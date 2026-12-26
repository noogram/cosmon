// SPDX-License-Identifier: AGPL-3.0-only

//! `DeepSeek` Harness (`dsh`) worker launch — sibling of [`crate::agy`]
//! (issue #244).
//!
//! `dsh`'s `headless` profile answers one task and exits:
//! `dsh --profile headless [--json] [--session-id <id>] [--permission-mode
//! <preset>] [--add-dir <path>] "<task>"`. A cosmon worker needs a session
//! that stays open for `cs whisper`, so the pane runs cosmon's driver
//! ([`crate::dsh_pane`], the hidden `cs dsh-pane`), which starts one dsh run
//! per turn and resumes the same dsh Session with `--session-id`.
//!
//! # Architectural posture
//!
//! A [`crate::registry::SupervisionMode::TmuxPane`] / `LoopOwnership::External`
//! / `RuntimeOwnership::Vendor` adapter, like agy: dsh runs its own agent loop,
//! cosmon supervises the pane through the standard `pane-died` hook.
//!
//! # Version pinning
//!
//! dsh is a developer preview whose README announces compatibility-breaking
//! changes, and this adapter reads dsh's `--json` run events for usage and
//! status. [`TESTED_VERSION`] is the release those events were read from;
//! [`check_version`] refuses any other version (see its documentation for why
//! it refuses rather than warns).

use std::path::{Path, PathBuf};

use cosmon_core::id::WorkerId;
use cosmon_state::events::worker_spawn::emit_worker_spawn_attempted;

use crate::agy::shell_escape;
use crate::spawn::SpawnError;
use crate::TmuxBackend;

pub use crate::spawn::AdapterTelemetry;

/// The adapter-name token carried on every Worker-Spawn Port event the dsh
/// transport emits.
pub const ADAPTER_NAME: &str = "dsh";

/// The dsh release whose `--json` run events, CLI flags and profile layout
/// this adapter was written against (deepseek-harness commit `841f76d3`).
pub const TESTED_VERSION: &str = "0.2.3-alpha.3";

/// File, in the molecule directory, holding the `--patch` overlay that pins
/// the model. dsh's headless profile has no `--model` flag; its model is the
/// `agent-default-model` row of the profile.
pub const MODEL_PATCH_FILE: &str = "dsh-model.patch.yml";

/// Permission arguments used when `[adapters.dsh].extra_args` is empty.
///
/// A worker commits in a git worktree whose metadata lives outside it, and
/// runs `cs evolve`, which writes the molecule's state outside the worktree;
/// headless dsh has no approval channel to ask. `danger-full-access` is dsh's
/// shipped preset with the `never` approval policy: the counterpart of agy's
/// `--dangerously-skip-permissions`.
pub const DEFAULT_PERMISSION_ARGS: [&str; 2] = ["--permission-mode", "danger-full-access"];

/// Error type for dsh adapter operations.
#[derive(Debug, thiserror::Error)]
pub enum DshError {
    /// Failed to spawn the dsh session.
    #[error("spawn failed: {0}")]
    SpawnFailed(String),

    /// A model pin is not in dsh's `provider/model` form.
    #[error(
        "dsh model `{0}` is not `<provider>/<model>` (for example \
         `deepseek-official/deepseek-v4-flash`): dsh selects a model by its \
         provider route and the provider's model id"
    )]
    InvalidModel(String),

    /// The installed dsh is not the version this adapter was written against.
    #[error(
        "dsh reports version `{found}`; cosmon's dsh adapter was written against \
         dsh {TESTED_VERSION}. dsh is a developer preview whose run events change \
         between releases, so cosmon refuses rather than misread usage and status. \
         Install dsh {TESTED_VERSION} or update the adapter"
    )]
    UnsupportedVersion {
        /// The version line dsh printed.
        found: String,
    },

    /// `dsh --version` could not be run or printed nothing.
    #[error(
        "cannot read the dsh version (`{binary} --version`): {reason}. cosmon's dsh \
         adapter was written against dsh {TESTED_VERSION} and refuses an unknown version"
    )]
    VersionUnknown {
        /// The binary that was probed.
        binary: String,
        /// Why no version was read.
        reason: String,
    },

    /// An I/O error occurred.
    #[error("I/O error: {0}")]
    Io(String),
}

impl From<DshError> for SpawnError {
    fn from(e: DshError) -> Self {
        match e {
            DshError::Io(m) => Self::Io(m),
            other => Self::SpawnFailed(other.to_string()),
        }
    }
}

/// A model pin split into dsh's provider route and the provider's model id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshModel {
    /// Registered provider route, e.g. `deepseek-official`.
    pub provider: String,
    /// Provider-owned model id, e.g. `deepseek-v4-flash`.
    pub model: String,
}

impl DshModel {
    /// Parse `<provider>/<model>`, split at the first `/` (a model id may
    /// itself contain slashes).
    ///
    /// # Errors
    /// Returns [`DshError::InvalidModel`] for a pin without both parts, or with
    /// whitespace or control characters, which a profile row cannot carry.
    pub fn parse(pin: &str) -> Result<Self, DshError> {
        let invalid = || DshError::InvalidModel(pin.to_owned());
        let (provider, model) = pin.split_once('/').ok_or_else(invalid)?;
        let clean = |part: &str| {
            !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control())
        };
        if !(clean(provider) && clean(model)) {
            return Err(invalid());
        }
        Ok(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
        })
    }

    /// The `--patch` overlay that selects this model for fresh dsh agents.
    ///
    /// Both fields are written because the row requires both. JSON string
    /// syntax is valid YAML double-quoted syntax for these characters.
    #[must_use]
    pub fn patch_yaml(&self) -> String {
        let quote = |s: &str| serde_json::Value::String(s.to_owned()).to_string();
        format!(
            "# Written by cosmon's dsh adapter: the model pinned for this worker.\n\
             - id: agent-default-model\n  config:\n    provider: {}\n    model: {}\n",
            quote(&self.provider),
            quote(&self.model)
        )
    }
}

/// Decide whether an installed dsh may be driven, from the first line of
/// `dsh --version`.
///
/// It refuses any version other than [`TESTED_VERSION`] instead of warning:
/// the risk is not a crash but a quiet misreading, since a renamed usage field
/// or failure code would show plausible counters or hide a quota refusal, and
/// a warning printed by a detached `cs tackle` is read by nobody. Refusing
/// costs the operator one pinned install.
///
/// # Errors
/// [`DshError::UnsupportedVersion`] for any other version line.
pub fn check_version(reported: &str) -> Result<(), DshError> {
    let found = reported.trim();
    let bare = found.strip_prefix('v').unwrap_or(found);
    if bare == TESTED_VERSION {
        Ok(())
    } else {
        Err(DshError::UnsupportedVersion {
            found: found.to_owned(),
        })
    }
}

/// Run `<binary> --version` and check it with [`check_version`]. Returns the
/// version line.
///
/// # Errors
/// [`DshError::VersionUnknown`] when the binary cannot run, exits non-zero or
/// prints nothing; [`DshError::UnsupportedVersion`] for another version.
pub fn probe_version(binary: &Path) -> Result<String, DshError> {
    let unknown = |reason: String| DshError::VersionUnknown {
        binary: binary.display().to_string(),
        reason,
    };
    let output = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .map_err(|e| unknown(e.to_string()))?;
    if !output.status.success() {
        return Err(unknown(format!("exited with {}", output.status)));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next().map(str::trim).unwrap_or_default();
    if line.is_empty() {
        return Err(unknown("it printed no version".to_owned()));
    }
    check_version(line)?;
    Ok(line.to_owned())
}

/// Configuration for spawning a dsh session.
#[derive(Debug, Clone)]
pub struct DshSessionConfig {
    /// Tmux socket name.
    pub socket: String,
    /// Tmux session name.
    pub session_name: String,
    /// Working directory: the worktree. dsh records it in every Session and
    /// resumes a Session only from the same directory.
    pub work_dir: String,
    /// Resolved dsh binary path (PATH-relative or absolute).
    pub binary: PathBuf,
    /// The pane driver: the `cs` executable whose hidden `dsh-pane`
    /// subcommand runs one dsh process per turn (see [`crate::dsh_pane`]).
    pub driver: PathBuf,
    /// Optional brief, the first run's task.
    pub prompt: Option<String>,
    /// Optional model pin, carried as a `--patch` overlay.
    pub model: Option<DshModel>,
    /// Permission arguments repeated on every run: [`DEFAULT_PERMISSION_ARGS`]
    /// or the operator's `[adapters.dsh].extra_args`.
    pub permission_args: Vec<String>,
    /// Optional IFBDD telemetry context.
    pub telemetry: Option<AdapterTelemetry>,
    /// Optional pre-existing worker the spawn path detected.
    pub pre_existing_worker: Option<WorkerId>,
    /// Environment entries injected into this tmux session with
    /// `new-session -e`.
    pub environment: Vec<(String, String)>,
}

/// Launch a dsh worker in a tmux window, with an optional terminal
/// incarnation captured at creation.
///
/// Writes the model overlay ([`MODEL_PATCH_FILE`]) into `mol_dir` when a model
/// is pinned, then starts the pane driver. The driver appends dsh's raw run
/// events to `dsh-stream.jsonl` in `mol_dir` and shows them readably.
///
/// # Errors
/// [`DshError::Io`] when the overlay cannot be written,
/// [`DshError::SpawnFailed`] when the tmux session cannot be created.
pub fn spawn_dsh_session_witnessed(
    config: &DshSessionConfig,
    mol_dir: &Path,
) -> Result<Option<cosmon_core::terminal::TerminalIdentity>, DshError> {
    if let Some(model) = &config.model {
        std::fs::write(mol_dir.join(MODEL_PATCH_FILE), model.patch_yaml())
            .map_err(|e| DshError::Io(e.to_string()))?;
    }
    let cmd = build_dsh_command(config, mol_dir);

    if let Some(t) = &config.telemetry {
        emit_worker_spawn_attempted(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            &config.work_dir,
            &t.invocation_uuid,
            0,
            config.pre_existing_worker.as_ref(),
        );
    }

    let backend = TmuxBackend::new(&config.socket);
    backend
        .spawn_worker_with_env_witnessed(
            &config.session_name,
            &config.work_dir,
            &cmd,
            &config.environment,
        )
        .map_err(|e| DshError::SpawnFailed(e.to_string()))
}

/// Build the shell command line for tmux.
///
/// Shape: `exec <driver> dsh-pane --molecule-dir <mol> [--prompt <prompt>] --
/// <dsh> --profile headless [--patch <mol>/dsh-model.patch.yml] --json
/// <permission args…>`, every word shell-quoted when it needs it.
///
/// - The driver appends `[--session-id <id>] -` to these words for each run
///   and writes the task on dsh's stdin: `-` is dsh's stdin marker, so a brief
///   that begins with a hyphen is never read as an option, and a long brief
///   never meets an argument-length limit.
/// - `--patch` is a launcher option, so it sits right after the profile; it is
///   repeated on every resume, as dsh requires of its run options.
/// - `exec` makes the driver the pane's process, so the pane dies with it.
#[must_use]
pub fn build_dsh_command(config: &DshSessionConfig, mol_dir: &Path) -> String {
    let mut words: Vec<String> = vec![
        "exec".into(),
        config.driver.to_string_lossy().into_owned(),
        "dsh-pane".into(),
        "--molecule-dir".into(),
        mol_dir.to_string_lossy().into_owned(),
    ];
    if let Some(prompt) = &config.prompt {
        words.push("--prompt".into());
        words.push(prompt.clone());
    }
    words.push("--".into());
    words.push(config.binary.to_string_lossy().into_owned());
    words.push("--profile".into());
    words.push("headless".into());
    if config.model.is_some() {
        words.push("--patch".into());
        words.push(
            mol_dir
                .join(MODEL_PATCH_FILE)
                .to_string_lossy()
                .into_owned(),
        );
    }
    words.push("--json".into());
    words.extend(config.permission_args.iter().cloned());
    words
        .iter()
        .map(|w| shell_escape(w))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DshSessionConfig {
        DshSessionConfig {
            socket: "s".into(),
            session_name: "n".into(),
            work_dir: "/w".into(),
            binary: PathBuf::from("dsh"),
            driver: PathBuf::from("/opt/cs"),
            prompt: Some("hi".into()),
            model: None,
            permission_args: DEFAULT_PERMISSION_ARGS.map(str::to_owned).to_vec(),
            telemetry: None,
            pre_existing_worker: None,
            environment: vec![],
        }
    }

    #[test]
    fn command_without_a_model_is_the_documented_shape() {
        assert_eq!(
            build_dsh_command(&cfg(), Path::new("/m")),
            "exec /opt/cs dsh-pane --molecule-dir /m --prompt hi -- dsh --profile headless \
             --json --permission-mode danger-full-access"
        );
    }

    #[test]
    fn a_model_travels_as_a_patch_after_the_profile() {
        let mut c = cfg();
        c.model = Some(DshModel::parse("deepseek-official/deepseek-v4-flash").unwrap());
        c.prompt = None;
        assert_eq!(
            build_dsh_command(&c, Path::new("/m")),
            "exec /opt/cs dsh-pane --molecule-dir /m -- dsh --profile headless \
             --patch /m/dsh-model.patch.yml --json --permission-mode danger-full-access"
        );
    }

    /// The default permission arguments realize the posture dsh requests
    /// (issue #256).
    #[test]
    fn default_permission_args_realize_the_requested_posture() {
        use cosmon_core::sandbox_posture::SandboxPosture;
        let words = DEFAULT_PERMISSION_ARGS.map(str::to_owned).to_vec();
        assert_eq!(
            Some(SandboxPosture::realize("dsh", &words)),
            SandboxPosture::requested("dsh")
        );
    }

    #[test]
    fn operator_permission_args_replace_the_default() {
        let mut c = cfg();
        c.permission_args = vec!["--permission-mode".into(), "workspace-write".into()];
        let cmd = build_dsh_command(&c, Path::new("/m"));
        assert!(
            cmd.ends_with("--json --permission-mode workspace-write"),
            "{cmd}"
        );
        assert!(!cmd.contains("danger"), "{cmd}");
    }

    #[test]
    fn a_model_pin_needs_a_provider_and_a_model() {
        assert_eq!(
            DshModel::parse("p/m/x").unwrap(),
            DshModel {
                provider: "p".into(),
                model: "m/x".into()
            }
        );
        for bad in ["deepseek-v4-flash", "/m", "p/", "p q/m", "p/m\n", ""] {
            assert!(
                matches!(DshModel::parse(bad), Err(DshError::InvalidModel(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_patch_selects_the_default_model_row() {
        let yaml = DshModel::parse("deepseek-official/deepseek-v4-flash")
            .unwrap()
            .patch_yaml();
        assert!(
            yaml.ends_with(
                "- id: agent-default-model\n  config:\n    provider: \"deepseek-official\"\n    \
                 model: \"deepseek-v4-flash\"\n"
            ),
            "{yaml}"
        );
    }

    #[test]
    fn only_the_tested_version_is_accepted() {
        assert!(check_version("0.2.3-alpha.3\n").is_ok());
        assert!(check_version("v0.2.3-alpha.3").is_ok());
        for other in ["0.2.3-alpha.4", "0.2.3", "0.2.3-alpha.3x", ""] {
            let err = check_version(other).unwrap_err().to_string();
            assert!(err.contains(TESTED_VERSION), "{err}");
            assert!(err.contains(&format!("`{}`", other.trim())), "{err}");
        }
    }

    #[test]
    fn a_missing_binary_is_an_unknown_version() {
        let err = probe_version(Path::new("/nonexistent/dsh")).unwrap_err();
        assert!(matches!(err, DshError::VersionUnknown { .. }), "{err}");
        assert!(err.to_string().contains("refuses an unknown version"));
    }

    // A sibling spawn can inherit the writer until exec, even with CLOEXEC.
    // Linux rejects an exec of the script during that interval with ETXTBSY.
    #[cfg(target_os = "linux")]
    #[test]
    fn scripts_execute_while_siblings_spawn() -> std::io::Result<()> {
        use std::process::Command;

        let dir = tempfile::tempdir()?;
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let status = Command::new("/bin/true")
                            .status()
                            .unwrap_or_else(|err| panic!("spawn /bin/true: {err}"));
                        assert!(status.success());
                    }
                });
            }
            for i in 0..200 {
                let path = dir.path().join(format!("script-{i}"));
                crate::executable_script::write_script(&path, "#!/bin/sh\nexit 17\n")?;
                assert_eq!(Command::new(path).status()?.code(), Some(17));
            }
            Ok(())
        })
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("dsh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn probe_version_reads_the_first_line_of_dsh_version() {
        let dir = tempfile::tempdir().unwrap();
        let ok = script(
            dir.path(),
            "[ \"$1\" = --version ] && printf '0.2.3-alpha.3\\nextra\\n'",
        );
        assert_eq!(probe_version(&ok).unwrap(), "0.2.3-alpha.3");
        let other = script(dir.path(), "echo 0.3.0");
        assert!(matches!(
            probe_version(&other),
            Err(DshError::UnsupportedVersion { found }) if found == "0.3.0"
        ));
    }

    #[test]
    fn a_failing_or_silent_version_probe_is_an_unknown_version() {
        let dir = tempfile::tempdir().unwrap();
        let failing = script(dir.path(), "echo 0.2.3-alpha.3; exit 2");
        let err = probe_version(&failing).unwrap_err();
        assert!(matches!(err, DshError::VersionUnknown { .. }), "{err}");
        assert!(err.to_string().contains("exited with"), "{err}");
        let silent = script(dir.path(), "exit 0");
        let err = probe_version(&silent).unwrap_err();
        assert!(err.to_string().contains("printed no version"), "{err}");
    }
}

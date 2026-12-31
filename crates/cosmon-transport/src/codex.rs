// SPDX-License-Identifier: AGPL-3.0-only

//! `Codex` (`OpenAI`) CLI session management — sibling of [`crate::claude`]
//! and [`crate::aider`].
//!
//! Spawns the publicly-installable `codex` binary
//! (`npm install -g @openai/codex`, Apache-2.0) inside a tmux pane —
//! the **outside-in safety valve** path. Perpendicular to the in-process
//! `cosmon-agent-harness` work: empirical capability today without
//! surrendering the structural contract.
//!
//! # Architectural posture
//!
//! This module deliberately does **not** introduce a
//! `crate::registry::SupervisionMode::Subprocess` variant. The
//! existing [`crate::registry::SupervisionMode::TmuxPane`] satisfies
//! the codex spawn path verbatim — the binary runs in a tmux pane and
//! cosmon's standard `pane-died` hook is the supervisor. The
//! binary-name distinction is a pane-signature concern (ADR-098 §C3),
//! not a supervision-mode concern.
//!
//! If during operational use a non-tmux supervision path proves
//! necessary, surface the finding in the molecule's `log.md` — adding
//! a new `SupervisionMode` variant is an ADR-grade decision (it widens
//! ADR-101's typestate), not a backdoor patch.
//!
//! # Version pin — three load-bearing pillars (tolnay §Q3)
//!
//! The pin is **decorative** unless all three of these are wired:
//! 1. **Config** — `.cosmon/adapters/codex.toml` carries
//!    `codex.version = "=0.49.2"` (the Cargo "=X.Y.Z" form is the
//!    precedent).
//! 2. **Runtime check** — `CodexAdapter::new` parses `codex --version`
//!    and refuses construction if it does not match.
//! 3. **Telemetry** — the mismatch is emitted as an
//!    [`EventV2::AdapterLivenessProbed`](cosmon_core::event_v2::EventV2::AdapterLivenessProbed)
//!    Stuck event with reason prefix `SF-7 binary_version_mismatch
//!    expected=<X> found=<Y>` so the operator sees it on the same
//!    cat-test surface as openai's SF-1..SF-5 trauma.
//!
//! The fake-binary test (`adapter_construction_fails_on_version_mismatch`)
//! exercises all three: a `/tmp/fake-codex/codex` script that emits
//! a wrong version string, a `PATH` override, and an assertion that
//! `CodexAdapter::new` both errors *and* writes the SF-7 envelope to
//! a test telemetry sink.

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};

use chrono::Utc;
use cosmon_core::advisory_attempt::{
    AdvisoryObservation, AdvisoryUnavailableReason, NativeAdvisoryProtocol, NativeAdvisoryTool,
    NativeCapabilityObservation,
};
use cosmon_core::event_v2::{AdapterHandleState, AdapterProbeKind, AdapterProbeResult};
use cosmon_core::id::WorkerId;
use cosmon_state::events::worker_spawn::{
    emit_adapter_briefing_consumed, emit_adapter_handle_reconciled, emit_adapter_liveness_probed,
    emit_worker_spawn_attempted,
};
use serde::{Deserialize, Serialize};
use toml_edit::{value, DocumentMut};

use crate::spawn::SpawnError;
use crate::TmuxBackend;

pub use crate::spawn::AdapterTelemetry;

/// The adapter-name token carried on every Worker-Spawn Port event the
/// codex transport emits.
pub const ADAPTER_NAME: &str = "codex";

/// Build a provider-neutral observation from injected Codex probe results.
///
/// The caller is responsible for invoking `codex --version` and
/// `codex features list` with the same profile and `-c` settings as the root
/// worker, and for supplying the tool names actually exposed to that root
/// model. This pure translator never starts a process and never reads global
/// configuration. A source checkout or default feature table is therefore not
/// mistaken for an installed worker observation.
///
/// V1 and V2 share `spawn_agent` and `wait_agent`; exclusive tool names and
/// the effective feature listing disambiguate them. Contradictory evidence is
/// retained as `conflicting_evidence`, not silently resolved.
#[must_use]
pub fn observe_native_advisory_capabilities(
    binary_version: Option<&str>,
    realized_model: Option<&str>,
    feature_listing: Option<&str>,
    exposed_tool_names: Option<&[String]>,
) -> NativeCapabilityObservation {
    let binary_version = text_observation(binary_version, "codex.--version.v1");
    let realized_model = text_observation(realized_model, "codex.root-model.v1");
    let feature_flags = feature_listing.map_or(
        AdvisoryObservation::Unavailable {
            reason: AdvisoryUnavailableReason::NotObserved,
        },
        |listing| match parse_advisory_feature_listing(listing) {
            Some(flags) => AdvisoryObservation::Observed {
                value: flags,
                source: "codex.features-list.v1".to_owned(),
            },
            None => AdvisoryObservation::Unavailable {
                reason: AdvisoryUnavailableReason::MalformedSource,
            },
        },
    );

    let tools = exposed_tool_names.map_or(
        AdvisoryObservation::Unavailable {
            reason: AdvisoryUnavailableReason::NotObserved,
        },
        |names| AdvisoryObservation::Observed {
            value: names
                .iter()
                .filter_map(|name| map_advisory_tool(name))
                .collect(),
            source: "codex.root-tool-exposure.v1".to_owned(),
        },
    );
    let protocol = infer_advisory_protocol(&feature_flags, &tools);
    NativeCapabilityObservation {
        binary_version,
        realized_model,
        feature_flags,
        tools,
        protocol,
    }
}

fn text_observation(value: Option<&str>, source: &str) -> AdvisoryObservation<String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => AdvisoryObservation::Observed {
            value: value.to_owned(),
            source: source.to_owned(),
        },
        None => AdvisoryObservation::Unavailable {
            reason: AdvisoryUnavailableReason::NotObserved,
        },
    }
}

fn parse_advisory_feature_listing(
    listing: &str,
) -> Option<std::collections::BTreeMap<String, bool>> {
    let wanted = ["multi_agent", "multi_agent_v2", "agent_message_board"];
    let mut flags = std::collections::BTreeMap::new();
    for line in listing.lines() {
        let columns: Vec<&str> = line.split_whitespace().collect();
        let Some(name) = columns
            .first()
            .copied()
            .filter(|name| wanted.contains(name))
        else {
            continue;
        };
        let value = columns
            .last()
            .and_then(|value| value.parse::<bool>().ok())?;
        flags.insert(name.to_owned(), value);
    }
    (!flags.is_empty()).then_some(flags)
}

fn map_advisory_tool(name: &str) -> Option<NativeAdvisoryTool> {
    let name = name
        .rsplit(['.', ':'])
        .find(|part| !part.is_empty())
        .unwrap_or(name);
    match name {
        "spawn_agent" => Some(NativeAdvisoryTool::Spawn),
        "send_message" => Some(NativeAdvisoryTool::Message),
        "followup_task" => Some(NativeAdvisoryTool::FollowUp),
        "wait_agent" => Some(NativeAdvisoryTool::Wait),
        "interrupt_agent" => Some(NativeAdvisoryTool::Interrupt),
        "list_agents" => Some(NativeAdvisoryTool::List),
        "send_input" => Some(NativeAdvisoryTool::SendInput),
        "resume_agent" => Some(NativeAdvisoryTool::Resume),
        "close_agent" => Some(NativeAdvisoryTool::Close),
        "create_channel" | "get_channels" | "list_threads" | "search_posts" | "read_thread"
        | "read_post" | "subscribe" | "unsubscribe" | "post" => {
            Some(NativeAdvisoryTool::MessageBoard)
        }
        _ => None,
    }
}

fn infer_advisory_protocol(
    features: &AdvisoryObservation<std::collections::BTreeMap<String, bool>>,
    tools: &AdvisoryObservation<std::collections::BTreeSet<NativeAdvisoryTool>>,
) -> AdvisoryObservation<NativeAdvisoryProtocol> {
    let tool_protocol = tools.value().and_then(|tools| {
        let v1 = tools
            .iter()
            .any(|tool| matches!(tool, NativeAdvisoryTool::Resume | NativeAdvisoryTool::Close));
        let v2 = tools.iter().any(|tool| {
            matches!(
                tool,
                NativeAdvisoryTool::FollowUp
                    | NativeAdvisoryTool::Interrupt
                    | NativeAdvisoryTool::List
                    | NativeAdvisoryTool::MessageBoard
            )
        });
        match (v1, v2) {
            (true, false) => Some(NativeAdvisoryProtocol::V1),
            (false, true) => Some(NativeAdvisoryProtocol::V2),
            _ => None,
        }
    });
    let feature_protocol = features.value().and_then(|features| {
        if features.get("multi_agent_v2") == Some(&true) {
            Some(NativeAdvisoryProtocol::V2)
        } else if features.get("multi_agent") == Some(&true) {
            Some(NativeAdvisoryProtocol::V1)
        } else {
            None
        }
    });
    match (tool_protocol, feature_protocol) {
        (Some(tool), Some(feature)) if tool != feature => AdvisoryObservation::Unavailable {
            reason: AdvisoryUnavailableReason::ConflictingEvidence,
        },
        (Some(protocol), _) => AdvisoryObservation::Observed {
            value: protocol,
            source: "codex.root-tool-exposure.v1".to_owned(),
        },
        (None, Some(protocol)) => AdvisoryObservation::Observed {
            value: protocol,
            source: "codex.features-list.v1".to_owned(),
        },
        (None, None) => AdvisoryObservation::Unavailable {
            reason: if features.value().is_some() || tools.value().is_some() {
                AdvisoryUnavailableReason::Unsupported
            } else {
                AdvisoryUnavailableReason::NotObserved
            },
        },
    }
}

/// Default config-file path for the version pin (relative to the
/// cosmon project root). Operator may override per-call via
/// `CodexAdapter::new_with_config_path`.
pub const DEFAULT_PIN_PATH: &str = ".cosmon/adapters/codex.toml";

/// Parsed shape of `.cosmon/adapters/codex.toml`.
///
/// Minimal by design — the only load-bearing field is `codex.version`.
/// A future C6-style extension (extra args, pane signatures override)
/// hangs new fields off this struct without breaking the construction
/// contract.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct CodexConfigFile {
    /// The `[codex]` table.
    #[serde(default)]
    pub codex: CodexConfigSection,
}

/// Body of the `[codex]` table.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct CodexConfigSection {
    /// Pinned codex binary version string. The form mirrors Cargo's
    /// `=X.Y.Z` discipline — the leading `=` is optional and stripped
    /// for the equality check, so both `version = "=0.49.2"` and
    /// `version = "0.49.2"` resolve to the same pin.
    #[serde(default)]
    pub version: Option<String>,
}

/// Error type for codex adapter operations.
#[derive(Debug, thiserror::Error)]
pub enum CodexError {
    /// Failed to spawn the codex session.
    #[error("spawn failed: {0}")]
    SpawnFailed(String),

    /// Failed to kill the session.
    #[error("kill failed: {0}")]
    KillFailed(String),

    /// An I/O error occurred.
    #[error("I/O error: {0}")]
    Io(String),

    /// The installed codex binary does not match the pinned version
    /// (SF-7 binary-version-mismatch silent-failure class).
    ///
    /// Carries both `expected` (from `.cosmon/adapters/codex.toml`) and
    /// `found` (parsed from `codex --version`) so the operator sees
    /// both on stderr without a second tool invocation.
    #[error("SF-7 binary_version_mismatch expected={expected} found={found}")]
    BinaryVersionMismatch {
        /// Pinned version from `.cosmon/adapters/codex.toml`.
        expected: String,
        /// Observed version from `codex --version`.
        found: String,
    },

    /// The pinned config file declared no version. The pin is not
    /// optional — a missing version is a load-bearing-config error,
    /// not a "fall back to whatever" signal.
    #[error("codex config at {path} declares no version pin")]
    MissingVersionPin {
        /// Path the constructor consulted.
        path: PathBuf,
    },

    /// The codex binary could not be invoked (not on PATH, exec
    /// failure, killed by signal).
    #[error("codex binary invocation failed: {0}")]
    BinaryUnavailable(String),

    /// Reading or parsing the version-pin config file failed.
    #[error("codex config at {path} unreadable: {reason}")]
    ConfigUnreadable {
        /// Path the constructor consulted.
        path: PathBuf,
        /// Underlying I/O / parse error message.
        reason: String,
    },

    /// Codex's user config could not be updated with the worker worktree's
    /// trust grant, so an interactive spawn would stall at a prompt.
    #[error("codex project trust config at {path} could not be updated: {reason}")]
    TrustConfig {
        /// User config path that was read or written.
        path: PathBuf,
        /// Underlying filesystem or TOML error.
        reason: String,
    },
}

impl From<CodexError> for SpawnError {
    fn from(e: CodexError) -> Self {
        match e {
            CodexError::SpawnFailed(m) => Self::SpawnFailed(m),
            CodexError::KillFailed(m) => Self::KillFailed(m),
            CodexError::Io(m) => Self::Io(m),
            other => Self::SpawnFailed(other.to_string()),
        }
    }
}

/// Launch mode for a codex worker pane.
///
/// The two modes mirror codex's own top-level shape (`codex [OPTIONS]
/// [PROMPT]` vs `codex exec [PROMPT]`):
///
/// - [`CodexMode::Interactive`] — the **default** since task-20260711-246d.
///   Spawns codex's steerable TUI (`codex <flags>`, no `exec` subcommand),
///   the same shape the `claude` adapter uses: the pane stays open after
///   the task, the worker is driveable by `cs whisper`, and completion is
///   the worker calling `cs evolve`/`cs complete` — not the pane dying.
///   This is the parity mode that makes a codex worker pilotable exactly
///   like a claude worker.
/// - [`CodexMode::Exec`] — the legacy `codex exec '<prompt>'`
///   fire-and-forget batch mode. Non-interactive, non-steerable; kept
///   reachable for batch use via `[adapters.codex].mode = "exec"`.
///
/// The `Default` is [`CodexMode::Interactive`] — selecting `--adapter codex`
/// with no further config gives the steerable pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodexMode {
    /// Steerable interactive TUI (parity with the claude adapter).
    #[default]
    Interactive,
    /// Non-interactive `codex exec` batch mode (fire-and-forget).
    Exec,
}

impl CodexMode {
    /// Parse the `[adapters.codex].mode` config value.
    ///
    /// `"exec"` (case-insensitive) selects [`CodexMode::Exec`]; every other
    /// value — including `"interactive"`, the empty string, and any typo —
    /// resolves to the [`CodexMode::Interactive`] default. Fail-*open* to
    /// the steerable mode by design: an unrecognised knob must never
    /// silently drop a worker back into the non-steerable batch path.
    #[must_use]
    pub fn from_config_str(s: &str) -> Self {
        if s.trim().eq_ignore_ascii_case("exec") {
            Self::Exec
        } else {
            Self::Interactive
        }
    }
}

/// Default `RUST_LOG` level for an interactive codex worker.
///
/// codex emits OTEL telemetry at `INFO` by default, which floods the
/// `cs peek` pane with noise that drowns the actual conversation (the
/// "weird" pane the operator reported 2026-07-11). Pinning `RUST_LOG=error`
/// on the interactive spawn keeps the pane readable without suppressing
/// genuine failures. Applied only in [`CodexMode::Interactive`]; `codex
/// exec` is left untouched so batch telemetry capture is unchanged.
pub const INTERACTIVE_LOG_LEVEL: &str = "error";

/// Default flags for an interactive codex worker.
///
/// - `--dangerously-bypass-approvals-and-sandbox` — no tool approval prompts
///   and no internal sandbox. Codex's separate repository trust gate is
///   handled by the exact-path pre-trust in [`spawn_codex_session`].
///   A cosmon worker already runs in an externally-supervised
///   git worktree + tmux pane (exactly the "externally sandboxed
///   environment" the flag's own help names), so the worker can run
///   `cargo` / `git` autonomously to completion.
/// - `--no-alt-screen` — render the TUI inline into normal scrollback
///   instead of the alternate screen. This keeps `tmux capture-pane`
///   (both the readiness probe and `cs peek`) showing the real
///   conversation, and is what makes the pane clean and driveable.
///
/// Overridable per-installation via `[adapters.codex].extra_args`; when
/// that row is non-empty it replaces this default set verbatim.
pub const DEFAULT_INTERACTIVE_ARGS: &[&str] = &[BYPASS_SANDBOX_FLAG, "--no-alt-screen"];

/// Flag that gives a codex worker its autonomy posture: no approval prompts and
/// no internal sandbox.
pub const BYPASS_SANDBOX_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";

/// Argv tokens (and `-c` key prefixes) by which an operator selects a codex
/// sandbox or permission posture of their own.
const OPERATOR_SANDBOX_FLAGS: &[&str] = &["--sandbox", "-s", "--full-auto", BYPASS_SANDBOX_FLAG];

/// Whether `args` already pick a sandbox/permission posture: a sandbox flag, or
/// a `-c sandbox_mode=…` / `-c default_permissions=…` setting.
fn sets_sandbox_posture(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let arg = arg.trim();
        OPERATOR_SANDBOX_FLAGS.contains(&arg)
            || arg.starts_with("--sandbox=")
            || arg.starts_with("sandbox_mode=")
            || arg.starts_with("default_permissions=")
    })
}

/// Posture flags of a [`CodexMode::Exec`] worker.
///
/// `codex exec` without a sandbox flag runs `read-only`: the worker cannot
/// write its worktree, commit, or write the galaxy state store (observed
/// 2026-10-28, and `workspace-write` keeps every `.git` directory read-only even
/// under `--add-dir`, so no sandboxed posture can commit). An exec worker runs
/// in the same externally supervised worktree as an interactive one, so it gets
/// the same posture ([`BYPASS_SANDBOX_FLAG`]) unless the operator chose one:
/// a non-empty `extra_args` replaces the default verbatim, and a sandbox setting
/// in `harness_args` suppresses it.
fn exec_posture_args(config: &CodexSessionConfig) -> Vec<String> {
    if !config.extra_args.is_empty() {
        config.extra_args.clone()
    } else if sets_sandbox_posture(&config.harness_args) {
        Vec::new()
    } else {
        vec![BYPASS_SANDBOX_FLAG.to_owned()]
    }
}

/// The interactive launch flags: `extra_args` when set, else
/// [`DEFAULT_INTERACTIVE_ARGS`].
fn interactive_flags(config: &CodexSessionConfig) -> Vec<String> {
    if config.extra_args.is_empty() {
        DEFAULT_INTERACTIVE_ARGS
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        config.extra_args.clone()
    }
}

/// The permission-carrying words of a codex launch: the mode's posture flags
/// plus the harness settings, which may carry a `sandbox_mode` of their own.
/// The single source for both [`build_codex_command`] and the sandbox-posture
/// receipt (issue #256).
#[must_use]
pub fn posture_words(config: &CodexSessionConfig) -> Vec<String> {
    let mut words = match config.mode {
        CodexMode::Exec => exec_posture_args(config),
        CodexMode::Interactive => interactive_flags(config),
    };
    words.extend(config.harness_args.iter().cloned());
    words
}

/// Configuration for spawning a codex session.
#[derive(Debug, Clone)]
pub struct CodexSessionConfig {
    /// Tmux socket name.
    pub socket: String,
    /// Tmux session name.
    pub session_name: String,
    /// Working directory. The tmux session is created with this as its
    /// cwd (`tmux new-session -c <work_dir>`), so codex inherits it
    /// without a redundant `--cd`/`--workdir` flag. Retained on the
    /// config because the spawn-telemetry envelope records it.
    pub work_dir: String,
    /// Resolved codex binary path (PATH-relative or absolute).
    pub binary: PathBuf,
    /// Optional prompt.
    ///
    /// In [`CodexMode::Exec`] this is forwarded as the positional argument
    /// to `codex exec`. In [`CodexMode::Interactive`] it is **not** placed
    /// on the command line — the prompt is injected into the TUI composer
    /// after readiness (mirroring the claude adapter), so the assembled
    /// command carries no positional prompt.
    pub prompt: Option<String>,
    /// Launch mode (interactive TUI vs `codex exec` batch). Defaults to
    /// [`CodexMode::Interactive`].
    pub mode: CodexMode,
    /// Optional model pin resolved by the common Incarnation selector.
    /// Carried as codex's native `--model` flag in both launch modes.
    pub model: Option<String>,
    /// Extra flags for the spawn. Empty means "use the mode's default posture"
    /// ([`DEFAULT_INTERACTIVE_ARGS`], or [`BYPASS_SANDBOX_FLAG`] in
    /// [`CodexMode::Exec`]); a non-empty list replaces that default verbatim.
    pub extra_args: Vec<String>,
    /// Optional IFBDD telemetry context.
    pub telemetry: Option<AdapterTelemetry>,
    /// Optional pre-existing worker the spawn path detected.
    pub pre_existing_worker: Option<WorkerId>,
    /// Environment entries injected into this tmux session with
    /// `new-session -e`. Gateway credentials belong here so they never appear
    /// in the pane command, molecule events, or logs.
    pub environment: Vec<(String, String)>,
    /// Optional operator git identity to pin on the codex worker
    /// (delib-20260717-194b, F3 — the codex belt-and-suspenders).
    ///
    /// codex is the sharpest case of the author-slot leak: an external CLI whose
    /// own git identity is out of cosmon's process. Per-worktree `git config`
    /// (F2) loses to the `GIT_AUTHOR_*` / `GIT_COMMITTER_*` environment, so when
    /// this is `Some`, [`build_codex_command`] prefixes those four variables —
    /// author AND committer, both set to the operator — onto the spawn command,
    /// and env beats config. `None` leaves the command byte-identical to the
    /// pre-194b shape (a bare CI checkout with no resolvable identity).
    pub git_identity: Option<GitIdentity>,

    /// Extra directories the codex sandbox must treat as **writable**, beyond
    /// the primary workspace (cwd = the worker's worktree).
    ///
    /// # The bug this closes (task-20260723-91db, Blocage 2)
    ///
    /// A cosmon worker's cwd is its isolated worktree
    /// (`<main-repo>/.worktrees/<mol>/`), but the fleet state it must write —
    /// the `fleet.lock` / `trunk.lock` advisory locks, molecule state, and
    /// `events.jsonl` — lives in the **main** repo's `.cosmon/state/`
    /// (walk-up discovery redirects a worktree's state host to the main
    /// checkout, see `cosmon_filestore::walk_up_find_cosmon_dir_from`). That
    /// path is a sibling-of-an-ancestor of the worktree, i.e. *outside* the
    /// cwd subtree. Codex's `workspace-write` seatbelt/landlock sandbox makes
    /// only the cwd (and `$TMPDIR`) writable by default, so `cs evolve` /
    /// `cs complete` writing the lock there fails with `Operation not
    /// permitted` — the codex worker does the work but can never persist it
    /// or self-complete, and the molecule wedges `running` with a dead pane
    /// (observed 2× — eb9f, e559). The morphological fix is codex's own
    /// first-class `--add-dir <DIR>` flag ("Additional directories that
    /// should be writable alongside the primary workspace"): each root here
    /// is emitted as one `--add-dir` on the spawn command.
    ///
    /// **Structural, not preferential.** These `--add-dir` flags are emitted
    /// in *both* launch modes and are **not** part of the
    /// [`DEFAULT_INTERACTIVE_ARGS`] set an
    /// `[adapters.codex].extra_args` row replaces — an operator who overrides
    /// the flags to adopt a genuine `--sandbox workspace-write` posture (the
    /// escape hatch that *drops* the nuclear
    /// `--dangerously-bypass-approvals-and-sandbox` default) must never
    /// thereby lose the worker's ability to write its own completion lock.
    /// Empty (the absence-default) emits no `--add-dir` and leaves the command
    /// byte-identical to the pre-fix shape.
    pub writable_roots: Vec<PathBuf>,

    /// Pre-rendered **harness-setting** argv tokens (ADR-177 / issue #65):
    /// one `-c`, one `key=value`, per resolved key, in the order the resolver
    /// produced them.
    ///
    /// Carried **verbatim**. This transport neither parses nor validates a
    /// token: `-c` accepts any dotted key and TOML-parses the value, so there
    /// is no unknown-key set to reject against, and an allowlist here would be
    /// enumerating a set codex does not have. A key codex cannot use fails in
    /// codex's own parser, at launch, loudly.
    ///
    /// **Structural, like [`Self::writable_roots`].** These tokens are emitted
    /// in *both* launch modes and are **not** part of the
    /// [`DEFAULT_INTERACTIVE_ARGS`] set an `[adapters.codex].extra_args` row
    /// replaces: an operator overriding the interactive flags must not thereby
    /// lose the effort their formula step pinned. The two surfaces have
    /// opposite merge semantics on purpose — `extra_args` replaces wholesale,
    /// harness settings merge per key — and keeping them disjoint is what stops
    /// them being one mechanism wearing two names (ADR-177 Decision 3).
    ///
    /// Empty (the absence-default) appends nothing and leaves the command
    /// byte-identical to the pre-#65 shape.
    pub harness_args: Vec<String>,

    /// Whether this worker may inherit `OPENAI_API_KEY` / `CODEX_API_KEY`
    /// from the dispatching process's environment.
    ///
    /// `false` (the default) is the safe posture: [`build_codex_command`]
    /// prepends `env -u OPENAI_API_KEY -u CODEX_API_KEY` so a codex worker
    /// authenticated via `codex login` (`ChatGPT`) is never diverted onto a
    /// stale or unrelated API key frozen into the tmux server's environment
    /// (observed 2026-09-26). The caller resolves this field from
    /// `[adapters.codex].pass_api_key` in `.cosmon/config.toml`
    /// (`cosmon_core::config::AdapterEntry::pass_api_key`, default `false`).
    /// `true` restores pass-through for an installation that intentionally
    /// bills codex by API key.
    pub pass_api_key: bool,
    /// Apply the selected adapter's account policy on shell and supervised launches.
    pub settings: cosmon_core::worker_argv::WorkerSettings,
    /// Isolated Codex home containing this member's measured `hooks.json`
    /// form. `None` keeps a non-member launch byte-identical.
    pub work_hook_home: Option<PathBuf>,
    /// The molecule's state directory, exported as `COSMON_MOL_DIR` so the
    /// worker's `cs` and any wrapper it runs can stamp the molecule. `None`
    /// exports nothing (a launch that is not a molecule dispatch).
    pub mol_dir: Option<PathBuf>,
    /// The molecule id, exported as `COSMON_PARENT_MOL_ID`. Present on every
    /// adapter's launch line, not only the claude one.
    pub parent_mol_id: Option<String>,
}

/// An operator git identity — the `(name, email)` pinned into the author and
/// committer slots of a worker's commits (delib-20260717-194b, F3).
///
/// The maker (Noogram) and the real adapter are credited only on
/// `Co-Authored-By:` trailers; this identity is the human operator, resolved
/// from the repo's own git config and never invented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitIdentity {
    /// Operator display name (`user.name`).
    pub name: String,
    /// Operator email (`user.email`).
    pub email: String,
}

/// Assemble the shell command string handed to the tmux backend for a
/// codex worker — the pure, unit-testable seam (mirror of
/// `cosmon_cli::tackle_env::build_claude_command`).
///
/// - [`CodexMode::Exec`] → `codex exec '<prompt>'` (the legacy batch shape;
///   the prompt is single-quote escaped).
/// - [`CodexMode::Interactive`] → `RUST_LOG=error codex <flags>` with **no**
///   positional prompt (the caller injects it into the composer after
///   readiness). [`spawn_codex_session`] pre-trusts `config.work_dir` before
///   executing this command. `<flags>` is [`DEFAULT_INTERACTIVE_ARGS`] unless
///   `config.extra_args` overrides it. The command also selects the worker's
///   own profile overlay so a setting changed in the TUI never reaches the
///   global codex config (issue #84,
///   [`cosmon_core::worker_argv::codex_worker_profile_args`]).
///
/// Neither mode overrides `check_for_update_on_startup`: update policy belongs
/// to the operator. An explicit value can still arrive through
/// [`CodexSessionConfig::harness_args`], while an interactive update prompt is
/// surfaced by the default `cs patrol` dialogue scan and blocks `cs whisper`
/// delivery. `cs tackle` also inspects the pane before briefing delivery.
#[must_use]
pub fn build_codex_command(config: &CodexSessionConfig) -> String {
    let bin = shell_escape(&config.binary.to_string_lossy());
    let connectors = config
        .settings
        .codex_connector_args(&[&config.extra_args, &config.harness_args]);
    let cmd = match config.mode {
        CodexMode::Exec => {
            let mut cmd = bin;
            cmd.push_str(" exec");
            push_writable_roots(&mut cmd, &config.writable_roots);
            push_harness_args(&mut cmd, &config.harness_args);
            push_harness_args(&mut cmd, &connectors);
            for token in
                cosmon_core::worker_argv::codex_work_hook_args(config.work_hook_home.is_some())
            {
                cmd.push(' ');
                cmd.push_str(&shell_escape(&token));
            }
            if let Some(ref model) = config.model {
                cmd.push_str(" --model ");
                cmd.push_str(&shell_escape(model));
            }
            for flag in exec_posture_args(config) {
                cmd.push(' ');
                cmd.push_str(&shell_escape(&flag));
            }
            if let Some(ref prompt) = config.prompt {
                let escaped = prompt.replace('\'', "'\\''");
                let _ = write!(cmd, " '{escaped}'");
            }
            cmd
        }
        CodexMode::Interactive => {
            // Quiet OTEL telemetry so the pane is readable, then the bare
            // interactive binary with its autonomy + inline-scrollback flags.
            // No positional prompt — it is injected post-readiness (the
            // claude-mirror that also fixes the submission bug).
            let mut cmd = format!("RUST_LOG={INTERACTIVE_LOG_LEVEL} {bin}");
            push_writable_roots(&mut cmd, &config.writable_roots);
            push_harness_args(&mut cmd, &config.harness_args);
            push_harness_args(&mut cmd, &connectors);
            for token in
                cosmon_core::worker_argv::codex_work_hook_args(config.work_hook_home.is_some())
            {
                cmd.push(' ');
                cmd.push_str(&shell_escape(&token));
            }
            // Issue #84: the worker's own profile overlay, from the builder
            // the library executor renders too (ADR-181).
            for token in cosmon_core::worker_argv::codex_worker_profile_args(
                &config.session_name,
                &[&config.extra_args, &config.harness_args],
            ) {
                cmd.push(' ');
                cmd.push_str(&shell_escape(&token));
            }
            if let Some(ref model) = config.model {
                cmd.push_str(" --model ");
                cmd.push_str(&shell_escape(model));
            }
            for flag in &interactive_flags(config) {
                cmd.push(' ');
                cmd.push_str(&shell_escape(flag));
            }
            cmd
        }
    };
    let mut env_prefix = String::new();
    if let Some(home) = &config.work_hook_home {
        let _ = write!(
            env_prefix,
            "CODEX_HOME={} ",
            shell_escape(&home.to_string_lossy())
        );
    }
    let mol_dir = config
        .mol_dir
        .as_deref()
        .or_else(|| config.work_hook_home.as_deref().and_then(Path::parent));
    for (name, value) in
        crate::spawn::molecule_environment(mol_dir, config.parent_mol_id.as_deref())
    {
        let _ = write!(env_prefix, "{name}={} ", shell_escape(&value));
    }
    let cmd = format!("{env_prefix}{cmd}");
    let cmd = push_api_key_strip(cmd, config.pass_api_key, &config.environment);
    prefix_git_identity_env(config.git_identity.as_ref(), cmd)
}

/// Resolve argv for direct-child supervision, without interpreting a shell string.
#[must_use]
pub fn supervised_worker_args(config: &CodexSessionConfig) -> Vec<String> {
    let mut args = Vec::new();
    if config.mode == CodexMode::Exec {
        args.push("exec".to_owned());
    }
    for root in &config.writable_roots {
        args.extend(["--add-dir".to_owned(), root.to_string_lossy().into_owned()]);
    }
    args.extend(config.harness_args.iter().cloned());
    args.extend(
        config
            .settings
            .codex_connector_args(&[&config.extra_args, &config.harness_args]),
    );
    args.extend(cosmon_core::worker_argv::codex_work_hook_args(
        config.work_hook_home.is_some(),
    ));
    if config.mode == CodexMode::Interactive {
        args.extend(cosmon_core::worker_argv::codex_worker_profile_args(
            &config.session_name,
            &[&config.extra_args, &config.harness_args],
        ));
    }
    if let Some(model) = &config.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    match config.mode {
        CodexMode::Exec => {
            args.extend(exec_posture_args(config));
            if let Some(prompt) = &config.prompt {
                args.push(prompt.clone());
            }
        }
        CodexMode::Interactive => {
            if config.extra_args.is_empty() {
                args.extend(
                    DEFAULT_INTERACTIVE_ARGS
                        .iter()
                        .map(|value| (*value).to_owned()),
                );
            } else {
                args.extend(config.extra_args.iter().cloned());
            }
        }
    }
    args
}

/// Resolve the same credential stripping, authority and identity changes as the historic
/// command builder. Values travel only through the session environment, never a receipt.
#[must_use]
pub fn supervised_worker_environment(config: &CodexSessionConfig) -> Vec<(String, Option<String>)> {
    let mut changes = std::collections::BTreeMap::new();
    if !config.pass_api_key {
        for name in API_KEY_ENV_VARS {
            changes.insert((*name).to_owned(), None);
        }
    }
    for (name, value) in &config.environment {
        changes.insert(name.clone(), Some(value.clone()));
    }
    if config.mode == CodexMode::Interactive {
        changes.insert(
            "RUST_LOG".to_owned(),
            Some(INTERACTIVE_LOG_LEVEL.to_owned()),
        );
    }
    if let Some(home) = &config.work_hook_home {
        changes.insert(
            "CODEX_HOME".to_owned(),
            Some(home.to_string_lossy().into_owned()),
        );
    }
    let mol_dir = config
        .mol_dir
        .as_deref()
        .or_else(|| config.work_hook_home.as_deref().and_then(Path::parent));
    for (name, value) in
        crate::spawn::molecule_environment(mol_dir, config.parent_mol_id.as_deref())
    {
        changes.insert(name, Some(value));
    }
    if let Some(identity) = &config.git_identity {
        for (name, value) in [
            ("GIT_AUTHOR_NAME", &identity.name),
            ("GIT_COMMITTER_NAME", &identity.name),
            ("GIT_AUTHOR_EMAIL", &identity.email),
            ("GIT_COMMITTER_EMAIL", &identity.email),
        ] {
            changes.insert(name.to_owned(), Some(value.clone()));
        }
    }
    changes.into_iter().collect()
}

/// Env vars codex reads as ambient API-key credentials, stripped by default
/// (see [`CodexSessionConfig::pass_api_key`]).
const API_KEY_ENV_VARS: &[&str] = &["OPENAI_API_KEY", "CODEX_API_KEY"];

/// Prepend `env -u OPENAI_API_KEY -u CODEX_API_KEY` onto `cmd` unless
/// `pass_api_key` opts back into inheriting them. A variable explicitly
/// supplied through the session-scoped `environment` channel is preserved:
/// it is intentional configuration, not ambient inheritance.
///
/// `env -u NAME` unsets `NAME` for the child it execs, which is what
/// actually matters here: the tmux **server** froze `OPENAI_API_KEY` into
/// its own environment at first spawn, and every `new-session` pane
/// inherits that frozen snapshot regardless of what the dispatching shell
/// looks like at tackle-time (same mechanics as the `CLAUDE_CONFIG_DIR`
/// freeze `cosmon_cli::tackle_env` documents). Unsetting in the launched
/// process's own env — here, at the front of the command the tmux pane
/// execs — is the point where it actually takes effect; exporting or
/// unsetting it in the operator's shell before `cs tackle` does nothing to
/// the frozen server snapshot.
///
/// `pass_api_key = true` (the absence-default is `false`) leaves `cmd`
/// byte-identical — the escape hatch for an installation that
/// intentionally bills codex by API key.
fn push_api_key_strip(cmd: String, pass_api_key: bool, environment: &[(String, String)]) -> String {
    if pass_api_key {
        return cmd;
    }
    let mut prefix = "env".to_owned();
    for var in API_KEY_ENV_VARS
        .iter()
        .filter(|var| !environment.iter().any(|(name, _)| name == **var))
    {
        prefix.push_str(" -u ");
        prefix.push_str(var);
    }
    if prefix == "env" {
        cmd
    } else {
        format!("{prefix} {cmd}")
    }
}

/// Append one structural `--add-dir <root>` flag per extra writable root
/// (task-20260723-91db, Blocage 2). Each path is [`shell_escape`]d.
///
/// This declares the out-of-worktree cosmon state dir writable to codex's
/// sandbox so a codex worker can persist its own `cs evolve` / `cs complete`
/// lock. See [`CodexSessionConfig::writable_roots`] for why this is
/// structural (emitted in both modes, surviving an `extra_args` override).
/// An empty slice appends nothing.
fn push_writable_roots(cmd: &mut String, roots: &[PathBuf]) {
    for root in roots {
        cmd.push_str(" --add-dir ");
        cmd.push_str(&shell_escape(&root.to_string_lossy()));
    }
}

/// Append the pre-rendered harness-setting tokens (`-c key=value` pairs) to an
/// in-flight command string (ADR-177 / issue #65). Each token is
/// [`shell_escape`]d, so a value carrying a space or a quote is carried to
/// codex intact rather than becoming a second argument.
///
/// Emitted in both launch modes and outside the `extra_args` replacement set —
/// see [`CodexSessionConfig::harness_args`] for why that is structural. An
/// empty slice appends nothing.
fn push_harness_args(cmd: &mut String, args: &[String]) {
    for token in args {
        cmd.push(' ');
        cmd.push_str(&shell_escape(token));
    }
}

/// Prepend the operator git-identity environment onto an assembled codex
/// command (delib-20260717-194b, F3).
///
/// Local `git config` (F2) loses to the `GIT_AUTHOR_*` / `GIT_COMMITTER_*`
/// environment, so codex — an external CLI running its own git process — is
/// pinned to the operator via env, which wins. Both the author AND the
/// committer slot are set (a `Co-Authored-By:` trailer credits the maker and
/// adapter; the author slot stays the operator, direction-of-control).
///
/// `None` returns the command unchanged, byte-identical to the pre-194b shape.
fn prefix_git_identity_env(identity: Option<&GitIdentity>, cmd: String) -> String {
    let Some(id) = identity else {
        return cmd;
    };
    let name = shell_escape(&id.name);
    let email = shell_escape(&id.email);
    format!(
        "GIT_AUTHOR_NAME={name} GIT_AUTHOR_EMAIL={email} \
         GIT_COMMITTER_NAME={name} GIT_COMMITTER_EMAIL={email} {cmd}"
    )
}

/// Resolve Codex's user configuration path without inventing a home.
fn codex_user_config_path() -> Result<PathBuf, CodexError> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".codex"))
        })
        .ok_or_else(|| CodexError::TrustConfig {
            path: PathBuf::from("config.toml"),
            reason: "neither CODEX_HOME nor HOME is set".to_owned(),
        })?;
    Ok(codex_home.join("config.toml"))
}

/// Prepare the Codex 0.157.1 hook form measured by W0 for one work member.
///
/// The per-worker home carries the operator's existing login and config but
/// has its own `hooks.json`; it never edits the operator's hook list. The
/// caller treats an error as pull-only delivery.
///
/// # Errors
/// Returns an I/O error if the home or hook file cannot be prepared.
pub fn write_work_hook_home(home: &Path, cs_bin: &Path) -> std::io::Result<()> {
    let source = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|value| PathBuf::from(value).join(".codex")))
        .ok_or_else(|| std::io::Error::other("Codex home is unavailable"))?;
    std::fs::create_dir_all(home)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
    }
    for name in ["config.toml", "auth.json"] {
        let from = source.join(name);
        if from.is_file() {
            let to = home.join(name);
            std::fs::copy(from, &to)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    let hooks = serde_json::json!({"hooks": {"PostToolUse": [{"hooks": [{
        "type": "command",
        "command": format!("{} work-hook codex", shell_escape(&cs_bin.to_string_lossy()))
    }]}]}});
    let path = home.join("hooks.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&hooks)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Persist a Codex project trust grant for a fresh cosmon worktree.
///
/// Codex evaluates repository trust before applying `-c` overrides, and its
/// approvals/sandbox bypass is intentionally a separate gate. Interactive
/// workers cannot answer that first-run screen, so cosmon records the exact,
/// canonical worktree path in Codex's user config before launching the pane.
/// The edit uses `toml_edit` to preserve the operator's comments and layout,
/// an advisory lock to serialize concurrent tackles, and rename-based atomic
/// replacement so a crash cannot leave a truncated config.
fn ensure_codex_project_trusted(work_dir: &str) -> Result<(), CodexError> {
    ensure_codex_project_trusted_at(&codex_user_config_path()?, Path::new(work_dir))
}

/// Injectable implementation of [`ensure_codex_project_trusted`].
fn ensure_codex_project_trusted_at(config_path: &Path, work_dir: &Path) -> Result<(), CodexError> {
    use fs2::FileExt;

    let canonical = std::fs::canonicalize(work_dir).map_err(|e| CodexError::TrustConfig {
        path: config_path.to_owned(),
        reason: format!("cannot canonicalize worktree {}: {e}", work_dir.display()),
    })?;
    let project_key = canonical.to_string_lossy().into_owned();
    let parent = config_path
        .parent()
        .ok_or_else(|| CodexError::TrustConfig {
            path: config_path.to_owned(),
            reason: "config path has no parent directory".to_owned(),
        })?;
    std::fs::create_dir_all(parent).map_err(|e| CodexError::TrustConfig {
        path: config_path.to_owned(),
        reason: e.to_string(),
    })?;

    let lock_path = parent.join("config.toml.cosmon.lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| CodexError::TrustConfig {
            path: config_path.to_owned(),
            reason: format!("open trust lock {}: {e}", lock_path.display()),
        })?;
    lock.lock_exclusive().map_err(|e| CodexError::TrustConfig {
        path: config_path.to_owned(),
        reason: format!("lock trust config: {e}"),
    })?;

    let update = (|| {
        let raw = match std::fs::read_to_string(config_path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(CodexError::TrustConfig {
                    path: config_path.to_owned(),
                    reason: e.to_string(),
                });
            }
        };
        let mut document = raw
            .parse::<DocumentMut>()
            .map_err(|e| CodexError::TrustConfig {
                path: config_path.to_owned(),
                reason: format!("invalid TOML: {e}"),
            })?;

        let already_trusted = document
            .get("projects")
            .and_then(|projects| projects.get(&project_key))
            .and_then(|project| project.get("trust_level"))
            .and_then(toml_edit::Item::as_str)
            == Some("trusted");
        if already_trusted {
            return Ok(());
        }
        document["projects"][&project_key]["trust_level"] = value("trusted");
        let rendered = document.to_string();

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let temp_path = parent.join(format!(
            ".config.toml.cosmon-{}-{nonce}.tmp",
            std::process::id()
        ));
        let mut temp = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)
            .map_err(|e| CodexError::TrustConfig {
                path: config_path.to_owned(),
                reason: format!("create temporary config {}: {e}", temp_path.display()),
            })?;
        if let Ok(metadata) = std::fs::metadata(config_path) {
            std::fs::set_permissions(&temp_path, metadata.permissions()).map_err(|e| {
                CodexError::TrustConfig {
                    path: config_path.to_owned(),
                    reason: format!("preserve config permissions: {e}"),
                }
            })?;
        }
        temp.write_all(rendered.as_bytes())
            .and_then(|()| temp.sync_all())
            .map_err(|e| CodexError::TrustConfig {
                path: config_path.to_owned(),
                reason: format!("write temporary config: {e}"),
            })?;
        std::fs::rename(&temp_path, config_path).map_err(|e| CodexError::TrustConfig {
            path: config_path.to_owned(),
            reason: format!("replace config atomically: {e}"),
        })?;
        Ok(())
    })();

    let unlock = fs2::FileExt::unlock(&lock).map_err(|e| CodexError::TrustConfig {
        path: config_path.to_owned(),
        reason: format!("unlock trust config: {e}"),
    });
    update?;
    unlock
}

/// Spawn a codex session in a tmux window.
///
/// Delegates command assembly to [`build_codex_command`] and the spawn to
/// [`TmuxBackend::spawn_worker`]. In [`CodexMode::Interactive`] (the
/// default) the command is the steerable TUI with no positional prompt —
/// the caller injects the prompt after readiness (mirror of the claude
/// adapter). In [`CodexMode::Exec`] it is `codex exec '<prompt>'`, codex's
/// non-interactive automation subcommand whose indistinct exit-1 the
/// classifier in [`cosmon_core::adapter_exit`] already accounts for. The
/// working directory is supplied by the tmux session itself
/// (`new-session -c <work_dir>`), so no `--cd`/`--workdir` flag is passed.
/// Emits
/// [`EventV2::WorkerSpawnAttempted`](cosmon_core::event_v2::EventV2::WorkerSpawnAttempted)
/// *before* the backend call when telemetry is attached.
///
/// # Errors
///
/// Returns [`CodexError::SpawnFailed`] when the tmux session cannot be
/// created.
pub fn spawn_codex_session(config: &CodexSessionConfig) -> Result<(), CodexError> {
    spawn_codex_session_witnessed(config).map(|_| ())
}

/// Launch with an optional terminal incarnation captured at creation.
///
/// # Errors
/// Returns the same launch errors as [`spawn_codex_session`].
pub fn spawn_codex_session_witnessed(
    config: &CodexSessionConfig,
) -> Result<Option<cosmon_core::terminal::TerminalIdentity>, CodexError> {
    let backend = TmuxBackend::new(&config.socket);
    spawn_codex_session_on(config, &backend)
}

/// Launch through the composed transport, keeping command assembly independent of hosting.
///
/// # Errors
/// Refuses unsupported command sessions or failed adapter preparation/launch.
pub fn spawn_codex_session_on(
    config: &CodexSessionConfig,
    backend: &dyn cosmon_core::transport::TransportBackend,
) -> Result<Option<cosmon_core::terminal::TerminalIdentity>, CodexError> {
    if config.mode == CodexMode::Exec && !backend.supports_command_sessions() {
        return Err(CodexError::SpawnFailed(
            "command sessions unavailable".into(),
        ));
    }
    prepare_codex_session(config)?;
    backend
        .spawn_command(
            &config.session_name,
            &config.work_dir,
            &build_codex_command(config),
            &config.environment,
        )
        .map_err(|e| CodexError::SpawnFailed(e.to_string()))
}

/// Apply the existing trust and telemetry preconditions before either Codex launch shape.
///
/// # Errors
/// Refuses a worker whose project trust configuration cannot be prepared.
pub fn prepare_codex_session(config: &CodexSessionConfig) -> Result<(), CodexError> {
    if config.mode == CodexMode::Interactive {
        if let Some(home) = &config.work_hook_home {
            ensure_codex_project_trusted_at(
                &home.join("config.toml"),
                Path::new(&config.work_dir),
            )?;
        } else {
            ensure_codex_project_trusted(&config.work_dir)?;
        }
    }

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

    Ok(())
}

/// Kill a codex session by tmux session name.
///
/// Emits [`EventV2::AdapterHandleReconciled`](cosmon_core::event_v2::EventV2::AdapterHandleReconciled)
/// when telemetry is attached.
///
/// # Errors
///
/// Returns [`CodexError::KillFailed`] if the session cannot be killed.
pub fn kill_session(
    socket: &str,
    session_name: &str,
    telemetry: Option<&AdapterTelemetry>,
) -> Result<(), CodexError> {
    use cosmon_core::transport::TransportBackend;

    let backend = TmuxBackend::new(socket);
    let wid = WorkerId::new(session_name).map_err(|e| CodexError::KillFailed(e.to_string()))?;
    let outcome = backend
        .terminate(&wid)
        .map_err(|e| CodexError::KillFailed(e.to_string()));

    if let Some(t) = telemetry {
        let released_at = Utc::now();
        let handle_state = if outcome.is_ok() {
            AdapterHandleState::ReleasedClean
        } else {
            AdapterHandleState::ReleasedOrphan
        };
        emit_adapter_handle_reconciled(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            handle_state,
            None,
            released_at,
            0,
        );
    }

    outcome
}

/// Check whether a codex tmux session is alive.
///
/// Emits [`EventV2::AdapterLivenessProbed`](cosmon_core::event_v2::EventV2::AdapterLivenessProbed)
/// with `probe_kind = PaneSignature` when telemetry is attached.
///
/// # Errors
///
/// Returns [`CodexError::Io`] if the tmux command fails unexpectedly.
pub fn check_alive(
    socket: &str,
    session_name: &str,
    telemetry: Option<&AdapterTelemetry>,
) -> Result<bool, CodexError> {
    use cosmon_core::transport::TransportBackend;

    let backend = TmuxBackend::new(socket);
    let wid = WorkerId::new(session_name).map_err(|e| CodexError::Io(e.to_string()))?;
    let outcome = backend
        .is_alive(&wid)
        .map_err(|e| CodexError::Io(e.to_string()));

    if let (Some(t), Ok(alive)) = (telemetry, &outcome) {
        let probe_result = if *alive {
            AdapterProbeResult::Alive {
                evidence: format!("tmux session {session_name} exists on socket {socket}"),
            }
        } else {
            AdapterProbeResult::Stuck {
                reason: format!("tmux session {session_name} absent on socket {socket}"),
            }
        };
        emit_adapter_liveness_probed(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            AdapterProbeKind::PaneSignature,
            probe_result,
            0,
        );
    }

    outcome
}

/// Read `briefing.md` bytes and emit
/// [`EventV2::AdapterBriefingConsumed`](cosmon_core::event_v2::EventV2::AdapterBriefingConsumed)
/// with `adapter_name = "codex"`.
///
/// # Errors
///
/// Returns [`CodexError::Io`] if the briefing cannot be read.
pub fn consume_briefing(
    briefing_path: &Path,
    recorded_seal: &str,
    telemetry: Option<&AdapterTelemetry>,
) -> Result<Vec<u8>, CodexError> {
    let bytes = std::fs::read(briefing_path).map_err(|e| CodexError::Io(e.to_string()))?;

    if let Some(t) = telemetry {
        let observed_seal = blake3::hash(&bytes).to_hex().to_string();
        let path_str = briefing_path.to_string_lossy().into_owned();
        emit_adapter_briefing_consumed(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            &path_str,
            &observed_seal,
            recorded_seal,
            bytes.len() as u64,
            Utc::now(),
        );
    }

    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Read the pin file and extract `codex.version`. Both the leading `=`
/// (Cargo "=X.Y.Z" form) and any surrounding whitespace are tolerated;
/// the comparison performed by [`versions_match`] is whitespace-and-
/// leading-`=` insensitive on both sides.
///
/// Reserved for the eventual codex dispatch wiring; the `CodexAdapter`
/// orchestrator that consumed it was deleted.
#[allow(dead_code)]
fn read_pinned_version(config_path: &Path) -> Result<String, CodexError> {
    let raw = std::fs::read_to_string(config_path).map_err(|e| CodexError::ConfigUnreadable {
        path: config_path.to_owned(),
        reason: e.to_string(),
    })?;
    let parsed: CodexConfigFile =
        toml::from_str(&raw).map_err(|e| CodexError::ConfigUnreadable {
            path: config_path.to_owned(),
            reason: e.to_string(),
        })?;
    parsed
        .codex
        .version
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| CodexError::MissingVersionPin {
            path: config_path.to_owned(),
        })
}

/// Walk up from `work_dir` looking for `.cosmon/adapters/codex.toml`.
/// Returns the resolved path or `None` if no ancestor carries one.
///
/// Mirrors git's repository-discovery gesture (walk upward until a
/// marker is found). The deferred dispatch path uses this to locate
/// the pin file without the registry knowing the project root.
///
/// Reserved for the eventual codex dispatch wiring; the `CodexAdapter`
/// orchestrator that consumed it was deleted.
#[allow(dead_code)]
fn locate_pin_for_workdir(work_dir: &Path) -> Option<PathBuf> {
    let mut cursor: Option<&Path> = Some(work_dir);
    while let Some(dir) = cursor {
        let candidate = dir.join(DEFAULT_PIN_PATH);
        if candidate.is_file() {
            return Some(candidate);
        }
        cursor = dir.parent();
    }
    None
}

/// Compare two version strings tolerating the Cargo `=X.Y.Z` prefix on
/// either side and surrounding whitespace. Equality is strict-string
/// once both prefixes are stripped — codex does not use semver-range
/// matching in this adapter.
///
/// Reserved for the eventual codex dispatch wiring; the `CodexAdapter`
/// orchestrator that consumed it was deleted.
#[allow(dead_code)]
fn versions_match(expected: &str, found: &str) -> bool {
    fn normalise(v: &str) -> &str {
        v.trim().trim_start_matches('=').trim()
    }
    normalise(expected) == normalise(found)
}

/// Minimal shell-escape — wraps `s` in single quotes when it contains
/// any character outside the safe ASCII subset. Mirrors
/// [`crate::aider::shell_escape`].
fn shell_escape(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '='))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executable_script::write_script;
    use cosmon_core::advisory_attempt::AdvisoryUnavailableReason;
    use cosmon_core::event_v2::{Envelope, EventV2};
    use cosmon_core::id::MoleculeId;
    use std::fs;
    use tempfile::tempdir;

    fn mol() -> MoleculeId {
        MoleculeId::new("task-20260518-9be4").unwrap()
    }

    fn wkr() -> WorkerId {
        WorkerId::new("polecat-codex").unwrap()
    }

    fn telemetry(state_dir: &Path) -> AdapterTelemetry {
        AdapterTelemetry::new(mol(), wkr(), state_dir.to_owned(), "uuid-codex")
    }

    #[test]
    fn advisory_probe_records_effective_v1_surface() {
        let listing = "multi_agent stable true\nmulti_agent_v2 stable false\nagent_message_board under-development false\n";
        let tools = vec![
            "spawn_agent".to_owned(),
            "send_input".to_owned(),
            "resume_agent".to_owned(),
            "wait_agent".to_owned(),
            "close_agent".to_owned(),
        ];
        let observed = observe_native_advisory_capabilities(
            Some("codex-cli 0.157.1"),
            Some("model-a"),
            Some(listing),
            Some(&tools),
        );
        assert_eq!(observed.protocol.value(), Some(&NativeAdvisoryProtocol::V1));
        let exposed = observed.tools.value().unwrap();
        assert!(exposed.contains(&NativeAdvisoryTool::SendInput));
        assert!(exposed.contains(&NativeAdvisoryTool::Resume));
        assert!(!exposed.contains(&NativeAdvisoryTool::FollowUp));
    }

    #[test]
    fn advisory_probe_does_not_hide_feature_tool_conflict() {
        let listing = "multi_agent stable true\nmulti_agent_v2 stable false\n";
        let tools = vec!["spawn_agent".to_owned(), "followup_task".to_owned()];
        let observed = observe_native_advisory_capabilities(
            Some("codex-cli 0.157.1"),
            None,
            Some(listing),
            Some(&tools),
        );
        assert!(matches!(
            observed.protocol,
            AdvisoryObservation::Unavailable {
                reason: AdvisoryUnavailableReason::ConflictingEvidence
            }
        ));
        assert!(matches!(
            observed.realized_model,
            AdvisoryObservation::Unavailable {
                reason: AdvisoryUnavailableReason::NotObserved
            }
        ));
    }

    fn read_envelopes(state_dir: &Path) -> Vec<Envelope> {
        let path = state_dir.join("events.jsonl");
        let raw = fs::read_to_string(&path).unwrap_or_default();
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| Envelope::from_line(l).expect("envelope must parse"))
            .collect()
    }

    /// Write `script` as an executable shim at `dir/codex` and prepend
    /// `dir` to `PATH` (returning the previous value for restoration).
    fn _install_fake_codex(dir: &Path, script: &str) {
        let path = dir.join("codex");
        write_script(&path, script).expect("write fake codex shim");
    }

    fn _prepend_path(extra: &Path) -> String {
        let previous = std::env::var("PATH").unwrap_or_default();
        let new = format!("{}:{}", extra.display(), previous);
        std::env::set_var("PATH", &new);
        previous
    }

    fn _restore_path(previous: String) {
        std::env::set_var("PATH", previous);
    }

    fn write_pin(dir: &Path, version: &str) -> PathBuf {
        let path = dir.join("codex.toml");
        fs::write(&path, format!("[codex]\nversion = \"{version}\"\n")).expect("write pin file");
        path
    }

    /// Locking guard so the four tests that mutate `PATH` cannot race
    /// each other when `cargo test` runs them on the same process.
    /// `std::sync::Mutex` is fine — these are short-lived sequential
    /// ops; no async crossings.
    fn _path_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn versions_match_strips_equality_and_whitespace() {
        assert!(versions_match("=0.49.2", "0.49.2"));
        assert!(versions_match("0.49.2", "=0.49.2"));
        assert!(versions_match("  =0.49.2  ", "0.49.2"));
        assert!(!versions_match("0.49.2", "0.49.3"));
    }

    #[test]
    fn shell_escape_passes_safe_input_untouched() {
        assert_eq!(shell_escape("codex"), "codex");
        assert_eq!(shell_escape("/usr/local/bin/codex"), "/usr/local/bin/codex");
    }

    #[test]
    fn shell_escape_quotes_unsafe_input() {
        assert_eq!(shell_escape("with spaces"), "'with spaces'");
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
    }

    #[test]
    fn read_pinned_version_extracts_codex_version() {
        let dir = tempdir().unwrap();
        let path = write_pin(dir.path(), "=0.49.2");
        let v = read_pinned_version(&path).expect("version read");
        assert_eq!(v, "=0.49.2");
    }

    #[test]
    fn read_pinned_version_errors_on_missing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("absent.toml");
        let err = read_pinned_version(&path).expect_err("missing file");
        assert!(matches!(err, CodexError::ConfigUnreadable { .. }));
    }

    #[test]
    fn read_pinned_version_errors_on_missing_version_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("codex.toml");
        fs::write(&path, "[codex]\n").unwrap();
        let err = read_pinned_version(&path).expect_err("missing version");
        assert!(matches!(err, CodexError::MissingVersionPin { .. }));
    }

    fn cfg(mode: CodexMode, prompt: Option<&str>, extra_args: Vec<String>) -> CodexSessionConfig {
        CodexSessionConfig {
            socket: "cosmon".into(),
            session_name: "polecat-codex".into(),
            work_dir: "/tmp/wt".into(),
            binary: PathBuf::from("codex"),
            prompt: prompt.map(str::to_owned),
            mode,
            model: None,
            extra_args,
            telemetry: None,
            pre_existing_worker: None,
            environment: Vec::new(),
            git_identity: None,
            writable_roots: vec![],
            harness_args: vec![],
            pass_api_key: false,
            settings: cosmon_core::worker_argv::WorkerSettings::default(),
            work_hook_home: None,
            mol_dir: None,
            parent_mol_id: None,
        }
    }

    #[test]
    fn account_connectors_respect_operator_tokens_in_both_modes() {
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            for (tokens, defaults) in [
                (vec![], 1),
                (vec!["--enable", "apps"], 0),
                (vec!["--disable", "apps"], 0),
                (vec!["--enable=apps"], 0),
                (vec!["--disable=apps"], 0),
                (vec!["-c", "features.apps=true"], 0),
                (vec!["--config=features.apps=false"], 0),
                (vec!["-c", "features.apps_extra=true"], 1),
                (vec!["--enable", "plugins"], 1),
            ] {
                let extra: Vec<String> = tokens.into_iter().map(str::to_owned).collect();
                let c = cfg(mode, None, extra.clone());
                let args = supervised_worker_args(&c);
                assert!(args.ends_with(&extra), "{args:?}");
                let expected = defaults + usize::from(extra == ["--disable", "apps"]);
                assert_eq!(
                    args.windows(2)
                        .filter(|p| *p == ["--disable", "apps"])
                        .count(),
                    expected,
                    "{args:?}"
                );
                assert_eq!(
                    build_codex_command(&c).matches("--disable apps").count(),
                    expected,
                    "{extra:?}"
                );
            }
        }
    }

    #[test]
    fn spawn_config_round_trips_fields() {
        let c = cfg(CodexMode::Exec, Some("hello"), vec![]).clone();
        assert_eq!(c.session_name, "polecat-codex");
        assert_eq!(c.prompt.as_deref(), Some("hello"));
    }

    #[cfg(unix)]
    #[test]
    fn direct_argv_and_environment_match_the_historic_builder_in_both_modes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let executable = root.path().join("worker with spaces");
        write_script(
            &executable,
            r#"#!/bin/sh
printf '%s\000' "$@"
printf '%s\000' "${OPENAI_API_KEY-unset}" "${CODEX_API_KEY-unset}" "${GIT_AUTHOR_NAME-unset}" "${GIT_COMMITTER_EMAIL-unset}" "${COSMON_MOL_DIR-unset}" "${COSMON_PARENT_MOL_ID-unset}" "${CODEX_HOME-unset}" "${RUST_LOG-unset}"
"#,
        )?;
        for mode in [CodexMode::Exec, CodexMode::Interactive] {
            let mut config = cfg(
                mode,
                Some("synthetic prompt ' \" $;{}"),
                vec!["--sandbox".to_owned(), "workspace-write".to_owned()],
            );
            config.binary = executable.clone();
            config.model = Some("opaque-model".to_owned());
            config.harness_args = vec!["-c".to_owned(), "test_value=\"spaces ' $;{}\"".to_owned()];
            config.writable_roots = vec![root.path().join("write root")];
            config.mol_dir = Some(root.path().join("molecule"));
            config.parent_mol_id = Some("task-20261019-aaaa".to_owned());
            config.work_hook_home = Some(root.path().join("hook home"));
            config.git_identity = Some(GitIdentity {
                name: "Noogram".to_owned(),
                email: "test@example.org".to_owned(),
            });
            config.environment = vec![(
                "CODEX_API_KEY".to_owned(),
                "synthetic-explicit-value".to_owned(),
            )];
            let common = |command: &mut std::process::Command| {
                command
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("OPENAI_API_KEY", "synthetic-ambient-value")
                    .env("CODEX_API_KEY", "synthetic-ambient-value")
                    .envs(config.environment.iter().cloned());
            };
            let mut legacy = std::process::Command::new("/bin/sh");
            legacy.args(["-c", &build_codex_command(&config)]);
            common(&mut legacy);
            let mut direct = std::process::Command::new(&executable);
            direct.args(supervised_worker_args(&config));
            common(&mut direct);
            for (name, value) in supervised_worker_environment(&config) {
                if let Some(value) = value {
                    direct.env(name, value);
                } else {
                    direct.env_remove(name);
                }
            }
            let legacy = legacy.output()?;
            let direct = direct.output()?;
            assert!(legacy.status.success() && direct.status.success());
            assert_eq!(direct.stdout, legacy.stdout, "mode {mode:?}");
            assert!(!direct
                .stdout
                .windows("synthetic-ambient-value".len())
                .any(|part| part == b"synthetic-ambient-value"));
        }
        Ok(())
    }

    /// F3 (delib-20260717-194b): with no `git_identity`, the command carries
    /// no `GIT_AUTHOR_*` prefix — only the default API-key strip (below) sits
    /// ahead of `RUST_LOG=`.
    #[test]
    fn build_command_without_identity_is_unprefixed() {
        let c = cfg(CodexMode::Interactive, None, vec![]);
        let cmd = build_codex_command(&c);
        assert!(!cmd.contains("GIT_AUTHOR_"));
        assert!(cmd.starts_with("env -u OPENAI_API_KEY -u CODEX_API_KEY RUST_LOG="));
    }

    /// F3: a pinned operator identity prefixes all four `GIT_AUTHOR_*` /
    /// `GIT_COMMITTER_*` variables (env beats per-worktree `git config`), so a
    /// codex worker commits with the operator in BOTH author and committer
    /// slots. The base command still follows the prefix intact.
    #[test]
    fn build_command_with_identity_prefixes_git_env() {
        let mut c = cfg(CodexMode::Interactive, None, vec![]);
        c.git_identity = Some(GitIdentity {
            name: "Ada Lovelace".to_owned(),
            email: "ada@operator.example".to_owned(),
        });
        let cmd = build_codex_command(&c);
        // Name has a space → single-quoted; email has `@` (not in the safe
        // set) → single-quoted too. Both slots pinned to the operator.
        assert!(cmd.contains("GIT_AUTHOR_NAME='Ada Lovelace'"));
        assert!(cmd.contains("GIT_AUTHOR_EMAIL='ada@operator.example'"));
        assert!(cmd.contains("GIT_COMMITTER_NAME='Ada Lovelace'"));
        assert!(cmd.contains("GIT_COMMITTER_EMAIL='ada@operator.example'"));
        // The env prefix precedes the base command.
        let author_at = cmd.find("GIT_AUTHOR_NAME").unwrap();
        let rustlog_at = cmd.find("RUST_LOG=").unwrap();
        assert!(author_at < rustlog_at);
    }

    /// F3 in `Exec` mode: the env prefix wraps `codex exec '<prompt>'` too, so
    /// the batch path is pinned identically to the interactive path.
    #[test]
    fn build_command_identity_prefixes_exec_mode() {
        let mut c = cfg(CodexMode::Exec, Some("do it"), vec![]);
        c.git_identity = Some(GitIdentity {
            name: "Op".to_owned(),
            email: "op@example.org".to_owned(),
        });
        let cmd = build_codex_command(&c);
        // `Op` is safe (unquoted); the email's `@` forces quoting.
        assert!(cmd.starts_with(
            "GIT_AUTHOR_NAME=Op GIT_AUTHOR_EMAIL='op@example.org' \
             GIT_COMMITTER_NAME=Op GIT_COMMITTER_EMAIL='op@example.org' \
             env -u OPENAI_API_KEY -u CODEX_API_KEY codex exec"
        ));
        assert!(cmd.ends_with("'do it'"));
        assert!(cmd.contains(" exec "));
    }

    // -- Codex-worker API-key strip (observed 2026-09-26) --

    /// Default posture (`pass_api_key: false`): the assembled command strips
    /// both env vars codex treats as ambient API-key credentials, in both
    /// launch modes, so a `codex login` (`ChatGPT`) worker is never diverted
    /// onto a stale key frozen into the tmux server's environment.
    #[test]
    fn api_key_is_stripped_by_default_in_both_modes() {
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            let c = cfg(mode, Some("work"), vec![]);
            let cmd = build_codex_command(&c);
            assert!(
                cmd.starts_with("env -u OPENAI_API_KEY -u CODEX_API_KEY "),
                "default posture must strip the API-key env vars in {mode:?}: {cmd:?}"
            );
        }
    }

    /// `pass_api_key: true` is the explicit opt-in: no strip prefix, command
    /// byte-identical to the pre-fix shape.
    #[test]
    fn pass_api_key_true_restores_pass_through() {
        let mut c = cfg(CodexMode::Interactive, None, vec![]);
        c.pass_api_key = true;
        let cmd = build_codex_command(&c);
        assert!(!cmd.contains("-u OPENAI_API_KEY"));
        assert!(!cmd.contains("-u CODEX_API_KEY"));
        assert!(cmd.starts_with("RUST_LOG="));
    }

    /// A gateway key deliberately injected through tmux's per-session
    /// environment must survive the ambient-key strip, while the other
    /// credential name remains denied. Its value never enters the pane command.
    #[test]
    fn explicit_gateway_key_environment_survives_default_strip() {
        let mut c = cfg(CodexMode::Interactive, None, vec![]);
        c.environment = vec![("OPENAI_API_KEY".to_owned(), "fixture-key".to_owned())];

        let cmd = build_codex_command(&c);

        assert!(!cmd.contains("-u OPENAI_API_KEY"));
        assert!(cmd.starts_with("env -u CODEX_API_KEY RUST_LOG="));
        assert!(!cmd.contains("fixture-key"));
    }

    /// The strip sits between the git-identity prefix and the base command —
    /// both env mechanisms compose rather than one clobbering the other.
    #[test]
    fn api_key_strip_composes_with_git_identity_prefix() {
        let mut c = cfg(CodexMode::Interactive, None, vec![]);
        c.git_identity = Some(GitIdentity {
            name: "Op".to_owned(),
            email: "op@example.org".to_owned(),
        });
        let cmd = build_codex_command(&c);
        assert!(cmd.starts_with(
            "GIT_AUTHOR_NAME=Op GIT_AUTHOR_EMAIL='op@example.org' \
             GIT_COMMITTER_NAME=Op GIT_COMMITTER_EMAIL='op@example.org' \
             env -u OPENAI_API_KEY -u CODEX_API_KEY RUST_LOG="
        ));
    }

    #[test]
    fn codex_mode_defaults_to_interactive() {
        assert_eq!(CodexMode::default(), CodexMode::Interactive);
    }

    #[test]
    fn codex_mode_parses_exec_case_insensitively() {
        assert_eq!(CodexMode::from_config_str("exec"), CodexMode::Exec);
        assert_eq!(CodexMode::from_config_str("EXEC"), CodexMode::Exec);
        assert_eq!(CodexMode::from_config_str("  Exec "), CodexMode::Exec);
    }

    #[test]
    fn codex_mode_fails_open_to_interactive() {
        // Any unrecognised value — including a typo — must resolve to the
        // steerable default, never silently drop to the batch path.
        assert_eq!(
            CodexMode::from_config_str("interactive"),
            CodexMode::Interactive
        );
        assert_eq!(CodexMode::from_config_str(""), CodexMode::Interactive);
        assert_eq!(CodexMode::from_config_str("batch"), CodexMode::Interactive);
    }

    /// Exec mode keeps the `codex exec '<prompt>'` fire-and-forget shape, with
    /// the default API-key strip ahead of the binary and the default posture
    /// flag before the prompt.
    #[test]
    fn build_command_exec_mode_has_the_batch_shape() {
        let c = cfg(CodexMode::Exec, Some("do the thing"), vec![]);
        assert_eq!(
            build_codex_command(&c),
            "env -u OPENAI_API_KEY -u CODEX_API_KEY codex exec --disable apps \
             --dangerously-bypass-approvals-and-sandbox 'do the thing'"
        );
    }

    #[test]
    fn build_command_exec_mode_escapes_single_quotes() {
        let c = cfg(CodexMode::Exec, Some("it's done"), vec![]);
        assert_eq!(
            build_codex_command(&c),
            "env -u OPENAI_API_KEY -u CODEX_API_KEY codex exec --disable apps \
             --dangerously-bypass-approvals-and-sandbox 'it'\\''s done'"
        );
    }

    /// Blocage 2 (task-20260723-91db) — the deterministic repro that fails for
    /// the RIGHT reason before the fix. A cosmon worker's cwd is its worktree,
    /// but the fleet lock it must write on `cs evolve` / `cs complete` lives in
    /// the main repo's out-of-worktree `.cosmon/state/`. Codex's
    /// `workspace-write` sandbox denies that write (`Operation not permitted`)
    /// unless the state dir is declared writable. The assembled command MUST
    /// therefore carry a `--add-dir <state-dir>` for the resolved root; without
    /// the fix `writable_roots` was absent from the struct entirely and no
    /// `--add-dir` could be emitted, so a codex worker could never self-close.
    #[test]
    fn writable_root_declares_out_of_worktree_state_dir_writable() {
        let state = PathBuf::from("/Users/op/galaxies/cosmon/.cosmon");
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            let mut c = cfg(mode, Some("audit"), vec![]);
            c.writable_roots = vec![state.clone()];
            let cmd = build_codex_command(&c);
            assert!(
                cmd.contains("--add-dir /Users/op/galaxies/cosmon/.cosmon"),
                "state dir not declared writable in {mode:?}: {cmd:?}"
            );
        }
    }

    /// The `--add-dir` declaration is **structural**: like the self-update
    /// kill, it survives an `extra_args` override that adopts a genuine
    /// `--sandbox workspace-write` posture (dropping the nuclear bypass
    /// default). Otherwise an operator hardening the sandbox would silently
    /// re-break the worker's ability to write its own completion lock.
    #[test]
    fn writable_root_survives_extra_args_override() {
        let mut c = cfg(
            CodexMode::Interactive,
            None,
            vec!["--sandbox".into(), "workspace-write".into()],
        );
        c.writable_roots = vec![PathBuf::from("/main/.cosmon")];
        let cmd = build_codex_command(&c);
        assert!(cmd.contains("--sandbox workspace-write"), "{cmd:?}");
        assert!(cmd.contains("--add-dir /main/.cosmon"), "{cmd:?}");
    }

    /// A path with an unsafe character is single-quoted (shell round-trip),
    /// and multiple roots each get their own `--add-dir`.
    #[test]
    fn writable_roots_are_escaped_and_repeatable() {
        let mut c = cfg(CodexMode::Exec, Some("go"), vec![]);
        c.writable_roots = vec![
            PathBuf::from("/space dir/.cosmon"),
            PathBuf::from("/plain/.cosmon"),
        ];
        let cmd = build_codex_command(&c);
        assert!(cmd.contains("--add-dir '/space dir/.cosmon'"), "{cmd:?}");
        assert!(cmd.contains("--add-dir /plain/.cosmon"), "{cmd:?}");
    }

    /// Empty `writable_roots` (the absence-default) emits no `--add-dir`, so
    /// the command is byte-identical to the pre-fix shape — backward compatible.
    #[test]
    fn empty_writable_roots_emit_no_add_dir() {
        let c = cfg(CodexMode::Interactive, None, vec![]);
        assert!(!build_codex_command(&c).contains("--add-dir"));
    }

    // -- Exec-mode posture (2026-10-28): `codex exec` defaults to a read-only
    // sandbox, under which a worker can write neither its worktree nor the
    // state store, and cannot commit even under `workspace-write`. --

    /// By default an exec worker carries the same bypass flag as an
    /// interactive one, placed before the positional prompt.
    #[test]
    fn exec_mode_carries_the_bypass_by_default() {
        let c = cfg(CodexMode::Exec, Some("do it"), vec![]);
        let cmd = build_codex_command(&c);
        assert!(
            cmd.ends_with(" --dangerously-bypass-approvals-and-sandbox 'do it'"),
            "{cmd:?}"
        );
        assert_eq!(
            supervised_worker_args(&c),
            [
                "exec",
                "--disable",
                "apps",
                "--dangerously-bypass-approvals-and-sandbox",
                "do it"
            ]
        );
    }

    /// A sandbox mode the operator set through `--harness` wins: no bypass.
    #[test]
    fn exec_mode_operator_harness_sandbox_wins() {
        for setting in [
            "sandbox_mode=\"workspace-write\"",
            "default_permissions=\":workspace\"",
        ] {
            let mut c = cfg(CodexMode::Exec, Some("do it"), vec![]);
            c.harness_args = vec!["-c".to_owned(), setting.to_owned()];
            assert!(
                !build_codex_command(&c).contains("bypass"),
                "{setting}: bypass must not override the operator"
            );
            assert!(!supervised_worker_args(&c)
                .iter()
                .any(|arg| arg.contains("bypass")));
        }
    }

    /// Non-empty `extra_args` replace the default posture in exec mode too.
    #[test]
    fn exec_mode_extra_args_replace_the_default() {
        let c = cfg(
            CodexMode::Exec,
            Some("do it"),
            vec!["--sandbox".into(), "workspace-write".into()],
        );
        let cmd = build_codex_command(&c);
        assert!(
            cmd.ends_with(" --sandbox workspace-write 'do it'"),
            "{cmd:?}"
        );
        assert!(!cmd.contains("bypass"), "{cmd:?}");
    }

    /// The shell-string and the supervised-argv builders agree on the default
    /// exec posture and on every operator override.
    #[cfg(unix)]
    #[test]
    fn exec_posture_is_equivalent_in_both_builders() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let executable = root.path().join("echo-args");
        write_script(&executable, "#!/bin/sh\nprintf '%s\\000' \"$@\"\n")?;
        let overrides: [(Vec<String>, Vec<String>); 3] = [
            (vec![], vec![]),
            (
                vec![],
                vec!["-c".into(), "sandbox_mode=\"read-only\"".into()],
            ),
            (vec!["--full-auto".into()], vec![]),
        ];
        for (extra_args, harness_args) in overrides {
            let mut c = cfg(CodexMode::Exec, Some("it's \"quoted\""), extra_args);
            c.binary = executable.clone();
            c.pass_api_key = true;
            c.harness_args = harness_args;
            let legacy = std::process::Command::new("/bin/sh")
                .args(["-c", &build_codex_command(&c)])
                .output()?;
            let direct = std::process::Command::new(&executable)
                .args(supervised_worker_args(&c))
                .output()?;
            assert_eq!(direct.stdout, legacy.stdout, "{:?}", c.extra_args);
        }
        Ok(())
    }

    /// The posture words are the words the command carries, and each mode's
    /// default realizes the off posture the adapter requests (issue #256).
    #[test]
    fn posture_words_are_in_the_command_and_realize_the_requested_posture() {
        use cosmon_core::sandbox_posture::SandboxPosture;
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            let c = cfg(mode, None, vec![]);
            let cmd = build_codex_command(&c);
            let words = posture_words(&c);
            assert!(
                cmd.contains(BYPASS_SANDBOX_FLAG) && words.iter().any(|w| w == BYPASS_SANDBOX_FLAG),
                "{mode:?}: {cmd}"
            );
            assert_eq!(
                Some(SandboxPosture::realize("codex", &words)),
                SandboxPosture::requested("codex"),
                "{mode:?}"
            );
        }
    }

    /// An operator-replaced flag set realizes the harness's own posture.
    #[test]
    fn operator_flags_without_the_bypass_realize_the_harness_own_posture() {
        use cosmon_core::sandbox_posture::SandboxPosture;
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            let c = cfg(
                mode,
                None,
                vec!["--sandbox".to_owned(), "workspace-write".to_owned()],
            );
            assert_eq!(
                SandboxPosture::realize("codex", &posture_words(&c)),
                SandboxPosture::HarnessOwn,
                "{mode:?}"
            );
        }
    }

    /// Interactive argv is unchanged by the exec posture.
    #[test]
    fn interactive_posture_is_unchanged() {
        let c = cfg(CodexMode::Interactive, None, vec![]);
        assert!(build_codex_command(&c)
            .ends_with("--dangerously-bypass-approvals-and-sandbox --no-alt-screen"));
    }

    #[test]
    fn model_pin_has_carrier_parity_in_both_modes() {
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            let mut c = cfg(mode, Some("work"), vec![]);
            c.model = Some("gpt-5.2-codex".to_owned());
            assert!(build_codex_command(&c).contains("--model gpt-5.2-codex"));
        }
    }

    /// Interactive mode: quiet telemetry prefix + bare binary + the autonomy
    /// / inline-scrollback default flags, and crucially **no** positional
    /// prompt (it is injected into the composer post-readiness).
    #[test]
    fn build_command_interactive_mode_is_steerable_and_quiet() {
        let c = cfg(CodexMode::Interactive, Some("ignored on cmdline"), vec![]);
        let cmd = build_codex_command(&c);
        assert_eq!(
            cmd,
            "env -u OPENAI_API_KEY -u CODEX_API_KEY RUST_LOG=error codex --disable apps \
             -p cosmon-worker-polecat-codex \
             --dangerously-bypass-approvals-and-sandbox --no-alt-screen"
        );
        // The prompt must NOT leak onto the command line in interactive mode.
        assert!(!cmd.contains("ignored on cmdline"));
        // No `exec` subcommand — this is the steerable TUI, not batch.
        assert!(!cmd.contains("exec"));
    }

    #[test]
    fn build_command_interactive_mode_honours_extra_args_override() {
        let c = cfg(
            CodexMode::Interactive,
            None,
            vec!["-m".into(), "gpt-5".into(), "--no-alt-screen".into()],
        );
        assert_eq!(
            build_codex_command(&c),
            "env -u OPENAI_API_KEY -u CODEX_API_KEY RUST_LOG=error codex --disable apps \
             -p cosmon-worker-polecat-codex \
             -m gpt-5 --no-alt-screen"
        );
    }

    /// Startup update policy belongs to the operator: absence preserves the
    /// active codex configuration, while an explicit harness setting is
    /// carried in both modes.
    #[test]
    fn build_command_preserves_operator_startup_update_policy() {
        for mode in [CodexMode::Interactive, CodexMode::Exec] {
            let bare = cfg(mode, Some("batch"), vec![]);
            let cmd = build_codex_command(&bare);
            assert!(!cmd.contains("check_for_update_on_startup"), "got {cmd:?}");

            for value in ["true", "false"] {
                let mut explicit = cfg(mode, Some("batch"), vec![]);
                explicit.harness_args = vec![
                    "-c".to_owned(),
                    format!("check_for_update_on_startup={value}"),
                ];
                let cmd = build_codex_command(&explicit);
                assert!(
                    cmd.contains(&format!("-c check_for_update_on_startup={value}")),
                    "operator update policy missing from {cmd:?}"
                );
            }
        }
    }

    #[test]
    fn project_pretrust_preserves_config_and_is_idempotent() {
        let home = tempdir().unwrap();
        let config_path = home.path().join("config.toml");
        let work_dir = home.path().join("fresh-worktree");
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(&config_path, "# operator comment\nmodel = \"gpt-test\"\n").unwrap();

        ensure_codex_project_trusted_at(&config_path, &work_dir).unwrap();
        let first = fs::read_to_string(&config_path).unwrap();
        assert!(first.contains("# operator comment"));
        assert!(first.contains("model = \"gpt-test\""));
        let document = first.parse::<DocumentMut>().unwrap();
        let key = fs::canonicalize(&work_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            document["projects"][&key]["trust_level"].as_str(),
            Some("trusted")
        );

        ensure_codex_project_trusted_at(&config_path, &work_dir).unwrap();
        assert_eq!(fs::read_to_string(&config_path).unwrap(), first);
    }

    #[test]
    fn project_pretrust_refuses_invalid_config_without_overwriting_it() {
        let home = tempdir().unwrap();
        let config_path = home.path().join("config.toml");
        let work_dir = home.path().join("fresh-worktree");
        fs::create_dir_all(&work_dir).unwrap();
        let invalid = "[broken\n";
        fs::write(&config_path, invalid).unwrap();

        let error = ensure_codex_project_trusted_at(&config_path, &work_dir).unwrap_err();
        assert!(error.to_string().contains("invalid TOML"));
        assert_eq!(fs::read_to_string(&config_path).unwrap(), invalid);
    }

    /// `consume_briefing` emits the same WS-4 envelope shape as
    /// claude/aider, with `adapter_name = "codex"`.
    #[test]
    fn consume_briefing_emits_codex_event() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path();
        let briefing_path = state_dir.join("briefing.md");
        fs::write(&briefing_path, b"codex hello").unwrap();

        let t = telemetry(state_dir);
        let bytes = consume_briefing(&briefing_path, "deadbeef", Some(&t)).expect("read succeeds");
        assert_eq!(bytes, b"codex hello");

        let envelopes = read_envelopes(state_dir);
        let (adapter, observed) = envelopes
            .iter()
            .find_map(|e| match &e.event {
                EventV2::AdapterBriefingConsumed {
                    adapter_name,
                    briefing_seal_observed,
                    ..
                } => Some((adapter_name.clone(), briefing_seal_observed.clone())),
                _ => None,
            })
            .expect("AdapterBriefingConsumed event emitted");
        assert_eq!(adapter, "codex");
        assert_eq!(observed, blake3::hash(b"codex hello").to_hex().to_string());
    }

    /// `locate_pin_for_workdir` walks upward like git does — a pin
    /// file at the project root is found from a deep `work_dir`.
    #[test]
    fn locate_pin_for_workdir_walks_upward() {
        let project = tempdir().unwrap();
        let pin_dir = project.path().join(".cosmon/adapters");
        fs::create_dir_all(&pin_dir).unwrap();
        fs::write(
            pin_dir.join("codex.toml"),
            "[codex]\nversion = \"=0.49.2\"\n",
        )
        .unwrap();

        let deep = project.path().join("crates/foo/src");
        fs::create_dir_all(&deep).unwrap();

        let resolved = locate_pin_for_workdir(&deep).expect("pin must be found");
        assert!(resolved.starts_with(project.path()));
        assert!(resolved.ends_with(".cosmon/adapters/codex.toml"));
    }

    /// No pin file anywhere on the ancestor chain → `None`.
    #[test]
    fn locate_pin_for_workdir_returns_none_when_absent() {
        let dir = tempdir().unwrap();
        // Probe a child directory that doesn't exist on disk; the
        // walk-up still works because `parent()` doesn't stat.
        let probe = dir.path().join("nowhere/in/particular");
        assert!(locate_pin_for_workdir(&probe).is_none());
    }
}

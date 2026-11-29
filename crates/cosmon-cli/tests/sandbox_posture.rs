// SPDX-License-Identifier: AGPL-3.0-only

//! The sandbox posture of each worker adapter, through the built `cs` binary
//! (issue #256).
//!
//! Each test dispatches one adapter with `cs tackle` against a fake harness in
//! an isolated tmux server, then reads `events.jsonl` the way an auditor would:
//! one `sandbox_posture_selected` line carrying the posture cosmon requested,
//! the posture the launched argv realizes, and the argv words as sent. The
//! fakes record nothing and answer nothing beyond what readiness needs: what is
//! under test is the receipt, not the harness.
//!
//! A second group dispatches with an operator-replaced permission mode and
//! checks that the receipt records the departure from the default.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use cosmon_core::event_v2::{EventV2, HarnessLaunchStatus};
use cosmon_core::sandbox_posture::SandboxPosture;
use serde_json::Value;

const OFF: SandboxPosture = SandboxPosture::HarnessSandboxOffWorktreeBoundary;
const OWN: SandboxPosture = SandboxPosture::HarnessOwn;
const DSH_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dsh");

fn executable(bin: &Path, name: &str, script: &str) {
    fs::create_dir_all(bin).expect("bin dir");
    let path = bin.join(name);
    fs::write(&path, script).expect("fake harness");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("executable");
}

/// A fake claude: a ready prompt, then it stays alive.
fn fake_claude(bin: &Path) {
    executable(
        bin,
        "claude",
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 9.9.9-fake; exit 0; fi\n\
         printf '\\xe2\\x9d\\xaf Type your message\\n'\nexec sleep 600\n",
    );
}

/// A fake codex: the banner its readiness probe looks for, then it stays alive.
fn fake_codex(bin: &Path) {
    executable(
        bin,
        "codex",
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo codex-cli 9.9.9-fake; exit 0; fi\n\
         printf 'OpenAI Codex (fake)\\n'\nexec sleep 600\n",
    );
}

/// A fake agy in multi-turn print mode: an `init` frame, then it reads stdin.
fn fake_agy(bin: &Path) {
    executable(
        bin,
        "agy",
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 9.9.9-fake; exit 0; fi\n\
         printf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"fake-1\",\"init\":{\"model\":\"fake\",\"tools\":[]}}'\n\
         while IFS= read -r line; do :; done\n",
    );
}

/// A fake dsh: one session line and one completed turn per run.
fn fake_dsh(bin: &Path) {
    executable(
        bin,
        "dsh",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 0.2.3-alpha.3; exit 0; fi\n\
             cat > /dev/null\n\
             printf '{{\"type\":\"session\",\"sessionId\":\"s1\",\"cwd\":\"%s\"}}\\n' \"$PWD\"\n\
             sed 's/SID/s1/' '{DSH_FIXTURES}/turn.jsonl'\n"
        ),
    );
}

struct Rig {
    root: tempfile::TempDir,
    sockets: tempfile::TempDir,
    bins: PathBuf,
    socket: String,
}

impl Rig {
    fn new(socket: &str, extra_config: &str) -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("note: tmux not installed; skipping the sandbox posture test");
            return None;
        }
        let root = tempfile::tempdir().unwrap();
        let sockets = tempfile::Builder::new()
            .prefix("csp-")
            .tempdir_in("/tmp")
            .unwrap();
        let bins = root.path().join("bin");
        let rig = Self {
            root,
            sockets,
            bins,
            socket: socket.to_owned(),
        };
        let config = rig.root.path().join(".cosmon");
        fs::create_dir_all(config.join("formulas")).unwrap();
        fs::write(
            config.join("config.toml"),
            format!(
                "[project]\nproject_id='{socket}'\n[harvest]\non_pane_died='mark'\n{extra_config}"
            ),
        )
        .unwrap();
        fs::write(
            config.join("formulas/witness.formula.toml"),
            "formula='witness'\nversion=1\nid_prefix='witness'\ndescription='Posture witness'\n\
             [[steps]]\nid='observe'\ntitle='Observe'\ndescription='Synthetic task input only'\n\
             acceptance='Dispatched'\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", ".cosmon"],
            vec!["commit", "-qm", "test: initialize isolated posture rig"],
        ] {
            let out = rig.command("git").args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Some(rig)
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.root.path())
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                    self.bins.display()
                ),
            )
            .env("HOME", self.root.path())
            .env("LANG", "C.UTF-8")
            .env("NO_COLOR", "1")
            // The receipt, not spawn latency, is under test: a loaded CI runner
            // can take longer than the default 12 s proof-of-life window to
            // start the fake claude, which tears the spawn down before the
            // posture line is written. Same widening as pilot_env_boundary.rs.
            .env("COSMON_SPAWN_POSTCONDITION_SECS", "90")
            .env("COSMON_CONFIG_HOME", self.root.path().join("config-home"))
            .env("TMUX_TMPDIR", self.sockets.path())
            .env("GIT_AUTHOR_NAME", "Noogram")
            .env("GIT_COMMITTER_NAME", "Noogram")
            .env("GIT_AUTHOR_EMAIL", "test@example.org")
            .env("GIT_COMMITTER_EMAIL", "test@example.org");
        command
    }

    fn cs(&self, args: &[&str]) -> Output {
        let out = self
            .command(env!("CARGO_BIN_EXE_cs"))
            .args(args)
            .output()
            .expect("cs runs");
        assert!(
            out.status.success(),
            "cs {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Nucleate a molecule and dispatch it on `adapter`.
    fn dispatch(&self, adapter: &str) {
        let value: Value =
            serde_json::from_slice(&self.cs(&["--json", "nucleate", "witness"]).stdout).unwrap();
        let id = value["id"].as_str().expect("molecule id").to_owned();
        self.cs(&["tackle", &id, "--adapter", adapter, "--name", adapter]);
    }

    /// Every `sandbox_posture_selected` line of the galaxy's event log.
    fn receipts(&self) -> Vec<Receipt> {
        let state = self.root.path().join(".cosmon/state");
        let log = cosmon_state::event_log::resolve_events_log_path(&state);
        cosmon_state::event_log::read_all(&log)
            .expect("the event log is readable")
            .into_iter()
            .filter_map(|env| match env.event {
                EventV2::SandboxPostureSelected {
                    adapter_name,
                    requested,
                    realized,
                    argv_fragment,
                    channel,
                    launch_status,
                    ..
                } => Some(Receipt {
                    adapter_name,
                    requested,
                    realized,
                    argv_fragment,
                    channel,
                    launch_status,
                }),
                _ => None,
            })
            .collect()
    }

    /// The raw lines of the event log that name the posture event kind.
    fn raw_posture_lines(&self) -> Vec<String> {
        let state = self.root.path().join(".cosmon/state");
        let log = cosmon_state::event_log::resolve_events_log_path(&state);
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("sandbox_posture_selected"))
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self
            .command("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
    }
}

struct Receipt {
    adapter_name: String,
    requested: SandboxPosture,
    realized: SandboxPosture,
    argv_fragment: String,
    channel: String,
    launch_status: HarnessLaunchStatus,
}

fn sole_receipt(rig: &Rig, adapter: &str) -> Receipt {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rig.receipts().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut all = rig.receipts();
    assert_eq!(
        all.len(),
        1,
        "one posture receipt for one {adapter} dispatch; got {}",
        all.len()
    );
    let receipt = all.remove(0);
    assert_eq!(receipt.adapter_name, adapter);
    assert_eq!(receipt.launch_status, HarnessLaunchStatus::Launched);
    receipt
}

/// claude: bypassPermissions, off, carried on `--permission-mode`.
#[test]
fn a_claude_dispatch_records_its_sandbox_posture() {
    let Some(rig) = Rig::new("posture-claude", "") else {
        return;
    };
    fake_claude(&rig.bins);
    // The dispatch refuses a claude worker with no credential to launch under.
    let claude_home = rig.root.path().join(".claude");
    fs::create_dir_all(&claude_home).unwrap();
    fs::write(
        claude_home.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fake","refreshToken":"fake","expiresAt":4102444800000}}"#,
    )
    .unwrap();
    rig.dispatch("claude");
    let r = sole_receipt(&rig, "claude");
    assert_eq!(r.requested, OFF);
    assert_eq!(r.realized, OFF);
    assert_eq!(r.argv_fragment, "--permission-mode bypassPermissions");
    assert_eq!(r.channel, "claude:--permission-mode");
    let raw = rig.raw_posture_lines();
    assert!(
        raw[0].contains("\"realized\":\"harness-sandbox-off/worktree-boundary\""),
        "the stable name is on the wire: {}",
        raw[0]
    );
}

/// codex: the bypass flag, off.
#[test]
fn a_codex_dispatch_records_its_sandbox_posture() {
    let Some(rig) = Rig::new("posture-codex", "") else {
        return;
    };
    fake_codex(&rig.bins);
    rig.dispatch("codex");
    let r = sole_receipt(&rig, "codex");
    assert_eq!(r.requested, OFF);
    assert_eq!(r.realized, OFF);
    assert!(
        r.argv_fragment
            .contains("--dangerously-bypass-approvals-and-sandbox"),
        "{}",
        r.argv_fragment
    );
    assert_eq!(r.channel, "codex:flag");
}

/// agy: the skip-permissions flag, off.
#[test]
fn an_agy_dispatch_records_its_sandbox_posture() {
    let Some(rig) = Rig::new("posture-agy", "") else {
        return;
    };
    fake_agy(&rig.bins);
    rig.dispatch("agy");
    let r = sole_receipt(&rig, "agy");
    assert_eq!(r.requested, OFF);
    assert_eq!(r.realized, OFF);
    assert_eq!(r.argv_fragment, "--dangerously-skip-permissions");
    assert_eq!(r.channel, "agy:flag");
}

/// dsh: `danger-full-access`, off.
#[test]
fn a_dsh_dispatch_records_its_sandbox_posture() {
    let Some(rig) = Rig::new("posture-dsh", "") else {
        return;
    };
    fake_dsh(&rig.bins);
    rig.dispatch("dsh");
    let r = sole_receipt(&rig, "dsh");
    assert_eq!(r.requested, OFF);
    assert_eq!(r.realized, OFF);
    assert_eq!(r.argv_fragment, "--permission-mode danger-full-access");
    assert_eq!(r.channel, "dsh:--permission-mode");
}

/// An operator who replaces dsh's permission arguments is recorded as having
/// left the default: requested stays off, realized is the harness's own.
#[test]
fn an_operator_replaced_dsh_mode_is_recorded_as_a_departure() {
    let Some(rig) = Rig::new(
        "posture-dsh-own",
        "[adapters.dsh]\nextra_args = [\"--permission-mode\", \"workspace-write\"]\n",
    ) else {
        return;
    };
    fake_dsh(&rig.bins);
    rig.dispatch("dsh");
    let r = sole_receipt(&rig, "dsh");
    assert_eq!(r.requested, OFF);
    assert_eq!(r.realized, OWN);
    assert_eq!(r.argv_fragment, "--permission-mode workspace-write");
}

/// Same for codex: `extra_args` replaces the default flag set verbatim.
#[test]
fn an_operator_replaced_codex_flag_set_is_recorded_as_a_departure() {
    let Some(rig) = Rig::new(
        "posture-codex-own",
        "[adapters.codex]\nextra_args = [\"--sandbox\", \"workspace-write\", \"--no-alt-screen\"]\n",
    ) else {
        return;
    };
    fake_codex(&rig.bins);
    rig.dispatch("codex");
    let r = sole_receipt(&rig, "codex");
    assert_eq!(r.requested, OFF);
    assert_eq!(r.realized, OWN);
}

/// An adapter that declares no posture writes no receipt.
#[test]
fn an_adapter_without_a_posture_writes_no_receipt() {
    let Some(rig) = Rig::new("posture-none", "") else {
        return;
    };
    executable(
        &rig.bins,
        "aider",
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo aider 0.0-fake; exit 0; fi\n\
         printf 'Aider v0.0-fake\\nmodel: fake\\n'\nexec sleep 600\n",
    );
    let value: Value =
        serde_json::from_slice(&rig.cs(&["--json", "nucleate", "witness"]).stdout).unwrap();
    let id = value["id"].as_str().expect("molecule id").to_owned();
    // The dispatch itself may be refused by the fake; the property is only that
    // no posture line exists for an adapter that declares none.
    let _ = rig
        .command(env!("CARGO_BIN_EXE_cs"))
        .args(["tackle", &id, "--adapter", "aider", "--name", "aider"])
        .output();
    assert!(rig.raw_posture_lines().is_empty());
}

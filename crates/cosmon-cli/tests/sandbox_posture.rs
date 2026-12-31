// SPDX-License-Identifier: AGPL-3.0-only

//! The sandbox posture of each worker adapter, through the built `cs` binary
//! (issue #256).
//!
//! Each test dispatches one adapter with `cs tackle` against a fake harness in
//! an isolated tmux server, then reads `events.jsonl` the way an auditor would:
//! one `sandbox_posture_selected` line carrying the posture cosmon requested,
//! the posture the launched argv realizes, and the argv words as sent. The
//! fakes are the shared ones in `adapter_fakes`; this file reads only the
//! receipt, not what the fakes recorded.
//!
//! A second group dispatches with an operator-replaced permission mode and
//! checks that the receipt records the departure from the default.

#![cfg(unix)]

mod adapter_fakes;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use cosmon_core::event_v2::{EventV2, HarnessLaunchStatus};
use cosmon_core::sandbox_posture::SandboxPosture;
use serde_json::Value;

const OFF: SandboxPosture = SandboxPosture::HarnessSandboxOffWorktreeBoundary;
const OWN: SandboxPosture = SandboxPosture::HarnessOwn;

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

    /// Where the fake harness records what it received.
    fn record(&self) -> PathBuf {
        self.root.path().join("record")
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
        self.dispatch_with(adapter, &[]);
    }

    fn dispatch_with(&self, adapter: &str, extra: &[&str]) {
        let value: Value =
            serde_json::from_slice(&self.cs(&["--json", "nucleate", "witness"]).stdout).unwrap();
        let id = value["id"].as_str().expect("molecule id").to_owned();
        let mut args = vec![
            "tackle",
            id.as_str(),
            "--adapter",
            adapter,
            "--name",
            adapter,
        ];
        args.extend_from_slice(extra);
        self.cs(&args);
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
    // The fake also writes the credential a claude dispatch requires.
    adapter_fakes::fake_claude(&rig.bins, &rig.record(), rig.root.path(), "fake-model");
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
    adapter_fakes::fake_codex(&rig.bins, &rig.record(), "fake-model");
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
    adapter_fakes::fake_agy(&rig.bins, &rig.record(), 0, None);
    rig.dispatch("agy");
    let r = sole_receipt(&rig, "agy");
    let argv = adapter_fakes::recorded_argv(&rig.record(), "argv");
    assert!(!argv.is_empty());
    assert!(!argv.iter().any(|a| a == "--settings" || a == "--disable"));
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
    adapter_fakes::fake_dsh(&rig.bins, &rig.record());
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
    adapter_fakes::fake_dsh(&rig.bins, &rig.record());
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
    adapter_fakes::fake_codex(&rig.bins, &rig.record(), "fake-model");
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
    adapter_fakes::fake_aider(&rig.bins, &rig.record());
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

#[test]
fn claude_account_connectors_on_tackle_and_thaw() {
    for (socket, config, pass) in [
        ("connector-off", "", false),
        (
            "connector-on",
            "[adapters.claude]\npass_account_connectors = true",
            true,
        ),
    ] {
        let Some(rig) = Rig::new(socket, config) else {
            return;
        };
        adapter_fakes::fake_claude(&rig.bins, &rig.record(), rig.root.path(), "fake-model");
        rig.dispatch("claude");
        let argv = adapter_fakes::recorded_argv(&rig.record(), "argv");
        let settings: Vec<_> = argv.windows(2).filter(|p| p[0] == "--settings").collect();
        assert_eq!(settings.len(), 1, "{argv:?}");
        let doc: Value = serde_json::from_slice(&fs::read(&settings[0][1]).unwrap()).unwrap();
        assert_eq!(
            doc.get("disableClaudeAiConnectors"),
            (!pass).then_some(&Value::Bool(true))
        );
        assert!(doc["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("briefing-receipt-hook"));
        rig.cs(&["freeze", "claude", "--timeout", "1"]);
        fs::remove_file(rig.record().join("argv")).unwrap();
        rig.cs(&["thaw", "claude"]);
        let argv = adapter_fakes::recorded_argv(&rig.record(), "argv");
        assert!(argv.iter().any(|a| a == "--permission-mode"), "{argv:?}");
        let settings: Vec<_> = argv
            .windows(2)
            .filter(|p| p[0] == "--settings")
            .map(|p| p[1].as_str())
            .collect();
        if pass {
            assert!(settings.is_empty());
        } else {
            assert_eq!(settings, [r#"{"disableClaudeAiConnectors":true}"#]);
        }
    }
}

#[test]
fn codex_account_connectors_respect_galaxy_and_mission_choices() {
    for (socket, config, harness, explicit, count) in [
        ("apps-off", "", false, false, 1),
        (
            "apps-on",
            "[adapters.codex]\npass_account_connectors=true",
            false,
            false,
            0,
        ),
        ("apps-pin", "", true, true, 0),
        (
            "apps-extra",
            "[adapters.codex]\nextra_args=['-c','features.apps=true']",
            false,
            true,
            0,
        ),
    ] {
        let Some(rig) = Rig::new(socket, config) else {
            return;
        };
        adapter_fakes::fake_codex(&rig.bins, &rig.record(), "fake-model");
        let extra: &[&str] = if harness {
            &["--harness", "features.apps=true"]
        } else {
            &[]
        };
        rig.dispatch_with("codex", extra);
        let argv = adapter_fakes::recorded_argv(&rig.record(), "argv");
        assert!(!argv.is_empty());
        assert_eq!(
            argv.windows(2)
                .filter(|p| *p == ["--disable", "apps"])
                .count(),
            count,
            "{argv:?}"
        );
        assert_eq!(
            argv.windows(2).any(|p| p == ["-c", "features.apps=true"]),
            explicit,
            "{argv:?}"
        );
    }
}

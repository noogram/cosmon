// SPDX-License-Identifier: AGPL-3.0-only

//! One conformance suite, run against every external adapter (issue #258).
//!
//! [`TABLE`] has one row per external adapter and one cell per capability.
//! Each cell is either an observable check or a declared absence with its
//! reason, and every check goes through the built `cs` binary: `cs tackle`
//! dispatches the adapter against its fake harness (see `adapter_fakes`) in an
//! isolated git repository and tmux server, then the suite reads what an
//! auditor would read: `events.jsonl`, `cs peek --json`, and what the fake
//! itself recorded of its argv and input. The fake's own record is the
//! witness wherever it can be, so a check does not rest on cosmon's account of
//! what it sent; the receipts are the witness only where the receipt is the
//! capability (posture, harness carriage, model selection).
//!
//! The capabilities:
//!
//! | Capability | Observable |
//! | --- | --- |
//! | spawn | `cs tackle` exits 0 (the readiness probe demanded harness output), the fake recorded its launch, and `adapter_selected` and `worker_spawned` name the adapter |
//! | worker environment | the fake receives `COSMON_MOL_DIR` equal to its state directory and `COSMON_PARENT_MOL_ID` equal to its molecule id |
//! | turn | a completed turn as cosmon reads it: the realized-model watcher's `model_observed`, a field of `cs peek --json`, or a one-shot run's `worker_exited` with status 0 |
//! | harness | `--harness k=v` reaches the fake's argv and `harness_setting_selected`, or `cs tackle` refuses it naming the adapter (`UnsupportedHarnessCarrier`) and starts no worker |
//! | posture | one `sandbox_posture_selected` with the argv words and channel, or no line at all |
//! | model | `--model` is recorded as `model_selected` and reaches the fake in the adapter's channel |
//! | steer | `cs whisper` text reaches the fake's input |
//!
//! Spawn has no column: every external adapter must spawn. The table itself is
//! checked: [`every_external_adapter_has_a_row`] fails when `cs config
//! adapters` lists a pane adapter the table does not, and
//! [`the_adapter_page_documents_this_table`] fails when the explanation page
//! drifts from it.
//!
//! In-process adapters (`openai`, `anthropic`, `local`, `ollama`,
//! `llama-cpp`, `llama`) are outside this suite: there is no external binary
//! to fake, and their loop runs inside cosmon.

#![cfg(unix)]

mod adapter_fakes;
// Only `DetachedByArgv` is used here.
#[allow(dead_code)]
mod rig_guard;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use cosmon_core::event_v2::{EventV2, HarnessLaunchStatus};
use cosmon_core::sandbox_posture::SandboxPosture;
use cosmon_core::spawn_seam::{axes_for_built_in, SupervisionMode};
use serde_json::Value;

use adapter_fakes::recorded_argv;

/// A model id no vendor lineage claims, so the adapter/model composition check
/// answers "not checked" instead of refusing the pair. The claude and codex
/// fakes also report it as the model they ran.
const PIN: &str = "conformance-model";

/// The text a steer check whispers and then looks for in the fake's input.
const STEER: &str = "conformance steer 258";

/// How long any one observable may take to appear. Generous: the gates run
/// this suite beside the whole workspace's tests.
const PATIENCE: Duration = Duration::from_secs(90);

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

/// Which fake harness a row installs.
#[derive(Clone, Copy, Debug)]
enum Fake {
    Claude,
    Codex,
    Agy,
    Dsh,
    Opencode,
    Aider,
}

/// How a completed turn is observed.
enum Turn {
    /// The realized-model watcher `cs tackle` leaves running reads the
    /// harness's session log and records `model_observed` naming the model the
    /// fake reported.
    ModelObserved,
    /// `cs peek --json` reads the harness's own receipt: at `pointer` in the
    /// molecule's row it holds `expected` (raw JSON).
    Peek {
        pointer: &'static str,
        expected: &'static str,
    },
    /// A one-shot harness: its run ends and the pane-died hook records
    /// `worker_exited` with status 0.
    RunExit,
}

/// What a `--harness` setting does on this adapter.
enum Harness {
    /// Carried verbatim (ADR-177): `argv` words in the launch, one receipt per
    /// key with `channel`.
    Carried {
        setting: &'static str,
        argv: &'static [&'static str],
        channel: &'static str,
    },
    /// The adapter has no settings channel: `cs tackle` refuses, naming it.
    Refused { setting: &'static str },
}

/// The sandbox posture receipt (issue #256).
enum Posture {
    /// One `sandbox_posture_selected` line, posture
    /// `harness-sandbox-off/worktree-boundary` requested and realized, whose
    /// `argv_fragment` contains `argv`. Contains, not equals: codex records
    /// its whole flag set, harness settings included, because a sandbox
    /// setting passed through `--harness` changes its posture.
    Receipt {
        argv: &'static str,
        channel: &'static str,
    },
    /// The adapter passes no permission flag; no line is written.
    NoReceipt(&'static str),
}

/// How the model pin reaches the harness.
enum Model {
    /// These words, in order, in the harness argv.
    Argv(&'static [&'static str]),
    /// dsh has no `--model` flag: the pin `provider/model` is written as a
    /// `--patch` overlay on the profile's default-model row.
    ProfilePatch,
}

/// Whether `cs whisper` can steer the worker.
enum Steer {
    /// The whisper reaches the harness's input.
    Whisper,
    /// Declared absence. Not checked by a refused whisper: the pane-signature
    /// gate decides on the pane's foreground program, which for a fake is a
    /// shell, so a refusal would say nothing about the adapter.
    Absent(&'static str),
}

/// One adapter's answers to every capability.
struct Row {
    adapter: &'static str,
    fake: Fake,
    /// The `--model` value dispatched.
    pin: &'static str,
    turn: Turn,
    harness: Harness,
    posture: Posture,
    model: Model,
    steer: Steer,
}

/// Every external adapter against every capability. Documented in
/// `docs/book/src/explanation/adapter.md` ("Conformance").
const TABLE: &[Row] = &[
    Row {
        adapter: "claude",
        fake: Fake::Claude,
        pin: PIN,
        turn: Turn::ModelObserved,
        harness: Harness::Carried {
            setting: "effort=high",
            argv: &["--effort", "high"],
            channel: "claude:flag",
        },
        posture: Posture::Receipt {
            argv: "--permission-mode bypassPermissions",
            channel: "claude:--permission-mode",
        },
        model: Model::Argv(&["--model", PIN]),
        steer: Steer::Whisper,
    },
    Row {
        adapter: "codex",
        fake: Fake::Codex,
        pin: PIN,
        turn: Turn::ModelObserved,
        harness: Harness::Carried {
            setting: "model_reasoning_effort=high",
            argv: &["-c", "model_reasoning_effort=high"],
            channel: "codex:-c",
        },
        posture: Posture::Receipt {
            argv: "--dangerously-bypass-approvals-and-sandbox",
            channel: "codex:flag",
        },
        model: Model::Argv(&["--model", PIN]),
        steer: Steer::Whisper,
    },
    Row {
        adapter: "agy",
        fake: Fake::Agy,
        pin: PIN,
        turn: Turn::Peek {
            pointer: "/agy_usage/input_tokens",
            expected: "100",
        },
        harness: Harness::Carried {
            setting: "effort=high",
            argv: &["--effort", "high"],
            channel: "agy:flag",
        },
        posture: Posture::Receipt {
            argv: "--dangerously-skip-permissions",
            channel: "agy:flag",
        },
        model: Model::Argv(&["--model", PIN]),
        steer: Steer::Whisper,
    },
    Row {
        adapter: "dsh",
        fake: Fake::Dsh,
        pin: "conformance-route/conformance-model",
        turn: Turn::Peek {
            pointer: "/dsh/outcome/kind",
            expected: "\"completed\"",
        },
        harness: Harness::Refused {
            setting: "effort=high",
        },
        posture: Posture::Receipt {
            argv: "--permission-mode danger-full-access",
            channel: "dsh:--permission-mode",
        },
        model: Model::ProfilePatch,
        steer: Steer::Whisper,
    },
    Row {
        adapter: "opencode",
        fake: Fake::Opencode,
        pin: "conformance/conformance-model",
        turn: Turn::RunExit,
        harness: Harness::Refused {
            setting: "effort=high",
        },
        posture: Posture::NoReceipt("`opencode run` is launched with no permission flag"),
        model: Model::Argv(&["--model", "conformance/conformance-model"]),
        steer: Steer::Absent("one-shot `opencode run`: the pane ends with the run"),
    },
    Row {
        adapter: "aider",
        fake: Fake::Aider,
        pin: PIN,
        turn: Turn::RunExit,
        harness: Harness::Refused {
            setting: "effort=high",
        },
        posture: Posture::NoReceipt("aider has no sandbox layer to turn off"),
        model: Model::Argv(&["--model", PIN]),
        steer: Steer::Absent("one-shot `aider --message`: the pane ends with the run"),
    },
];

fn row(adapter: &str) -> &'static Row {
    TABLE
        .iter()
        .find(|r| r.adapter == adapter)
        .unwrap_or_else(|| panic!("no conformance row for {adapter}"))
}

// ---------------------------------------------------------------------------
// One test per adapter
// ---------------------------------------------------------------------------

#[test]
fn claude_conforms() {
    conform(row("claude"));
}

#[test]
fn codex_conforms() {
    conform(row("codex"));
}

#[test]
fn agy_conforms() {
    conform(row("agy"));
}

#[test]
fn dsh_conforms() {
    conform(row("dsh"));
}

#[test]
fn opencode_conforms() {
    conform(row("opencode"));
}

#[test]
fn aider_conforms() {
    conform(row("aider"));
}

/// Run every capability of `row`: one dispatch carrying the model pin (and the
/// harness setting when the adapter carries one), then one refused dispatch
/// when it does not.
fn conform(row: &Row) {
    let Some(rig) = Rig::new(row.adapter) else {
        return;
    };
    rig.install_fake(row);

    let mut args = vec!["--model", row.pin];
    if let Harness::Carried { setting, .. } = row.harness {
        args.extend(["--harness", setting]);
    }
    let id = rig.nucleate();
    rig.tackle(&id, row.adapter, &args);

    check_spawn(&rig, row, &id);
    check_worker_environment(&rig, row, &id);
    check_model(&rig, row, &id);
    check_harness(&rig, row, &id);
    check_posture(&rig, row);
    check_turn(&rig, row, &id);
    check_steer(&rig, row, &id);
}

// ---------------------------------------------------------------------------
// Capability checks
// ---------------------------------------------------------------------------

fn check_spawn(rig: &Rig, row: &Row, id: &str) {
    assert!(
        wait_for(|| rig.record.join(row.fake.argv_file()).exists()),
        "{}: the fake harness never recorded a launch",
        row.adapter
    );
    let events = rig.events();
    assert!(
        events.iter().any(|e| matches!(e,
            EventV2::AdapterSelected { mol_id, adapter_name, .. }
                if mol_id.as_str() == id && adapter_name == row.adapter)),
        "{}: adapter_selected names the adapter",
        row.adapter
    );
    assert!(
        events.iter().any(|e| matches!(e,
            EventV2::WorkerSpawned { molecule: Some(m), adapter_name, .. }
                if m.as_str() == id && adapter_name == row.adapter)),
        "{}: worker_spawned names the adapter",
        row.adapter
    );
}

/// Read the harness's own environment, beyond the tmux and pane-driver boundaries.
fn check_worker_environment(rig: &Rig, row: &Row, id: &str) {
    let observed = fs::read_to_string(rig.record.join("environment"))
        .expect("the fake records its worker environment before argv");
    let expected_dir = rig
        .state_dir()
        .join("fleets/default/molecules")
        .join(id)
        .canonicalize()
        .expect("the molecule state directory exists");
    let expected = format!("{}\n{id}\n", expected_dir.display());
    assert_eq!(
        observed, expected,
        "{}: worker molecule environment",
        row.adapter
    );
}

fn check_model(rig: &Rig, row: &Row, id: &str) {
    assert!(
        rig.events().iter().any(|e| matches!(e,
            EventV2::ModelSelected { mol_id, adapter_name, model: Some(m), .. }
                if mol_id.as_str() == id && adapter_name == row.adapter && m == row.pin)),
        "{}: model_selected records the pin",
        row.adapter
    );
    let argv = recorded_argv(&rig.record, row.fake.argv_file());
    match row.model {
        Model::Argv(words) => assert!(
            contains_run(&argv, words),
            "{}: the pin reaches the harness as {words:?}: {argv:?}",
            row.adapter
        ),
        Model::ProfilePatch => {
            let patch = argv
                .iter()
                .position(|w| w == "--patch")
                .and_then(|i| argv.get(i + 1))
                .unwrap_or_else(|| panic!("{}: a --patch overlay: {argv:?}", row.adapter));
            let body = fs::read_to_string(patch).unwrap_or_default();
            let (provider, model) = row.pin.split_once('/').expect("a provider/model pin");
            assert!(
                body.contains(&format!("provider: \"{provider}\""))
                    && body.contains(&format!("model: \"{model}\"")),
                "{}: the overlay names the pinned route and model: {body}",
                row.adapter
            );
        }
    }
}

fn check_harness(rig: &Rig, row: &Row, id: &str) {
    match row.harness {
        Harness::Carried {
            setting,
            argv: words,
            channel,
        } => {
            let argv = recorded_argv(&rig.record, row.fake.argv_file());
            assert!(
                contains_run(&argv, words),
                "{}: `{setting}` reaches the harness as {words:?}: {argv:?}",
                row.adapter
            );
            let fragment = words.join(" ");
            assert!(
                rig.events().iter().any(|e| matches!(e,
                    EventV2::HarnessSettingSelected {
                        mol_id, adapter_name, argv_fragment, channel: c, launch_status, ..
                    } if mol_id.as_str() == id
                        && adapter_name == row.adapter
                        && *argv_fragment == fragment
                        && c == channel
                        && *launch_status == HarnessLaunchStatus::Launched)),
                "{}: harness_setting_selected records `{fragment}` on {channel}",
                row.adapter
            );
        }
        Harness::Refused { setting } => {
            let refused = rig.nucleate();
            let out = rig.cs_output(&[
                "tackle",
                &refused,
                "--adapter",
                row.adapter,
                "--harness",
                setting,
                "--name",
                &format!("{}-refused", row.adapter),
            ]);
            assert!(
                !out.status.success(),
                "{}: a harness setting must be refused",
                row.adapter
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(&format!(
                    "adapter '{}' has no harness-settings channel",
                    row.adapter
                )),
                "{}: the refusal names the adapter: {stderr}",
                row.adapter
            );
            assert!(
                !rig.events().iter().any(|e| matches!(e,
                    EventV2::WorkerSpawned { molecule: Some(m), .. } if m.as_str() == refused)),
                "{}: a refused dispatch starts no worker",
                row.adapter
            );
        }
    }
}

fn check_posture(rig: &Rig, row: &Row) {
    // The receipt is written after the spawn returns; the spawn check has
    // already waited for the fake to launch.
    let receipts = |rig: &Rig| -> Vec<EventV2> {
        rig.events()
            .into_iter()
            .filter(|e| matches!(e, EventV2::SandboxPostureSelected { .. }))
            .collect()
    };
    match row.posture {
        Posture::Receipt { argv, channel } => {
            assert!(wait_for(|| !receipts(rig).is_empty()));
            let all = receipts(rig);
            assert_eq!(all.len(), 1, "{}: one receipt per dispatch", row.adapter);
            let off = SandboxPosture::HarnessSandboxOffWorktreeBoundary;
            assert!(
                matches!(&all[0],
                    EventV2::SandboxPostureSelected {
                        adapter_name, requested, realized, argv_fragment, channel: c, launch_status, ..
                    } if adapter_name == row.adapter
                        && *requested == off
                        && *realized == off
                        && contains_run(&words(argv_fragment), &argv.split(' ').collect::<Vec<_>>())
                        && c == channel
                        && *launch_status == HarnessLaunchStatus::Launched),
                "{}: the receipt carries `{argv}` on {channel}: {:?}",
                row.adapter,
                all[0]
            );
        }
        Posture::NoReceipt(_) => assert!(
            receipts(rig).is_empty(),
            "{}: an adapter without a posture writes no receipt",
            row.adapter
        ),
    }
}

fn check_turn(rig: &Rig, row: &Row, id: &str) {
    match row.turn {
        Turn::ModelObserved => assert!(
            wait_for(|| rig.events().iter().any(|e| matches!(e,
                EventV2::ModelObserved { mol_id, adapter_name, model, .. }
                    if mol_id.as_str() == id && adapter_name == row.adapter && model == PIN))),
            "{}: model_observed after the first turn",
            row.adapter
        ),
        Turn::Peek { pointer, expected } => {
            let read = || {
                rig.peek_row(id)
                    .and_then(|r| r.pointer(pointer).cloned())
                    .map(|v| v.to_string())
            };
            assert!(
                wait_for(|| read().as_deref() == Some(expected)),
                "{}: `cs peek --json` {pointer} = {expected}; got {:?}",
                row.adapter,
                read()
            );
        }
        Turn::RunExit => {
            fs::write(rig.record.join("release"), b"").expect("release the run");
            assert!(
                wait_for(|| rig.events().iter().any(|e| matches!(e,
                    EventV2::WorkerExited { molecule_id, exit_code: Some(0), .. }
                        if molecule_id.as_str() == id))),
                "{}: worker_exited with status 0 after the run\n{}",
                row.adapter,
                rig.run_exit_diagnostics(id)
            );
        }
    }
}

/// Keep molecule events in wire form and state missing worker exit codes explicitly.
fn format_run_exit_diagnostics(
    id: &str,
    events: &[EventV2],
    panes: &str,
    hooks: &str,
    worker_exit: &str,
) -> String {
    let events = events
        .iter()
        .filter(|event| event.molecule_id().is_some_and(|m| m.as_str() == id))
        .map(|event| {
            let json = serde_json::to_string(event)
                .unwrap_or_else(|error| format!("event serialization failed: {error}"));
            match event {
                EventV2::WorkerExited {
                    exit_code, reason, ..
                } => format!("worker_exited exit_code={exit_code:?} reason={reason} | {json}"),
                _ => json,
            }
        })
        .collect::<Vec<_>>();
    let events = if events.is_empty() {
        "(none)".to_owned()
    } else {
        events.join("\n")
    };
    format!(
        "events:\n{events}\ntmux list-panes:\n{}\ntmux show-hooks -g:\n{}\nworker.exit:\n{}",
        panes.trim(),
        hooks.trim(),
        worker_exit.trim(),
    )
}

const DIAGNOSTICS_MOLECULE_ID: &str = "witness-diagnostics-20261211-ab12";
const OTHER_MOLECULE_ID: &str = "witness-other-20261211-cd34";

/// Fabricated observations exercise the timeout message without waiting 90 seconds.
#[test]
fn run_exit_diagnostics_include_events_pane_hooks_and_exit_file(
) -> Result<(), Box<dyn std::error::Error>> {
    use cosmon_core::id::MoleculeId;

    let id = MoleculeId::new(DIAGNOSTICS_MOLECULE_ID)?;
    let events = vec![
        EventV2::WorkerExited {
            molecule_id: id.clone(),
            exit_code: None,
            reason: "pane_died".to_owned(),
        },
        EventV2::WorkerExited {
            molecule_id: id.clone(),
            exit_code: Some(7),
            reason: "pane_died".to_owned(),
        },
        EventV2::GateCompleted {
            molecule_id: id,
            step_id: "observe".to_owned(),
            exit_code: 0,
            duration_ms: 1,
        },
        EventV2::WorkerExited {
            molecule_id: MoleculeId::new(OTHER_MOLECULE_ID)?,
            exit_code: Some(0),
            reason: "unrelated".to_owned(),
        },
    ];
    let message = format_run_exit_diagnostics(
        DIAGNOSTICS_MOLECULE_ID,
        &events,
        "  opencode 1 7\n",
        "  pane-died[0] run-shell harvest-witness\n",
        "7\n",
    );
    for expected in [
        "\"type\":\"worker_exited\"",
        "worker_exited exit_code=None reason=pane_died | {\"type\":\"worker_exited\"",
        "worker_exited exit_code=Some(7) reason=pane_died | {\"type\":\"worker_exited\"",
        "\"exit_code\":7",
        "\n{\"type\":\"gate_completed\"",
        "\"exit_code\":0",
        "tmux list-panes:\nopencode 1 7\n",
        "tmux show-hooks -g:\npane-died[0] run-shell harvest-witness\n",
        "worker.exit:\n7",
    ] {
        assert!(
            message.contains(expected),
            "missing {expected:?}: {message}"
        );
    }
    assert!(!message.contains(OTHER_MOLECULE_ID), "{message}");
    Ok(())
}

#[test]
fn run_exit_diagnostics_preserve_unavailable_observations() {
    let message = format_run_exit_diagnostics(
        DIAGNOSTICS_MOLECULE_ID,
        &[],
        "tmux failed: no server running",
        "tmux unavailable: executable missing",
        "unavailable: file not found",
    );
    assert!(message.contains("events:\n(none)\n"), "{message}");
    assert!(
        message.contains("tmux failed: no server running"),
        "{message}"
    );
    assert!(
        message.contains("tmux unavailable: executable missing"),
        "{message}"
    );
    assert!(
        message.contains("worker.exit:\nunavailable: file not found"),
        "{message}"
    );
}

fn check_steer(rig: &Rig, row: &Row, id: &str) {
    if let Steer::Absent(_) = row.steer {
        return;
    }
    if row.fake.pane_runs_a_shell() {
        rig.admit_pane_command(row.adapter);
    }
    rig.cs(&["whisper", id, "--message", STEER]);
    assert!(
        wait_for(|| rig.record_contains(STEER)),
        "{}: the whisper reaches the harness's input",
        row.adapter
    );
}

// ---------------------------------------------------------------------------
// Checks on the table itself
// ---------------------------------------------------------------------------

/// Adapters `cs config adapters` lists that run in cosmon's own process. The
/// rule that excludes them is read from the product (their supervision axis),
/// not from this list; the list only names them so the doc and this file agree.
const IN_PROCESS: &[&str] = &[
    "openai",
    "anthropic",
    "llama-cpp",
    "llama",
    "local",
    "ollama",
];

/// Every built-in adapter `cs config adapters` lists is either supervised in
/// a tmux pane, and then has a row, or runs in process, and then has none.
#[test]
fn every_external_adapter_has_a_row() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join(".cosmon")).unwrap();
    fs::write(
        tmp.path().join(".cosmon/config.toml"),
        "[project]\nproject_id='conformance-table'\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cs"))
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("COSMON_CONFIG_HOME", tmp.path().join("config-home"))
        .args(["--json", "config", "adapters"])
        .output()
        .expect("cs runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    let listed: Vec<String> = doc["adapters"]
        .as_array()
        .expect("adapters")
        .iter()
        .filter(|a| a["built_in"] == true)
        .filter_map(|a| a["name"].as_str().map(str::to_owned))
        .collect();
    assert!(!listed.is_empty(), "cs config adapters lists the built-ins");

    let mut external = BTreeSet::new();
    let mut in_process = BTreeSet::new();
    for name in &listed {
        match axes_for_built_in(name).map(|(mode, _)| mode) {
            Some(SupervisionMode::TmuxPane) => external.insert(name.as_str()),
            Some(SupervisionMode::InProcess) => in_process.insert(name.as_str()),
            other => panic!("{name}: an adapter with no known supervision axis ({other:?})"),
        };
    }
    let rows: BTreeSet<&str> = TABLE.iter().map(|r| r.adapter).collect();
    assert_eq!(
        rows, external,
        "every pane adapter has exactly one conformance row, and no row names \
         anything else; add a row to TABLE for a new adapter, with a declared \
         absence for each capability it lacks"
    );
    assert_eq!(
        in_process,
        IN_PROCESS.iter().copied().collect::<BTreeSet<_>>(),
        "the in-process adapters named in this file and in the doc"
    );
}

/// The conformance table in the adapter explanation page is this table.
#[test]
fn the_adapter_page_documents_this_table() {
    let page = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/book/src/explanation/adapter.md"
    ))
    .expect("the adapter page");
    for line in render_table() {
        assert!(
            page.contains(&line),
            "docs/book/src/explanation/adapter.md lacks the conformance line\n{line}"
        );
    }
    assert!(
        page.contains(&format!("`{}`", IN_PROCESS.join("`, `"))),
        "the page names the in-process adapters left out of the suite"
    );
}

/// The table as Markdown rows, the form the explanation page carries.
fn render_table() -> Vec<String> {
    let mut lines = vec![
        "| Adapter | Turn observed as | `--harness` | Sandbox posture | Model pin | `cs whisper` |"
            .to_owned(),
        "| --- | --- | --- | --- | --- | --- |".to_owned(),
    ];
    for r in TABLE {
        let turn = match r.turn {
            Turn::ModelObserved => "`model_observed` from the session log".to_owned(),
            Turn::Peek { pointer, .. } => format!("`cs peek` `{pointer}`"),
            Turn::RunExit => "`worker_exited` 0 when the run ends".to_owned(),
        };
        let harness = match r.harness {
            Harness::Carried { argv, channel, .. } => {
                format!("`{}` (`{channel}`)", argv.join(" "))
            }
            Harness::Refused { .. } => "refused, naming the adapter".to_owned(),
        };
        let posture = match r.posture {
            Posture::Receipt { argv, .. } => format!("`{argv}`"),
            Posture::NoReceipt(why) => format!("none: {why}"),
        };
        let model = match r.model {
            Model::Argv(words) => format!("`{}`", words.join(" ").replace(r.pin, "<model>")),
            Model::ProfilePatch => "`--patch` overlay, `<provider>/<model>`".to_owned(),
        };
        let steer = match r.steer {
            Steer::Whisper => "delivered".to_owned(),
            Steer::Absent(why) => format!("none: {why}"),
        };
        lines.push(format!(
            "| `{}` | {turn} | {harness} | {posture} | {model} | {steer} |",
            r.adapter
        ));
    }
    lines
}

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

impl Fake {
    /// The file holding the words of the launch the checks read.
    fn argv_file(self) -> &'static str {
        match self {
            Self::Dsh => "argv.1",
            _ => "argv",
        }
    }

    /// Whether the pane's foreground program is the fake's shell rather than
    /// a program the whisper gate knows. True for claude and codex, whose real
    /// panes run `claude`/`codex`/`node`; agy and dsh panes run cosmon's own
    /// `cs` driver whatever the harness is.
    fn pane_runs_a_shell(self) -> bool {
        matches!(self, Self::Claude | Self::Codex)
    }
}

/// An isolated galaxy: a git repository with a one-step formula, its own tmux
/// server, `HOME` and `PATH`, torn down on drop.
struct Rig {
    root: tempfile::TempDir,
    sockets: tempfile::TempDir,
    bins: PathBuf,
    record: PathBuf,
    socket: String,
    _watchers: rig_guard::DetachedByArgv,
}

impl Rig {
    fn new(adapter: &str) -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("note: tmux not installed; skipping the {adapter} conformance test");
            return None;
        }
        let root = tempfile::tempdir().unwrap();
        let sockets = tempfile::Builder::new()
            .prefix("csc-")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = format!("conformance-{adapter}");
        let rig = Self {
            bins: root.path().join("bin"),
            record: root.path().join("record"),
            // `cs tackle` leaves a realized-model watcher behind for claude and
            // codex; its argv carries the worktree path, unique to this rig.
            _watchers: rig_guard::DetachedByArgv::watching(root.path().to_string_lossy()),
            root,
            sockets,
            socket,
        };
        let config = rig.root.path().join(".cosmon");
        fs::create_dir_all(config.join("formulas")).unwrap();
        fs::write(
            config.join("config.toml"),
            format!(
                "[project]\nproject_id='{}'\n[harvest]\non_pane_died='mark'\n",
                rig.socket
            ),
        )
        .unwrap();
        fs::write(
            config.join("formulas/witness.formula.toml"),
            "formula='witness'\nversion=1\nid_prefix='witness'\ndescription='Conformance witness'\n\
             [[steps]]\nid='observe'\ntitle='Observe'\ndescription='Synthetic task input only'\n\
             acceptance='Dispatched'\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", ".cosmon"],
            vec!["commit", "-qm", "test: initialize isolated conformance rig"],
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

    fn install_fake(&self, row: &Row) {
        match row.fake {
            Fake::Claude => {
                adapter_fakes::fake_claude(&self.bins, &self.record, self.root.path(), PIN)
            }
            Fake::Codex => adapter_fakes::fake_codex(&self.bins, &self.record, PIN),
            Fake::Agy => {
                adapter_fakes::fake_agy(&self.bins, &self.record, 0, None);
            }
            Fake::Dsh => {
                adapter_fakes::fake_dsh(&self.bins, &self.record);
            }
            Fake::Opencode => adapter_fakes::fake_opencode(&self.bins, &self.record),
            Fake::Aider => adapter_fakes::fake_aider(&self.bins, &self.record),
        }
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

    fn cs_output(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_cs"))
            .args(args)
            .output()
            .expect("cs runs")
    }

    fn cs(&self, args: &[&str]) -> Output {
        let out = self.cs_output(args);
        assert!(
            out.status.success(),
            "cs {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn nucleate(&self) -> String {
        let value: Value =
            serde_json::from_slice(&self.cs(&["--json", "nucleate", "witness"]).stdout).unwrap();
        value["id"].as_str().expect("molecule id").to_owned()
    }

    /// `cs tackle <id> --adapter <adapter> --name <adapter> <extra…>`.
    fn tackle(&self, id: &str, adapter: &str, extra: &[&str]) {
        let mut args = vec!["tackle", id, "--adapter", adapter, "--name", adapter];
        args.extend_from_slice(extra);
        self.cs(&args);
    }

    /// Every event of the galaxy's log.
    fn events(&self) -> Vec<EventV2> {
        let log = cosmon_state::event_log::resolve_events_log_path(&self.state_dir());
        cosmon_state::event_log::read_all(&log)
            .unwrap_or_default()
            .into_iter()
            .map(|env| env.event)
            .collect()
    }

    /// Read diagnostics only after the RunExit assertion's wait has failed.
    fn run_exit_diagnostics(&self, id: &str) -> String {
        use cosmon_core::id::MoleculeId;

        let worker_exit = match MoleculeId::new(id) {
            Ok(id) => {
                let store = cosmon_filestore::FileStore::new(self.state_dir());
                match fs::read_to_string(store.molecule_dir(&id).join("worker.exit")) {
                    Ok(body) => body,
                    Err(error) => format!("unavailable: {error}"),
                }
            }
            Err(error) => format!("invalid molecule id: {error}"),
        };
        format_run_exit_diagnostics(
            id,
            &self.events(),
            &self.tmux_diagnostic(&[
                "list-panes",
                "-a",
                "-F",
                "#{session_name} #{pane_dead} #{pane_dead_status}",
            ]),
            &self.tmux_diagnostic(&["show-hooks", "-g"]),
            &worker_exit,
        )
    }

    /// Use the same private server and environment as the worker under test.
    fn tmux_diagnostic(&self, args: &[&str]) -> String {
        match self
            .command("tmux")
            .args(["-L", &self.socket])
            .args(args)
            .output()
        {
            Ok(output) => format!(
                "{}\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim(),
            ),
            Err(error) => format!("tmux unavailable: {error}"),
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.root.path().join(".cosmon/state")
    }

    /// The molecule's row in `cs peek --json`.
    fn peek_row(&self, id: &str) -> Option<Value> {
        let out = self.cs_output(&["--json", "peek"]);
        let doc: Value = serde_json::from_slice(&out.stdout).ok()?;
        doc["molecules"]
            .as_array()?
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
    }

    /// Whether any file the fake recorded contains `text`.
    fn record_contains(&self, text: &str) -> bool {
        fs::read_dir(&self.record).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                fs::read(e.path()).is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text))
            })
        })
    }

    /// Admit the pane's observed foreground program through the documented
    /// `[whisper].allowed_commands` override. A shell-script fake cannot carry
    /// the real harness's process name, and what tmux reports for a script
    /// differs between macOS and Linux, so the suite reads it instead of
    /// guessing. The gate itself is covered by the whisper tests; what this
    /// suite checks is that the whisper reaches the harness.
    fn admit_pane_command(&self, session: &str) {
        let out = self
            .command("tmux")
            .args(["-L", &self.socket, "display", "-p", "-t", session])
            .arg("#{pane_current_command}")
            .output()
            .expect("tmux runs");
        let observed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert!(!observed.is_empty(), "{session}: the pane is alive");
        let path = self.root.path().join(".cosmon/config.toml");
        let mut config = fs::read_to_string(&path).unwrap();
        config.push_str(&format!("[whisper]\nallowed_commands = [\"{observed}\"]\n"));
        fs::write(path, config).unwrap();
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

/// The space-separated words of a recorded argv fragment.
fn words(fragment: &str) -> Vec<String> {
    fragment.split(' ').map(str::to_owned).collect()
}

/// Whether `words` appear in `argv` as one contiguous run.
fn contains_run(argv: &[String], words: &[&str]) -> bool {
    !words.is_empty() && argv.windows(words.len()).any(|w| w.iter().eq(words.iter()))
}

fn wait_for(mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    predicate()
}

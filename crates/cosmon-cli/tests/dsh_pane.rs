// SPDX-License-Identifier: AGPL-3.0-only

//! A dsh worker through the built `cs` binary with a fake `dsh` (#244).
//!
//! The fake speaks dsh 0.2.3-alpha.3's headless profile as far as cosmon
//! relies on it: `--version` prints a version, a run reads its task from
//! stdin when the last word is `-`, writes a `session` event (the id passed
//! with `--session-id`, or a fresh one) and replays a recorded `--json` event
//! file, then exits. Every run's argv and task are recorded so a test can see
//! exactly what reached dsh.
//!
//! The first group drives `cs dsh-pane` directly and reads the result with
//! `cs peek` and `cs pulse`. The tmux group runs the whole path in an isolated
//! tmux server: `cs tackle --adapter dsh`, the readable pane, `cs whisper`, and
//! the refusals that happen before a pane exists.

#![cfg(unix)]

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use cosmon_core::event_v2::{AdapterSelectionSource, EventV2};
use cosmon_core::id::{MoleculeId, WorkerId};
use cosmon_filestore::FileStore;
use cosmon_state::{Fleet, MoleculeData, StateStore, WorkerData};
use serde_json::{json, Value};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dsh");
const SESSION: &str = "session-fixture-1";
/// A task containing this word makes the fake answer with the quota fixture.
const QUOTA_MARKER: &str = "force-quota-refusal";

/// Write a fake `dsh` into `bin`, recording runs under `record`. Its version
/// is the content of `bin/dsh.version`, or the tested version when absent.
fn fake_dsh(bin: &Path, record: &Path) -> PathBuf {
    fs::create_dir_all(bin).expect("bin dir");
    fs::create_dir_all(record).expect("record dir");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = --version ]; then cat '{bin}/dsh.version' 2>/dev/null || echo 0.2.3-alpha.3; exit 0; fi
n=$(( $(cat '{rec}/runs' 2>/dev/null || echo 0) + 1 )); echo $n > '{rec}/runs'
printf '%s\0' "$@" > '{rec}/argv.'$n
sid={SESSION}
prev=; for a in "$@"; do [ "$prev" = --session-id ] && sid=$a; prev=$a; done
cat > '{rec}/task.'$n
printf '{{"type":"session","sessionId":"%s","cwd":"%s"}}\n' "$sid" "$PWD"
fixture='{fx}/turn.jsonl'; code=0
if grep -q {QUOTA_MARKER} '{rec}/task.'$n; then fixture='{fx}/quota.jsonl'; code=1; fi
sed "s/SID/$sid/" "$fixture"
[ $code = 0 ] || echo 'dsh: QUOTA: fixture: HTTP 402 balance exhausted' >&2
exit $code
"#,
        bin = bin.display(),
        rec = record.display(),
        fx = FIXTURES,
    );
    let path = bin.join("dsh");
    fs::write(&path, script).expect("fake dsh");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("executable");
    path
}

fn runs(record: &Path) -> usize {
    fs::read_to_string(record.join("runs"))
        .ok()
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

fn argv(record: &Path, run: usize) -> Vec<String> {
    fs::read(record.join(format!("argv.{run}")))
        .unwrap_or_default()
        .split(|b| *b == 0)
        .filter(|w| !w.is_empty())
        .map(|w| String::from_utf8_lossy(w).into_owned())
        .collect()
}

fn task(record: &Path, run: usize) -> String {
    fs::read_to_string(record.join(format!("task.{run}"))).unwrap_or_default()
}

fn wait_for(limit: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    predicate()
}

const WORKER: &str = "worker-dsh-pane";

/// A molecule `cs peek` lists as a dsh worker, so the receipt the driver
/// writes into its directory is read the way peek and pulse read it.
fn seed_molecule(root: &Path) -> PathBuf {
    let state = root.join(".cosmon/state");
    fs::create_dir_all(&state).unwrap();
    fs::write(
        root.join(".cosmon/config.toml"),
        "[project]\nproject_id = \"dsh-pane-test\"\n",
    )
    .unwrap();
    let store = FileStore::new(&state);
    let id = MoleculeId::new("task-20261128-d244").unwrap();
    let worker_id = WorkerId::new(WORKER).unwrap();
    let now = Utc::now();
    let worker: WorkerData = serde_json::from_value(json!({
        "id": worker_id, "agent_id": "agent-test", "role": "implementation",
        "clearance": "execute", "status": "stopped", "current_molecule": id, "updated_at": now
    }))
    .unwrap();
    let molecule: MoleculeData = serde_json::from_value(json!({
        "id": id, "formula_id": "task-work", "status": "running", "variables": {},
        "assigned_worker": worker_id, "created_at": now, "updated_at": now,
        "total_steps": 1, "current_step": 0, "completed_steps": [], "links": [],
        "project_id": "dsh-pane-test"
    }))
    .unwrap();
    let mut fleet = Fleet::new();
    fleet.workers.insert(worker_id, worker);
    store.save_fleet(&fleet).unwrap();
    store.save_molecule(&id, &molecule).unwrap();
    cosmon_state::event_log::emit_one(
        &cosmon_state::event_log::resolve_events_log_path(&state),
        EventV2::AdapterSelected {
            mol_id: id.clone(),
            adapter_name: "dsh".to_owned(),
            selected_at: now,
            selection_source: AdapterSelectionSource::Cli {
                flag: "dsh".to_owned(),
            },
            role_hint: None,
            loop_ownership: Default::default(),
        },
        None,
    )
    .unwrap();
    store.molecule_dir(&id)
}

fn cs_json(root: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_cs"))
        .current_dir(root)
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .expect("cs runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON document")
}

fn peek_row(root: &Path) -> Value {
    let doc = cs_json(root, &["--json", "peek"]);
    doc["molecules"][0].clone()
}

fn dsh_pane(mol_dir: &Path, prompt: &str, dsh: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.args(["dsh-pane", "--molecule-dir"])
        .arg(mol_dir)
        .args(["--prompt", prompt, "--"])
        .arg(dsh)
        .args([
            "--profile",
            "headless",
            "--json",
            "--permission-mode",
            "danger-full-access",
        ]);
    cmd
}

/// The brief starts a dsh Session and each later line resumes it, the task
/// travels on stdin, the pane is readable, the receipt is dsh's raw output,
/// and peek and pulse read the cumulative usage and the completed outcome.
#[test]
fn a_driven_session_resumes_for_each_line_and_reports_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let mol_dir = seed_molecule(tmp.path());
    let record = tmp.path().join("record");
    let dsh = fake_dsh(&tmp.path().join("bin"), &record);
    let brief = "- Work on it's \"brief\"\n--second line";

    let mut child = dsh_pane(&mol_dir, brief, &dsh)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut terminal = child.stdin.take().unwrap();
    terminal.write_all(b"\n   \ncontinue please\n").unwrap();
    drop(terminal);
    let out: Output = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(runs(&record), 2, "blank lines start no run");
    assert_eq!(task(&record, 1), brief, "the brief is the first task");
    assert_eq!(task(&record, 2), "continue please");
    let base = [
        "--profile",
        "headless",
        "--json",
        "--permission-mode",
        "danger-full-access",
    ];
    assert_eq!(argv(&record, 1), [&base[..], &["-"]].concat());
    assert_eq!(
        argv(&record, 2),
        [&base[..], &["--session-id", SESSION, "-"]].concat(),
        "the second run resumes the first run's Session"
    );

    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        shown.contains(&format!("dsh session {SESSION}\n")),
        "{shown}"
    );
    assert!(shown.contains("→ read src/lib.rs\n"), "{shown}");
    assert!(shown.contains("The function returns 42.\n"), "{shown}");
    assert!(
        shown.contains("── run completed · tokens in 140 cache 2000 out 40 reasoning -\n"),
        "{shown}"
    );
    assert!(
        !shown.contains("{\"type\""),
        "no raw event in the pane: {shown}"
    );
    assert!(
        !shown.contains("answer is in lib.rs"),
        "reasoning is not shown: {shown}"
    );
    assert_eq!(
        fs::read_to_string(mol_dir.join("dsh-exit.code")).unwrap(),
        "0\n"
    );
    let receipt = fs::read_to_string(mol_dir.join("dsh-stream.jsonl")).unwrap();
    assert_eq!(receipt.matches("{\"type\":\"session\"").count(), 2);
    assert_eq!(receipt.matches("{\"type\":\"final\"").count(), 2);

    let row = peek_row(tmp.path());
    let tokens = &row["usage"][0]["tokens"];
    assert_eq!(tokens["input_tokens"]["tokens"], 2 * 2140, "{row}");
    assert_eq!(tokens["cached_input_tokens"]["tokens"], 2 * 2000, "{row}");
    assert_eq!(tokens["output_tokens"]["tokens"], 2 * 40, "{row}");
    assert_eq!(
        tokens["reasoning_output_tokens"]["status"], "unavailable",
        "a count dsh never reported is unknown, not zero: {row}"
    );
    assert_eq!(
        row["dsh"],
        json!({"outcome": {"kind": "completed"}}),
        "{row}"
    );
    assert!(row.get("ghost").is_none(), "{row}");

    let pulse = cs_json(tmp.path(), &["pulse", "--json"]);
    let worker = &pulse["worker_usage"][0];
    assert_eq!(worker["worker_id"], WORKER, "{pulse}");
    assert_eq!(worker["dsh"], row["dsh"], "{pulse}");
    assert_eq!(worker["usage"], row["usage"][0], "{pulse}");
}

/// A quota refusal ends the session with dsh's status, keeps the counts of
/// the failed step unknown, and reaches peek as a typed refusal and ghost.
#[test]
fn a_quota_refusal_ends_the_pane_and_reaches_peek() {
    let tmp = tempfile::tempdir().unwrap();
    let mol_dir = seed_molecule(tmp.path());
    let record = tmp.path().join("record");
    let dsh = fake_dsh(&tmp.path().join("bin"), &record);

    // The terminal stays open: the failed run alone must end the session.
    let (done, outcome) = std::sync::mpsc::channel();
    let mut command = dsh_pane(&mol_dir, QUOTA_MARKER, &dsh);
    std::thread::spawn(move || {
        let _ = done.send(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .output(),
        );
    });
    let out = outcome
        .recv_timeout(Duration::from_secs(60))
        .expect("the pane ends when the run fails")
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(shown.contains("── turn 1 error: QUOTA\n"), "{shown}");
    assert!(shown.contains("dsh: QUOTA: fixture"), "{shown}");
    assert_eq!(runs(&record), 1);
    assert_eq!(
        fs::read_to_string(mol_dir.join("dsh-exit.code")).unwrap(),
        "1\n"
    );

    let row = peek_row(tmp.path());
    assert_eq!(row["ghost"], "quota_exhausted", "{row}");
    assert_eq!(
        row["dsh"],
        json!({"outcome": {"kind": "error", "code": "QUOTA"}, "refusal": "quota_exhausted"}),
        "{row}"
    );
    assert_eq!(
        row["usage"][0]["tokens"]["input_tokens"]["status"], "unavailable",
        "the refused step reported no usage: {row}"
    );
    let snapshot = Command::new(env!("CARGO_BIN_EXE_cs"))
        .current_dir(tmp.path())
        .env("NO_COLOR", "1")
        .args(["peek", "--snapshot"])
        .output()
        .unwrap();
    let snapshot = String::from_utf8_lossy(&snapshot.stdout);
    assert!(snapshot.contains("-/-/-/-"), "{snapshot}");
    assert!(snapshot.contains("error QUOTA"), "{snapshot}");
    assert!(snapshot.contains("quota-exhausted"), "{snapshot}");
}

/// The plain-text `cs peek --no-tui` stream shows the dsh line once.
#[test]
fn peek_follow_prints_the_dsh_line() {
    let tmp = tempfile::tempdir().unwrap();
    let mol_dir = seed_molecule(tmp.path());
    let record = tmp.path().join("record");
    let dsh = fake_dsh(&tmp.path().join("bin"), &record);
    let out = dsh_pane(&mol_dir, QUOTA_MARKER, &dsh)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let follow = Command::new(env!("CARGO_BIN_EXE_cs"))
        .current_dir(tmp.path())
        .env("NO_COLOR", "1")
        .args(["peek", "--no-tui", "--once", "--no-tmux"])
        .output()
        .unwrap();
    assert!(
        follow.status.success(),
        "{}",
        String::from_utf8_lossy(&follow.stderr)
    );
    let text = String::from_utf8_lossy(&follow.stdout).into_owned();
    let line = format!(
        "~ task-20261128-d244 dsh IN/CACHED/OUT/RSN -/-/-/-  API equiv. unavailable  \
         error QUOTA  quota-exhausted"
    );
    assert_eq!(text.matches(&line).count(), 1, "{text}");
}

// ---------------------------------------------------------------------------
// Whole path in an isolated tmux server
// ---------------------------------------------------------------------------

struct TmuxRig {
    root: tempfile::TempDir,
    sockets: tempfile::TempDir,
    bins: PathBuf,
}

const SOCKET: &str = "dshpane-0000";

impl TmuxRig {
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

    fn tmux(&self, args: &[&str]) -> String {
        let out = self
            .command("tmux")
            .args(["-L", SOCKET])
            .args(args)
            .output()
            .expect("tmux runs");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn nucleate(&self) -> String {
        let value: Value =
            serde_json::from_slice(&self.cs(&["--json", "nucleate", "witness"]).stdout).unwrap();
        value["id"].as_str().expect("molecule id").to_owned()
    }

    fn new() -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("note: tmux not installed; skipping the tmux dsh test");
            return None;
        }
        let root = tempfile::tempdir().unwrap();
        let sockets = tempfile::Builder::new()
            .prefix("csd-")
            .tempdir_in("/tmp")
            .unwrap();
        let bins = root.path().join("bin");
        let rig = Self {
            root,
            sockets,
            bins,
        };
        let config = rig.root.path().join(".cosmon");
        fs::create_dir_all(config.join("formulas")).unwrap();
        fs::write(
            config.join("config.toml"),
            format!("[project]\nproject_id='{SOCKET}'\n[harvest]\non_pane_died='mark'\n"),
        )
        .unwrap();
        fs::write(
            config.join("formulas/witness.formula.toml"),
            "formula='witness'\nversion=1\nid_prefix='witness'\ndescription='Fake dsh worker'\n\
             [[steps]]\nid='observe'\ntitle='Observe'\ndescription='Synthetic task input only'\n\
             acceptance='Pane driven'\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", ".cosmon"],
            vec!["commit", "-qm", "test: initialize isolated dsh rig"],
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
}

impl Drop for TmuxRig {
    fn drop(&mut self) {
        let _ = self
            .command("tmux")
            .args(["-L", SOCKET, "kill-server"])
            .output();
    }
}

/// #244 end to end: the launch command and model overlay reach dsh, the pane
/// is readable and stays open after the brief, `cs whisper` resumes the same
/// Session with the same flags, `cs peek` reads the usage, and ending the
/// input ends the pane with the last run's status.
#[test]
fn tackle_whisper_and_peek_a_dsh_worker_in_tmux() {
    let Some(rig) = TmuxRig::new() else { return };
    let record = rig.root.path().join("record");
    fake_dsh(&rig.bins, &record);
    let id = rig.nucleate();
    rig.cs(&[
        "tackle",
        &id,
        "--adapter",
        "dsh",
        "--model",
        "deepseek-official/deepseek-v4-flash",
        "--name",
        "dsh-worker",
    ]);
    let mol_dir = FileStore::new(rig.root.path().join(".cosmon/state"))
        .molecule_dir(&MoleculeId::new(&id).unwrap());

    assert!(wait_for(Duration::from_secs(60), || runs(&record) == 1));
    let patch = fs::canonicalize(&mol_dir)
        .unwrap()
        .join("dsh-model.patch.yml");
    let patch_word = patch.to_string_lossy().into_owned();
    let launch = [
        "--profile",
        "headless",
        "--patch",
        patch_word.as_str(),
        "--json",
        "--permission-mode",
        "danger-full-access",
    ];
    assert_eq!(argv(&record, 1), [&launch[..], &["-"]].concat());
    assert!(
        fs::read_to_string(&patch).unwrap().ends_with(
            "- id: agent-default-model\n  config:\n    provider: \"deepseek-official\"\n    \
             model: \"deepseek-v4-flash\"\n"
        ),
        "the model pin is the profile's default-model row"
    );
    assert!(
        task(&record, 1).contains(&id),
        "the brief is the first task"
    );

    let pane = || rig.tmux(&["capture-pane", "-p", "-J", "-S", "-200", "-t", "dsh-worker"]);
    assert!(
        wait_for(Duration::from_secs(60), || pane()
            .contains("── run completed")),
        "{}",
        pane()
    );
    let first = pane();
    assert!(first.contains(&format!("dsh session {SESSION}")), "{first}");
    assert!(first.contains("The function returns 42."), "{first}");
    assert!(
        !first.contains("{\"type\""),
        "the pane shows no raw event: {first}"
    );
    assert_eq!(
        rig.tmux(&["display", "-p", "-t", "dsh-worker", "#{pane_dead}"])
            .trim(),
        "0",
        "the pane stays open after the brief's run"
    );

    rig.cs(&["whisper", &id, "--message", "step two\nwith a second line"]);
    assert!(
        wait_for(Duration::from_secs(60), || runs(&record) >= 2),
        "the whisper starts a run: {}",
        pane()
    );
    assert_eq!(task(&record, 2), "step two\nwith a second line");
    assert_eq!(
        argv(&record, 2),
        [&launch[..], &["--session-id", SESSION, "-"]].concat(),
        "a whisper resumes the Session with the same flags"
    );
    assert!(wait_for(Duration::from_secs(60), || pane()
        .matches("── run completed")
        .count()
        == 2));
    assert_eq!(runs(&record), 2, "one whisper is one run");

    let doc: Value = serde_json::from_slice(&rig.cs(&["--json", "peek"]).stdout).unwrap();
    let row = doc["molecules"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == id.as_str()))
        .cloned()
        .unwrap_or_else(|| panic!("molecule in peek: {doc}"));
    assert_eq!(
        row["usage"][0]["tokens"]["input_tokens"]["tokens"],
        2 * 2140,
        "{row}"
    );
    assert_eq!(row["dsh"]["outcome"]["kind"], "completed", "{row}");
    assert_eq!(
        row["usage"].as_array().map(Vec::len),
        Some(1),
        "the live row and the receipt are one usage history, listed once: {row}"
    );

    rig.tmux(&["send-keys", "-t", "dsh-worker", "C-d"]);
    assert!(
        wait_for(Duration::from_secs(60), || {
            fs::read_to_string(mol_dir.join("dsh-exit.code")).is_ok_and(|c| c == "0\n")
        }),
        "ending the input ends the session with the last run's status"
    );
}

/// A dsh of another version is refused by `cs tackle` itself, before any
/// pane or dsh run, with both versions in the message, and the molecule can
/// be tackled again once the tested version is installed.
#[test]
fn tackle_refuses_an_untested_dsh_version() {
    let Some(rig) = TmuxRig::new() else { return };
    let record = rig.root.path().join("record");
    fake_dsh(&rig.bins, &record);
    fs::write(rig.bins.join("dsh.version"), "0.2.4\n").unwrap();
    let id = rig.nucleate();
    let out = rig.cs_output(&["tackle", &id, "--adapter", "dsh", "--name", "dsh-old"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("dsh reports version `0.2.4`"), "{stderr}");
    assert!(stderr.contains("0.2.3-alpha.3"), "{stderr}");
    assert_eq!(runs(&record), 0, "no dsh run started");
    let pane_exists = rig
        .command("tmux")
        .args(["-L", SOCKET, "has-session", "-t", "dsh-old"])
        .status()
        .unwrap()
        .success();
    assert!(!pane_exists, "no pane was created");

    // The refusal leaves the molecule re-tacklable: with the tested version
    // installed, a plain `cs tackle` (no --force) dispatches it.
    fs::remove_file(rig.bins.join("dsh.version")).unwrap();
    let retry = rig.cs_output(&["tackle", &id, "--adapter", "dsh", "--name", "dsh-old"]);
    assert!(
        retry.status.success(),
        "re-tackle after a version refusal: {}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert!(wait_for(Duration::from_secs(60), || runs(&record) == 1));
}

/// Launch-time refusals that name the adapter: a harness setting (dsh has no
/// per-session settings flag) and a model pin without a provider route.
#[test]
fn tackle_refuses_harness_settings_and_a_model_without_a_provider() {
    let Some(rig) = TmuxRig::new() else { return };
    let record = rig.root.path().join("record");
    fake_dsh(&rig.bins, &record);

    let id = rig.nucleate();
    let out = rig.cs_output(&[
        "tackle",
        &id,
        "--adapter",
        "dsh",
        "--harness",
        "effort=high",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("adapter 'dsh' has no harness-settings channel"),
        "{stderr}"
    );

    let id = rig.nucleate();
    let out = rig.cs_output(&[
        "tackle",
        &id,
        "--adapter",
        "dsh",
        "--model",
        "deepseek-v4-flash",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("dsh model `deepseek-v4-flash` is not `<provider>/<model>`"),
        "{stderr}"
    );
    assert_eq!(runs(&record), 0, "no dsh run started");
}

/// `[adapters.dsh]`: a non-empty `extra_args` replaces the default permission
/// words on every run, and a `base_url` is refused before any pane exists.
#[test]
fn adapters_dsh_config_replaces_permissions_and_refuses_a_gateway() {
    let Some(rig) = TmuxRig::new() else { return };
    let record = rig.root.path().join("record");
    fake_dsh(&rig.bins, &record);
    let config = rig.root.path().join(".cosmon/config.toml");
    let base = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!(
            "{base}[adapters.dsh]\nextra_args = [\"--permission-mode\", \"workspace-write\"]\n"
        ),
    )
    .unwrap();
    let id = rig.nucleate();
    rig.cs(&["tackle", &id, "--adapter", "dsh", "--name", "dsh-perm"]);
    assert!(wait_for(Duration::from_secs(60), || runs(&record) == 1));
    assert_eq!(
        argv(&record, 1),
        [
            "--profile",
            "headless",
            "--json",
            "--permission-mode",
            "workspace-write",
            "-"
        ]
    );

    fs::write(
        &config,
        format!(
            "{base}[adapters.dsh]\nbase_url = \"https://gateway.example\"\napi_key_env = \"K\"\n"
        ),
    )
    .unwrap();
    let id = rig.nucleate();
    let out = rig.cs_output(&["tackle", &id, "--adapter", "dsh", "--name", "dsh-gw"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[adapters.dsh].base_url is not supported"),
        "{stderr}"
    );
    assert_eq!(runs(&record), 1, "the refused dispatch started no dsh run");
}

// SPDX-License-Identifier: AGPL-3.0-only

//! `cs wait` returns when the worker of the awaited molecule is gone.
//!
//! A `Running` molecule whose worker session no longer exists is what
//! `cs status` calls a dead worker. `cs wait` used to poll such a molecule
//! until `--timeout`. These tests drive the built binary against fixtures
//! and assert the exit code, the human cause line and the typed JSON field.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use chrono::Utc;
use cosmon_core::agent::AgentRole;
use cosmon_core::clearance::Clearance;
use cosmon_core::id::{AgentId, FleetId, FormulaId, MoleculeId, WorkerId};
use cosmon_core::molecule::MoleculeStatus;
use cosmon_core::worker::WorkerStatus;
use cosmon_filestore::FileStore;
use cosmon_state::{Fleet, MoleculeData, StateStore, WorkerData};
use std::time::{Duration, Instant};

const MOL: &str = "task-20260101-dead";
const EXIT_WORKER_GONE: i32 = 95;
const EXIT_TIMEOUT: i32 = 124;
const WORKER: &str = "worker-whose-host-vanished";

fn running_molecule(id: &str, worker: &WorkerId) -> MoleculeData {
    MoleculeData {
        harvest_reason: None,
        id: MoleculeId::new(id).expect("valid fixture id"),
        fleet_id: FleetId::new("default").expect("valid fleet id"),
        formula_id: FormulaId::new("task-work").expect("valid formula id"),
        status: MoleculeStatus::Running,
        variables: HashMap::new(),
        assigned_worker: Some(worker.clone()),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        total_steps: 2,
        current_step: 1,
        completed_steps: Vec::new(),
        collapse_reason: None,
        collapse_cause: None,
        collapse_reason_kind: None,
        collapsed_step: None,
        links: Vec::new(),
        kind: None,
        class: cosmon_core::molecule_class::MoleculeClass::default(),
        typed_links: Vec::new(),
        protected_paths: Vec::new(),
        project_id: None,
        assigned_role: None,
        session_name: None,
        tags: std::collections::BTreeSet::new(),
        escalations: Vec::new(),
        freeze_on_last_step: false,
        expires_at: None,
        expiry_policy: None,
        originating_branch: None,
        base_branch: None,
        pending_step: None,
        merged_at: None,
        non_integration: None,
        prompt_seal: None,
        briefing_seals: Vec::new(),
        collapse_receipt: None,
        bootstrap_seals: Vec::new(),
        archived: false,
        last_progress_at: None,
        last_output_at: None,
        nudge_count: 0,
        last_nudged_at: None,
        propel_count: 0,
        last_propelled_at: None,
        process: None,
        energy_budget: None,
        stuck_at: None,
        tackled_by: None,
        tackled_at: None,
        adapter: None,
    }
}

/// Seed a `Running` molecule bound to a worker whose session cannot exist.
/// `tackled_ago` is how long ago `cs tackle` bound the worker.
fn seed(state_dir: &Path, tackled_ago: chrono::Duration) -> MoleculeId {
    let worker_id = WorkerId::new(WORKER).expect("valid worker id");
    let mut molecule = running_molecule(MOL, &worker_id);
    molecule.tackled_at = Some(Utc::now() - tackled_ago);
    let mut fleet = Fleet::default();
    fleet.workers.insert(
        worker_id.clone(),
        WorkerData::new(
            worker_id,
            AgentId::new("tackle").expect("valid agent id"),
            AgentRole::Implementation,
            Clearance::Write,
            WorkerStatus::Active,
        )
        .with_molecule(molecule.id.clone()),
    );
    let store = FileStore::new(state_dir);
    store.save_fleet(&fleet).expect("save fleet");
    store
        .save_molecule(&molecule.id, &molecule)
        .expect("save molecule");
    molecule.id
}

fn mol_dir(state_dir: &Path) -> std::path::PathBuf {
    FileStore::new(state_dir).molecule_dir(&MoleculeId::new(MOL).expect("id"))
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    took: Duration,
}

fn cs_wait(tmp: &Path, state_dir: &Path, json: bool, timeout: u64) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.current_dir(tmp)
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR");
    if json {
        cmd.arg("--json");
    }
    cmd.args(["--config", state_dir.to_str().expect("utf-8 state dir")]);
    cmd.args(["wait", MOL, "--poll-interval", "1", "--timeout"]);
    cmd.arg(timeout.to_string());
    let start = Instant::now();
    let out = cmd.output().expect("run cs wait");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        took: start.elapsed(),
    }
}

fn record_exit(state_dir: &Path, code: i32) {
    let log = cosmon_state::event_log::resolve_events_log_path(state_dir);
    cosmon_state::event_log::emit_one(
        &log,
        cosmon_core::event_v2::EventV2::WorkerExited {
            molecule_id: MoleculeId::new(MOL).expect("id"),
            exit_code: Some(code),
            reason: "pane_died".to_owned(),
        },
        None,
    )
    .expect("emit worker_exited");
}

/// Red before the change: the wait hangs until `--timeout` and exits 124.
#[test]
fn wait_returns_with_its_own_code_when_the_worker_is_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, chrono::Duration::minutes(10));
    record_exit(&state_dir, 3);

    let run = cs_wait(tmp.path(), &state_dir, false, 30);

    assert_eq!(run.code, Some(EXIT_WORKER_GONE), "stderr: {}", run.stderr);
    assert!(
        run.took < Duration::from_secs(10),
        "must not wait for the timeout, took {:?}",
        run.took
    );
    let text = format!("{}{}", run.stdout, run.stderr);
    assert!(text.contains(MOL), "names the molecule: {text}");
    assert!(text.contains("worker is gone"), "says so: {text}");
    assert!(text.contains("exit code 3"), "gives the exit code: {text}");
    assert!(text.contains("pane_died"), "gives the reason: {text}");
}

#[test]
fn the_cause_is_unknown_when_nothing_was_recorded() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, chrono::Duration::minutes(10));

    let run = cs_wait(tmp.path(), &state_dir, false, 30);

    assert_eq!(run.code, Some(EXIT_WORKER_GONE), "stderr: {}", run.stderr);
    let text = format!("{}{}", run.stdout, run.stderr);
    assert!(text.contains("exit code unknown"), "{text}");
    assert!(text.contains("reason unknown"), "{text}");
}

#[test]
fn the_exit_code_file_of_the_worker_is_used_when_no_event_exists() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, chrono::Duration::minutes(10));
    std::fs::write(mol_dir(&state_dir).join("agy-exit.code"), "3\n").expect("write code");

    let run = cs_wait(tmp.path(), &state_dir, false, 30);

    assert_eq!(run.code, Some(EXIT_WORKER_GONE), "stderr: {}", run.stderr);
    let text = format!("{}{}", run.stdout, run.stderr);
    assert!(text.contains("exit code 3"), "{text}");
}

#[test]
fn json_reports_the_awaited_workers_exit_despite_a_later_unrelated_exit() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, chrono::Duration::minutes(10));
    record_exit(&state_dir, 3);
    let log = cosmon_state::event_log::resolve_events_log_path(&state_dir);
    cosmon_state::event_log::emit_one(
        &log,
        cosmon_core::event_v2::EventV2::WorkerExited {
            molecule_id: MoleculeId::new("task-20260101-else").expect("other molecule id"),
            exit_code: Some(7),
            reason: "other_worker_failed".to_owned(),
        },
        None,
    )
    .expect("emit later unrelated worker_exited");

    let run = cs_wait(tmp.path(), &state_dir, true, 30);

    assert_eq!(run.code, Some(EXIT_WORKER_GONE), "stderr: {}", run.stderr);
    let line = format!("{}{}", run.stdout, run.stderr);
    let value: serde_json::Value = serde_json::from_str(line.trim()).expect("one JSON document");
    assert_eq!(value["error"], "worker_gone");
    assert_eq!(value["molecule"], MOL);
    assert_eq!(value["worker_gone"]["exit_code"], 3);
    assert_eq!(value["worker_gone"]["reason"], "pane_died");
}

#[test]
fn json_carries_a_typed_worker_gone_field_and_not_reached() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, chrono::Duration::minutes(10));
    record_exit(&state_dir, 3);

    let run = cs_wait(tmp.path(), &state_dir, true, 30);

    assert_eq!(run.code, Some(EXIT_WORKER_GONE), "stderr: {}", run.stderr);
    let line = format!("{}{}", run.stdout, run.stderr);
    let value: serde_json::Value = serde_json::from_str(line.trim()).expect("one JSON document");
    assert_eq!(value["molecule"], MOL);
    assert_eq!(value["worker_gone"]["exit_code"], 3);
    assert_eq!(value["worker_gone"]["reason"], "pane_died");
    assert!(
        value.get("reached").is_none(),
        "`reached` is not overloaded"
    );
}

/// A worker bound a moment ago has not had time to start: not dead.
#[test]
fn a_worker_inside_the_spawn_grace_is_not_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, chrono::Duration::seconds(0));

    let run = cs_wait(tmp.path(), &state_dir, false, 3);

    assert_eq!(run.code, Some(EXIT_TIMEOUT), "stderr: {}", run.stderr);
}

/// A freshly nucleated molecule has no worker yet.
#[test]
fn a_molecule_without_a_worker_is_not_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let worker_id = WorkerId::new(WORKER).expect("worker id");
    let mut molecule = running_molecule(MOL, &worker_id);
    molecule.status = MoleculeStatus::Pending;
    molecule.assigned_worker = None;
    let store = FileStore::new(&state_dir);
    store.save_fleet(&Fleet::default()).expect("save fleet");
    store
        .save_molecule(&molecule.id, &molecule)
        .expect("save molecule");

    let run = cs_wait(tmp.path(), &state_dir, false, 3);

    assert_eq!(run.code, Some(EXIT_TIMEOUT), "stderr: {}", run.stderr);
}

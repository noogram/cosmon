// SPDX-License-Identifier: AGPL-3.0-only

//! `cs wait` returns when the molecule ended in a status it was not asked for.
//!
//! Nothing leaves `completed` or `collapsed`, so a collapsed molecule under
//! `--for completed` can never satisfy the wait. `cs wait` used to poll it
//! until `--timeout` and exit 124, the code of a molecule still at work.
//! These tests drive the built binary against fixtures and assert the exit
//! code, the human line and the typed JSON document.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use chrono::Utc;
use cosmon_core::id::{FleetId, FormulaId, MoleculeId};
use cosmon_core::molecule::MoleculeStatus;
use cosmon_filestore::FileStore;
use cosmon_state::{Fleet, MoleculeData, StateStore};

const MOL: &str = "task-20260101-ende";
const REASON: &str = "the gate refused the patch";
const EXIT_OTHER_TERMINAL: i32 = 125;

fn molecule(status: MoleculeStatus, reason: Option<&str>) -> MoleculeData {
    MoleculeData {
        harvest_reason: None,
        id: MoleculeId::new(MOL).expect("valid fixture id"),
        fleet_id: FleetId::new("default").expect("valid fleet id"),
        formula_id: FormulaId::new("task-work").expect("valid formula id"),
        status,
        variables: HashMap::new(),
        assigned_worker: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        total_steps: 2,
        current_step: 1,
        completed_steps: Vec::new(),
        collapse_reason: reason.map(str::to_owned),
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

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    took: Duration,
}

/// Seed one molecule with `status` and `reason`, then run `cs wait` on it with
/// a 30 s budget. `target` is the value of `--for`; `None` leaves the default.
fn cs_wait(status: MoleculeStatus, reason: Option<&str>, target: Option<&str>, json: bool) -> Run {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    seed(&state_dir, &molecule(status, reason));

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.current_dir(tmp.path())
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR");
    if json {
        cmd.arg("--json");
    }
    cmd.args(["--config", state_dir.to_str().expect("utf-8 state dir")]);
    cmd.args(["wait", MOL, "--poll-interval", "1", "--timeout", "30"]);
    if let Some(target) = target {
        cmd.args(["--for", target]);
    }
    let start = Instant::now();
    let out = cmd.output().expect("run cs wait");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        took: start.elapsed(),
    }
}

fn seed(state_dir: &Path, molecule: &MoleculeData) {
    let store = FileStore::new(state_dir);
    store.save_fleet(&Fleet::default()).expect("save fleet");
    store
        .save_molecule(&molecule.id, molecule)
        .expect("save molecule");
}

fn assert_ended_elsewhere(run: &Run) {
    assert_eq!(
        run.code,
        Some(EXIT_OTHER_TERMINAL),
        "stderr: {}",
        run.stderr
    );
    assert!(
        run.took < Duration::from_secs(10),
        "must not wait for the timeout, took {:?}",
        run.took
    );
}

/// Red before the change: the wait hangs until `--timeout` and exits 124.
#[test]
fn waiting_for_completed_on_a_collapsed_molecule_ends_at_once_with_the_reason() {
    let run = cs_wait(
        MoleculeStatus::Collapsed,
        Some(REASON),
        Some("completed"),
        false,
    );

    assert_ended_elsewhere(&run);
    assert!(run.stderr.contains(MOL), "names it: {}", run.stderr);
    assert!(run.stderr.contains("collapsed"), "status: {}", run.stderr);
    assert!(run.stderr.contains(REASON), "reason: {}", run.stderr);
    assert!(
        run.stderr.contains("will not move again"),
        "says waiting is pointless: {}",
        run.stderr
    );
}

#[test]
fn json_is_one_typed_document_on_stderr_without_reached() {
    let run = cs_wait(
        MoleculeStatus::Collapsed,
        Some(REASON),
        Some("completed"),
        true,
    );

    assert_ended_elsewhere(&run);
    assert!(run.stdout.is_empty(), "stdout: {}", run.stdout);
    let value: serde_json::Value =
        serde_json::from_str(run.stderr.trim()).expect("one JSON document");
    assert_eq!(value["error"], "other_terminal");
    assert_eq!(value["molecule"], MOL);
    assert_eq!(value["last_status"], "collapsed");
    assert_eq!(value["reason"], REASON);
    assert!(value["elapsed_seconds"].is_number(), "{value}");
    assert!(value.get("reached").is_none(), "{value}");
}

/// The key stays present so a script can read it without testing for it.
#[test]
fn json_reason_is_null_when_none_was_recorded() {
    let run = cs_wait(MoleculeStatus::Collapsed, None, Some("completed"), true);

    assert_ended_elsewhere(&run);
    let value: serde_json::Value =
        serde_json::from_str(run.stderr.trim()).expect("one JSON document");
    assert_eq!(value.get("reason"), Some(&serde_json::Value::Null));
}

/// The rule is about terminal statuses, not about collapse.
#[test]
fn waiting_for_frozen_on_a_completed_molecule_ends_at_once() {
    let run = cs_wait(MoleculeStatus::Completed, None, Some("frozen"), false);

    assert_ended_elsewhere(&run);
    assert!(run.stderr.contains("completed"), "status: {}", run.stderr);
    assert!(
        !run.stderr.contains("reason"),
        "no reason was recorded: {}",
        run.stderr
    );
}

#[test]
fn a_collapsed_molecule_satisfies_the_default_targets_and_an_explicit_one() {
    for target in [None, Some("collapsed")] {
        let run = cs_wait(MoleculeStatus::Collapsed, Some(REASON), target, false);
        assert_eq!(run.code, Some(0), "--for {target:?}: {}", run.stderr);
    }
}

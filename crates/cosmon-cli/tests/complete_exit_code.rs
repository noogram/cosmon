// SPDX-License-Identifier: AGPL-3.0-only

//! A per-molecule failure must reach scripts after the whole batch is reported.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Output};

use chrono::Utc;
use cosmon_core::id::{FleetId, FormulaId, MoleculeId};
use cosmon_core::molecule::MoleculeStatus;
use cosmon_filestore::FileStore;
use cosmon_state::{Fleet, MoleculeData, StateStore};

fn molecule(id: &str, status: MoleculeStatus) -> MoleculeData {
    MoleculeData {
        harvest_reason: None,
        id: MoleculeId::new(id).expect("valid fixture id"),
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

const FIRST: &str = "task-20260101-aaaa";
const SECOND: &str = "task-20260101-bbbb";

fn seed(root: &Path, entries: &[(&str, MoleculeStatus)]) -> FileStore {
    let store = FileStore::new(root.join("state"));
    store.save_fleet(&Fleet::default()).expect("save fleet");
    for &(id, status) in entries {
        let data = molecule(id, status);
        store.save_molecule(&data.id, &data).expect("save molecule");
    }
    store
}

fn complete(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    for name in cosmon_core::pilot_env::names() {
        cmd.env_remove(name);
    }
    cmd.env_remove("COSMON_RUNTIME_ACTIVE")
        .env("NO_COLOR", "1")
        .env("COSMON_STATE_DIR", root.join("state"))
        .current_dir(root)
        .args(["complete", "--ignore-mindguard"])
        .args(args)
        .output()
        .expect("run cs complete")
}

fn status(store: &FileStore, id: &str) -> MoleculeStatus {
    let id = MoleculeId::new(id).expect("fixture id");
    store.load_molecule(&id).expect("reload molecule").status
}

#[test]
fn missing_molecule_fails_and_names_the_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    seed(tmp.path(), &[]);
    let out = complete(tmp.path(), &[FIRST]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&format!("error completing {FIRST}:")));
    assert!(stderr.ends_with(&format!(
        "cs: cs complete failed for 1 of 1 molecule(s): {FIRST}\n"
    )));
}

#[test]
fn collapsed_molecule_stays_collapsed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = seed(tmp.path(), &[(FIRST, MoleculeStatus::Collapsed)]);
    let out = complete(tmp.path(), &[FIRST]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(status(&store, FIRST), MoleculeStatus::Collapsed);
}

#[test]
fn json_batch_reports_both_rows_and_completes_the_second_molecule() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = seed(
        tmp.path(),
        &[
            (FIRST, MoleculeStatus::Collapsed),
            (SECOND, MoleculeStatus::Running),
        ],
    );
    let out = complete(tmp.path(), &["--json", "--batch", FIRST, SECOND]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(status(&store, SECOND), MoleculeStatus::Completed);
    let stdout = String::from_utf8(out.stdout).expect("stdout");
    let rows: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON row"))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["molecule"], FIRST);
    assert!(rows[0]["error"]
        .as_str()
        .expect("error")
        .contains("collapsed"));
    assert_eq!(rows[1]["molecule"], SECOND);
    assert_eq!(rows[1]["previous_status"], "running");
    assert_eq!(rows[1]["new_status"], "completed");
    assert_eq!(rows[1]["already_completed"], false);
    assert_eq!(rows[1]["reason"], "completed via cs complete");
    assert_eq!(rows[1]["branch"], format!("feat/{SECOND}"));
    assert!(rows[1]["worktree"].is_string());
    assert_eq!(rows[1]["harvest_command"], format!("cs done {SECOND}"));
    let stderr = String::from_utf8(out.stderr).expect("stderr");
    let last = stderr.lines().last().expect("summary");
    let summary: serde_json::Value = serde_json::from_str(last).expect("JSON error");
    assert_eq!(
        summary["error"],
        format!("cs complete failed for 1 of 2 molecule(s): {FIRST}")
    );
}

#[test]
fn log_failure_after_save_and_missing_id_are_reported_in_order() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = seed(tmp.path(), &[(SECOND, MoleculeStatus::Running)]);
    let id = MoleculeId::new(SECOND).expect("fixture id");
    std::fs::create_dir(store.molecule_dir(&id).join("log.md")).expect("block log write");
    let out = complete(tmp.path(), &["--batch", SECOND, FIRST]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(status(&store, SECOND), MoleculeStatus::Completed);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to write log.md"));
    assert!(stderr.ends_with(&format!(
        "cs: cs complete failed for 2 of 2 molecule(s): {SECOND}, {FIRST}\n"
    )));
}

#[test]
fn already_completed_succeeds_alone_and_with_a_running_molecule() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = seed(
        tmp.path(),
        &[
            (FIRST, MoleculeStatus::Completed),
            (SECOND, MoleculeStatus::Running),
        ],
    );
    let alone = complete(tmp.path(), &[FIRST]);
    assert_eq!(alone.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&alone.stdout).contains("already completed (no-op)"));
    let batch = complete(tmp.path(), &["--batch", FIRST, SECOND]);
    assert_eq!(batch.status.code(), Some(0));
    assert_eq!(status(&store, SECOND), MoleculeStatus::Completed);
}

// SPDX-License-Identifier: AGPL-3.0-only

//! `cs complete` — shortcut to mark molecules as completed.
//!
//! Skips the full evolve ceremony: no formula needed, no step-by-step
//! validation. Just transitions the molecule directly to `Completed`.
//! Supports single and batch completion.
//!
//! # Mindguard `surface_visual`
//!
//! Every `cs complete <MOL>` runs the [`crate::mindguard::surface_visual`]
//! gate first. If `<MOL>` touched the visual surface (HTML/CSS/JS/wiki/
//! lumen-web) without a sibling `verify-surface` molecule landing
//! GREEN inside `T_max`, the transition refuses with `MindguardRefused`
//! and prints the `cs nucleate verify-surface --var target=<MOL>`
//! remedy. The gate is fail-closed — see
//! [`crate::mindguard`] for the axiome janis that mandates this.

use std::fs;

use chrono::Utc;
use colored::Colorize;
use cosmon_core::event::{Envelope, Event};
use cosmon_core::event_v2::EventV2;
use cosmon_core::id::MoleculeId;
use cosmon_core::molecule::MoleculeStatus;
use cosmon_filestore::FileStore;
use cosmon_state::{event_log, StateStore};

use super::Context;
use crate::mindguard::{self, MindguardError};

/// Mark one or more molecules as completed.
#[derive(clap::Args)]
pub struct Args {
    /// Molecule ID to complete (single mode).
    #[arg(required_unless_present = "batch")]
    molecule: Option<String>,

    /// Complete multiple molecules at once.
    #[arg(long, num_args = 1..)]
    batch: Option<Vec<String>>,

    /// Reason for completion (recorded in the log).
    #[arg(long, default_value = "completed via cs complete")]
    reason: String,

    /// Path to the state store root (overrides walk-up discovery).
    #[arg(long)]
    ops_dir: Option<std::path::PathBuf>,

    /// Bypass mindguard *only when the gate machinery itself is
    /// unreachable*. Requires `--justification`. Lands a record in the
    /// append-only ledger at `~/.cosmon/audit/mindguard-overrides.jsonl`
    /// *before* the completion proceeds. NEVER use this to bypass a
    /// `MindguardRefused` — the remedy for that is to run
    /// `cs nucleate verify-surface --var target=<MOL>`.
    #[arg(long)]
    override_mindguard_down: bool,

    /// Justification for `--override-mindguard-down`. Required when the
    /// override flag is set. Recorded write-once in the audit ledger.
    #[arg(long)]
    justification: Option<String>,

    /// Skip the mindguard gate entirely (test/CI escape hatch). Hidden
    /// from `--help`. Used by integration tests that construct a
    /// `FileStore` in a non-git temp directory where the gate cannot
    /// run. Operator-facing flow must NEVER pass this — the override
    /// path with a justification is the only sanctioned bypass.
    #[arg(long, hide = true)]
    ignore_mindguard: bool,
}

/// Execute the `complete` command.
pub fn run(ctx: &Context, args: &Args) -> anyhow::Result<()> {
    let ids = collect_ids(args)?;
    let ops_dir = cosmon_filestore::resolve_state_dir(args.ops_dir.as_deref());
    let store = FileStore::new(&ops_dir);

    if args.override_mindguard_down && args.justification.is_none() {
        anyhow::bail!(
            "--override-mindguard-down requires --justification \"…\" (recorded write-once in \
             ~/.cosmon/audit/mindguard-overrides.jsonl)"
        );
    }

    // ADR-168 §D6 — authority guard, applied to every id before the first one
    // is completed. A batch is one gesture: refusing halfway would leave the
    // operator with a partially flown mission set and a refusal to read
    // afterwards, which is the compensation D6's third bullet rules out.
    for mol_id in &ids {
        super::guard::refuse_unleased_pilot_gesture(
            &ctx.state_dir(),
            mol_id,
            "cs complete",
            &super::guard::process_env,
        )?;
    }

    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut failed = Vec::new();

    for mol_id in &ids {
        if !args.ignore_mindguard {
            if let Err(e) = run_mindguard(&store, mol_id, args, ctx) {
                if ctx.json {
                    results.push(serde_json::json!({
                        "molecule": mol_id.as_str(),
                        "error": format!("{e}"),
                        "mindguard": match &e {
                            MindguardError::Refused(_) => "refused",
                            MindguardError::Unavailable(_) => "unavailable",
                        },
                    }));
                }
                failed.push(mol_id.as_str());
                continue;
            }
        }
        match complete_one(&store, &ops_dir, mol_id, &args.reason) {
            Ok(prev_status) => {
                let already = prev_status == MoleculeStatus::Completed;
                let completed = store.load_molecule(mol_id)?;
                let fleet = store.load_fleet().unwrap_or_default();
                let location = super::work_location::WorkLocation::from_state(
                    &completed,
                    &fleet,
                    &super::work_location::repo_root(ctx),
                );
                if ctx.json {
                    results.push(serde_json::json!({
                        "molecule": mol_id.as_str(),
                        "previous_status": prev_status.to_string(),
                        "new_status": "completed",
                        "already_completed": already,
                        "reason": args.reason,
                        "branch": location.branch,
                        "worktree": location.worktree,
                        "harvest_command": location.harvest_command,
                    }));
                } else if already {
                    println!(
                        "{} {} already completed (no-op)",
                        MoleculeStatus::Completed.emoji(),
                        mol_id
                    );
                    println!("  {}", location.render());
                } else {
                    println!(
                        "{} {} completed (was {})",
                        MoleculeStatus::Completed.emoji(),
                        mol_id,
                        prev_status
                    );
                    // issue #95 — a completed molecule is finished work
                    // sitting only on its branch until harvested. Say
                    // where it is and how to bring it back, every time,
                    // so stopping here is never silent.
                    println!(
                        "  {}\n  or record abandonment with `cs collapse {mol_id} --reason \"…\"`; \
                         that preserves the branch for audit.",
                        location.render()
                    );
                }
            }
            Err(e) => {
                failed.push(mol_id.as_str());
                if ctx.json {
                    results.push(serde_json::json!({
                        "molecule": mol_id.as_str(),
                        "error": format!("{e:#}"),
                    }));
                } else {
                    eprintln!("  error completing {mol_id}: {e:#}");
                }
            }
        }
    }

    if ctx.json {
        for r in &results {
            println!("{}", serde_json::to_string(r).unwrap_or_default());
        }
    }

    batch_outcome(&failed, ids.len())
}

/// Turn the failed ids into the exit status, once every result is printed.
fn batch_outcome(failed: &[&str], total: usize) -> anyhow::Result<()> {
    if failed.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "cs complete failed for {} of {total} molecule(s): {}",
        failed.len(),
        failed.join(", ")
    );
}

/// Collect molecule IDs from single or batch mode.
fn collect_ids(args: &Args) -> anyhow::Result<Vec<MoleculeId>> {
    let raw: Vec<&str> = if let Some(ref batch) = args.batch {
        batch.iter().map(String::as_str).collect()
    } else if let Some(ref single) = args.molecule {
        vec![single.as_str()]
    } else {
        anyhow::bail!("provide a molecule ID or use --batch");
    };

    raw.into_iter()
        .map(|s| MoleculeId::new(s).map_err(|e| anyhow::anyhow!("{e}")))
        .collect()
}

/// Complete a single molecule, returning the previous status on success.
///
/// Idempotent on `Completed`: if the molecule is already completed, this
/// returns `Ok(Completed)` without rewriting state. This matters because
/// the final `cs evolve` on the last formula step auto-completes the
/// molecule, so a subsequent `cs complete` (as emitted by the propulsion
/// prompt's terminal protocol) would otherwise fail spuriously.
///
/// Still errors on `Collapsed`: that is a deliberate terminal state and
/// overriding it to `Completed` would lose the collapse reason.
///
/// Exposed as `pub(crate)` for lifecycle callers that explicitly complete a
/// molecule. Owned agent loops instead pass through formula-bound worker
/// acceptance, which advances one current step and reaches this terminal state
/// only when that accepted step is the formula tail.
pub(crate) fn complete_one(
    store: &FileStore,
    ops_dir: &std::path::Path,
    mol_id: &MoleculeId,
    reason: &str,
) -> anyhow::Result<MoleculeStatus> {
    // Hold the fleet lock for the load → check → save cycle (ADR-131
    // Decision 2: RAII guard — `_g` releases the flock at end of block).
    let prev_status = 'lock: {
        let _g = store.lock_fleet()?;
        let mol_data = store.load_molecule(mol_id)?;
        let prev_status = mol_data.status;

        if prev_status == MoleculeStatus::Completed {
            // Idempotent on the status. It still re-records the branch head:
            // a repeat `cs complete` is how a correction made after the first
            // one (a whisper, issue #266) is declared finished, and what puts
            // the molecule back in the harvest queue.
            crate::energy_probe::capture_realized_at_completion(ops_dir, mol_id);
            super::harvest_queue::record_completion_head(ops_dir, mol_id);
            break 'lock prev_status;
        }
        if prev_status == MoleculeStatus::Collapsed {
            anyhow::bail!("molecule {mol_id} is collapsed — cannot complete a collapsed molecule");
        }

        // Flush the worker's realized model before Completed becomes visible
        // to an immediate `cs done` in another process. The observer is
        // best-effort: missing session evidence never blocks completion.
        crate::energy_probe::capture_realized_at_completion(ops_dir, mol_id);
        // Record the head this completion vouches for before `Completed` is
        // visible, so no harvester reads the status without it (issue #266).
        super::harvest_queue::record_completion_head(ops_dir, mol_id);

        // Transition to Completed.
        //
        // Set `current_step = total_steps` so observers report the molecule as
        // fully advanced (e.g. "2/2"). Without this, a completed molecule would
        // still display its pre-completion step index, contradicting its status.
        let mut updated = mol_data;
        updated.status = MoleculeStatus::Completed;
        updated.current_step = updated.total_steps;
        updated.updated_at = Utc::now();
        store.save_molecule(&updated.id.clone(), &updated)?;

        prev_status
    };

    // Append to log.md.
    let mol_dir = store.molecule_dir(mol_id);
    let log_path = mol_dir.join("log.md");
    let timestamp = Utc::now().format("%Y-%m-%d %H:%M UTC");
    let log_entry = format!("\n## {timestamp} — Completed\n\n{reason}\n");
    let existing_log = fs::read_to_string(&log_path).unwrap_or_default();
    let new_log = if existing_log.is_empty() {
        format!("# Evolution Log\n{log_entry}")
    } else {
        format!("{existing_log}{log_entry}")
    };
    fs::write(&log_path, new_log).map_err(|e| anyhow::anyhow!("failed to write log.md: {e}"))?;

    // Update briefing.md to reflect completion.
    let briefing_path = mol_dir.join("briefing.md");
    fs::write(
        &briefing_path,
        "# Molecule Briefing\n\n**Status:** COMPLETED\n\nCompleted via `cs complete`.\n",
    )
    .map_err(|e| anyhow::anyhow!("failed to write briefing.md: {e}"))?;

    // Committee-posture survival across the LAST rewrite of the briefing.
    //
    // The terse COMPLETED text above replaces whatever the briefing carried,
    // including a committee seat's pointer at its durable `committee-posture.md`
    // — and `cs complete` is the verb every seat ends with. Without this call
    // the persona witness (2) `BriefingNotInjected` would be satisfiable only
    // *while a seat runs* and false at the moment any auditor, release gate or
    // `cs reconcile --check` reads the record, which is the only moment such a
    // record is ever read. Measured on committee-20260728-2d37's two seats:
    // green after `cs tackle`, `grep -c committee-posture.md briefing.md == 0`
    // after `cs complete`, both seats.
    //
    // `cs tackle` and `cs evolve` call the same function at their own briefing
    // writes; this is its third and terminal call site. It is a no-op for every
    // molecule that is not a seat (no durable file → nothing to point at), which
    // is what makes a third call site safe.
    super::evolve::deliver_committee_posture_reference(&mol_dir, &briefing_path)?;

    // Seal proof-of-work manifest: capture artifact hashes so `cs verify`
    // can later detect tampering. Best-effort — a manifest write failure
    // does not abort the completion (the molecule is already transitioned).
    {
        let mol_data = store.load_molecule(mol_id).ok();
        let formula_id = mol_data
            .as_ref()
            .map(|m| m.formula_id.as_str().to_owned())
            .unwrap_or_default();
        let _ = crate::pow::seal(&mol_dir, mol_id.as_str(), &formula_id);
    }

    // Emit legacy events.
    let events_path = ops_dir.join("events.jsonl");
    let _ = cosmon_filestore::event::append(
        &events_path,
        &Envelope::now(Event::MoleculeTransitioned {
            molecule_id: mol_id.clone(),
            from: prev_status,
            to: MoleculeStatus::Completed,
        }),
    );
    let _ = cosmon_filestore::event::append(
        &events_path,
        &Envelope::now(Event::MoleculeCompleted {
            molecule_id: mol_id.clone(),
            reason: reason.to_owned(),
        }),
    );

    // Emit EventV2 records.
    let status_seq = event_log::emit_one(
        &events_path,
        EventV2::MoleculeStatusChanged {
            molecule_id: mol_id.clone(),
            from: prev_status.to_string(),
            to: "completed".to_owned(),
        },
        None,
    )
    .ok();
    let _ = event_log::emit_one(
        &events_path,
        EventV2::MoleculeCompleted {
            molecule_id: mol_id.clone(),
            duration_ms: None,
            reason: reason.to_owned(),
            summary: Some(reason.to_owned()),
        },
        status_seq,
    );

    Ok(prev_status)
}

/// Run the mindguard `surface_visual` gate for one molecule.
///
/// On [`MindguardError::Refused`] — prints the red remedy and returns
/// the error so the caller skips `complete_one`.
///
/// On [`MindguardError::Unavailable`] — if `--override-mindguard-down`
/// is set with a valid justification, lands a record in the ledger and
/// returns `Ok(())`. Otherwise prints the red error and returns it.
///
/// The fail-closed discipline is non-negotiable. A mindguard that
/// passes by default when it is down is a mindguard that agents learn
/// to make fall (janis §3d).
fn run_mindguard(
    store: &FileStore,
    mol_id: &MoleculeId,
    args: &Args,
    ctx: &Context,
) -> Result<(), MindguardError> {
    match mindguard::surface_visual::gate(store, mol_id) {
        Ok(()) => Ok(()),
        Err(MindguardError::Refused(msg)) => {
            if !ctx.json {
                eprintln!(
                    "{} {}",
                    "✘ mindguard surface_visual refused".red().bold(),
                    mol_id
                );
                eprintln!("  {msg}");
                eprintln!(
                    "  {}: this is NOT an override case — the gate fired \
                     intentionally. Land the missing verify-surface evidence.",
                    "note".yellow()
                );
            }
            Err(MindguardError::Refused(msg))
        }
        Err(MindguardError::Unavailable(msg)) => {
            if args.override_mindguard_down {
                // Caller already validated justification is_some.
                let justification = args
                    .justification
                    .as_deref()
                    .unwrap_or("(no justification recorded — bug)");
                match mindguard::ledger::append("surface_visual", mol_id, justification, &msg) {
                    Ok(_rec) => {
                        if !ctx.json {
                            eprintln!(
                                "{} {} (mindguard down: {msg})",
                                "⚠ mindguard override recorded".yellow().bold(),
                                mol_id
                            );
                        }
                        Ok(())
                    }
                    Err(e) => {
                        // Ledger write failed — refuse the override.
                        // A ledger we can write around silently is a
                        // ledger we cannot trust to audit later.
                        if !ctx.json {
                            eprintln!(
                                "{} {}: ledger write failed: {e}",
                                "✘ mindguard override refused".red().bold(),
                                mol_id
                            );
                        }
                        Err(MindguardError::Unavailable(format!(
                            "{msg}; AND ledger write failed: {e}"
                        )))
                    }
                }
            } else {
                if !ctx.json {
                    eprintln!(
                        "{} {}: {msg}",
                        "✘ mindguard unavailable".red().bold(),
                        mol_id
                    );
                    eprintln!(
                        "  remedy: cs complete --override-mindguard-down \
                         --justification \"…\" {mol_id}"
                    );
                }
                Err(MindguardError::Unavailable(msg))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmon_core::id::{FleetId, FormulaId};
    use cosmon_state::MoleculeData;
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn make_store() -> (TempDir, FileStore) {
        let tmp = TempDir::new().unwrap();
        let store = FileStore::new(tmp.path());
        store.save_fleet(&cosmon_state::Fleet::default()).unwrap();
        (tmp, store)
    }

    fn sample_mol(id: &str, status: MoleculeStatus) -> MoleculeData {
        MoleculeData {
            harvest_reason: None,
            id: MoleculeId::new(id).unwrap(),
            fleet_id: FleetId::new("default").unwrap(),
            formula_id: FormulaId::new("task-work").unwrap(),
            status,
            variables: HashMap::new(),
            assigned_worker: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            total_steps: 2,
            current_step: 0,
            completed_steps: Vec::new(),
            collapse_reason: None,
            collapse_cause: None,
            collapse_reason_kind: None,
            collapsed_step: None,
            links: Vec::new(),
            kind: None,
            class: cosmon_core::molecule_class::MoleculeClass::default(),
            typed_links: Vec::new(),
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
            protected_paths: Vec::new(),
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

    #[test]
    fn test_complete_sets_current_step_to_total() {
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-0001", MoleculeStatus::Running);
        store.save_molecule(&mol.id, &mol).unwrap();

        let result = complete_one(&store, tmp.path(), &mol.id, "test").unwrap();
        assert_eq!(result, MoleculeStatus::Running);

        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert_eq!(reloaded.status, MoleculeStatus::Completed);
        assert_eq!(reloaded.current_step, reloaded.total_steps);
        assert_eq!(reloaded.current_step, 2);
    }

    #[test]
    fn test_complete_is_idempotent_on_completed() {
        let (tmp, store) = make_store();
        let mut mol = sample_mol("task-20260409-0002", MoleculeStatus::Completed);
        mol.current_step = mol.total_steps;
        store.save_molecule(&mol.id, &mol).unwrap();
        let original_updated_at = mol.updated_at;

        // Second call should succeed silently, returning Completed as prev_status.
        let result = complete_one(&store, tmp.path(), &mol.id, "retry").unwrap();
        assert_eq!(result, MoleculeStatus::Completed);

        // Verify state was NOT rewritten (updated_at unchanged).
        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert_eq!(reloaded.updated_at, original_updated_at);
    }

    #[test]
    fn test_complete_rejects_collapsed() {
        let (tmp, store) = make_store();
        let mut mol = sample_mol("task-20260409-0003", MoleculeStatus::Collapsed);
        mol.collapse_reason = Some("test collapse".to_owned());
        store.save_molecule(&mol.id, &mol).unwrap();

        let err = complete_one(&store, tmp.path(), &mol.id, "nope").unwrap_err();
        assert!(err.to_string().contains("collapsed"));
    }

    #[test]
    fn test_complete_from_pending() {
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-0004", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        complete_one(&store, tmp.path(), &mol.id, "skip").unwrap();
        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert_eq!(reloaded.status, MoleculeStatus::Completed);
        assert_eq!(reloaded.current_step, reloaded.total_steps);
    }
}

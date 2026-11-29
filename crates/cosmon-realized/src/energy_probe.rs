// SPDX-License-Identifier: AGPL-3.0-only

//! Shared energy probing for active workers.
//!
//! The probe is **adapter-aware**: the adapter that actually ran a worker's
//! molecule (last `AdapterSelected` on `events.jsonl`) selects the resolution
//! chain.
//!
//! Claude chain: worker → tmux pane PID → `~/.claude/sessions/{pid}.json`
//! → `sessionId` + `cwd` → `~/.claude/projects/{encoded-cwd}/{sessionId}.jsonl`
//! → parse with `claudion` → aggregate tokens and cost.
//!
//! Codex chain: worker → tmux pane cwd (`#{pane_current_path}`, with the
//! fleet-recorded worktree as post-mortem fallback) →
//! molecule-owned work-hook home first, then the ambient session home →
//! `resolve_codex_session_by_cwd` (the `session_meta.payload.cwd` join)
//! → [`cosmon_core::codex_energy`] token parser + price manifest →
//! [`crate::energy_probe::WorkerEnergy`]. Cumulative deltas are priced against their exact realized
//! models. A `ChatGPT` allowance and API-equivalent USD remain independent;
//! an unpriced segment keeps its real counters and explicit partial coverage.
//!
//! Used by `cs ensemble` and `cs peek` to display the real energy spent by
//! every active worker, whichever subprocess adapter hosts it.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use cosmon_core::codex_energy::{codex_energy_from_session, CodexSubscriptionUsage};
use cosmon_core::energy::TokenCount;
use cosmon_core::event_v2::{EventV2, ModelEvidenceGeneration};
use cosmon_core::id::{MoleculeId, WorkerId};
use cosmon_core::model_realization::{
    realized_efforts_from_codex_session, realized_models_from_codex_session,
    ModelEvidenceAccumulator, ModelEvidenceAssessment, ModelEvidenceCoverage, ModelEvidenceGrammar,
    ModelEvidenceInputLoss, ModelEvidenceReason, ModelObservationSource,
};
use cosmon_core::plan_observation::{PlanObservationStore, PlanSource};
use cosmon_core::price_manifest::{bundled_price_manifest, value_model_segments};
use cosmon_core::usage::{
    ApiEquivalent, Availability, ModelUsageSegment, NonNegativeFinite, ObservationProvenance,
    ObservationScope, PlanApplicability, PlanUsage, PricingBasis, PricingCoverage,
    TokenCount as UsageTokenCount, TokenUsage, UnavailableReason, UsageHistory, UsageObservationId,
    UsageRecord, UsageSubject, CURRENT_USAGE_SCHEMA_VERSION,
};
use cosmon_observability::agy::{parse_agy_receipt, AgyReceipt, AgyTokenCounts};
use cosmon_observability::dsh::{parse_dsh_receipt, DshReceipt, DshStatus};
use cosmon_observability::opencode::{OpencodeReading, OpencodeStatus};
use cosmon_state::events::worker_spawn::ModelAssessmentSnapshot;
use cosmon_state::plan_observation::FilePlanObservationStore;
use sha2::{Digest as _, Sha256};

// The CLI's binary unit tests include this module by path.
#[path = "opencode.rs"]
mod opencode;

/// Per-worker aggregated energy values.
#[derive(Clone, Debug, Default)]
pub struct WorkerEnergy {
    /// Total input tokens, including the cached subset.
    pub input: TokenCount,
    /// Cached-input subset of [`Self::input`].
    pub cached_input: TokenCount,
    /// Total output tokens, including the reasoning subset.
    pub output: TokenCount,
    /// Reasoning-output subset of [`Self::output`].
    pub reasoning_output: TokenCount,
    /// Backward-compatible projection of API-equivalent USD cost.
    pub cost: cosmon_observability::EnergyCost,
    /// Versioned API-equivalent valuation with explicit coverage.
    pub api_equivalent: Option<ApiEquivalent>,
    /// Plan allowance remains independent from API-equivalent USD.
    pub subscription: Option<CodexSubscriptionUsage>,
    /// Authoritative record consumed by every new projection and durable
    /// producer. The legacy fields remain populated for compatibility.
    pub usage: Option<UsageRecord>,
    /// Raw Antigravity counters and quota information for the display.
    pub agy_receipt: Option<AgyReceipt>,
    /// Native `OpenCode` model and terminal refusal, when this is an `OpenCode` worker.
    pub opencode: Option<OpencodeStatus>,
    /// Final status and provider refusal of a `dsh` worker, read from its receipt.
    pub dsh: Option<DshStatus>,
    /// Model context-window capacity, when the adapter reports it.
    pub context_window: Option<u64>,
    /// Input tokens in the last reported turn, including cached input.
    pub latest_turn_input_tokens: Option<u64>,
}

#[cfg(test)]
mod model_evidence_capture_tests {
    use super::*;
    use cosmon_core::model_realization::{LatestModelEvidence, ModelEvidenceReason};
    use std::io::Write as _;

    fn tail(path: &Path) -> SessionLogTail {
        SessionLogTail::new(path.to_path_buf(), "claude", None)
    }

    #[test]
    fn empty_and_model_less_captures_publish_assessable_states() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "").unwrap();
        let mut capture = tail(&path);
        assert_eq!(
            capture.read_new(false).coverage,
            ModelEvidenceCoverage::NoResponseEvidence
        );
        std::fs::write(&path, "{\"type\":\"assistant\",\"message\":{}}\n").unwrap();
        let result = capture.read_new(false);
        assert!(matches!(
            result.coverage,
            ModelEvidenceCoverage::Degraded(_)
        ));
        assert_eq!(result.latest, LatestModelEvidence::ModelMissing);
        assert!(result.trajectory.is_empty());
    }

    #[test]
    fn later_gap_survives_rebuild_and_read_failure_qualifies_old_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        let first = b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-a\"}}\n";
        std::fs::write(&path, first).unwrap();
        let mut capture = tail(&path);
        let healthy = capture.read_new(false);
        assert_eq!(healthy.coverage, ModelEvidenceCoverage::CompleteRecords);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"type\":\"assistant\",\"message\":{}}\n")
            .unwrap();
        let degraded = capture.read_new(false);
        assert!(matches!(
            degraded.coverage,
            ModelEvidenceCoverage::Degraded(_)
        ));
        assert_eq!(degraded.trajectory, healthy.trajectory);
        let mut rebuilt = SessionLogTail::new(
            path.clone(),
            "claude",
            Some((capture.generation, degraded.clone())),
        );
        assert_eq!(rebuilt.read_new(false).coverage, degraded.coverage);

        std::fs::rename(&path, dir.path().join("parked")).unwrap();
        let unreadable = capture.read_new(false);
        assert!(
            matches!(unreadable.coverage, ModelEvidenceCoverage::Degraded(ref reasons)
            if reasons.contains(&ModelEvidenceReason::ReadFailure))
        );
        assert_eq!(unreadable.trajectory, healthy.trajectory);
    }

    #[test]
    fn final_torn_record_and_replaced_source_remain_degraded() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-a\"}}\n",
        )
        .unwrap();
        let mut capture = tail(&path);
        capture.read_new(false);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"type\":\"assistant\"")
            .unwrap();
        assert!(
            matches!(capture.read_new(true).coverage, ModelEvidenceCoverage::Degraded(ref reasons)
            if reasons.contains(&ModelEvidenceReason::UnassessedTail))
        );
        let replacement = dir.path().join("replacement");
        std::fs::write(
            &replacement,
            b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-b\"}}\n",
        )
        .unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(
            matches!(capture.read_new(false).coverage, ModelEvidenceCoverage::Degraded(ref reasons)
            if reasons.contains(&ModelEvidenceReason::ContinuityLost))
        );
    }

    #[test]
    fn read_failure_qualifies_a_previously_complete_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-a\"}}\n",
        )
        .unwrap();
        let mut capture = tail(&path);
        let first = capture.read_new(false);
        assert_eq!(first.coverage, ModelEvidenceCoverage::CompleteRecords);
        std::fs::rename(&path, dir.path().join("parked")).unwrap();
        let failed = capture.read_new(false);
        assert_eq!(failed.trajectory, first.trajectory);
        assert!(
            matches!(failed.coverage, ModelEvidenceCoverage::Degraded(ref reasons)
            if reasons.contains(&ModelEvidenceReason::ReadFailure))
        );
        std::fs::rename(dir.path().join("parked"), &path).unwrap();
        let recovered = capture.read_new(false);
        assert_eq!(recovered.coverage, ModelEvidenceCoverage::CompleteRecords);
        assert!(capture.generation.0 > 0);
    }

    #[test]
    fn same_path_rewrite_is_a_continuity_finding() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-a\"}}\n",
        )
        .unwrap();
        let mut capture = tail(&path);
        capture.read_new(false);
        let generation = capture.generation;
        std::fs::write(
            &path,
            b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-b\"}}\n",
        )
        .unwrap();
        let rewritten = capture.read_new(false);
        assert!(capture.generation.0 > generation.0);
        assert!(
            matches!(rewritten.coverage, ModelEvidenceCoverage::Degraded(ref reasons)
            if reasons.contains(&ModelEvidenceReason::ContinuityLost))
        );
    }

    #[test]
    fn oversize_record_is_reported_and_following_model_is_kept() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&vec![b'x'; SESSION_READ_CHUNK * 4 + 1])
            .unwrap();
        drop(file);
        let mut capture = tail(&path);
        let result = capture.read_new(false);
        assert!(capture.skipping_oversize);
        assert!(matches!(
            result.coverage,
            ModelEvidenceCoverage::Degraded(_)
        ));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"x\n{\"type\":\"assistant\",\"message\":{\"model\":\"model-a\"}}\n")
            .unwrap();
        let result = capture.read_new(false);
        assert_eq!(result.trajectory.len(), 1);
        assert!(
            matches!(result.coverage, ModelEvidenceCoverage::Degraded(ref reasons)
            if reasons.contains(&ModelEvidenceReason::OversizeRecord)
                && !reasons.contains(&ModelEvidenceReason::MalformedRecord))
        );
    }

    #[test]
    fn worker_change_rebuilds_capture_under_new_scope() {
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let project = root
            .path()
            .join(sanitize_path(&cwd.path().to_string_lossy()));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("session.jsonl"),
            b"{\"type\":\"assistant\",\"message\":{\"model\":\"model-a\"}}\n",
        )
        .unwrap();
        let mol = MoleculeId::new("task-20260930-5571").unwrap();
        test_support::seed_dispatch(state.path(), &mol, "claude", "worker-1");
        let mut capture = RealizedCapture::new(state.path(), &mol, cwd.path(), Some(root.path()));
        capture.tick();
        test_support::seed_dispatch(state.path(), &mol, "claude", "worker-2");
        capture.tick();
        let log = cosmon_state::event_log::resolve_events_log_path(state.path());
        let receipts: Vec<_> = cosmon_state::event_log::read_all(&log)
            .unwrap()
            .into_iter()
            .filter_map(|env| match env.event {
                EventV2::ModelEvidenceAssessed { worker_id, .. } => Some(worker_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            receipts,
            [
                WorkerId::new("worker-1").unwrap(),
                WorkerId::new("worker-2").unwrap()
            ]
        );
    }
}

impl WorkerEnergy {
    /// Return the four non-overlapping display counters.
    #[must_use]
    pub fn token_tuple(&self) -> (u64, u64, u64, u64) {
        (
            self.input.get(),
            self.cached_input.get(),
            self.output.get(),
            self.reasoning_output.get(),
        )
    }
}

/// Discover all fleet-scoped tmux backends by scanning deployed fleet specs.
///
/// Returns backends for each fleet's socket plus a fallback for `project_socket`.
#[must_use]
pub fn discover_fleet_backends(
    state_dir: &std::path::Path,
    project_socket: &str,
) -> Vec<cosmon_transport::TmuxBackend> {
    let mut backends = Vec::new();
    let fleets_dir = state_dir.join("fleets");
    if let Ok(entries) = std::fs::read_dir(&fleets_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    if let Ok(spec) = serde_json::from_str::<serde_json::Value>(&content) {
                        if let Some(name) = spec["name"].as_str() {
                            backends.push(cosmon_transport::TmuxBackend::new(name));
                        }
                    }
                }
            }
        }
    }
    backends.push(cosmon_transport::TmuxBackend::new(project_socket));
    backends
}

/// Load energy for every worker in `fleet`, probing every tmux socket in
/// `backends`. `state_dir` locates `events.jsonl`, whose last
/// `AdapterSelected` per molecule routes each worker to the right
/// receipt or session-log parser.
#[must_use]
pub fn load_worker_energy(
    state_dir: &Path,
    backends: &[cosmon_transport::TmuxBackend],
    fleet: &cosmon_state::Fleet,
) -> HashMap<WorkerId, WorkerEnergy> {
    // Fold the global journal **once** into a `mol_id -> last adapter` map,
    // then read the per-worker adapter from that map. The previous shape
    // called `last_adapter_for` inside the loop, and each call re-read and
    // re-parsed the entire `events.jsonl` — so a fleet with `W` workers
    // folded the whole journal `W` times, an `O(W × J)` blowup that
    // dominated `cs peek` on aged galaxies (a 94-worker / 80k-line journal
    // fleet spent ~6 s here alone, folding 7.6M envelopes to answer a
    // question one fold of 80k answers). See
    // `docs/design/peek-fold-cost.md`.
    let adapters = fold_last_adapters(state_dir);
    load_worker_energy_with_adapters(state_dir, backends, fleet, &adapters)
}

/// [`load_worker_energy`] with the `mol_id -> last adapter` map supplied by
/// the caller — the refresh-loop form. `cs peek` keeps that map current from
/// an incremental [`JournalFold`] instead of re-parsing `events.jsonl` on
/// every refresh (issue #116).
#[must_use]
pub fn load_worker_energy_with_adapters<S: std::hash::BuildHasher>(
    state_dir: &Path,
    backends: &[cosmon_transport::TmuxBackend],
    fleet: &cosmon_state::Fleet,
    adapters: &HashMap<MoleculeId, String, S>,
) -> HashMap<WorkerId, WorkerEnergy> {
    let mut map: HashMap<WorkerId, WorkerEnergy> = HashMap::new();

    // Resolve every live Codex cwd first, then join all of them to the
    // session history in one newest-first pass. Rebuilding and sorting the
    // complete ~/.codex session inventory once per Codex worker made a peek
    // refresh O(W × H), even after rollout bodies stopped being read.
    let codex_workers: HashMap<WorkerId, (PathBuf, MoleculeId)> = fleet
        .workers
        .iter()
        .filter(|(_, data)| {
            data.current_molecule
                .as_ref()
                .and_then(|molecule| adapters.get(molecule))
                .is_some_and(|adapter| adapter == "codex")
        })
        .filter_map(|(worker_id, data)| {
            resolve_tmux_pane_cwd(backends, worker_id)
                .or_else(|| resolve_recorded_worker_cwd(state_dir, worker_id))
                .zip(data.current_molecule.clone())
                .map(|(cwd, molecule)| (worker_id.clone(), (cwd, molecule)))
        })
        .collect();
    let codex_targets: HashSet<String> = codex_workers
        .values()
        .map(|(cwd, _)| cwd.to_string_lossy().into_owned())
        .collect();
    let mut codex_sessions = HashMap::new();
    for (cwd, molecule) in codex_workers.values() {
        let Some(root) = codex_work_hook_sessions_dir(state_dir, molecule) else {
            continue;
        };
        if let Some(session) = resolve_codex_session_by_cwd_under(&root, cwd) {
            codex_sessions.insert(cwd.to_string_lossy().into_owned(), session);
        }
    }
    let unresolved = codex_targets
        .into_iter()
        .filter(|cwd| !codex_sessions.contains_key(cwd))
        .collect();
    codex_sessions.extend(resolve_codex_sessions_by_cwd_under(
        &codex_sessions_dir(),
        &unresolved,
    ));

    for (worker_id, data) in &fleet.workers {
        let adapter = data
            .current_molecule
            .as_ref()
            .and_then(|m| adapters.get(m))
            .map(String::as_str);
        let energy = if adapter == Some("codex") {
            codex_workers
                .get(worker_id)
                .and_then(|(cwd, _)| codex_sessions.get(cwd.to_string_lossy().as_ref()))
                .and_then(|session| read_codex_worker_energy(session, worker_id))
        } else if adapter == Some("opencode") {
            data.current_molecule
                .as_ref()
                .filter(|_| data.worker_role == cosmon_core::worker::WorkerRole::Cognition)
                .map(|molecule| read_opencode_worker_energy(state_dir, molecule, worker_id))
        } else if adapter == Some("agy") {
            data.current_molecule
                .as_ref()
                .filter(|_| data.worker_role == cosmon_core::worker::WorkerRole::Cognition)
                .map(|molecule| read_agy_worker_energy(state_dir, molecule, worker_id))
        } else if adapter == Some("dsh") {
            data.current_molecule
                .as_ref()
                .filter(|_| data.worker_role == cosmon_core::worker::WorkerRole::Cognition)
                .map(|molecule| read_dsh_worker_energy(state_dir, molecule, worker_id))
        } else {
            let plan_root = data
                .current_molecule
                .as_ref()
                .and_then(|molecule| {
                    cosmon_state::archive::resolve_molecule_dir(state_dir, molecule)
                })
                .map(|dir| dir.join("plan-observations"));
            probe_worker_energy_with_adapter(
                state_dir,
                backends,
                worker_id,
                adapter,
                plan_root.as_deref(),
            )
        };
        let Some(energy) = energy else {
            continue;
        };
        map.insert(worker_id.clone(), energy);
    }
    map
}

/// Fold the global `events.jsonl` **once** into a `mol_id -> last adapter`
/// map: for every [`EventV2::AdapterSelected`], the last one wins (forward
/// scan, overwrite). One journal read answers the adapter question for *every* molecule at once,
/// so callers with many workers avoid re-parsing the whole journal per
/// worker.
///
/// Returns an empty map on read error; a molecule absent from it is treated
/// by the caller as "legacy → claude".
#[must_use]
fn fold_last_adapters(state_dir: &Path) -> HashMap<MoleculeId, String> {
    let log_path = cosmon_state::event_log::resolve_events_log_path(state_dir);
    let mut out: HashMap<MoleculeId, String> = HashMap::new();
    let Ok(envelopes) = cosmon_state::event_log::read_all(&log_path) else {
        return out;
    };
    for env in envelopes {
        if let EventV2::AdapterSelected {
            mol_id,
            adapter_name,
            ..
        } = env.event
        {
            out.insert(mol_id, adapter_name);
        }
    }
    out
}

/// The part of one state dir's `events.jsonl` that `cs peek` displays,
/// folded incrementally: per molecule, only the events
/// [`AdapterAttribution::fold`](cosmon_core::adapter_attribution::AdapterAttribution::fold)
/// reads.
///
/// # Why it exists (issue #116)
///
/// Every peek refresh parsed the whole journal twice — once for the adapter
/// column, once for the adapter routing of the energy probe. At one to four
/// refreshes a second against a 170 MB journal, an idle TUI held 2–3 GB and
/// most of a core. A fold kept across refreshes reads each journal byte once
/// and retains only the attribution events, a few per dispatch (91 k of 554 k
/// lines on that journal), never the rest of the history.
#[derive(Debug)]
pub struct JournalFold {
    tail: cosmon_state::event_log::EventLogTail,
    events: HashMap<MoleculeId, Vec<EventV2>>,
}

impl JournalFold {
    /// A fold over `state_dir`'s journal; nothing is read before
    /// [`Self::catch_up`].
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        Self {
            tail: cosmon_state::event_log::EventLogTail::new(
                cosmon_state::event_log::resolve_events_log_path(state_dir),
            ),
            events: HashMap::new(),
        }
    }

    /// Fold what was appended since the last call. A missing or unreadable
    /// journal leaves the fold as it was (the display degrades to its
    /// placeholder, never to an error).
    pub fn catch_up(&mut self) {
        let events = &mut self.events;
        let _ = self.tail.read_new(|item| match item {
            cosmon_state::event_log::TailItem::Restarted => events.clear(),
            cosmon_state::event_log::TailItem::Envelope(env) => {
                if !cosmon_core::adapter_attribution::AdapterAttribution::folds(&env.event) {
                    return;
                }
                if let Some(mol) = env.event.molecule_id().cloned() {
                    events.entry(mol).or_default().push(env.event);
                }
            }
        });
    }

    /// The honest adapter/model attribution for `mol`, or `None` when no
    /// relevant event names it.
    #[must_use]
    pub fn attribution(
        &self,
        mol: &MoleculeId,
    ) -> Option<cosmon_core::adapter_attribution::AdapterAttribution> {
        self.events
            .get(mol)
            .map(cosmon_core::adapter_attribution::AdapterAttribution::fold)
    }

    /// `mol_id -> last selected adapter`, the input of
    /// [`load_worker_energy_with_adapters`] — the same answer
    /// `fold_last_adapters` gives, from the retained events.
    #[must_use]
    pub fn last_adapters(&self) -> HashMap<MoleculeId, String> {
        self.events
            .iter()
            .filter_map(|(mol, events)| {
                events.iter().rev().find_map(|e| match e {
                    EventV2::AdapterSelected { adapter_name, .. } => {
                        Some((mol.clone(), adapter_name.clone()))
                    }
                    _ => None,
                })
            })
            .collect()
    }
}

/// One [`JournalFold`] per state dir, shared by the peek UI thread and its
/// background reload thread.
pub type SharedJournalFolds = std::sync::Arc<std::sync::Mutex<HashMap<PathBuf, JournalFold>>>;

/// Catch the fold for `state_dir` up and run `f` on it.
pub fn with_journal_fold<T>(
    folds: &SharedJournalFolds,
    state_dir: &Path,
    f: impl FnOnce(&JournalFold) -> T,
) -> T {
    let mut guard = folds
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fold = guard
        .entry(state_dir.to_path_buf())
        .or_insert_with(|| JournalFold::new(state_dir));
    fold.catch_up();
    f(fold)
}

/// Probe a single worker's current energy values, **adapter-aware**.
///
/// The `adapter` that ran the worker's molecule (the last
/// [`EventV2::AdapterSelected`] on `events.jsonl`, resolved by the caller —
/// batched once via `fold_last_adapters`, or for one molecule by a
/// [`RealizedCapture`]) selects the chain: `codex` reads the codex rollout
/// log via `probe_codex_worker_energy`; `claude` — and the legacy case
/// where no selection was ever recorded (`adapter == None`) — reads the
/// Claude Code session log via the PID-sidecar chain, unchanged. In-process
/// provider adapters (openai/anthropic/mistral) have no session log on disk
/// and resolve to `None` through the claude chain's missing PID sidecar.
///
/// The adapter is passed in rather than folded here so a caller iterating
/// over a whole fleet folds the journal a **single** time instead of once
/// per worker — the difference between `O(J)` and `O(W × J)` on an aged
/// galaxy. See [`load_worker_energy`].
#[must_use]
pub fn probe_worker_energy_with_adapter(
    state_dir: &Path,
    backends: &[cosmon_transport::TmuxBackend],
    worker_id: &WorkerId,
    adapter: Option<&str>,
    plan_root: Option<&Path>,
) -> Option<WorkerEnergy> {
    if adapter == Some("codex") {
        return probe_codex_worker_energy(state_dir, backends, worker_id);
    }
    let pid = resolve_tmux_pid(backends, worker_id)?;
    let (session_id, cwd) = read_claude_pid_file(pid)?;
    let encoded = sanitize_path(&cwd);
    let jsonl_path = claude_projects_dir()
        .join(&encoded)
        .join(format!("{session_id}.jsonl"));

    if !jsonl_path.exists() {
        return None;
    }
    read_claude_worker_energy(&jsonl_path, worker_id, plan_root)
}

fn read_claude_worker_energy(
    jsonl_path: &Path,
    worker_id: &WorkerId,
    plan_root: Option<&Path>,
) -> Option<WorkerEnergy> {
    let session_log = claudion::parse_session(jsonl_path).ok()?;
    let (input_total, cached_input, cache_write, output) = claude_totals(&session_log)?;
    let (segments, segments_complete) = claude_model_segments(&session_log);
    let api_equivalent = value_current_segments(
        &segments,
        segments_complete,
        "claude_code_session_log",
        "anthropic",
    );
    let plan = plan_root.map_or_else(
        unavailable_plan,
        |root| match FilePlanObservationStore::new(root.to_path_buf())
            .load(worker_id, PlanSource::ClaudeStatusLine)
        {
            Ok(Some(mut sample)) if sample.source == PlanSource::ClaudeStatusLine => {
                sample.refresh(chrono::Utc::now(), chrono::Duration::minutes(10));
                sample.plan
            }
            Ok(None) => unavailable_plan(),
            Ok(Some(_)) | Err(_) => unavailable_plan_for(UnavailableReason::MalformedSource),
        },
    );
    let canonical_usage = build_usage_record(
        worker_id,
        jsonl_path,
        "anthropic",
        "claude_code_session_log",
        input_total,
        cached_input,
        cache_write,
        output,
        0,
        &segments,
        api_equivalent.clone(),
        plan,
        file_capture_time(jsonl_path),
    );
    Some(WorkerEnergy {
        input: TokenCount::new(input_total),
        cached_input: TokenCount::new(cached_input),
        output: TokenCount::new(output),
        reasoning_output: TokenCount::new(0),
        cost: legacy_cost_projection(&api_equivalent),
        api_equivalent: Some(api_equivalent),
        subscription: None,
        usage: canonical_usage,
        agy_receipt: None,
        opencode: None,
        dsh: None,
        context_window: None,
        latest_turn_input_tokens: session_log.turns.last().and_then(|turn| {
            turn.input_tokens
                .get()
                .checked_add(turn.cache_creation_input_tokens.get())?
                .checked_add(turn.cache_read_input_tokens.get())
        }),
    })
}

fn claude_totals(session: &claudion::SessionLog) -> Option<(u64, u64, u64, u64)> {
    let mut input = 0_u64;
    let mut cached = 0_u64;
    let mut cache_write = 0_u64;
    let mut output = 0_u64;
    for turn in &session.turns {
        input = input
            .checked_add(turn.input_tokens.get())?
            .checked_add(turn.cache_creation_input_tokens.get())?
            .checked_add(turn.cache_read_input_tokens.get())?;
        cached = cached.checked_add(turn.cache_read_input_tokens.get())?;
        cache_write = cache_write.checked_add(turn.cache_creation_input_tokens.get())?;
        output = output.checked_add(turn.output_tokens.get())?;
    }
    Some((input, cached, cache_write, output))
}

/// Probe a **codex** worker's energy from its rollout session log.
///
/// Chain: live pane cwd (`#{pane_current_path}`), falling back to the
/// worktree `cs tackle` recorded on the fleet when no pane answers (dead
/// pane — same post-mortem fallback as the realized-model capture) →
/// [`resolve_codex_session_by_cwd`] → last cumulative `token_count` line
/// ([`codex_energy_from_session`]) → deduplicated model-segment valuation.
///
/// A rollout-reported `ChatGPT` plan is retained beside the reference-price
/// estimate. Honest floor: a wholly unpriced history yields real token counts
/// with unknown cost. Input tokens include the cached portion — the same class
/// of total the claude chain reports (fresh + cache creation + cache read).
fn probe_codex_worker_energy(
    state_dir: &Path,
    backends: &[cosmon_transport::TmuxBackend],
    worker_id: &WorkerId,
) -> Option<WorkerEnergy> {
    let cwd = resolve_tmux_pane_cwd(backends, worker_id)
        .or_else(|| resolve_recorded_worker_cwd(state_dir, worker_id))?;
    let molecule = last_molecule_for_worker(state_dir, worker_id);
    let session_path = molecule
        .as_ref()
        .and_then(|mol| resolve_codex_work_hook_session(state_dir, mol, &cwd))
        .or_else(|| resolve_codex_session_by_cwd(&cwd))?;
    read_codex_worker_energy(&session_path, worker_id)
}

/// Project one already-resolved Codex rollout into worker energy.
fn read_codex_worker_energy(session_path: &Path, worker_id: &WorkerId) -> Option<WorkerEnergy> {
    let (snapshot, _, plan) = read_codex_rollout_energy(session_path)?;
    let token_usage = snapshot.usage;
    let api_equivalent = value_current_segments(
        &snapshot.model_segments,
        snapshot.model_segments_complete,
        "codex_rollout_token_count",
        "openai",
    );
    let cost = legacy_cost_projection(&api_equivalent);
    let canonical_usage = build_usage_record(
        worker_id,
        session_path,
        "openai",
        "codex_rollout_token_count",
        token_usage.input_tokens,
        token_usage.cached_input_tokens,
        0,
        token_usage.output_tokens,
        token_usage.reasoning_output_tokens,
        &snapshot.model_segments,
        api_equivalent.clone(),
        plan,
        file_capture_time(session_path),
    );
    Some(WorkerEnergy {
        input: TokenCount::new(token_usage.input_tokens),
        cached_input: TokenCount::new(token_usage.cached_input_tokens),
        output: TokenCount::new(token_usage.output_tokens),
        reasoning_output: TokenCount::new(token_usage.reasoning_output_tokens),
        cost,
        api_equivalent: Some(api_equivalent),
        subscription: snapshot.subscription,
        usage: canonical_usage,
        agy_receipt: None,
        opencode: None,
        dsh: None,
        context_window: snapshot.model_context_window,
        latest_turn_input_tokens: snapshot.latest_turn_input_tokens,
    })
}

fn agy_receipt_path(state_dir: &Path, molecule: &MoleculeId) -> Option<PathBuf> {
    cosmon_state::archive::resolve_molecule_dir(state_dir, molecule)
        .map(|dir| dir.join("agy-stream.jsonl"))
}

fn read_agy_file(path: &Path) -> Option<AgyReceipt> {
    let file = std::fs::File::open(path).ok()?;
    Some(parse_agy_receipt(
        BufReader::new(file).split(b'\n').map_while(Result::ok),
    ))
}

/// Read the molecule's Antigravity receipt independently of its tmux pane.
/// A missing or unreadable receipt leaves its counters and stop unknown.
#[must_use]
pub fn read_agy_receipt(state_dir: &Path, molecule: &MoleculeId) -> AgyReceipt {
    agy_receipt_path(state_dir, molecule)
        .and_then(|path| read_agy_file(&path))
        .unwrap_or_default()
}

fn read_agy_worker_energy(
    state_dir: &Path,
    molecule: &MoleculeId,
    worker_id: &WorkerId,
) -> WorkerEnergy {
    let path = agy_receipt_path(state_dir, molecule);
    let receipt = path.as_deref().and_then(read_agy_file).unwrap_or_default();
    let usage = path
        .as_deref()
        .zip(receipt.usage)
        .and_then(|(path, counts)| agy_usage_record(path, worker_id, counts, receipt.init_count));
    let mut energy = WorkerEnergy {
        agy_receipt: Some(receipt),
        ..WorkerEnergy::default()
    };
    if let Some(record) = usage {
        let tokens = &record.tokens;
        energy.input = TokenCount::new(tokens.input_tokens.measured().unwrap_or_default());
        energy.cached_input =
            TokenCount::new(tokens.cached_input_tokens.measured().unwrap_or_default());
        energy.output = TokenCount::new(tokens.output_tokens.measured().unwrap_or_default());
        energy.reasoning_output = TokenCount::new(
            tokens
                .reasoning_output_tokens
                .measured()
                .unwrap_or_default(),
        );
        energy.usage = Some(record);
    }
    energy
}

fn agy_usage_record(
    path: &Path,
    worker_id: &WorkerId,
    counts: AgyTokenCounts,
    init_count: u64,
) -> Option<UsageRecord> {
    let unavailable = UsageTokenCount::Unavailable {
        reason: UnavailableReason::NotObserved,
    };
    let observed = |count: Option<u64>| {
        count.map_or(unavailable, |tokens| UsageTokenCount::Measured { tokens })
    };
    // The provider reports uncached input separately. Canonical usage requires
    // the inclusive total, which can only be observed with both counters.
    let input = counts
        .input
        .zip(counts.cache_read)
        .and_then(|(input, cache)| input.checked_add(cache));
    let reasoning = match (counts.thinking, counts.output) {
        (Some(thinking), Some(output)) if thinking > output => UsageTokenCount::Unavailable {
            reason: UnavailableReason::MalformedSource,
        },
        _ => observed(counts.thinking),
    };
    let tokens = TokenUsage {
        input_tokens: observed(input),
        cached_input_tokens: observed(counts.cache_read),
        cache_write_tokens: unavailable,
        output_tokens: observed(counts.output),
        reasoning_output_tokens: reasoning,
        model_segments: Availability::Unavailable {
            reason: UnavailableReason::NotObserved,
        },
        provenance: ObservationProvenance {
            source: "agy_stream_jsonl".to_owned(),
            provider: Some("google".to_owned()),
            observed_at: None,
            captured_at: file_capture_time(path),
            scope: ObservationScope::UsageHistory,
        },
    };
    let api_equivalent = ApiEquivalent::Unavailable {
        reason: UnavailableReason::NotObserved,
    };
    let mut history_digest = Sha256::new();
    history_digest.update(path.as_os_str().as_encoded_bytes());
    history_digest.update(init_count.to_le_bytes());
    finalize_usage_record(
        worker_id,
        "google",
        history_digest.finalize(),
        tokens,
        api_equivalent,
        unavailable_plan(),
        |history_id, api, plan| serde_json::to_vec(&(history_id, counts, api, plan)),
    )
}

fn dsh_receipt_path(state_dir: &Path, molecule: &MoleculeId) -> Option<PathBuf> {
    cosmon_state::archive::resolve_molecule_dir(state_dir, molecule)
        .map(|dir| dir.join(cosmon_transport::dsh_pane::RECEIPT_FILE))
}

fn read_dsh_file(path: &Path) -> Option<DshReceipt> {
    let file = std::fs::File::open(path).ok()?;
    Some(parse_dsh_receipt(
        BufReader::new(file).split(b'\n').map_while(Result::ok),
    ))
}

/// Read a `dsh` worker's usage, final status and refusal from the molecule's
/// receipt, independently of its tmux pane (issue #244). A missing or
/// unreadable receipt leaves every counter unknown and the status empty.
#[must_use]
pub fn read_dsh_worker_energy(
    state_dir: &Path,
    molecule: &MoleculeId,
    worker_id: &WorkerId,
) -> WorkerEnergy {
    let path = dsh_receipt_path(state_dir, molecule);
    let receipt = path.as_deref().and_then(read_dsh_file).unwrap_or_default();
    let mut energy = WorkerEnergy {
        dsh: Some(receipt.status),
        ..WorkerEnergy::default()
    };
    let Some((path, totals)) = path.as_deref().zip(receipt.totals) else {
        return energy;
    };
    let unavailable = UsageTokenCount::Unavailable {
        reason: UnavailableReason::NotObserved,
    };
    let observed = |count: Option<u64>| {
        count.map_or(unavailable, |tokens| UsageTokenCount::Measured { tokens })
    };
    let reasoning = match (totals.reasoning, totals.output) {
        (Some(reasoning), Some(output)) if reasoning > output => UsageTokenCount::Unavailable {
            reason: UnavailableReason::MalformedSource,
        },
        _ => observed(totals.reasoning),
    };
    let tokens = TokenUsage {
        input_tokens: observed(totals.input),
        cached_input_tokens: observed(totals.cache_read),
        cache_write_tokens: observed(totals.cache_write),
        output_tokens: observed(totals.output),
        reasoning_output_tokens: reasoning,
        model_segments: Availability::Unavailable {
            reason: UnavailableReason::NotObserved,
        },
        provenance: ObservationProvenance {
            source: "dsh_stream_jsonl".to_owned(),
            // dsh routes to several providers and its run events do not
            // name the one that answered.
            provider: None,
            observed_at: None,
            captured_at: file_capture_time(path),
            scope: ObservationScope::UsageHistory,
        },
    };
    let api_equivalent = ApiEquivalent::Unavailable {
        reason: UnavailableReason::NotObserved,
    };
    // The receipt is one cumulative history across every run it holds: a
    // resume appends to the totals rather than starting new ones.
    let mut history_digest = Sha256::new();
    history_digest.update(path.as_os_str().as_encoded_bytes());
    energy.usage = finalize_usage_record(
        worker_id,
        "dsh",
        history_digest.finalize(),
        tokens,
        api_equivalent.clone(),
        unavailable_plan(),
        |history_id, api, plan| serde_json::to_vec(&(history_id, totals, api, plan)),
    );
    if let Some(record) = &energy.usage {
        let tokens = &record.tokens;
        energy.input = TokenCount::new(tokens.input_tokens.measured().unwrap_or_default());
        energy.cached_input =
            TokenCount::new(tokens.cached_input_tokens.measured().unwrap_or_default());
        energy.output = TokenCount::new(tokens.output_tokens.measured().unwrap_or_default());
        energy.reasoning_output = TokenCount::new(
            tokens
                .reasoning_output_tokens
                .measured()
                .unwrap_or_default(),
        );
        energy.api_equivalent = Some(api_equivalent);
    }
    energy
}

/// Read the `OpenCode` worker's exact session binding without a tmux pane.
#[must_use]
pub fn read_opencode_worker_energy(
    state_dir: &Path,
    molecule: &MoleculeId,
    worker: &WorkerId,
) -> WorkerEnergy {
    let mut energy = WorkerEnergy {
        opencode: Some(OpencodeStatus::default()),
        ..WorkerEnergy::default()
    };
    let Some(session) = opencode::read_session(state_dir, molecule, worker) else {
        return energy;
    };
    let OpencodeReading {
        totals,
        provider,
        status,
    } = session.reading;
    energy.opencode = Some(status);
    let Some(totals) = totals else {
        return energy;
    };
    let measured = |value: Option<u64>| {
        value.map_or(
            UsageTokenCount::Unavailable {
                reason: UnavailableReason::NotObserved,
            },
            |tokens| UsageTokenCount::Measured { tokens },
        )
    };
    let provenance = ObservationProvenance {
        source: "opencode_session_message".to_owned(),
        provider,
        observed_at: None,
        captured_at: None,
        scope: ObservationScope::UsageHistory,
    };
    let tokens = TokenUsage {
        input_tokens: measured(totals.input),
        cached_input_tokens: measured(totals.cache_read),
        cache_write_tokens: measured(totals.cache_write),
        output_tokens: measured(totals.output),
        reasoning_output_tokens: measured(totals.reasoning),
        model_segments: Availability::Unavailable {
            reason: UnavailableReason::NotObserved,
        },
        provenance: provenance.clone(),
    };
    let api_equivalent = totals
        .cost_usd
        .and_then(|usd| NonNegativeFinite::new(usd, "opencode cost").ok())
        .map_or(
            ApiEquivalent::Unavailable {
                reason: UnavailableReason::NotObserved,
            },
            |amount_usd| ApiEquivalent::Estimated {
                amount_usd,
                coverage: PricingCoverage::LegacyUnknown,
                basis: PricingBasis::LegacyUnknown,
                provenance,
            },
        );
    let mut history_digest = Sha256::new();
    history_digest.update(session.db_path.as_os_str().as_encoded_bytes());
    history_digest.update([0]);
    history_digest.update(session.session_key.as_bytes());
    energy.usage = finalize_usage_record(
        worker,
        "opencode",
        history_digest.finalize(),
        tokens,
        api_equivalent.clone(),
        unavailable_plan(),
        |history_id, api, plan| serde_json::to_vec(&(history_id, totals, api, plan)),
    );
    energy.input = TokenCount::new(totals.input.unwrap_or_default());
    energy.cached_input = TokenCount::new(totals.cache_read.unwrap_or_default());
    energy.output = TokenCount::new(totals.output.unwrap_or_default());
    energy.reasoning_output = TokenCount::new(totals.reasoning.unwrap_or_default());
    energy.api_equivalent = Some(api_equivalent);
    energy
}

fn unavailable_plan() -> PlanUsage {
    unavailable_plan_for(UnavailableReason::NotObserved)
}

fn unavailable_plan_for(reason: UnavailableReason) -> PlanUsage {
    PlanUsage {
        applicability: PlanApplicability::Unknown { reason },
        windows: Vec::new(),
        worker_attributed: Availability::Unavailable {
            reason: UnavailableReason::MissingAttributionEvidence,
        },
        credits: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_usage_record(
    worker_id: &WorkerId,
    history_path: &Path,
    provider: &str,
    source: &str,
    input: u64,
    cached_input: u64,
    cache_write: u64,
    output: u64,
    reasoning_output: u64,
    segments: &[ModelUsageSegment],
    api_equivalent: ApiEquivalent,
    plan: PlanUsage,
    captured_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<UsageRecord> {
    let tokens = TokenUsage {
        input_tokens: UsageTokenCount::Measured { tokens: input },
        cached_input_tokens: UsageTokenCount::Measured {
            tokens: cached_input,
        },
        cache_write_tokens: if provider == "openai" {
            UsageTokenCount::Unavailable {
                reason: UnavailableReason::Unsupported,
            }
        } else {
            UsageTokenCount::Measured {
                tokens: cache_write,
            }
        },
        output_tokens: UsageTokenCount::Measured { tokens: output },
        reasoning_output_tokens: if provider == "anthropic" {
            UsageTokenCount::Unavailable {
                reason: UnavailableReason::Unsupported,
            }
        } else {
            UsageTokenCount::Measured {
                tokens: reasoning_output,
            }
        },
        model_segments: if segments.is_empty() {
            Availability::Unavailable {
                reason: UnavailableReason::NotObserved,
            }
        } else {
            Availability::Available {
                value: segments.to_vec(),
            }
        },
        provenance: ObservationProvenance {
            source: source.to_owned(),
            provider: Some(provider.to_owned()),
            observed_at: None,
            captured_at,
            scope: ObservationScope::UsageHistory,
        },
    };
    finalize_usage_record(
        worker_id,
        provider,
        Sha256::digest(history_path.as_os_str().as_encoded_bytes()),
        tokens,
        api_equivalent,
        plan,
        |history_id, api_equivalent, identity_plan| {
            serde_json::to_vec(&(
                history_id,
                input,
                cached_input,
                cache_write,
                output,
                reasoning_output,
                api_equivalent,
                identity_plan,
            ))
        },
    )
}

fn finalize_usage_record(
    worker_id: &WorkerId,
    history_namespace: &str,
    history_digest: sha2::digest::Output<Sha256>,
    tokens: TokenUsage,
    api_equivalent: ApiEquivalent,
    plan: PlanUsage,
    identity: impl FnOnce(&str, &ApiEquivalent, &PlanUsage) -> serde_json::Result<Vec<u8>>,
) -> Option<UsageRecord> {
    let core_worker = cosmon_core::id::WorkerId::new(worker_id.as_str()).ok()?;
    let history_id = format!("{history_namespace}-{history_digest:x}");
    let mut identity_plan = plan.clone();
    for window in &mut identity_plan.windows {
        window.provenance.captured_at = None;
    }
    let observation_material = identity(&history_id, &api_equivalent, &identity_plan).ok()?;
    let observation_digest = Sha256::digest(observation_material);
    let record = UsageRecord {
        schema_version: CURRENT_USAGE_SCHEMA_VERSION,
        observation_id: UsageObservationId::Known {
            id: format!("usage-{observation_digest:x}"),
        },
        subject: UsageSubject {
            worker_id: core_worker,
            attempt: None,
            history: UsageHistory::Known { id: history_id },
        },
        tokens,
        api_equivalent,
        plan,
    };
    record.validate().ok()?;
    Some(record)
}

/// Return the stable capture time for a cumulative history snapshot.
///
/// A wall-clock timestamp generated on every poll would make an unchanged
/// record compare unequal and cause the durable producer to emit duplicates.
/// The history mtime advances when the provider appends data and remains
/// stable between polls.
fn file_capture_time(path: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .map(chrono::DateTime::<chrono::Utc>::from)
}

fn value_current_segments(
    segments: &[ModelUsageSegment],
    segments_complete: bool,
    source: &str,
    provider: &str,
) -> ApiEquivalent {
    let provenance = ObservationProvenance {
        source: source.to_owned(),
        provider: Some(provider.to_owned()),
        observed_at: None,
        captured_at: None,
        scope: ObservationScope::UsageHistory,
    };
    let Ok(manifest) = bundled_price_manifest() else {
        return ApiEquivalent::Unavailable {
            reason: UnavailableReason::MissingPricingCategory,
        };
    };
    let Some(card) = manifest.current_card() else {
        return ApiEquivalent::Unavailable {
            reason: UnavailableReason::MissingPricingCategory,
        };
    };
    value_model_segments(card, segments, segments_complete, provenance)
}

fn legacy_cost_projection(value: &ApiEquivalent) -> cosmon_observability::EnergyCost {
    match value {
        ApiEquivalent::Estimated { amount_usd, .. } => {
            cosmon_observability::EnergyCost::ReferenceUsd {
                usd: amount_usd.get(),
            }
        }
        ApiEquivalent::Unavailable { .. } | _ => cosmon_observability::EnergyCost::Unknown,
    }
}

fn claude_model_segments(session: &claudion::SessionLog) -> (Vec<ModelUsageSegment>, bool) {
    let mut segments = Vec::new();
    let mut complete = true;
    for turn in &session.turns {
        let Some(model) = turn.model.as_deref().filter(|model| !model.is_empty()) else {
            complete = false;
            continue;
        };
        let Some(input_tokens) = turn
            .input_tokens
            .get()
            .checked_add(turn.cache_creation_input_tokens.get())
            .and_then(|total| total.checked_add(turn.cache_read_input_tokens.get()))
        else {
            complete = false;
            continue;
        };
        segments.push(ModelUsageSegment {
            model: model.to_owned(),
            input_tokens: UsageTokenCount::Measured {
                tokens: input_tokens,
            },
            cached_input_tokens: UsageTokenCount::Measured {
                tokens: turn.cache_read_input_tokens.get(),
            },
            cache_write_tokens: UsageTokenCount::Measured {
                tokens: turn.cache_creation_input_tokens.get(),
            },
            cache_write_5m_tokens: turn.cache_creation_5m_input_tokens,
            cache_write_1h_tokens: turn.cache_creation_1h_input_tokens,
            output_tokens: UsageTokenCount::Measured {
                tokens: turn.output_tokens.get(),
            },
            reasoning_output_tokens: UsageTokenCount::Unavailable {
                reason: UnavailableReason::Unsupported,
            },
        });
    }
    (segments, complete)
}

/// Stream one resolved Codex rollout into its latest energy + model reading.
///
/// The file is read once and retains only compact `token_count` and
/// `turn_context` events. The latter binds cumulative counter deltas to exact
/// realized model ids, while a rate-limit-only tail can still update the
/// subscription share without allocating the complete rollout. Session
/// discovery has already selected the one rollout whose header matches the
/// worker cwd, so this is O(active session), not O(all historical sessions).
fn read_codex_rollout_energy(
    path: &Path,
) -> Option<(
    cosmon_core::codex_energy::CodexEnergySnapshot,
    Option<String>,
    PlanUsage,
)> {
    use std::io::BufRead as _;

    let file = std::fs::File::open(path).ok()?;
    let mut energy_events = String::new();
    let mut latest_model = None;
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if line.contains("\"type\":\"token_count\"") || line.contains("\"type\":\"turn_context\"") {
            energy_events.push_str(&line);
            energy_events.push('\n');
        }
        if let Some(model) = realized_models_from_codex_session(&line).into_iter().last() {
            latest_model = Some(model.to_string());
        }
    }
    let captured_at = file_capture_time(path).unwrap_or_else(chrono::Utc::now);
    let mut observation = cosmon_core::plan_observation::codex_plan(&energy_events, captured_at);
    observation.refresh(chrono::Utc::now(), chrono::Duration::minutes(10));
    let plan = observation.plan;
    Some((
        codex_energy_from_session(&energy_events)?,
        latest_model,
        plan,
    ))
}

/// **Always-on realized-model capture** at the completion seam
/// (delib-20260718-c70e / F-01). Called before `cs complete` or the last
/// `cs evolve` publishes `Completed`, so an immediate harvest sees the
/// observation when the session log contains one. `cs peek` is a **strict
/// reader**: it never emits.
///
/// Resolution is filesystem-only and pane-independent: the worker's recorded
/// worktree is the join key, with the caller's cwd used for legacy workers
/// lacking that record. The adapter that actually ran and the worker to scope
/// observations to are read from the last
/// `AdapterSelected` / `WorkerSpawned` on `events.jsonl` (F-02). The in-process
/// provider adapters (openai/anthropic/mistral) emit during their run at the
/// response seam, so they are skipped here.
///
/// Best-effort and trace-not-lock: any I/O or resolution failure yields no
/// observation, never an error.
pub fn capture_realized_at_completion(state_dir: &Path, mol_id: &MoleculeId) {
    // A completion can be driven by a controller standing outside the worker's
    // worktree. Resolve the dispatch's recorded cwd before falling back to the
    // caller's cwd, while the fleet entry still exists ahead of harvest.
    let cwd = last_worker_for(state_dir, mol_id)
        .and_then(|worker| resolve_recorded_worker_cwd(state_dir, &worker))
        .or_else(|| std::env::current_dir().ok());
    let Some(cwd) = cwd else {
        return;
    };
    RealizedCapture::new(state_dir, mol_id, &cwd, None).tick_final();
}

/// **Runtime realized-model capture** (round-3 / F-01) — called from the poll
/// tick of a live surface (`cs wait`, `cs run`) *while the worker is still
/// running*, so `ModelObserved` lands on `events.jsonl` at the **first**
/// model-bearing turn, not at teardown. This is what makes the observation
/// durable across a worker crash that never reaches `cs complete` (D4:
/// "premier assistant turn, pas au teardown").
///
/// The polling process may run outside the worker's cwd (the operator runs
/// `cs wait` from the repo root), so the worker's working directory is
/// resolved live from its tmux pane
/// (`#{pane_current_path}`). The rest of the chain is the same
/// [`capture_realized_from_cwd`] core: session-log resolution by cwd, typed
/// parse, first-observation + on-change dedup, worker-scoped emission.
///
/// **Post-mortem resolution** (round-4 / COND-1): a dead pane must not lose
/// the observation — the worker's session JSONL is already durable on disk
/// when the pane dies, so `turn(model) → crash → next poll` must still emit.
/// When no pane answers, the cwd falls back to the worker's working directory
/// recorded at dispatch on the fleet (`WorkerData::repo`, stamped by
/// `cs tackle` when it creates the worktree), which survives the worker's
/// death until harvest tears the state down.
///
/// Best-effort and cheap to call repeatedly: once the trajectory is on the
/// wire, re-capture emits nothing (idempotent), and a missing session
/// resolves to a silent no-op.
pub fn capture_realized_runtime(
    state_dir: &Path,
    mol_id: &MoleculeId,
    backends: &[cosmon_transport::TmuxBackend],
) {
    // Fail-closed scoping (F-02): no resolvable worker → no emission.
    let Some(worker) = last_worker_for(state_dir, mol_id) else {
        return;
    };
    let cwd = resolve_tmux_pane_cwd(backends, &worker)
        .or_else(|| resolve_recorded_worker_cwd(state_dir, &worker));
    let Some(cwd) = cwd else {
        return;
    };
    capture_realized_from_cwd(state_dir, mol_id, &cwd);
}

/// The runtime capture of a **long-lived poller** (`cs wait`), kept across
/// polls.
///
/// [`capture_realized_runtime`] is stateless: each call parses the whole of
/// `events.jsonl` to find the worker ([`last_worker_for`]), builds a fresh
/// [`RealizedCapture`] (which folds the journal again), spawns `tmux` for the
/// pane path and loads the fleet. Called every few seconds by a `cs wait`
/// against a journal of ~185 MB, that is what made one poll cost seconds of
/// CPU (plan 0023). This holds the journal fold and the session-log offset
/// between polls, so a poll costs what was appended since the last one, and
/// resolves the worker's cwd once per worker instead of once per poll.
///
/// The emitted observations are the ones [`capture_realized_runtime`] emits:
/// same worker scoping, same cwd resolution order (live pane, then the cwd
/// recorded at dispatch), same dedup.
pub struct RuntimeCapture {
    capture: RealizedCapture,
    backends: Vec<cosmon_transport::TmuxBackend>,
    resolved_for: Option<WorkerId>,
    polls_since_cwd_attempt: u32,
}

/// Polls to wait before re-trying a cwd resolution that found nothing (no live
/// pane and no recorded repo). A resolved cwd is never re-resolved for the
/// same worker.
const CWD_RETRY_EVERY_POLLS: u32 = 3;

impl RuntimeCapture {
    /// A capture for `mol_id`, probing `backends` for the worker's pane.
    #[must_use]
    pub fn new(
        state_dir: &Path,
        mol_id: &MoleculeId,
        backends: Vec<cosmon_transport::TmuxBackend>,
    ) -> Self {
        Self {
            capture: RealizedCapture::new(state_dir, mol_id, Path::new(""), None),
            backends,
            resolved_for: None,
            polls_since_cwd_attempt: 0,
        }
    }

    /// One poll: fold what the journal gained, resolve the worker's cwd if it
    /// is not resolved yet, and capture what its session log gained.
    ///
    /// Best-effort, like [`capture_realized_runtime`]: no resolvable worker or
    /// cwd means no emission.
    pub fn poll(&mut self) {
        let Some(worker) = self.capture.last_worker() else {
            return;
        };
        if self.resolved_for.as_ref() != Some(&worker) {
            if self.polls_since_cwd_attempt > 0
                && self.polls_since_cwd_attempt < CWD_RETRY_EVERY_POLLS
            {
                self.polls_since_cwd_attempt += 1;
                return;
            }
            self.polls_since_cwd_attempt = 1;
            let cwd = resolve_tmux_pane_cwd(&self.backends, &worker)
                .or_else(|| resolve_recorded_worker_cwd(&self.capture.state_dir, &worker));
            let Some(cwd) = cwd else {
                return;
            };
            self.capture.set_cwd(&cwd);
            self.resolved_for = Some(worker);
            self.polls_since_cwd_attempt = 0;
        }
        self.capture.tick();
    }
}

/// The working directory `cs tackle` recorded for `worker_id` on the fleet
/// (`WorkerData::repo`, relative to the project root) — the pane-independent
/// join key back to the worker's session log. `None` when the worker is not
/// on the fleet or carries no repo (e.g. already harvested).
fn resolve_recorded_worker_cwd(state_dir: &Path, worker_id: &WorkerId) -> Option<PathBuf> {
    use cosmon_state::StateStore as _;
    let store = cosmon_filestore::FileStore::new(state_dir);
    let fleet = store.load_fleet().ok()?;
    let repo = fleet.workers.get(worker_id)?.repo.clone()?;
    Some(match store.project_root() {
        Some(root) => cosmon_filestore::resolve_repo_path(&repo, &root),
        // Legacy absolute path (or rootless test layout): use as recorded.
        None => PathBuf::from(repo),
    })
}

/// The molecule currently assigned to `worker_id` in the fleet roster.
fn last_molecule_for_worker(state_dir: &Path, worker_id: &WorkerId) -> Option<MoleculeId> {
    use cosmon_state::StateStore as _;
    cosmon_filestore::FileStore::new(state_dir)
        .load_fleet()
        .ok()?
        .workers
        .get(worker_id)?
        .current_molecule
        .clone()
}

/// The live working directory of a worker's tmux pane
/// (`#{pane_current_path}`), probing every socket in `backends`. `None` when
/// no pane answers — the worker is dead or was never tmux-hosted.
fn resolve_tmux_pane_cwd(
    backends: &[cosmon_transport::TmuxBackend],
    worker_id: &WorkerId,
) -> Option<PathBuf> {
    for be in backends {
        let Ok(output) = std::process::Command::new("tmux")
            .args(["-L", be.socket(), "display-message", "-t"])
            .arg(worker_id.as_str())
            .args(["-p", "#{pane_current_path}"])
            .output()
        else {
            continue;
        };
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

/// The `cwd`-parameterised core of [`capture_realized_at_completion`] and
/// [`capture_realized_runtime`], split out so tests can drive it with a
/// fixture directory instead of a process cwd / live pane.
pub fn capture_realized_from_cwd(state_dir: &Path, mol_id: &MoleculeId, cwd: &Path) {
    capture_realized_from_cwd_under(state_dir, mol_id, cwd, None);
}

/// [`capture_realized_from_cwd`] with an explicitly named Claude `projects/`
/// root (`None` = resolve from this process's environment, the historical
/// behaviour).
///
/// The detached `cs realized-watch` child passes `Some(root)` because the
/// dispatcher knows which Claude configuration directory the worker was
/// actually launched under, and the watcher's own environment may not name it
/// (a `cb next`-derived `~/.claude-accounts/<email>/` appears in no inherited
/// variable). Codex resolution is unaffected — it joins on
/// `session_meta.payload.cwd` under `~/.codex`, a root cosmon never rewrites.
pub fn capture_realized_from_cwd_under(
    state_dir: &Path,
    mol_id: &MoleculeId,
    cwd: &Path,
    claude_projects_root: Option<&Path>,
) {
    RealizedCapture::new(state_dir, mol_id, cwd, claude_projects_root).tick();
}

thread_local! {
    static SESSION_LOG_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Bytes of worker session logs this thread has read for realized-model
/// capture — the session-log sibling of
/// [`cosmon_state::event_log::journal_bytes_read_by_this_thread`], so a test
/// can measure what a watcher tick re-reads (issue #116).
#[cfg(test)]
#[must_use]
pub fn session_log_bytes_read_by_this_thread() -> u64 {
    SESSION_LOG_BYTES_READ.with(std::cell::Cell::get)
}

fn note_session_log_bytes_read(n: u64) {
    SESSION_LOG_BYTES_READ.with(|c| c.set(c.get().saturating_add(n)));
}

/// Largest slice of a session log read into memory at once.
///
/// A first read of a long codex rollout or claude transcript can be hundreds of
/// megabytes; reading it in bounded slices keeps the watcher's peak memory at
/// this size rather than at the size of the file (issue #116).
const SESSION_READ_CHUNK: usize = 4 * 1024 * 1024;

/// How many ticks a resolved codex rollout is trusted before the session
/// history is walked again to look for a newer one (a resume or retry in the
/// same worktree). Walking `~/.codex/sessions` touches every rollout the user
/// ever ran, so it is not a per-tick cost.
const CODEX_RESOLVE_EVERY_TICKS: u32 = 30;

/// The realized-model capture of **one dispatch**, kept across ticks.
///
/// # Why it holds state (issue #116)
///
/// [`capture_realized_from_cwd_under`] used to be the whole tick: resolve the
/// adapter and the worker by parsing all of `events.jsonl` (twice), read the
/// entire session log into one `String`, parse every line of it, then parse the
/// journal again for the dedup. The detached `cs realized-watch` runs that once
/// a second for up to six hours. Measured against a 170 MB journal and a 20 MB
/// session log growing 50 KB/s, one watcher peaked at 4.4 GB resident and
/// used 47 s of CPU in 90 s. With the journal cut to the molecule's own eleven
/// lines the same watcher stayed under 40 MB, so the journal re-parses, not the
/// session-log re-read, carried the growth; the session log is read
/// incrementally anyway, since it grows for the whole run.
///
/// Holding the journal fold ([`ObservationLedger`]) and the session-log offset
/// here makes each tick proportional to what was **appended** since the last
/// one, and keeps only the realized trajectories — a handful of ids — in memory.
/// The trajectory an incremental parse builds is the one a whole-file parse
/// builds: collapsing consecutive duplicates over a concatenation is the same
/// as collapsing each part and then collapsing across the seam.
///
/// [`ObservationLedger`]: cosmon_state::events::worker_spawn::ObservationLedger
pub struct RealizedCapture {
    state_dir: PathBuf,
    mol_id: MoleculeId,
    cwd: PathBuf,
    claude_projects_root: Option<PathBuf>,
    ledger: cosmon_state::events::worker_spawn::ObservationLedger,
    session: Option<SessionLogTail>,
    session_worker: Option<WorkerId>,
    ticks_since_resolve: u32,
}

/// Incremental read position and parsed trajectories of one session log.
struct SessionLogTail {
    path: PathBuf,
    adapter: String,
    offset: u64,
    efforts: Vec<cosmon_core::model_realization::EffortLevel>,
    evidence: ModelEvidenceAccumulator,
    generation: ModelEvidenceGeneration,
    identity: Option<(u64, u64)>,
    prefix: Option<[u8; 32]>,
    continuity_lost: bool,
    read_failed: bool,
    skipping_oversize: bool,
    prior: Option<ModelEvidenceAssessment>,
}

impl RealizedCapture {
    /// A capture for `mol_id`'s worker running in `cwd`. `claude_projects_root`
    /// names the Claude `projects/` root (`None` = this process's environment).
    #[must_use]
    pub fn new(
        state_dir: &Path,
        mol_id: &MoleculeId,
        cwd: &Path,
        claude_projects_root: Option<&Path>,
    ) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            mol_id: mol_id.clone(),
            cwd: cwd.to_path_buf(),
            claude_projects_root: claude_projects_root.map(Path::to_path_buf),
            ledger: cosmon_state::events::worker_spawn::ObservationLedger::new(state_dir, mol_id),
            session: None,
            session_worker: None,
            ticks_since_resolve: 0,
        }
    }

    /// Point the capture at a new working directory, dropping the session-log
    /// position when it actually moved (the log is resolved from the cwd).
    pub fn set_cwd(&mut self, cwd: &Path) {
        if self.cwd != cwd {
            self.cwd = cwd.to_path_buf();
            self.session = None;
            self.ticks_since_resolve = 0;
        }
    }

    /// The adapter that most recently ran for the molecule (last
    /// `AdapterSelected`), folded incrementally.
    pub fn last_adapter(&mut self) -> Option<String> {
        self.ledger.last_adapter()
    }

    /// The current attempt's worker — the incremental form of
    /// [`last_worker_for`].
    pub fn last_worker(&mut self) -> Option<WorkerId> {
        self.ledger.last_worker()
    }

    /// Say once that this dispatch's session-log root is missing, deduped
    /// against the journal fold this capture already holds.
    pub fn emit_model_observation_unavailable_once(
        &mut self,
        worker: &WorkerId,
        adapter: &str,
        expected_root: &Path,
    ) {
        self.ledger
            .emit_model_observation_unavailable_once(worker, adapter, expected_root);
    }

    /// One capture: read what the session log gained since the last tick and
    /// emit the newly-observed tail of the realized trajectories (D4:
    /// first observation emits, unchanged emits nothing, change re-emits).
    pub fn tick(&mut self) {
        self.capture(false);
    }

    /// Final capture after a worker exit: undelimited bytes qualify coverage.
    pub fn tick_final(&mut self) {
        self.capture(true);
    }

    fn capture(&mut self, final_capture: bool) {
        let adapter = self.ledger.last_adapter();
        // Fail-closed worker scoping (round-3 / F-02): every new observation
        // must be attached to the worker that produced it. No resolvable
        // worker → no emission — an unscoped line would be ambiguous forever.
        let Some(worker) = self.ledger.last_worker() else {
            return;
        };
        if self.session_worker.as_ref() != Some(&worker) {
            self.session = None;
            self.session_worker = Some(worker.clone());
        }
        let (adapter_name, source) = match adapter.as_deref() {
            // Subprocess adapters whose model lives in a session log on disk.
            Some("claude") | None => ("claude", ModelObservationSource::ClaudeStreamJson),
            Some("codex") => ("codex", ModelObservationSource::CodexSessionMeta),
            // In-process providers emit at their own response seam.
            _ => return,
        };
        let Some(path) = self.resolve_session(adapter_name).or_else(|| {
            self.session
                .as_ref()
                .filter(|s| s.adapter == adapter_name)
                .map(|s| s.path.clone())
        }) else {
            return;
        };
        let prior = if self.session.is_none() {
            self.last_assessment(&worker, adapter_name)
        } else {
            None
        };
        let session = match self.session.take() {
            Some(s) if s.path == path && s.adapter == adapter_name => s,
            Some(mut s) => {
                s.reset(path, adapter_name, true);
                s
            }
            None => SessionLogTail::new(path, adapter_name, prior),
        };
        let session = self.session.insert(session);
        let provenance = cosmon_core::algorithmic_provenance::AlgorithmicProvenance::adapter_silent(
            adapter_name,
        );
        let ledger = &mut self.ledger;
        let _ = ledger.publish_model_assessment(
            &worker,
            adapter_name,
            || {
                let assessment = session.read_new(final_capture);
                Some(ModelAssessmentSnapshot {
                    observation_basis: session.grammar(),
                    generation: session.generation,
                    assessment,
                    final_capture,
                    observed_source: source,
                })
            },
            &provenance,
        );
        if adapter_name == "codex" {
            // The ex-post half of ADR-177 Decision 5, read from the same bytes
            // the model axis already reads. Emitted separately from the model
            // emission below because an effort trajectory can be present while
            // the model trajectory is empty (and vice versa), and neither axis
            // may be inferred from the other.
            self.ledger.emit_new_effort_observations(
                &worker,
                "codex",
                &session.efforts,
                ModelObservationSource::CodexSessionMeta,
            );
        }
    }

    /// The session log to read this tick. Claude's per-cwd directory is small
    /// and is listed every tick; codex's history is walked only while nothing
    /// is resolved and then every [`CODEX_RESOLVE_EVERY_TICKS`].
    fn resolve_session(&mut self, adapter: &str) -> Option<PathBuf> {
        if adapter == "claude" {
            return match self.claude_projects_root.as_deref() {
                Some(root) => resolve_claude_session_by_cwd_under(root, &self.cwd),
                None => resolve_claude_session_by_cwd(&self.cwd),
            };
        }
        if let Some(s) = self.session.as_ref().filter(|s| s.adapter == adapter) {
            if self.ticks_since_resolve < CODEX_RESOLVE_EVERY_TICKS {
                self.ticks_since_resolve += 1;
                return Some(s.path.clone());
            }
        }
        self.ticks_since_resolve = 0;
        if let Some(path) =
            resolve_codex_work_hook_session(&self.state_dir, &self.mol_id, &self.cwd)
        {
            return Some(path);
        }
        resolve_codex_session_by_cwd(&self.cwd)
    }

    /// The session-log root this capture actually searches first.
    #[must_use]
    pub fn session_log_root(
        &self,
        adapter: Option<&str>,
        claude_projects_root: Option<&Path>,
    ) -> Option<PathBuf> {
        if adapter == Some("codex") {
            return codex_work_hook_sessions_dir(&self.state_dir, &self.mol_id)
                .or_else(|| Some(codex_sessions_dir()));
        }
        session_log_root_for_adapter(adapter, claude_projects_root)
    }

    fn last_assessment(
        &self,
        worker: &WorkerId,
        adapter: &str,
    ) -> Option<(ModelEvidenceGeneration, ModelEvidenceAssessment)> {
        let log = cosmon_state::event_log::resolve_events_log_path(&self.state_dir);
        let mut tail = cosmon_state::event_log::EventLogTail::new(log);
        let mut prior = None;
        tail.read_new(|item| {
            if let cosmon_state::event_log::TailItem::Envelope(env) = item {
                if let EventV2::ModelEvidenceAssessed {
                    mol_id,
                    worker_id,
                    adapter_name,
                    generation,
                    assessment,
                    ..
                } = env.event
                {
                    if mol_id == self.mol_id && worker_id == *worker && adapter_name == adapter {
                        prior = Some((generation, assessment));
                    }
                }
            }
        })
        .ok()?;
        prior
    }
}

impl SessionLogTail {
    fn new(
        path: PathBuf,
        adapter: &str,
        prior: Option<(ModelEvidenceGeneration, ModelEvidenceAssessment)>,
    ) -> Self {
        let grammar = if adapter == "codex" {
            ModelEvidenceGrammar::Codex
        } else {
            ModelEvidenceGrammar::Claude
        };
        let (generation, prior) =
            prior.map_or((ModelEvidenceGeneration(0), None), |(g, a)| (g, Some(a)));
        Self {
            path,
            adapter: adapter.to_owned(),
            offset: 0,
            efforts: Vec::new(),
            evidence: ModelEvidenceAccumulator::new(grammar),
            generation,
            identity: None,
            prefix: None,
            continuity_lost: false,
            read_failed: false,
            skipping_oversize: false,
            prior,
        }
    }

    fn grammar(&self) -> ModelEvidenceGrammar {
        if self.adapter == "codex" {
            ModelEvidenceGrammar::Codex
        } else {
            ModelEvidenceGrammar::Claude
        }
    }

    fn reset(&mut self, path: PathBuf, adapter: &str, continuity_lost: bool) {
        self.path = path;
        adapter.clone_into(&mut self.adapter);
        self.offset = 0;
        self.efforts.clear();
        self.evidence = ModelEvidenceAccumulator::new(self.grammar());
        self.identity = None;
        self.prefix = None;
        self.skipping_oversize = false;
        self.continuity_lost |= continuity_lost;
        self.generation.0 = self.generation.0.saturating_add(1);
    }

    /// Parse the complete lines appended since the last read, in bounded
    /// slices, and extend the trajectories. A file that shrank (rewritten)
    /// is re-read from the start.
    fn read_new(&mut self, final_capture: bool) -> ModelEvidenceAssessment {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let Ok(mut file) = std::fs::File::open(&self.path) else {
            self.read_failed = true;
            return self.snapshot(final_capture, &[]);
        };
        let Ok(meta) = file.metadata() else {
            self.read_failed = true;
            return self.snapshot(final_capture, &[]);
        };
        let len = meta.len();
        let identity = session_file_identity(&meta);
        let changed = self.identity.is_some_and(|old| old != identity)
            || len < self.offset
            || (self.offset > 0
                && self.prefix.is_some()
                && source_prefix(&mut file, self.offset).ok() != self.prefix);
        if changed {
            self.reset(self.path.clone(), &self.adapter.clone(), true);
        }
        self.identity = Some(identity);
        if len == self.offset {
            if self.read_failed {
                self.generation.0 = self.generation.0.saturating_add(1);
            }
            self.read_failed = false;
            return self.snapshot(final_capture, &[]);
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            self.read_failed = true;
            return self.snapshot(final_capture, &[]);
        }
        let mut remaining = len - self.offset;
        let mut buf: Vec<u8> = Vec::new();
        while remaining > 0 {
            let want = usize::try_from(remaining)
                .unwrap_or(SESSION_READ_CHUNK)
                .min(SESSION_READ_CHUNK);
            let start = buf.len();
            buf.resize(start + want, 0);
            let Ok(got) = file.read(&mut buf[start..]) else {
                self.read_failed = true;
                return self.snapshot(final_capture, &buf[..start]);
            };
            note_session_log_bytes_read(got as u64);
            buf.truncate(start + got);
            if got == 0 {
                self.read_failed = true;
                break;
            }
            remaining -= got as u64;
            if self.skipping_oversize {
                if let Some(end) = buf.iter().position(|b| *b == b'\n') {
                    self.offset += end as u64 + 1;
                    buf.drain(..=end);
                    self.skipping_oversize = false;
                } else {
                    self.offset += buf.len() as u64;
                    buf.clear();
                    continue;
                }
            }
            // Parse up to the last complete line; carry the torn remainder.
            let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
                if buf.len() >= SESSION_READ_CHUNK * 4 {
                    self.evidence
                        .note_input_loss(ModelEvidenceInputLoss::OversizeRecord);
                    self.offset += buf.len() as u64;
                    buf.clear();
                    self.skipping_oversize = true;
                }
                continue;
            };
            for line in buf[..=end].split_inclusive(|b| *b == b'\n') {
                if line.len() >= SESSION_READ_CHUNK * 4 {
                    self.evidence
                        .note_input_loss(ModelEvidenceInputLoss::OversizeRecord);
                } else {
                    self.absorb(line);
                }
            }
            self.offset += end as u64 + 1;
            buf.drain(..=end);
        }
        self.prefix = source_prefix(&mut file, self.offset).ok();
        if remaining == 0 {
            if self.read_failed {
                self.generation.0 = self.generation.0.saturating_add(1);
            }
            self.read_failed = false;
        }
        self.snapshot(final_capture, &buf)
    }

    fn absorb(&mut self, bytes: &[u8]) {
        self.evidence.push(bytes);
        let text = String::from_utf8_lossy(bytes);
        if self.adapter == "codex" {
            extend_collapsed(
                &mut self.efforts,
                realized_efforts_from_codex_session(&text),
            );
        }
    }

    fn snapshot(&mut self, final_capture: bool, trailing: &[u8]) -> ModelEvidenceAssessment {
        let mut evidence = self.evidence.clone();
        evidence.push(trailing);
        if self.read_failed {
            evidence.note_input_loss(ModelEvidenceInputLoss::ReadFailure);
        }
        if self.continuity_lost {
            evidence.note_input_loss(ModelEvidenceInputLoss::ContinuityLost);
        }
        let mut assessment = if final_capture {
            evidence.finish()
        } else {
            evidence.assessment()
        };
        if let Some(prior) = if self.read_failed {
            None
        } else {
            self.prior.take()
        } {
            let repaired_read = matches!(&prior.coverage,
                ModelEvidenceCoverage::Degraded(reasons)
                    if reasons.iter().all(|reason| *reason == ModelEvidenceReason::ReadFailure));
            if repaired_read && !matches!(assessment.coverage, ModelEvidenceCoverage::Degraded(_)) {
                self.generation.0 = self.generation.0.saturating_add(1);
            } else if assessment.complete_bytes < prior.complete_bytes
                || (matches!(prior.coverage, ModelEvidenceCoverage::Degraded(_))
                    && !matches!(assessment.coverage, ModelEvidenceCoverage::Degraded(_)))
            {
                self.continuity_lost = true;
                self.generation.0 = self.generation.0.saturating_add(1);
                assessment = self.snapshot(final_capture, trailing);
            }
        }
        assessment
    }
}

fn source_prefix(file: &mut std::fs::File, boundary: u64) -> std::io::Result<[u8; 32]> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut hasher = Sha256::new();
    let head = boundary.min(4096) as usize;
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0; head];
    file.read_exact(&mut buf)?;
    hasher.update(&buf);
    if boundary > head as u64 {
        let tail = boundary.min(4096) as usize;
        file.seek(SeekFrom::Start(boundary - tail as u64))?;
        buf.resize(tail, 0);
        file.read_exact(&mut buf)?;
        hasher.update(&buf);
    }
    Ok(hasher.finalize().into())
}

fn session_file_identity(meta: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

/// Append an already-collapsed trajectory, collapsing across the seam.
fn extend_collapsed<T: PartialEq>(into: &mut Vec<T>, more: Vec<T>) {
    for item in more {
        if into.last() != Some(&item) {
            into.push(item);
        }
    }
}

/// The session-log **root directory** the realized-model observer will read
/// for a dispatch run by `adapter`, given the Claude `projects/` root this process was told to
/// use (`None` = resolve from the environment).
///
/// This is the directory whose *absence* means no observation can ever
/// arrive — the thing the watcher checks so it can say so instead of ticking
/// in silence (task-20260727-3f46). `None` is returned for adapters that keep
/// no session log on disk (the in-process providers): there is no root to
/// miss, so there is nothing to report.
///
/// Note this is the shared root (`…/projects`, `~/.codex/sessions`), not the
/// per-`cwd` subdirectory. The subdirectory is legitimately absent for the
/// first seconds of every run — the worker creates it when it writes its
/// first turn — so treating *its* absence as a broken seam would cry wolf on
/// every healthy dispatch.
///
/// The adapter is passed in rather than looked up: the watcher already holds
/// it in its incremental journal fold and must not re-parse the journal to
/// learn it again (issue #116).
#[must_use]
pub fn session_log_root_for_adapter(
    adapter: Option<&str>,
    claude_projects_root: Option<&Path>,
) -> Option<PathBuf> {
    match adapter {
        Some("claude") | None => {
            Some(claude_projects_root.map_or_else(claude_projects_dir, Path::to_path_buf))
        }
        Some("codex") => Some(codex_sessions_dir()),
        _ => None,
    }
}

/// The worker most recently spawned for `mol_id` (the current attempt), from the
/// last [`EventV2::WorkerSpawned`]. Scopes the emitted observations (F-02).
///
/// One-shot form for callers that do not hold a [`RealizedCapture`]; it
/// parses the whole journal, so nothing that ticks may call it (issue #116).
#[must_use]
pub fn last_worker_for(state_dir: &Path, mol_id: &MoleculeId) -> Option<WorkerId> {
    let log_path = cosmon_state::event_log::resolve_events_log_path(state_dir);
    let envelopes = cosmon_state::event_log::read_all(&log_path).ok()?;
    envelopes.into_iter().rev().find_map(|env| match env.event {
        EventV2::WorkerSpawned {
            molecule: Some(ref m),
            worker_id,
            ..
        } if m == mol_id => Some(worker_id),
        _ => None,
    })
}

/// Resolve the claude session `*.jsonl` for a worker whose `cwd` is known: the
/// most-recently-modified log under `~/.claude/projects/{sanitize(cwd)}/`.
fn resolve_claude_session_by_cwd(cwd: &Path) -> Option<PathBuf> {
    resolve_claude_session_by_cwd_under(&claude_projects_dir(), cwd)
}

/// [`resolve_claude_session_by_cwd`] against an explicitly named `projects/`
/// root — the watcher's path, where the root comes from the dispatcher rather
/// than from this process's environment.
fn resolve_claude_session_by_cwd_under(projects_root: &Path, cwd: &Path) -> Option<PathBuf> {
    most_recent_jsonl(&projects_root.join(sanitize_path(&cwd.to_string_lossy())))
}

/// Resolve the codex session `rollout-*.jsonl` for a worker whose `cwd` is
/// known: the most-recently-modified log under `~/.codex/sessions/**` whose
/// `session_meta.payload.cwd` equals `cwd`. codex writes no pid sidecar, so the
/// worktree `cwd` recorded in `session_meta` is the only join key.
///
/// **Multiple sessions per cwd** (resume, retry, a second `codex` run in the
/// same worktree): the most-recent-mtime session wins. The mtime of an
/// append-only log tracks its last write, so the session currently being
/// written — the live worker's — always outranks finished ones. An abandoned
/// earlier attempt is at worst under-reported, never double-counted; the
/// energy shown is that of the *current* attempt, matching what the claude
/// chain reports through its pid sidecar.
fn resolve_codex_session_by_cwd(cwd: &Path) -> Option<PathBuf> {
    resolve_codex_session_by_cwd_under(&codex_sessions_dir(), cwd)
}

/// The molecule-owned Codex session root created by a `cs work` launch.
fn codex_work_hook_sessions_dir(state_dir: &Path, mol_id: &MoleculeId) -> Option<PathBuf> {
    let home =
        cosmon_state::archive::resolve_molecule_dir(state_dir, mol_id)?.join("codex-work-home");
    home.is_dir().then(|| home.join("sessions"))
}

/// Resolve a rollout from the molecule-owned home before any ambient home.
fn resolve_codex_work_hook_session(
    state_dir: &Path,
    mol_id: &MoleculeId,
    cwd: &Path,
) -> Option<PathBuf> {
    resolve_codex_session_by_cwd_under(&codex_work_hook_sessions_dir(state_dir, mol_id)?, cwd)
}

/// Resolve a Codex rollout under an explicitly named session root.
///
/// Candidates are ordered by mtime before their small JSONL header is read,
/// so the live rollout normally resolves after one file open.  The previous
/// implementation read every complete rollout in the user's history on every
/// refresh; on the issue #87 reproducer that meant 1,751 files / 4.8 GB for a
/// single energy cell.
fn resolve_codex_session_by_cwd_under(root: &Path, cwd: &Path) -> Option<PathBuf> {
    let target = cwd.to_string_lossy().into_owned();
    resolve_codex_sessions_by_cwd_under(root, &HashSet::from([target.clone()])).remove(&target)
}

/// Resolve the newest rollout for every requested cwd in one history pass.
///
/// Files are inspected newest first, so the first header for a cwd wins and
/// scanning stops once every target has a match. This is the batched form used
/// by a fleet refresh: one session inventory and one small-header read per
/// candidate, rather than one complete inventory per Codex worker.
fn resolve_codex_sessions_by_cwd_under(
    root: &Path,
    targets: &HashSet<String>,
) -> HashMap<String, PathBuf> {
    if targets.is_empty() {
        return HashMap::new();
    }
    let mut remaining = targets.clone();
    let mut resolved = HashMap::new();
    for path in codex_session_files_under(root) {
        if remaining.is_empty() {
            break;
        }
        let Some(cwd) = codex_session_cwd(&path) else {
            continue;
        };
        if remaining.remove(&cwd) {
            resolved.insert(cwd, path);
        }
    }
    resolved
}

/// Whether a codex session log's `session_meta` line names `cwd` as its
/// working directory (`payload.cwd`, with a top-level `cwd` fallback).
#[cfg(test)]
fn codex_session_matches_cwd(content: &str, cwd: &str) -> bool {
    for line in content.lines().take(8) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("type").and_then(serde_json::Value::as_str) != Some("session_meta") {
            continue;
        }
        let found = value
            .get("payload")
            .and_then(|p| p.get("cwd"))
            .or_else(|| value.get("cwd"))
            .and_then(serde_json::Value::as_str);
        return found == Some(cwd);
    }
    false
}

/// Read the cwd from a rollout's small `session_meta` header only.
fn codex_session_cwd(path: &Path) -> Option<String> {
    use std::io::BufRead as _;

    let file = std::fs::File::open(path).ok()?;
    for line in std::io::BufReader::new(file).lines().take(8).flatten() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(serde_json::Value::as_str) != Some("session_meta") {
            continue;
        }
        return value
            .get("payload")
            .and_then(|payload| payload.get("cwd"))
            .or_else(|| value.get("cwd"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
    }
    None
}

/// All Codex rollout files beneath `root`, newest first.
fn codex_session_files_under(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    // Decorate once before sorting. Calling `metadata` from `sort_by_key`
    // recomputes the key throughout the sort; one stat per file is enough.
    let mut dated: Vec<_> = out
        .into_iter()
        .map(|path| {
            let modified = path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    dated.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    dated.into_iter().map(|(_, path)| path).collect()
}

/// The most-recently-modified `*.jsonl` directly inside `dir`, or `None` when
/// the directory is absent/empty.
fn most_recent_jsonl(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "jsonl") {
            let mtime = path
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mtime >= *t) {
                best = Some((mtime, path));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// `~/.codex/sessions/` directory.
#[must_use]
pub fn codex_sessions_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".codex").join("sessions")
}

/// Resolve the tmux pane PID for a worker by probing all sockets.
#[must_use]
pub fn resolve_tmux_pid(
    backends: &[cosmon_transport::TmuxBackend],
    worker_id: &WorkerId,
) -> Option<u32> {
    for be in backends {
        let Ok(output) = std::process::Command::new("tmux")
            .args(["-L", be.socket(), "display-message", "-t"])
            .arg(worker_id.as_str())
            .args(["-p", "#{pane_pid}"])
            .output()
        else {
            continue;
        };
        if output.status.success() {
            let pid_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if let Ok(pid) = pid_str.parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

/// Read `~/.claude/sessions/{pid}.json` → `(sessionId, cwd)`.
#[must_use]
pub fn read_claude_pid_file(pid: u32) -> Option<(String, String)> {
    let path = claude_sessions_dir().join(format!("{pid}.json"));
    let content = std::fs::read_to_string(path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    let session_id = json.get("sessionId")?.as_str()?.to_string();
    let cwd = json.get("cwd")?.as_str()?.to_string();
    Some((session_id, cwd))
}

/// Encode a filesystem path the same way Claude Code does
/// (non-alphanumeric → `-`). Mirrors `sanitizePath()` in Claude Code's
/// `sessionStoragePortable.ts`.
#[must_use]
pub fn sanitize_path(path: &str) -> String {
    cosmon_core::session_thread::sanitise_agent_path(path)
}

/// The Claude Code **configuration root** — the directory that holds
/// `projects/` and `sessions/`.
///
/// Precedence mirrors Claude Code's own, and that is the whole point:
/// `CLAUDE_CONFIG_DIR` when it is set to a non-empty value, `$HOME/.claude`
/// otherwise. cosmon *itself* exports `CLAUDE_CONFIG_DIR` onto every worker it
/// spawns (multi-account routing via `cb`, and every container deployment),
/// so a resolver that hardcoded `$HOME/.claude` looked for the session log in
/// a directory that does not exist while the real one sat one level over —
/// silently losing the realized-model observation for the whole life of the
/// run (task-20260727-3f46; measured in a Colima container where
/// `$HOME/.claude` was absent entirely).
///
/// Note the asymmetry with `$HOME`: an unset `HOME` falls back to `"."`
/// (historical behaviour, kept), while an *empty* `CLAUDE_CONFIG_DIR` is
/// treated as unset — an empty path would resolve to `/projects` at the
/// filesystem root, which is never what an operator means.
#[must_use]
pub fn claude_config_dir() -> PathBuf {
    match std::env::var("CLAUDE_CONFIG_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".claude")
        }
    }
}

/// The Claude Code `sessions/` directory (pid sidecars), under
/// [`claude_config_dir`].
#[must_use]
pub fn claude_sessions_dir() -> PathBuf {
    claude_config_dir().join("sessions")
}

/// The Claude Code `projects/` directory (session logs), under
/// [`claude_config_dir`].
#[must_use]
pub fn claude_projects_dir() -> PathBuf {
    claude_config_dir().join("projects")
}

/// The `projects/` directory of an **explicitly named** Claude configuration
/// root — the value `cs tackle` resolved for this dispatch and handed to the
/// watcher on its command line.
///
/// The detached watcher cannot re-derive the worker's config dir from its own
/// environment: when the account came from `cb next`, the directory is
/// `~/.claude-accounts/<email>/` and appears in no environment variable the
/// watcher inherits. So the dispatcher tells it, and this is where that
/// answer is turned into a path.
#[must_use]
pub fn claude_projects_dir_under(config_dir: &Path) -> PathBuf {
    config_dir.join("projects")
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Shared fixtures for the realized-model capture tests — used by this
    //! module's tests and by `cmd::realized_watch`'s: journal seeding, a
    //! Running molecule skeleton, crash simulation, fleet-worker registration,
    //! and the serialized `HOME` swap (capture resolves session logs under
    //! `$HOME`, so tests that redirect it must not overlap).

    use super::*;
    use std::sync::Mutex;

    /// Serializes every test that swaps `HOME` to a fixture root.
    pub(crate) static HOME_LOCK: Mutex<()> = Mutex::new(());

    /// Take the `HOME` serialization lock **and neutralize
    /// `CLAUDE_CONFIG_DIR`** for the duration of the test.
    ///
    /// Since task-20260727-3f46 the session-log root honours
    /// `CLAUDE_CONFIG_DIR` in preference to `$HOME/.claude` — correctly, since
    /// that is what Claude Code itself does. But it means a test that
    /// redirects `HOME` to a fixture no longer controls the resolution: on any
    /// developer machine that exports `CLAUDE_CONFIG_DIR` (this fleet's own
    /// multi-account setup does), the fixture would be ignored and the test
    /// would read the operator's real logs. The guard removes the variable on
    /// acquire and restores it on drop, so a fixture `HOME` means what it says.
    pub(crate) fn home_guard() -> HomeGuard {
        // Poisoning is expected here: a test that panics mid-swap leaves the
        // mutex poisoned, and every later test would fail for a reason that
        // has nothing to do with it. The lock serializes; it guards no
        // invariant a panic could have broken.
        let lock = HOME_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::env::var_os("CLAUDE_CONFIG_DIR");
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        HomeGuard {
            _lock: lock,
            previous,
        }
    }

    /// RAII guard returned by [`home_guard`]: holds the serialization lock and
    /// restores the ambient `CLAUDE_CONFIG_DIR` when the test ends.
    pub(crate) struct HomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(v) => std::env::set_var("CLAUDE_CONFIG_DIR", v),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
        }
    }

    /// Seed the dispatch journal: `AdapterSelected` + `WorkerSpawned`.
    pub(crate) fn seed_dispatch(state_dir: &Path, mol: &MoleculeId, adapter: &str, worker: &str) {
        let log = cosmon_state::event_log::resolve_events_log_path(state_dir);
        cosmon_state::event_log::emit_one(
            &log,
            EventV2::AdapterSelected {
                mol_id: mol.clone(),
                adapter_name: adapter.to_owned(),
                selected_at: chrono::Utc::now(),
                selection_source: cosmon_core::event_v2::AdapterSelectionSource::Cli {
                    flag: adapter.to_owned(),
                },
                role_hint: None,
                loop_ownership: Default::default(),
            },
            None,
        )
        .unwrap();
        cosmon_state::event_log::emit_one(
            &log,
            EventV2::WorkerSpawned {
                transport: None,
                worker_id: WorkerId::new(worker).unwrap(),
                molecule: Some(mol.clone()),
                session_name: "sess".to_owned(),
                role: "polecat".to_owned(),
                adapter_name: adapter.to_owned(),
                loop_ownership: Default::default(),
            },
            None,
        )
        .unwrap();
    }

    /// Persist a minimal Running molecule so status-driven loops (`cs wait`,
    /// the realized watcher) see a live run.
    pub(crate) fn seed_running_molecule(
        state_dir: &Path,
        mol: &MoleculeId,
    ) -> cosmon_filestore::FileStore {
        use std::collections::{BTreeSet, HashMap};
        let store = cosmon_filestore::FileStore::new(state_dir);
        let data = cosmon_state::MoleculeData {
            harvest_reason: None,
            id: mol.clone(),
            fleet_id: cosmon_core::id::FleetId::new("default").unwrap(),
            formula_id: cosmon_core::id::FormulaId::new("task-work").unwrap(),
            status: cosmon_core::molecule::MoleculeStatus::Running,
            variables: HashMap::new(),
            assigned_worker: Some(WorkerId::new("worker-1").unwrap()),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            total_steps: 1,
            current_step: 0,
            completed_steps: vec![],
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
            tags: BTreeSet::new(),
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
        };
        use cosmon_state::StateStore as _;
        store.save_molecule(mol, &data).unwrap();
        store
    }

    /// Probe one registered worker's energy through the **production** batch
    /// path ([`super::load_worker_energy`]): fold the journal once, resolve
    /// the adapter from that fold, then probe. Tests use this rather than a
    /// bespoke single-shot probe so they exercise exactly the code `cs peek`
    /// runs — including [`super::fold_last_adapters`] and the
    /// adapter-routing it feeds [`super::probe_worker_energy_with_adapter`].
    pub(crate) fn probe_one_worker_energy(
        state_dir: &Path,
        worker: &str,
    ) -> Option<super::WorkerEnergy> {
        use cosmon_state::StateStore as _;
        let store = cosmon_filestore::FileStore::new(state_dir);
        let fleet = store.load_fleet().unwrap();
        super::load_worker_energy(state_dir, &[], &fleet)
            .get(&WorkerId::new(worker).unwrap())
            .cloned()
    }

    /// Register `worker` on the fleet with its working directory recorded
    /// relative to the project root — exactly what `cs tackle`'s
    /// `register_tackle_worker` persists, and the join key the post-mortem
    /// capture falls back to when no pane answers.
    pub(crate) fn register_fleet_worker(
        state_dir: &Path,
        mol: &MoleculeId,
        worker: &str,
        repo_rel: &str,
    ) {
        use cosmon_state::StateStore as _;
        let store = cosmon_filestore::FileStore::new(state_dir);
        let mut fleet = store.load_fleet().unwrap_or_default();
        let mut data = cosmon_state::WorkerData::new(
            WorkerId::new(worker).unwrap(),
            cosmon_core::id::AgentId::new("tackle").unwrap(),
            cosmon_core::agent::AgentRole::Implementation,
            cosmon_core::clearance::Clearance::Write,
            cosmon_core::worker::WorkerStatus::Active,
        );
        data.repo = Some(repo_rel.to_owned());
        data.current_molecule = Some(mol.clone());
        fleet.workers.insert(WorkerId::new(worker).unwrap(), data);
        store.save_fleet(&fleet).unwrap();
    }

    /// Simulate the worker's death on the journal (pane died, exit 137).
    pub(crate) fn crash_worker(state_dir: &Path, mol: &MoleculeId) {
        let log = cosmon_state::event_log::resolve_events_log_path(state_dir);
        cosmon_state::event_log::emit_one(
            &log,
            EventV2::WorkerExited {
                molecule_id: mol.clone(),
                exit_code: Some(137),
                reason: "pane_died".to_owned(),
            },
            None,
        )
        .unwrap();
    }

    /// Fold the molecule-scoped journal into an [`AdapterAttribution`].
    pub(crate) fn fold_from_log(
        state_dir: &Path,
        mol: &MoleculeId,
    ) -> cosmon_core::adapter_attribution::AdapterAttribution {
        let log = cosmon_state::event_log::resolve_events_log_path(state_dir);
        let events: Vec<EventV2> = cosmon_state::event_log::read_all(&log)
            .unwrap()
            .into_iter()
            .filter(|e| e.event.molecule_id() == Some(mol))
            .map(|e| e.event)
            .collect();
        cosmon_core::adapter_attribution::AdapterAttribution::fold(&events)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    /// The batched fold keeps only the **last** `AdapterSelected` per
    /// molecule (forward scan, overwrite), and each molecule is independent.
    /// This is the map `load_worker_energy` reads instead of re-scanning the
    /// whole journal per worker.
    #[test]
    fn fold_last_adapters_keeps_last_selection_per_molecule() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_dir = tmp.path();
        let a = MoleculeId::new("task-20260720-aaaa").unwrap();
        let b = MoleculeId::new("task-20260720-bbbb").unwrap();

        // `a` is re-selected (claude → codex); `b` is selected once.
        seed_dispatch(state_dir, &a, "claude", "w-a1");
        seed_dispatch(state_dir, &b, "codex", "w-b1");
        seed_dispatch(state_dir, &a, "codex", "w-a2");

        let map = fold_last_adapters(state_dir);
        assert_eq!(map.get(&a).map(String::as_str), Some("codex"), "last wins");
        assert_eq!(map.get(&b).map(String::as_str), Some("codex"));
        assert_eq!(map.len(), 2);
    }

    /// A molecule with no recorded selection is absent from the fold, so the
    /// caller's `adapters.get(m)` yields `None` — the legacy "treat as
    /// claude" path, exactly as `last_adapter_for` returned `None` before.
    #[test]
    fn fold_last_adapters_omits_molecules_without_a_selection() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(fold_last_adapters(tmp.path()).is_empty());
    }

    /// Non-regression on the **fold cost** (task-20260720-6699): reading
    /// energy for a fleet of many workers must fold the journal *once*, not
    /// once per worker. The previous shape re-parsed the whole `events.jsonl`
    /// inside the worker loop — an `O(W × J)` blowup that made `cs peek` take
    /// ~11 s on an aged galaxy (94 workers × an 80k-line journal). Here a
    /// 64-worker fleet over a ~4k-line journal would fold ~256k envelopes
    /// under the old shape and ~4k under the batched one; the coarse ceiling
    /// separates the two by more than an order of magnitude without asserting
    /// a brittle absolute latency.
    #[test]
    fn load_worker_energy_does_not_scale_with_worker_count() {
        use std::time::Instant;

        let tmp = tempfile::TempDir::new().unwrap();
        let state_dir = tmp.path();

        // 64 workers, each on its own molecule with a recorded selection.
        // `claude` with no live pane resolves to `None` fast (no pid
        // sidecar), so per-worker cost is dominated purely by the journal
        // read the fix removes.
        const WORKERS: usize = 64;
        let mut fleet = cosmon_state::Fleet::default();
        for i in 0..WORKERS {
            let mol = MoleculeId::new(&format!("task-20260720-{i:04x}")).unwrap();
            seed_dispatch(state_dir, &mol, "claude", &format!("w-{i:04}"));
            let wid = WorkerId::new(&format!("w-{i:04}")).unwrap();
            let mut data = cosmon_state::WorkerData::new(
                wid.clone(),
                cosmon_core::id::AgentId::new("polecat").unwrap(),
                cosmon_core::agent::AgentRole::Implementation,
                cosmon_core::clearance::Clearance::Write,
                cosmon_core::worker::WorkerStatus::Active,
            );
            data.current_molecule = Some(mol);
            fleet.workers.insert(wid, data);
        }
        {
            use cosmon_state::StateStore as _;
            cosmon_filestore::FileStore::new(state_dir)
                .save_fleet(&fleet)
                .unwrap();
        }

        let started = Instant::now();
        let energy = load_worker_energy(state_dir, &[], &fleet);
        let elapsed = started.elapsed();

        // No live sessions, so no energy resolves — the point is the fold
        // cost, not the token values.
        assert!(energy.is_empty());
        // The batched fold is milliseconds; the `O(W × J)` regression would
        // be well into the seconds on this fixture. A 3 s ceiling is far
        // above the batched path on any CI host yet far below the quadratic
        // shape.
        assert!(
            elapsed.as_secs() < 3,
            "load_worker_energy folded the journal per worker again \
             (took {elapsed:?} for {WORKERS} workers) — the O(W × J) \
             regression is back",
        );
    }

    #[test]
    fn sanitize_path_replaces_non_alphanumeric() {
        assert_eq!(
            sanitize_path("/Users/e/dev/projects/cosmon"),
            "-Users-e-dev-projects-cosmon"
        );
    }

    #[test]
    fn codex_session_matches_cwd_reads_session_meta_payload() {
        let content = concat!(
            r#"{"type":"session_meta","payload":{"cwd":"/work/tree","session_id":"s"}}"#,
            "\n",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-terra"}}"#,
        );
        assert!(codex_session_matches_cwd(content, "/work/tree"));
        assert!(!codex_session_matches_cwd(content, "/other"));
    }

    #[test]
    fn codex_session_matches_cwd_false_without_session_meta() {
        let content = r#"{"type":"turn_context","payload":{"model":"gpt-5"}}"#;
        assert!(!codex_session_matches_cwd(content, "/work/tree"));
    }

    /// The cwd join reads the small session header, not the rollout body.
    /// Invalid UTF-8 after the header is an independent oracle: the former
    /// whole-file `read_to_string` implementation could not resolve this
    /// fixture, while the header reader can do so without touching the tail.
    #[test]
    fn codex_session_resolution_does_not_read_the_rollout_tail() {
        use std::io::Write as _;

        let root = tempfile::TempDir::new().unwrap();
        let day = root.path().join("2026/09/27");
        std::fs::create_dir_all(&day).unwrap();
        let rollout = day.join("rollout-current.jsonl");
        let mut file = std::fs::File::create(&rollout).unwrap();
        file.write_all(
            br#"{"type":"session_meta","payload":{"cwd":"/work/tree","session_id":"s"}}
"#,
        )
        .unwrap();
        file.write_all(&[0xff, 0xfe, 0xfd]).unwrap();

        assert_eq!(
            resolve_codex_session_by_cwd_under(root.path(), Path::new("/work/tree")),
            Some(rollout)
        );
    }

    #[test]
    fn codex_rollout_reader_keeps_usage_when_subscription_tail_has_no_counters() {
        let root = tempfile::TempDir::new().unwrap();
        let rollout = root.path().join("rollout.jsonl");
        std::fs::write(
            &rollout,
            concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-5.6-terra"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":3663232,"cached_input_tokens":3515520,"output_tokens":9813,"reasoning_output_tokens":1903,"total_tokens":3673045}}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":7.0,"window_minutes":10080},"plan_type":"pro"}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let (snapshot, model, _plan) = read_codex_rollout_energy(&rollout).unwrap();
        assert_eq!(snapshot.usage.input_tokens, 3_663_232);
        assert_eq!(snapshot.usage.cached_input_tokens, 3_515_520);
        assert_eq!(snapshot.usage.output_tokens, 9_813);
        assert_eq!(snapshot.usage.reasoning_output_tokens, 1_903);
        assert_eq!(snapshot.subscription.unwrap().used_percent, 7.0);
        assert_eq!(model.as_deref(), Some("gpt-5.6-terra"));
    }

    #[test]
    fn codex_production_reader_preserves_account_scope_and_unavailable_attribution() {
        let root = tempfile::TempDir::new().unwrap();
        let rollout = root.path().join("rollout.jsonl");
        std::fs::write(
            &rollout,
            concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-5.6-terra"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":200,"output_tokens":300,"reasoning_output_tokens":50,"total_tokens":1500}},"rate_limits":{"primary":{"used_percent":42,"window_minutes":300}}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();
        let usage = read_codex_worker_energy(&rollout, &worker)
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.plan.windows.len(), 1);
        assert!(usage
            .plan
            .windows
            .iter()
            .all(|w| w.scope == ObservationScope::Account));
        assert!(matches!(
            usage.plan.worker_attributed,
            Availability::Unavailable {
                reason: UnavailableReason::MissingAttributionEvidence
            }
        ));
    }

    #[test]
    fn codex_production_reader_refreshes_stale_and_reset_windows() {
        let root = tempfile::TempDir::new().unwrap();
        let rollout = root.path().join("rollout.jsonl");
        std::fs::write(
            &rollout,
            concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-5.6-terra"}}"#,
                "\n",
                r#"{"timestamp":"2020-01-01T00:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":200,"output_tokens":300,"reasoning_output_tokens":50,"total_tokens":1500}},"rate_limits":{"primary":{"used_percent":42,"window_minutes":300,"resets_at":1},"secondary":{"used_percent":10,"window_minutes":10080}}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();
        let usage = read_codex_worker_energy(&rollout, &worker)
            .unwrap()
            .usage
            .unwrap();
        let labels = usage
            .plan
            .windows
            .iter()
            .map(cosmon_observability::usage_projection::format_plan_window)
            .collect::<Vec<_>>();
        assert!(
            labels
                .iter()
                .any(|s| s.contains("reset") && !s.contains("42%")),
            "{labels:?}"
        );
        assert!(labels.iter().any(|s| s.contains("stale")), "{labels:?}");
    }

    #[test]
    fn unsupported_token_categories_are_not_reported_as_measured_zero() {
        let worker = WorkerId::new("quartz").unwrap();
        for (provider, category) in [("anthropic", "reasoning"), ("openai", "cache_write")] {
            let record = build_usage_record(
                &worker,
                Path::new("/tmp/sanitized-fixture"),
                provider,
                "fixture",
                100,
                0,
                0,
                10,
                0,
                &[],
                ApiEquivalent::Unavailable {
                    reason: UnavailableReason::NotObserved,
                },
                unavailable_plan(),
                None,
            )
            .unwrap();
            let count = if category == "reasoning" {
                record.tokens.reasoning_output_tokens
            } else {
                record.tokens.cache_write_tokens
            };
            assert!(
                matches!(
                    count,
                    UsageTokenCount::Unavailable {
                        reason: UnavailableReason::Unsupported
                    }
                ),
                "{provider}: {count:?}"
            );
        }
    }

    #[test]
    fn unchanged_rollout_produces_the_same_canonical_observation() {
        let root = tempfile::TempDir::new().unwrap();
        let rollout = root.path().join("rollout.jsonl");
        std::fs::write(
            &rollout,
            concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-5.6-terra"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":200,"output_tokens":300,"reasoning_output_tokens":50,"total_tokens":1500}}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();

        let first = read_codex_worker_energy(&rollout, &worker)
            .unwrap()
            .usage
            .unwrap();
        let second = read_codex_worker_energy(&rollout, &worker)
            .unwrap()
            .usage
            .unwrap();

        assert_eq!(first, second, "an unchanged poll must not emit again");
        assert!(first.tokens.provenance.captured_at.is_some());
    }

    #[test]
    fn worker_energy_tuple_roundtrip() {
        let e = WorkerEnergy {
            input: TokenCount::new(100),
            cached_input: TokenCount::new(40),
            output: TokenCount::new(50),
            reasoning_output: TokenCount::new(20),
            cost: cosmon_observability::EnergyCost::ReferenceUsd { usd: 0.25 },
            api_equivalent: None,
            subscription: None,
            usage: None,
            agy_receipt: None,
            opencode: None,
            dsh: None,
            context_window: Some(1_000),
            latest_turn_input_tokens: Some(80),
        };
        let (i, cached, o, reasoning) = e.token_tuple();
        assert_eq!(i, 100);
        assert_eq!(cached, 40);
        assert_eq!(o, 50);
        assert_eq!(reasoning, 20);
        assert_eq!(e.cost.reference_usd(), Some(0.25));
    }

    #[test]
    fn claude_reader_joins_hook_plan_with_reference_usage() {
        use cosmon_core::plan_observation::{claude_plan, PlanObservationStore, PlanSource};
        use cosmon_state::plan_observation::FilePlanObservationStore;

        let root = tempfile::TempDir::new().unwrap();
        let history = root.path().join("session.jsonl");
        std::fs::write(
            &history,
            concat!(
                r#"{"type":"assistant","message":{"model":"claude-opus-4-6","usage":{"input_tokens":1000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":100}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();
        let captured = chrono::Utc::now();
        let reset = (captured + chrono::Duration::hours(1)).timestamp();
        let raw = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":42,"resets_at":{reset}}}}}}}"#
        );
        let sample = claude_plan(&raw, PlanSource::ClaudeStatusLine, captured);
        let plan_root = root.path().join("plan-observations");
        FilePlanObservationStore::new(plan_root.clone())
            .save(&worker, &sample)
            .unwrap();

        let usage = read_claude_worker_energy(&history, &worker, Some(&plan_root))
            .unwrap()
            .usage
            .unwrap();
        assert!(matches!(
            usage.api_equivalent,
            ApiEquivalent::Estimated { .. }
        ));
        assert_eq!(usage.plan.windows.len(), 1);
        assert_eq!(usage.plan.windows[0].scope, ObservationScope::Account);
        assert_eq!(usage.plan.windows[0].utilization.get(), 0.42);
        assert!(matches!(
            usage.plan.worker_attributed,
            Availability::Unavailable {
                reason: UnavailableReason::MissingAttributionEvidence
            }
        ));
    }

    #[test]
    fn stored_plan_age_and_reset_are_applied_at_the_reader() {
        use cosmon_core::plan_observation::{claude_plan, PlanObservationStore, PlanSource};
        use cosmon_core::usage::Freshness;
        use cosmon_state::plan_observation::FilePlanObservationStore;

        let root = tempfile::TempDir::new().unwrap();
        let history = root.path().join("session.jsonl");
        std::fs::write(
            &history,
            r#"{"type":"assistant","message":{"model":"claude-opus-4-6","usage":{"input_tokens":1000,"output_tokens":100}}}"#,
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();
        let old = chrono::Utc::now() - chrono::Duration::minutes(20);
        let raw = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":42,"resets_at":{}}},"seven_day":{{"used_percentage":15,"resets_at":{}}}}}}}"#,
            (old + chrono::Duration::minutes(5)).timestamp(),
            (old + chrono::Duration::days(1)).timestamp(),
        );
        let root_path = root.path().join("plan-observations");
        FilePlanObservationStore::new(root_path.clone())
            .save(
                &worker,
                &claude_plan(&raw, PlanSource::ClaudeStatusLine, old),
            )
            .unwrap();
        let usage = read_claude_worker_energy(&history, &worker, Some(&root_path))
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.plan.windows.len(), 2);
        assert_eq!(usage.plan.windows[0].freshness, Freshness::Reset);
        assert_eq!(usage.plan.windows[1].freshness, Freshness::Stale);
        assert!(usage
            .plan
            .windows
            .iter()
            .all(|window| window.scope == ObservationScope::Account));
    }

    #[test]
    fn malformed_stored_plan_does_not_disappear_as_an_unobserved_plan() {
        use cosmon_core::plan_observation::{claude_plan, PlanObservationStore, PlanSource};
        use cosmon_state::plan_observation::FilePlanObservationStore;

        let root = tempfile::TempDir::new().unwrap();
        let history = root.path().join("session.jsonl");
        std::fs::write(
            &history,
            r#"{"type":"assistant","message":{"model":"claude-opus-4-6","usage":{"input_tokens":1000,"output_tokens":100}}}"#,
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();
        let plan_root = root.path().join("plan-observations");
        FilePlanObservationStore::new(plan_root.clone())
            .save(
                &worker,
                &claude_plan("{}", PlanSource::ClaudeStatusLine, chrono::Utc::now()),
            )
            .unwrap();
        let path = std::fs::read_dir(&plan_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .unwrap();
        std::fs::write(path, "{").unwrap();
        let usage = read_claude_worker_energy(&history, &worker, Some(&plan_root))
            .unwrap()
            .usage
            .unwrap();
        assert!(matches!(
            usage.plan.applicability,
            PlanApplicability::Unknown {
                reason: UnavailableReason::MalformedSource
            }
        ));
    }

    #[test]
    fn cli_claude_reader_prices_each_realized_model() {
        use std::io::Write as _;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"s","timestamp":"2026-09-28T08:00:00Z","message":{{"model":"claude-opus-4-6","usage":{{"input_tokens":1000000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":100000}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"s","timestamp":"2026-09-28T08:01:00Z","message":{{"model":"claude-sonnet-5","usage":{{"input_tokens":1000000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":100000}}}}}}"#
        )
        .unwrap();
        let session = claudion::parse_session(file.path()).unwrap();
        let (segments, complete) = claude_model_segments(&session);
        let value =
            value_current_segments(&segments, complete, "independent_cli_fixture", "anthropic");
        assert_eq!(legacy_cost_projection(&value).reference_usd(), Some(10.5));
    }

    #[test]
    fn cli_claude_reader_prices_cache_duration_split_from_session_log() {
        use std::io::Write as _;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, r#"{{"type":"assistant","sessionId":"s","message":{{"model":"claude-opus-5-5","usage":{{"input_tokens":0,"cache_creation_input_tokens":1000000,"cache_read_input_tokens":0,"output_tokens":0,"cache_creation":{{"ephemeral_5m_input_tokens":400000,"ephemeral_1h_input_tokens":600000}}}}}}}}"#).unwrap();
        let session = claudion::parse_session(file.path()).unwrap();
        let (segments, complete) = claude_model_segments(&session);
        let value =
            value_current_segments(&segments, complete, "independent_cli_fixture", "anthropic");
        match value {
            ApiEquivalent::Estimated {
                amount_usd,
                coverage: cosmon_core::usage::PricingCoverage::Complete,
                ..
            } => {
                assert!((amount_usd.get() - 6.8).abs() < 1e-12);
            }
            other => panic!("cache split must have complete valuation: {other:?}"),
        }
    }

    // ---- task-20260727-3f46: the session-log root actually used ----------

    /// The defect, stated as a test: cosmon exports `CLAUDE_CONFIG_DIR` onto
    /// the worker it spawns, so the resolver that reads the worker's session
    /// log must honour the same variable. Before the fix it resolved
    /// `$HOME/.claude/projects` unconditionally — a directory that does not
    /// exist at all in a container deployment.
    #[test]
    fn projects_dir_honours_claude_config_dir_over_home() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let routed = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        assert_eq!(claude_projects_dir(), home.path().join(".claude/projects"));
        assert_eq!(claude_sessions_dir(), home.path().join(".claude/sessions"));

        std::env::set_var("CLAUDE_CONFIG_DIR", routed.path());
        assert_eq!(claude_projects_dir(), routed.path().join("projects"));
        assert_eq!(claude_sessions_dir(), routed.path().join("sessions"));

        // An empty value is not a path to the filesystem root — it means
        // "unset", exactly as an absent variable does.
        std::env::set_var("CLAUDE_CONFIG_DIR", "");
        assert_eq!(claude_projects_dir(), home.path().join(".claude/projects"));

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// The same defect end to end, through the real capture core: the worker
    /// wrote its log under the routed config dir and `$HOME/.claude` does not
    /// exist — the exact shape measured in the container. The observation must
    /// still land.
    #[test]
    fn capture_finds_the_session_log_under_a_routed_claude_config_dir() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let routed = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        std::env::set_var("CLAUDE_CONFIG_DIR", routed.path());

        // `$HOME/.claude` is deliberately never created: in the container it
        // did not exist, and the old resolver looked there anyway.
        assert!(!home.path().join(".claude").exists());

        let proj = routed
            .path()
            .join("projects")
            .join(sanitize_path(&cwd.path().to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\"}}\n",
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260727-1f01").unwrap();
        seed_dispatch(state.path(), &mol, "claude", "worker-1");
        capture_realized_from_cwd(state.path(), &mol, cwd.path());

        assert_eq!(
            fold_from_log(state.path(), &mol).realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec![
                "claude-opus-4-8".to_string()
            ]),
        );

        std::env::remove_var("CLAUDE_CONFIG_DIR");
        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// The watcher's path: the root comes from the dispatcher on the command
    /// line, not from this process's environment. This is the `cb next` case,
    /// where the worker's `~/.claude-accounts/<email>/` is named by no
    /// variable the detached child inherits — so an explicit root must
    /// override whatever the environment happens to say.
    #[test]
    fn capture_under_an_explicit_root_ignores_the_ambient_environment() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let decoy = tempfile::TempDir::new().unwrap();
        let account = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        // The environment points somewhere else entirely — and stays wrong.
        std::env::set_var("CLAUDE_CONFIG_DIR", decoy.path());

        let encoded = sanitize_path(&cwd.path().to_string_lossy());
        let real = claude_projects_dir_under(account.path()).join(&encoded);
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(
            real.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-sonnet-5\"}}\n",
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260727-1f02").unwrap();
        seed_dispatch(state.path(), &mol, "claude", "worker-1");
        capture_realized_from_cwd_under(
            state.path(),
            &mol,
            cwd.path(),
            Some(&claude_projects_dir_under(account.path())),
        );

        assert_eq!(
            fold_from_log(state.path(), &mol).realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec![
                "claude-sonnet-5".to_string()
            ]),
            "the explicitly-named root must win over the ambient variable"
        );

        std::env::remove_var("CLAUDE_CONFIG_DIR");
        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    // ---- F-01/F-06 end-to-end: completion-seam capture -------------------
    //
    // fixture session file on disk → `capture_realized_from_cwd` (the real
    // completion seam) → `ModelObserved` on `events.jsonl` → retrospective
    // fold → `compact_cell`. Exercised for claude and codex, which resolve
    // their session by the worker's cwd. HOME is swapped to a fixture root;
    // the swap is serialized so a parallel test never sees the borrowed HOME.

    #[test]
    fn capture_at_completion_claude_end_to_end() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        // Claude wrote a session log under projects/{sanitize(cwd)}/.
        let proj = claude_projects_dir().join(sanitize_path(&cwd.path().to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            concat!(
                r#"{"type":"system","subtype":"init","model":"claude-opus-4-8"}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"claude-opus-4-8"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"claude-sonnet-5"}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260718-c1a1").unwrap();
        seed_dispatch(state.path(), &mol, "claude", "worker-1");
        // Intention pinned opus.
        cosmon_state::events::worker_spawn::emit_model_selected(
            state.path(),
            &mol,
            "claude",
            Some("claude-opus-4-8"),
            cosmon_core::event_v2::ModelSelectionSource::Flag {
                flag: "claude-opus-4-8".to_owned(),
            },
        );

        capture_realized_from_cwd(state.path(), &mol, cwd.path());

        let att = fold_from_log(state.path(), &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec![
                "claude-opus-4-8".to_string(),
                "claude-sonnet-5".to_string(),
            ]),
        );
        // A real quota fallback surfaces as drift in the compact cell.
        assert_eq!(
            att.compact_cell(),
            "claude/claude-opus-4-8~>claude-sonnet-5 [cli]"
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn capture_at_completion_codex_end_to_end() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        // Codex wrote a date-bucketed rollout log; session_meta.payload.cwd is
        // the only join key back to the worker's worktree.
        let sess = codex_sessions_dir().join("2026").join("07").join("18");
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(
            sess.join("rollout-x.jsonl"),
            format!(
                concat!(
                    r#"{{"type":"session_meta","payload":{{"cwd":"{cwd}","session_id":"s"}}}}"#,
                    "\n",
                    r#"{{"type":"turn_context","payload":{{"model":"gpt-5.6-terra"}}}}"#,
                    "\n",
                ),
                cwd = cwd.path().to_string_lossy()
            ),
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260718-c0de").unwrap();
        seed_dispatch(state.path(), &mol, "codex", "worker-1");

        capture_realized_from_cwd(state.path(), &mol, cwd.path());

        let att = fold_from_log(state.path(), &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec!["gpt-5.6-terra".to_string()]),
        );
        // No pin, but a model was observed → shown after adapter with `~>`.
        assert_eq!(att.compact_cell(), "codex~>gpt-5.6-terra [cli]");

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    // ---- Codex energy: adapter-aware probe (idea-20260718-e622) -----------
    //
    // fixture rollout log on disk → `probe_worker_energy` routed by the
    // journal's `AdapterSelected: codex` → cwd join → token parse → pricing
    // → `WorkerEnergy`. The pane is dead in the fixture (no backend), so the
    // cwd resolves through the fleet-recorded worktree — the same
    // post-mortem fallback the realized-model capture uses.

    /// Seed a codex rollout log carrying a `session_meta.cwd` join key, a
    /// `turn_context` model, and one cumulative `token_count` line.
    /// Make `root` a galaxy: `FileStore::project_root()` only derives a root
    /// from a state dir whose galaxy carries a `.cosmon/config.toml`.
    fn write_galaxy_config(root: &Path) {
        std::fs::create_dir_all(root.join(".cosmon")).unwrap();
        std::fs::write(
            root.join(".cosmon").join("config.toml"),
            "[project]\nproject_id = \"fixture-ab12\"\n",
        )
        .unwrap();
    }

    fn seed_codex_rollout(cwd: &Path, model: &str) {
        let sess = codex_sessions_dir().join("2026").join("07").join("19");
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(
            sess.join("rollout-x.jsonl"),
            format!(
                concat!(
                    r#"{{"type":"session_meta","payload":{{"cwd":"{cwd}","session_id":"s"}}}}"#,
                    "\n",
                    r#"{{"type":"turn_context","payload":{{"model":"{model}"}}}}"#,
                    "\n",
                    r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":2000000,"cached_input_tokens":1000000,"output_tokens":100000,"reasoning_output_tokens":40000,"total_tokens":2100000}}}},"rate_limits":{{"primary":{{"used_percent":7.0,"window_minutes":10080}},"plan_type":"pro"}}}}}}"#,
                    "\n",
                ),
                cwd = cwd.to_string_lossy(),
                model = model,
            ),
        )
        .unwrap();
    }

    /// A work-hook launch puts the rollout below the molecule-owned Codex
    /// home, so both operator projections must find it without inheriting
    /// the worker's `CODEX_HOME`.
    #[test]
    fn codex_work_hook_home_projects_usage_and_realized_model() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20261002-217b").unwrap();
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&wt).unwrap();
        let store = seed_running_molecule(&state_dir, &mol);
        // A matching ambient rollout is deliberately present: the
        // molecule-owned source must win, not merely act as a fallback.
        seed_codex_rollout(&wt, "gpt-7-hypothetical");
        let sessions = store
            .molecule_dir(&mol)
            .join("codex-work-home/sessions/2026/10/02");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-synthetic.jsonl"),
            format!(
                concat!(
                    r#"{{"type":"session_meta","payload":{{"cwd":"{cwd}","session_id":"synthetic"}}}}"#,
                    "\n",
                    r#"{{"type":"turn_context","payload":{{"model":"gpt-5.3-codex"}}}}"#,
                    "\n",
                    r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1200,"cached_input_tokens":200,"output_tokens":300,"reasoning_output_tokens":100,"total_tokens":1500}}}}}}}}"#,
                    "\n",
                ),
                cwd = wt.to_string_lossy(),
            ),
        )
        .unwrap();

        seed_dispatch(&state_dir, &mol, "codex", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );
        capture_realized_from_cwd(&state_dir, &mol, &wt);

        let energy = probe_one_worker_energy(&state_dir, "worker-1")
            .expect("peek must read usage from the molecule-owned Codex home");
        assert_eq!(energy.token_tuple(), (1_200, 200, 300, 100));
        assert_eq!(
            fold_from_log(&state_dir, &mol).realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec!["gpt-5.3-codex".to_owned()]),
            "observe must read model evidence from the molecule-owned Codex home"
        );

        match previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
    }

    /// A codex dispatch fills the row with real tokens and a
    /// realized-model-priced cost — same fidelity class as a claude row.
    #[test]
    fn codex_worker_energy_probes_tokens_and_priced_cost() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20260719-e401").unwrap();
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        seed_codex_rollout(&wt, "gpt-5.3-codex");

        seed_dispatch(&state_dir, &mol, "codex", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );

        let energy = probe_one_worker_energy(&state_dir, "worker-1")
            .expect("codex energy must resolve through the recorded worktree");
        let (input, cached, output, reasoning) = energy.token_tuple();
        assert_eq!(input, 2_000_000, "input includes the cached portion");
        assert_eq!(cached, 1_000_000);
        assert_eq!(output, 100_000);
        assert_eq!(reasoning, 40_000);
        // 1M fresh × $1.75 + 1M cached × $0.175 + 100k out × $14 = $3.325.
        assert_eq!(energy.cost.reference_usd(), Some(3.325));
        assert_eq!(
            energy.subscription.as_ref().map(|usage| usage.used_percent),
            Some(7.0)
        );
        assert!(matches!(
            energy.api_equivalent,
            Some(ApiEquivalent::Estimated {
                coverage: cosmon_core::usage::PricingCoverage::Partial { ref missing },
                ..
            }) if missing == &["gpt-5.3-codex:cache_write_unavailable"]
        ));

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// Honest floor: an unpriced model keeps the real token counts and
    /// carries an explicit unknown cost, never the numeric value zero.
    #[test]
    fn codex_worker_energy_unpriced_model_keeps_tokens_unknown_cost() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20260719-e402").unwrap();
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        seed_codex_rollout(&wt, "gpt-7-hypothetical");

        seed_dispatch(&state_dir, &mol, "codex", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );

        let energy = probe_one_worker_energy(&state_dir, "worker-1")
            .expect("tokens stay computable for an unpriced model");
        let (input, cached, output, reasoning) = energy.token_tuple();
        assert_eq!(input, 2_000_000);
        assert_eq!(cached, 1_000_000);
        assert_eq!(output, 100_000);
        assert_eq!(reasoning, 40_000);
        assert_eq!(energy.cost, cosmon_observability::EnergyCost::Unknown);

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// A claude dispatch never takes the codex branch: with no live pane and
    /// no pid sidecar the claude chain resolves to `None`, even when a codex
    /// rollout log happens to name the same cwd.
    #[test]
    fn claude_worker_never_reads_codex_rollout() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20260719-e403").unwrap();
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        seed_codex_rollout(&wt, "gpt-5.6-terra");

        seed_dispatch(&state_dir, &mol, "claude", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );

        let energy = probe_one_worker_energy(&state_dir, "worker-1");
        assert!(
            energy.is_none(),
            "claude chain must stay on the pid-sidecar path"
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    // ---- COND-1 (round-3 / F-01): runtime capture + crash durability ------
    //
    // The normative cadence (D4) is "first assistant turn, not teardown". The
    // runtime consumer rides the poll tick of `cs wait` / `cs run`
    // (`wait_for_status_with_metrics_probed` / `Runtime::with_tick_probe`), so
    // the observation is on `events.jsonl` while the worker is still running.
    // These tests drive the REAL wait loop against a real `FileStore` and the
    // real capture core, then crash the worker (WorkerExited, never
    // `MoleculeCompleted`) and prove the observation is durable — with
    // `cs peek` never involved.

    /// Claude: the FIRST model-bearing turn is captured by the runtime poll
    /// (real `cs wait` loop, probed per tick) → the worker crashes before any
    /// `cs complete` → the observation is durable and the fold renders it.
    #[test]
    fn runtime_first_turn_observation_survives_claude_crash_before_complete() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        // The worker has produced exactly ONE model-bearing turn so far — the
        // session is mid-run, nowhere near teardown.
        let proj = claude_projects_dir().join(sanitize_path(&cwd.path().to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\"}}\n",
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260718-11f1").unwrap();
        let store = seed_running_molecule(state.path(), &mol);
        seed_dispatch(state.path(), &mol, "claude", "worker-1");

        // Drive the REAL runtime seam: the wait poll loop, with the capture as
        // its per-poll probe (exactly what `cs wait` wires). The molecule
        // stays Running, so the wait times out — but the probe has fired
        // during the run.
        let err = cosmon_state::wait::wait_for_status_with_metrics_probed(
            &store,
            state.path(),
            &mol,
            &[cosmon_core::molecule::MoleculeStatus::Completed],
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(1),
            || capture_realized_from_cwd(state.path(), &mol, cwd.path()),
        )
        .expect_err("worker is still running — the wait must time out");
        assert!(matches!(err, cosmon_state::wait::WaitError::Timeout { .. }));

        // The observation landed DURING the run, before any completion.
        let log = cosmon_state::event_log::resolve_events_log_path(state.path());
        let events = cosmon_state::event_log::read_all(&log).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.event, EventV2::ModelObserved { .. }))
                .count(),
            1,
            "first model-bearing turn must be observed during the run"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.event, EventV2::MoleculeCompleted { .. })),
            "no completion ever happened — D4: not at teardown"
        );

        // The worker crashes. `cs complete` never runs, `cs peek` never opens.
        crash_worker(state.path(), &mol);

        // The observation is durable: the retrospective fold still renders it.
        let att = fold_from_log(state.path(), &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec![
                "claude-opus-4-8".to_string()
            ]),
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// Codex: same crash-durability property through the codex session-log
    /// resolution (`session_meta.payload.cwd` join).
    #[test]
    fn runtime_first_turn_observation_survives_codex_crash_before_complete() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let sess = codex_sessions_dir().join("2026").join("07").join("18");
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(
            sess.join("rollout-x.jsonl"),
            format!(
                concat!(
                    r#"{{"type":"session_meta","payload":{{"cwd":"{cwd}","session_id":"s"}}}}"#,
                    "\n",
                    r#"{{"type":"turn_context","payload":{{"model":"gpt-5.6-terra"}}}}"#,
                    "\n",
                ),
                cwd = cwd.path().to_string_lossy()
            ),
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260718-11f2").unwrap();
        let store = seed_running_molecule(state.path(), &mol);
        seed_dispatch(state.path(), &mol, "codex", "worker-1");

        let err = cosmon_state::wait::wait_for_status_with_metrics_probed(
            &store,
            state.path(),
            &mol,
            &[cosmon_core::molecule::MoleculeStatus::Completed],
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(1),
            || capture_realized_from_cwd(state.path(), &mol, cwd.path()),
        )
        .expect_err("worker is still running — the wait must time out");
        assert!(matches!(err, cosmon_state::wait::WaitError::Timeout { .. }));

        crash_worker(state.path(), &mol);

        let att = fold_from_log(state.path(), &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec!["gpt-5.6-terra".to_string()]),
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// Round-3 / F-02 fail-closed at the emitter: a dispatch with NO
    /// `WorkerSpawned` on the journal must not emit an unscoped observation —
    /// no worker, no line.
    #[test]
    fn capture_without_worker_boundary_emits_nothing() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let proj = claude_projects_dir().join(sanitize_path(&cwd.path().to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\"}}\n",
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260718-11f3").unwrap();
        // AdapterSelected only — no WorkerSpawned boundary.
        let log = cosmon_state::event_log::resolve_events_log_path(state.path());
        cosmon_state::event_log::emit_one(
            &log,
            EventV2::AdapterSelected {
                mol_id: mol.clone(),
                adapter_name: "claude".to_owned(),
                selected_at: chrono::Utc::now(),
                selection_source: cosmon_core::event_v2::AdapterSelectionSource::Cli {
                    flag: "claude".to_owned(),
                },
                role_hint: None,
                loop_ownership: Default::default(),
            },
            None,
        )
        .unwrap();

        capture_realized_from_cwd(state.path(), &mol, cwd.path());

        let n_observed = cosmon_state::event_log::read_all(&log)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.event, EventV2::ModelObserved { .. }))
            .count();
        assert_eq!(n_observed, 0, "no worker boundary → no unscoped emission");

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn capture_is_idempotent_across_repeated_completion_reads() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let proj = claude_projects_dir().join(sanitize_path(&cwd.path().to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\"}}\n",
        )
        .unwrap();

        let mol = MoleculeId::new("task-20260718-1de1").unwrap();
        seed_dispatch(state.path(), &mol, "claude", "worker-1");

        // Two capture passes must emit the observation exactly once.
        capture_realized_from_cwd(state.path(), &mol, cwd.path());
        capture_realized_from_cwd(state.path(), &mol, cwd.path());

        let log = cosmon_state::event_log::resolve_events_log_path(state.path());
        let n_observed = cosmon_state::event_log::read_all(&log)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.event, EventV2::ModelObserved { .. }))
            .count();
        assert_eq!(n_observed, 1, "idempotent: one observation, not two");

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn capture_skips_in_process_provider_adapters() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        // An openai dispatch: the completion seam must NOT read a session file
        // (there is none) — the provider emitted at its own response seam.
        let mol = MoleculeId::new("task-20260718-0a11").unwrap();
        seed_dispatch(state.path(), &mol, "openai", "worker-1");
        capture_realized_from_cwd(state.path(), &mol, cwd.path());

        let log = cosmon_state::event_log::resolve_events_log_path(state.path());
        let n_observed = cosmon_state::event_log::read_all(&log)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.event, EventV2::ModelObserved { .. }))
            .count();
        assert_eq!(n_observed, 0, "completion seam is a no-op for openai");

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    // ---- COND-1 (round-4): post-mortem capture, crash BEFORE any tick -----
    //
    // The round-3 audit's strict counter-example, in the CRITICAL order the
    // previous tests inverted: (1) the worker writes its first model-bearing
    // turn, (2) the pane DIES — no tmux pane will ever answer again, (3) only
    // THEN does a poll tick fire. The session JSONL is already durable on
    // disk, so the capture must resolve it without the live pane — via the
    // worker cwd `cs tackle` recorded on the fleet — and still emit.

    /// Claude: turn → pane death → first-ever capture tick. The observation
    /// must be emitted post-mortem through the recorded-cwd fallback (the
    /// backends list resolves no pane, exactly like a dead pane in prod).
    #[test]
    fn post_mortem_capture_claude_turn_then_kill_then_capture() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20260719-4a01").unwrap();
        // Canonical project layout: state under .cosmon/state, worker parked
        // in .worktrees/<mol> — the repo path tackle records on the fleet.
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();

        // (1) The first model-bearing turn is on disk.
        let proj = claude_projects_dir().join(sanitize_path(&wt.to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\"}}\n",
        )
        .unwrap();

        seed_running_molecule(&state_dir, &mol);
        seed_dispatch(&state_dir, &mol, "claude", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );

        // (2) The pane dies. No capture has run yet — zero observations.
        crash_worker(&state_dir, &mol);

        // (3) THEN the first tick fires. No backend can answer for the dead
        // pane; resolution must go through the fleet-recorded cwd.
        capture_realized_runtime(&state_dir, &mol, &[]);

        let att = fold_from_log(&state_dir, &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec![
                "claude-opus-4-8".to_string()
            ]),
            "a crash before the first tick must not lose the durable turn"
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// A long-lived `cs wait` polls every few seconds. Once the journal is
    /// folded, a poll that finds nothing new must not read the journal again
    /// (plan 0023): the stateless `capture_realized_runtime` re-parses all of
    /// it on every call, which is what made one poll cost seconds of CPU.
    #[test]
    fn runtime_capture_poll_does_not_reread_the_journal() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20261025-3c01").unwrap();
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        let proj = claude_projects_dir().join(sanitize_path(&wt.to_string_lossy()));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sess.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\"}}\n",
        )
        .unwrap();
        seed_running_molecule(&state_dir, &mol);
        seed_dispatch(&state_dir, &mol, "claude", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );

        let mut capture = RuntimeCapture::new(&state_dir, &mol, Vec::new());
        capture.poll(); // folds the journal, emits the observation
        capture.poll(); // folds the lines the first poll appended
        let before = cosmon_state::event_log::journal_bytes_read_by_this_thread();
        for _ in 0..5 {
            capture.poll();
        }
        let read = cosmon_state::event_log::journal_bytes_read_by_this_thread() - before;
        assert_eq!(read, 0, "idle polls re-read {read} journal bytes");

        // The observation still reached the journal.
        let att = fold_from_log(&state_dir, &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec![
                "claude-opus-4-8".to_string()
            ]),
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// Codex: same turn → kill → capture order through the codex
    /// `session_meta.payload.cwd` join — pane-independent by construction.
    #[test]
    fn post_mortem_capture_codex_turn_then_kill_then_capture() {
        let _guard = test_support::home_guard();
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let mol = MoleculeId::new("task-20260719-4a02").unwrap();
        let state_dir = root.path().join(".cosmon").join("state");
        write_galaxy_config(root.path());
        let wt = root.path().join(".worktrees").join(mol.as_str());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();

        let sess = codex_sessions_dir().join("2026").join("07").join("19");
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(
            sess.join("rollout-x.jsonl"),
            format!(
                concat!(
                    r#"{{"type":"session_meta","payload":{{"cwd":"{cwd}","session_id":"s"}}}}"#,
                    "\n",
                    r#"{{"type":"turn_context","payload":{{"model":"gpt-5.6-terra"}}}}"#,
                    "\n",
                ),
                cwd = wt.to_string_lossy()
            ),
        )
        .unwrap();

        seed_running_molecule(&state_dir, &mol);
        seed_dispatch(&state_dir, &mol, "codex", "worker-1");
        register_fleet_worker(
            &state_dir,
            &mol,
            "worker-1",
            &format!(".worktrees/{}", mol.as_str()),
        );

        crash_worker(&state_dir, &mol);
        capture_realized_runtime(&state_dir, &mol, &[]);

        let att = fold_from_log(&state_dir, &mol);
        assert_eq!(
            att.realized,
            cosmon_core::adapter_attribution::Realized::Observed(vec!["gpt-5.6-terra".to_string()]),
            "codex post-mortem resolution must survive the dead pane"
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }
}

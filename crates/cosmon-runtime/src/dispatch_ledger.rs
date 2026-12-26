// SPDX-License-Identifier: AGPL-3.0-only

//! The dispatch ledger — recording a spawn is a precondition of spawning it.
//!
//! # The defect this module closes
//!
//! `cs tackle` used to spawn the worker first and record the dispatch
//! afterwards. Between those two acts sat the whole readiness pipeline:
//! the model preflight probe, the 30 s liveness wait, the briefing paste,
//! and the submit-confirmation window. On a healthy dispatch that window
//! measured **~98 seconds** (molecule `task-20260727-cd79`, 2026-07-27:
//! `remote_egress_opt_in` at 10:03:22, `worker_spawned` at 10:05:01).
//!
//! A tmux worker is committed to the operating system the instant
//! `spawn_worker` returns; it is detached and outlives its dispatcher. So
//! anything that ended the dispatcher inside that ~98 s window — an
//! operator `^C` on a dispatch that looked hung, a closed terminal, a
//! host suspend, an OOM kill, or an error return whose best-effort
//! `terminate` did not take — left a live worker with **no ledger entry at
//! all**: molecule still `pending`, `tackled_at` absent, `assigned_worker`
//! absent, no `worker_spawned` event.
//!
//! That state is invisible by construction. `cs patrol`'s orphan scan looks
//! for `Running` molecules whose session died; it cannot see a live session
//! whose molecule never left `pending`. The worker meanwhile cannot record
//! its own progress: `cs evolve` refuses with *"molecule is pending, must be
//! running to evolve"*, so a molecule can complete real, committed work with
//! an empty `completed_steps`.
//!
//! Measured on this fleet on 2026-07-27: 6 of 240 completed molecules
//! (2.5 %) carry that signature — `task-20260720-79cc`,
//! `task-20260720-bbd8`, `task-20260723-778a`, `task-20260723-9d29`,
//! `task-20260725-14f0`, `task-20260727-bbaf`. All six stop at the same
//! event (`remote_egress_opt_in`) and none ever emits `worker_spawned`.
//!
//! # The fix: order, not atomicity
//!
//! A filesystem ledger and a `fork`/`exec` cannot be made to commit
//! together — there is no transaction spanning `state.json` and the kernel
//! process table. So the ledger write is moved to the **near side** of the
//! spawn and rolled back if the spawn fails. The two failure modes are not
//! symmetric:
//!
//! - *recorded, never spawned* → the molecule reads `Running` with a dead
//!   session, which is exactly the shape [`crate::orphan_scan`]
//!   already detects and heals;
//! - *spawned, never recorded* → invisible to every observer cosmon has.
//!
//! We therefore prefer the first, and shrink the unwitnessed window from
//! the whole readiness pipeline down to a single `state.json` write.
//!
//! # Enforced by the type system, not by comment
//!
//! [`DispatchRecorded`] is a token with no public constructor: the only way
//! to obtain one is [`commit_dispatch`], and both spawn seams — the CLI's
//! `spawn_and_prompt` and the library executor's `spawn_recorded`
//! ([`crate::tackle_exec`]) — require one by reference. A future edit that
//! reintroduces spawn-then-record through either seam does not compile.
//! (The guarantee is per-seam, not global: a caller that ignores both seams
//! and talks to the transport port directly is outside it — which is why
//! the executor routes its one spawn through `spawn_recorded`.) This is the
//! typestate discipline `CLAUDE.md` asks for, applied to the one transition
//! where getting the order wrong loses work silently.
//!
//! # Why this lives in `cosmon-runtime`
//!
//! Issue #54 / U5. The ledger was born binary-private inside `cosmon-cli`,
//! which made "record a dispatch" reachable only by shelling the `cs`
//! binary — the exact runtime dependency the ADR-080 §3.5 clause (e)
//! envelope encodes and issue #54 retires. The runtime crate is the
//! library home of dispatch execution (it already owns the resident loop
//! and [`crate::orphan_scan`], the ledger's reader), so the CLI now
//! re-exports this module rather than owning it.

use std::path::PathBuf;

use cosmon_core::agent::AgentRole;
use cosmon_core::clearance::Clearance;
use cosmon_core::error::CosmonError;
use cosmon_core::id::{AgentId, MoleculeId, WorkerId};
use cosmon_core::molecule::MoleculeStatus;
use cosmon_core::spawn_seam::{LoopOwnership, ValidatedAdapterName};
use cosmon_core::tackle::TackledBy;
use cosmon_core::worker::{DesiredState, WorkerStatus};
use cosmon_filestore::FileStore;
use cosmon_state::{MoleculeData, StateStore, WorkerData};

/// Failure modes of the dispatch ledger.
///
/// Typed rather than stringly so the CLI and library callers can render the
/// refusal with their own vocabulary while tests can assert on structure.
#[derive(Debug, thiserror::Error)]
pub enum DispatchLedgerError {
    /// A state-store read, write, or lock failed.
    #[error("state store error: {0}")]
    State(#[from] CosmonError),

    /// The fixed `tackle` agent identifier could not be constructed.
    #[error("identifier error: {0}")]
    Id(#[from] cosmon_core::id::IdError),

    /// Another tackle bound the molecule after this caller read it.
    #[error("dispatch claim lost: winning worker {worker}, adapter {adapter}, model {model}")]
    ClaimLost {
        /// The worker already bound to the molecule.
        worker: WorkerId,
        /// Its recorded adapter, or an explicit unknown for legacy state.
        adapter: String,
        /// Its selected model, or the unrecorded adapter default.
        model: String,
    },

    /// A lifecycle or tag writer changed the claim's starting state.
    #[error("dispatch claim changed before commit; current status is {status}")]
    ClaimChanged {
        /// The current lifecycle status, for a useful refusal without a spawn.
        status: MoleculeStatus,
    },

    /// The `WorkerSpawned` event could not be appended to `events.jsonl`.
    ///
    /// The dispatch is refused (and its partial writes undone) because a
    /// recorded dispatch with no `WorkerSpawned` on the wire is bit-for-bit
    /// the forensic signature of the six lost molecules this module exists
    /// to prevent.
    #[error("failed to record WorkerSpawned for {worker} at {path}: {source}")]
    WorkerSpawnedEmit {
        /// The worker whose spawn could not be recorded.
        worker: WorkerId,
        /// The event-log path the append failed against.
        path: PathBuf,
        /// The underlying I/O failure.
        source: std::io::Error,
    },
}

/// Proof that a dispatch was written to the ledger before the worker was
/// spawned.
///
/// Constructed only by [`commit_dispatch`], and required by the spawn seam
/// (the CLI's `spawn_and_prompt`, the library executor in
/// [`crate::tackle_exec`]). The token carries the identities it witnesses so
/// a caller cannot pair a commit for one molecule with a spawn for another;
/// [`Self::molecule`] and [`Self::worker`] expose them for that check.
#[derive(Debug, Clone)]
pub struct DispatchRecorded {
    molecule: MoleculeId,
    worker: WorkerId,
}

impl DispatchRecorded {
    /// The molecule whose ledger entry this token witnesses.
    #[must_use]
    pub fn molecule(&self) -> &MoleculeId {
        &self.molecule
    }

    /// The worker bound to the molecule by the recorded dispatch.
    #[must_use]
    pub fn worker(&self) -> &WorkerId {
        &self.worker
    }
}

/// Everything the ledger entry needs, gathered at the one call site that
/// knows all of it.
///
/// A struct rather than eight positional arguments: the two `&str` fields
/// (`session_name`, `model`) are trivially transposable and a mix-up would
/// bind a molecule to the wrong tmux session.
pub struct DispatchRecord<'a> {
    /// Qualified host selection pinned before process creation; absent for legacy paths.
    pub transport: Option<cosmon_core::transport_selection::TransportSelection>,
    /// The worker identity about to be spawned.
    pub worker: &'a WorkerId,
    /// The tmux session name (or in-process sentinel) the worker will own.
    pub session_name: &'a str,
    /// The validated adapter serving this dispatch.
    pub adapter: &'a ValidatedAdapterName,
    /// The adapter's loop-ownership axis, stamped on `WorkerSpawned`.
    pub loop_ownership: LoopOwnership,
    /// The resolved model pin, or `None` for "the adapter's own default".
    pub model: Option<&'a str>,
    /// The actor class holding the dispatch claim (`human` / `runtime:<pid>`).
    pub tackled_by: TackledBy,
    /// The worker's working directory, registered on the fleet entry.
    pub worktree_path: &'a std::path::Path,
    /// The repository root the worktree path is made relative to.
    pub repo_root: &'a std::path::Path,
}

/// Write the dispatch to the ledger **before** the worker is spawned, and
/// return the token that authorises the spawn.
///
/// Performs, under the fleet lock, exactly what `cs tackle` used to perform
/// after the spawn: flip `Pending`/`Queued`/`Frozen` → `Running`, bind the
/// process record, stamp the anti-preemption claim, save the molecule, and
/// register the worker in `fleet.json` (which emits `WorkerSpawned`).
///
/// `Frozen` is in that set because a recorded dispatch *is* a thaw (COSMON #35
/// §4). Freezing is how patrol parks work whose worker died; the respawn that
/// picks it back up leaves a live worker attached to a molecule that reads
/// `frozen`, which `cs peek` renders as `◉ stuck` while the pane produces
/// output. Liveness that is wrong in the reassuring direction (§1) and wrong
/// in the alarming direction (§4) costs the same thing: an operator who cannot
/// use recorded state to decide anything.
///
/// The PID witness is deliberately absent here — a process id is not
/// knowable before the process exists. [`stamp_pid_witness`] adds it after
/// the spawn returns, as a second write to an already-`Running` molecule.
///
/// # Errors
///
/// Returns an error if the fleet lock cannot be taken, if the molecule or
/// fleet cannot be saved, or if the `WorkerSpawned` event cannot be
/// appended. In every error case nothing has been spawned **and nothing is
/// left recorded**: the writes this function already landed are undone
/// before the error returns.
///
/// That second half is not decoration. [`register_tackle_worker`]'s
/// `emit_one` is the only fallible step that runs *after* both ledger
/// writes have landed, and the state it would otherwise leave behind — a
/// `Running` molecule, a bound `MoleculeProcess`, an `Active` fleet worker,
/// and **no `WorkerSpawned` on the wire** — is bit-for-bit the forensic
/// signature `d62ba58` used to identify the six lost molecules this module
/// exists to prevent. Leaving it behind would have made that signature
/// reachable from a dispatch that correctly refused to start, which is the
/// one reading the forensics must never have to doubt.
///
/// The undo is performed here rather than in the callers because it is the
/// only place that both knows every write that landed and already holds the
/// fleet lock. A caller-side [`rollback_dispatch`] would deadlock against
/// that lock, and `cs resurrect`'s bare `?` would have to remember to make
/// the call at all.
pub fn commit_dispatch(
    store: &FileStore,
    mol: &MoleculeData,
    record: &DispatchRecord<'_>,
) -> Result<(MoleculeData, DispatchRecorded), DispatchLedgerError> {
    let mol_id = mol.id.clone();
    let _g = store.lock_fleet()?;
    let current = store.load_molecule(&mol_id)?;
    if current.process != mol.process {
        if let Some(process) = current.process.as_ref() {
            return Err(DispatchLedgerError::ClaimLost {
                worker: process.worker_id.clone(),
                adapter: process
                    .adapter_name
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned()),
                model: process
                    .model
                    .clone()
                    .unwrap_or_else(|| "adapter default (unrecorded)".to_owned()),
            });
        }
        return Err(DispatchLedgerError::ClaimChanged {
            status: current.status,
        });
    }
    if current.status != mol.status
        || current.tags != mol.tags
        || current.assigned_worker != mol.assigned_worker
        || current.session_name != mol.session_name
        || current.tackled_by != mol.tackled_by
        || current.tackled_at != mol.tackled_at
    {
        return Err(DispatchLedgerError::ClaimChanged {
            status: current.status,
        });
    }
    // Only the dispatch fields below belong to this transition. Preserve
    // every other writer's fields from the state read under the fleet lock.
    let mut updated = current.clone();
    if matches!(
        updated.status,
        MoleculeStatus::Pending | MoleculeStatus::Queued | MoleculeStatus::Frozen
    ) {
        updated.status = MoleculeStatus::Running;
    }
    let mut process = cosmon_core::process::MoleculeProcess::new(
        record.worker.clone(),
        record.session_name.to_owned(),
    )
    .with_adapter_name(record.adapter.as_str())
    .with_model(record.model)
    .with_worktree_path(record.worktree_path.to_string_lossy());
    process.transport = record.transport;
    updated.bind_process(process);
    updated.mark_tackled(record.tackled_by.clone());
    store.save_molecule(&mol_id, &updated)?;

    if let Err(e) = register_tackle_worker(
        store,
        record.worker,
        record.worktree_path,
        record.repo_root,
        &updated,
        record.adapter,
        record.loop_ownership,
    ) {
        // Undo against the state read under this lock, which can contain
        // independent changes made after the caller took its snapshot.
        undo_committed_writes(store, &current, record.worker);
        return Err(e);
    }

    // The durable transcript locator, written once, here — the only place
    // that knows the worktree and the adapter at the instant the dispatch is
    // committed. Best-effort by design: the molecule is fully recorded and
    // about to be spawned, and refusing a healthy dispatch because a
    // read-convenience sidecar could not be written would trade a working
    // worker for a readable history. What it buys is that the transcript
    // stays locatable after `cs done` / `cs purge` remove the fleet entry
    // this read used to depend on — see
    // [`cosmon_core::session_thread::SessionLocator`].
    let _ = store.save_session_locator(
        &mol_id,
        &cosmon_core::session_thread::SessionLocator::new(
            record.worktree_path.to_string_lossy(),
            Some(record.adapter.as_str().to_owned()),
        ),
    );

    Ok((
        updated,
        DispatchRecorded {
            molecule: mol_id,
            worker: record.worker.clone(),
        },
    ))
}

/// Register a tackle-created worker in the fleet.
///
/// Tackle workers are bound 1-to-1 to a session and a molecule. Registering
/// them in `fleet.json` lets `cs patrol`, `cs patrol --propel`, `cs resume`,
/// and `cs ensemble` see and manage them uniformly with spawn/deploy workers.
///
/// `adapter` is the Worker-Spawn Port Adapter that actually produced the
/// worker (ADR-097 / C8). Pre-TS-0 (ADR-099) this was a `&str`; the
/// [`ValidatedAdapterName`] newtype now forces every caller to thread
/// the value through `validate_adapter_name`, so the byte sequence
/// carried by the emitted `EventV2::WorkerSpawned` is the same one
/// that traversed the validation gate — the cat-test cross-reference
/// `adapter_selected.adapter_name == worker_spawned.adapter_name` is
/// satisfied by construction, not by convention.
///
/// `loop_ownership` is the per-Adapter axis carried jointly with the
/// validated name (ADR-103). The emitted `EventV2::WorkerSpawned`
/// carries the wire-string projection so the cat-test extends to a
/// second invariant: `adapter_selected.loop_ownership ==
/// worker_spawned.loop_ownership`.
///
/// Idempotent: overwrites an existing entry with the same `worker_id`.
///
/// # Errors
///
/// Returns [`DispatchLedgerError`] when the fleet cannot be read or saved or the
/// `WorkerSpawned` event cannot be appended — the caller
/// ([`commit_dispatch`]) then undoes its own writes and refuses the
/// dispatch.
pub fn register_tackle_worker(
    store: &FileStore,
    wid: &WorkerId,
    worktree_path: &std::path::Path,
    repo_root: &std::path::Path,
    mol: &MoleculeData,
    adapter: &ValidatedAdapterName,
    loop_ownership: LoopOwnership,
) -> Result<(), DispatchLedgerError> {
    let mut fleet = store.load_fleet_for_update()?;
    let agent_id = AgentId::new("tackle")?;
    let role = mol.assigned_role.unwrap_or(AgentRole::Implementation);
    let mut worker = WorkerData::new(
        wid.clone(),
        agent_id,
        role,
        Clearance::Write,
        WorkerStatus::Active,
    );
    worker.desired = DesiredState::Running;
    worker.repo = Some(cosmon_filestore::make_relative(worktree_path, repo_root));
    worker.current_molecule = Some(mol.id.clone());
    fleet.workers.insert(wid.clone(), worker);
    store.save_fleet(&fleet)?;

    // Emit EventV2::WorkerSpawned. This event IS the passive "worker created
    // at ..." metadata — its envelope timestamp is the authoritative
    // spawned_at for the worker.
    //
    // Since task-20260727-198f this fires just *before* the spawn rather
    // than ~98 s after it: the dispatch record and this event are now one
    // act, written on the near side of the process creation (see the module
    // docs). The timestamp therefore marks the moment cosmon committed to
    // the worker, not the moment the readiness pipeline finished with it —
    // which is the boundary the energy probe and the attribution cat-test
    // actually want, and the only one that exists before a crash can
    // swallow it. A dispatch that then fails to spawn emits
    // `WorkerSpawnRolledBack` and removes the fleet entry.
    //
    // We deliberately do NOT also emit a seed WorkerHeartbeat here: a
    // heartbeat means "the live process just proved it exists" (1 bit of
    // real entropy). Emitting one from the spawner impersonates liveness —
    // it produced the exact failure mode diagnosed in task-4046 (silent
    // exec failure, heartbeat still on the wire). The only legitimate
    // heartbeat emitters are the worker process itself and its bridge
    // (`cs heartbeat`).
    //
    // The store's own state root, not `resolve_state_dir(None)`. The ambient
    // resolver answers about the process's environment; every write above
    // this line went through `store`. In production they are the same
    // directory and in a test they are not, which meant the event landed in
    // a different tree than the fleet entry it describes.
    let events_path = store.state_root().join("events.jsonl");
    // Propagated, not discarded. The comment above claims this event and the
    // dispatch record are one act; a `let _ =` here made that false, and the
    // falsity had teeth: "no `worker_spawned` on the wire" is the exact
    // forensic signature `d62ba58` used to identify six lost molecules, so a
    // dropped error made that signature reachable from a healthy, fully
    // recorded dispatch. `commit_dispatch` is the primary caller and it runs
    // before the spawn — its own contract is that "in every error case
    // nothing has been spawned" — so failing here costs a dispatch that has
    // not started and keeps the signature meaning what the forensics assume.
    cosmon_state::event_log::emit_one(
        &events_path,
        cosmon_core::event_v2::EventV2::WorkerSpawned {
            transport: mol.process.as_ref().and_then(|process| process.transport),
            worker_id: wid.clone(),
            molecule: Some(mol.id.clone()),
            session_name: wid.as_str().to_owned(),
            role: role.to_string(),
            adapter_name: adapter.as_str().to_owned(),
            loop_ownership: cosmon_core::event_v2::LoopOwnershipTag::from(loop_ownership),
        },
        None,
    )
    .map_err(|e| DispatchLedgerError::WorkerSpawnedEmit {
        worker: wid.clone(),
        path: events_path,
        source: e,
    })?;

    Ok(())
}

/// Stamp the spawned worker's PID and launch fingerprint on the ledger
/// entry [`commit_dispatch`] already wrote.
///
/// Separate from the commit because the value does not exist until the
/// process does. Best-effort by design: the molecule is already `Running`
/// and supervised through its tmux session, so a failed second write costs
/// the PID axis of `orphan_scan`'s liveness check, never the dispatch.
///
/// Returns `true` when the fingerprint landed.
#[must_use]
pub fn stamp_pid_witness(
    store: &FileStore,
    mol_id: &MoleculeId,
    pid: u32,
    pid_start_time: Option<u64>,
) -> bool {
    let Ok(_g) = store.lock_fleet() else {
        return false;
    };
    let Ok(mut mol) = store.load_molecule(mol_id) else {
        return false;
    };
    let Some(process) = mol.process.take() else {
        return false;
    };
    let mut process = process.with_pid(pid);
    if let Some(start) = pid_start_time {
        process = process.with_pid_start_time(start);
    }
    mol.bind_process(process);
    store.save_molecule(mol_id, &mol).is_ok()
}

/// Persist creation-time terminal evidence only while the same dispatch is bound.
/// A concurrent lifecycle/process write refuses the optional capability.
#[must_use]
pub fn stamp_terminal_witness(
    store: &FileStore,
    mol_id: &MoleculeId,
    expected: Option<&cosmon_core::process::MoleculeProcess>,
    identity: &cosmon_core::terminal::TerminalIdentity,
) -> bool {
    let Ok(_guard) = store.lock_fleet() else {
        return false;
    };
    let Ok(revision) = cosmon_state::ops::collapse::current_revision(store, mol_id) else {
        return false;
    };
    let Ok(mut mol) = store.load_molecule(mol_id) else {
        return false;
    };
    if expected.is_none() || mol.process.as_ref() != expected {
        return false;
    }
    let Some(ref mut process) = mol.process else {
        return false;
    };
    process.terminal = Some(identity.clone());
    store
        .save_molecule_if_revision(mol_id, &mol, &revision)
        .is_ok()
}

/// Undo the ledger entry when the spawn it authorised did not happen.
///
/// Reverses only this worker's binding, claim and status promotion while
/// retaining later lifecycle and tag changes. Removes the worker from
/// `fleet.json`. Best-effort throughout: this runs on a path that is
/// already returning an error, and a rollback failure must not mask the
/// original cause. What it leaves behind on failure is the recoverable
/// shape — a `Running` molecule with no session — not the invisible one.
pub fn rollback_dispatch(store: &FileStore, prior: &MoleculeData, worker: &WorkerId) {
    if let Ok(_g) = store.lock_fleet() {
        undo_committed_writes(store, prior, worker);
    }
}

/// Persisted outcome of undoing a qualified dispatch.
///
/// Molecule restoration precedes fleet cleanup, so a cleanup error must not
/// hide the successful molecule write from launch-failure recovery.
#[derive(Debug)]
pub enum DispatchRollbackResult {
    /// The original dispatch was not restored, including an incarnation mismatch.
    NotUndone,
    /// The molecule was restored and the failed dispatch worker was removed.
    Undone,
    /// The molecule was restored, but its worker entry may remain in the fleet.
    MoleculeRestoredFleetCleanupFailed {
        /// The fleet read or save error that prevented confirmed cleanup.
        error: CosmonError,
    },
}

/// Undo a failed qualified launch only while its original dispatch incarnation is bound.
/// Later terminal/receipt enrichment is allowed; a replacement process is never undone.
#[must_use]
pub fn rollback_dispatch_incarnation(
    store: &FileStore,
    prior: &MoleculeData,
    expected: &cosmon_core::process::MoleculeProcess,
) -> DispatchRollbackResult {
    rollback_dispatch_incarnation_with_fleet_save(store, prior, expected, |fleet| {
        store.save_fleet(fleet)
    })
}

fn rollback_dispatch_incarnation_with_fleet_save(
    store: &FileStore,
    prior: &MoleculeData,
    expected: &cosmon_core::process::MoleculeProcess,
    save_fleet: impl FnOnce(&cosmon_state::Fleet) -> Result<(), CosmonError>,
) -> DispatchRollbackResult {
    let Ok(_guard) = store.lock_fleet() else {
        return DispatchRollbackResult::NotUndone;
    };
    let Ok(revision) = cosmon_state::ops::collapse::current_revision(store, &prior.id) else {
        return DispatchRollbackResult::NotUndone;
    };
    let Ok(mut current) = store.load_molecule(&prior.id) else {
        return DispatchRollbackResult::NotUndone;
    };
    if !current.process.as_ref().is_some_and(|p| {
        p.worker_id == expected.worker_id
            && p.started_at == expected.started_at
            && p.transport == expected.transport
    }) {
        return DispatchRollbackResult::NotUndone;
    }
    if current.status == MoleculeStatus::Running {
        current.status = prior.status;
    }
    current.process.clone_from(&prior.process);
    current.assigned_worker.clone_from(&prior.assigned_worker);
    current.session_name.clone_from(&prior.session_name);
    current.tackled_by.clone_from(&prior.tackled_by);
    current.tackled_at.clone_from(&prior.tackled_at);
    current.updated_at = chrono::Utc::now();
    if store
        .save_molecule_if_revision(&prior.id, &current, &revision)
        .is_err()
    {
        return DispatchRollbackResult::NotUndone;
    }
    let cleanup = store.load_fleet_for_update().and_then(|mut fleet| {
        fleet.workers.remove(&expected.worker_id);
        save_fleet(&fleet)
    });
    match cleanup {
        Ok(()) => DispatchRollbackResult::Undone,
        Err(error) => DispatchRollbackResult::MoleculeRestoredFleetCleanupFailed { error },
    }
}

/// The undo itself, with the fleet lock left to the caller.
///
/// Split out of [`rollback_dispatch`] so [`commit_dispatch`] can call it
/// from inside its own critical section. The fleet lock is an advisory
/// `flock` taken on a freshly opened file descriptor, so it is **not**
/// reentrant: a `commit_dispatch` that called `rollback_dispatch` while
/// holding its guard would block on itself forever, which is the mute hang
/// this codebase treats as worse than the error it was handling.
///
/// Best-effort throughout, for [`rollback_dispatch`]'s reason: this only
/// ever runs on a path already returning an error, and a failed undo must
/// not mask the original cause.
fn undo_committed_writes(store: &FileStore, prior: &MoleculeData, worker: &WorkerId) {
    if let Ok(mut fleet) = store.load_fleet_for_update() {
        fleet.workers.remove(worker);
        let _ = store.save_fleet(&fleet);
    }
    if let Ok(mut current) = store.load_molecule(&prior.id) {
        // A collapse may already have released the process, or a new
        // dispatch may have replaced it. Neither state belongs to this undo.
        if current
            .process
            .as_ref()
            .is_some_and(|process| &process.worker_id == worker)
        {
            if current.status == MoleculeStatus::Running {
                current.status = prior.status;
            }
            current.process.clone_from(&prior.process);
            current.assigned_worker.clone_from(&prior.assigned_worker);
            current.session_name.clone_from(&prior.session_name);
            current.tackled_by.clone_from(&prior.tackled_by);
            current.tackled_at.clone_from(&prior.tackled_at);
            current.updated_at = chrono::Utc::now();
            let _ = store.save_molecule(&prior.id, &current);
        }
    }
}

/// A live worker session whose molecule does not say it is running.
///
/// The mirror image of [`crate::orphan_scan`]'s orphan: that one
/// finds a `Running` molecule with a dead session, this one finds a live
/// session with a molecule that never left `pending`. Before the
/// commit-before-spawn reordering, nothing in cosmon could name this state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrecordedDispatch {
    /// The molecule that owns the live session but does not admit it.
    pub molecule: MoleculeId,
    /// The tmux session observed alive.
    pub session_name: String,
    /// The status the molecule actually reads.
    pub status: MoleculeStatus,
}

impl UnrecordedDispatch {
    /// One line an operator can act on, without cosmon vocabulary.
    ///
    /// Cosmon has no verb that adopts a running session into a molecule, so
    /// this deliberately does not invent one. It names the two moves that
    /// exist: the worker's commits are recoverable from its branch by hand,
    /// or the dispatch can be restarted under a recorded one.
    #[must_use]
    pub fn operator_line(&self) -> String {
        format!(
            "molecule {mol} reads `{status}` but its worker session \
             `{session}` is alive and working. Nothing recorded the dispatch, \
             so the worker cannot run `cs evolve` and its progress is not \
             being counted. Its commits are still real — look at branch \
             `feat/{mol}`. Either let it finish and merge that branch by hand, \
             or restart it under a recorded dispatch with \
             `cs tackle {mol} --force` (which kills the session and loses its \
             in-flight context, not its commits).",
            mol = self.molecule.as_str(),
            status = self.status,
            session = self.session_name,
        )
    }
}

/// Scan non-running molecules for a live worker session.
///
/// `expected_session` maps a molecule to the session name a dispatch would
/// have given it (`cs tackle` derives it deterministically from the topic
/// and id, so the mapping is reconstructible without any stored pointer —
/// which is the whole point: an unrecorded dispatch stored no pointer).
/// `is_alive` answers whether that session exists.
///
/// Both are injected so the scan is a pure function over its inputs and
/// testable without a tmux server.
pub fn scan_unrecorded_dispatches<S, A>(
    molecules: &[MoleculeData],
    expected_session: S,
    is_alive: A,
) -> Vec<UnrecordedDispatch>
where
    S: Fn(&MoleculeData) -> String,
    A: Fn(&str) -> bool,
{
    molecules
        .iter()
        .filter(|m| is_unrecorded_candidate(m.status))
        .filter_map(|m| {
            let session = expected_session(m);
            is_alive(&session).then(|| UnrecordedDispatch {
                molecule: m.id.clone(),
                session_name: session,
                status: m.status,
            })
        })
        .collect()
}

/// Which molecule statuses are suspicious when a live session exists.
///
/// `Running` is the recorded case and `Frozen` is a deliberate pause with a
/// session still bound (`cs freeze` keeps the pane). Everything else — a
/// molecule that says it was never dispatched, or that says it is already
/// finished — has no business owning a live worker.
fn is_unrecorded_candidate(status: MoleculeStatus) -> bool {
    !matches!(status, MoleculeStatus::Running | MoleculeStatus::Frozen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmon_core::molecule::MoleculeStatus;
    use cosmon_filestore::FileStore;

    /// A pending `task-work` molecule, the shape all six victims had.
    fn pending_molecule() -> MoleculeData {
        let now = chrono::Utc::now();
        MoleculeData {
            harvest_reason: None,
            id: MoleculeId::new("task-20260727-aaaa").expect("id"),
            fleet_id: cosmon_core::id::FleetId::new("default").expect("fleet"),
            formula_id: cosmon_core::id::FormulaId::new("task-work").expect("formula"),
            status: MoleculeStatus::Pending,
            variables: std::collections::HashMap::new(),
            assigned_worker: None,
            created_at: now,
            updated_at: now,
            total_steps: 2,
            current_step: 0,
            completed_steps: vec![],
            collapse_reason: None,
            collapse_cause: None,
            collapse_reason_kind: None,
            collapsed_step: None,
            links: vec![],
            kind: None,
            class: cosmon_core::molecule_class::MoleculeClass::default(),
            typed_links: vec![],
            project_id: None,
            assigned_role: None,
            session_name: None,
            tags: std::collections::BTreeSet::new(),
            escalations: vec![],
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

    /// Build a store with one pending molecule, returning both.
    fn fixture() -> (tempfile::TempDir, FileStore, MoleculeData) {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = FileStore::new(&state_dir);
        let mol = pending_molecule();
        store
            .save_molecule(&mol.id, &mol)
            .expect("save seed molecule");
        (dir, store, mol)
    }

    fn adapter() -> ValidatedAdapterName {
        let (adapter, _, _) = cosmon_core::spawn_seam::validate_adapter_name(
            "claude",
            &["claude".to_owned(), "aider".to_owned()],
        )
        .expect("'claude' is built in");
        adapter
    }

    fn record<'a>(
        worker: &'a WorkerId,
        adapter: &'a ValidatedAdapterName,
        path: &'a std::path::Path,
    ) -> DispatchRecord<'a> {
        DispatchRecord {
            transport: None,
            worker,
            session_name: "rewrite-briefing-aaaa",
            adapter,
            loop_ownership: LoopOwnership::External,
            model: Some("claude-opus-5"),
            tackled_by: TackledBy::Human,
            worktree_path: path,
            repo_root: path,
        }
    }

    const REGISTRY: [&str; 2] = ["fleet.json", "fleet.runtime.json"];

    fn registry_bytes(dir: &std::path::Path) -> [Vec<u8>; 2] {
        REGISTRY.map(|name| std::fs::read(dir.join(name)).expect("read registry half"))
    }

    fn truncate_registry(dir: &std::path::Path, name: &str) -> std::io::Result<[Vec<u8>; 2]> {
        let path = dir.join(name);
        let mut bytes = std::fs::read(&path)?;
        assert_eq!(bytes.pop(), Some(b'}'));
        std::fs::write(path, bytes)?;
        Ok(registry_bytes(dir))
    }

    fn check_registry_refusal(name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, first) = fixture();
        let state = dir.path().join("state");
        let worker = WorkerId::new("first")?;
        commit_dispatch(&store, &first, &record(&worker, &adapter(), dir.path()))?;
        let mut second = pending_molecule();
        second.id = MoleculeId::new("task-20260727-bbbb")?;
        store.save_molecule(&second.id, &second)?;
        let other = WorkerId::new("second")?;
        let before = truncate_registry(&state, name)?;

        let err = commit_dispatch(&store, &second, &record(&other, &adapter(), dir.path()))
            .expect_err("dispatch replaced a damaged registry")
            .to_string();
        assert!(err.contains(name) && err.contains("EOF"), "{err}");
        assert_eq!(registry_bytes(&state), before);
        let restored = store.load_molecule(&second.id)?;
        assert_eq!(restored.status, second.status);
        assert!(restored.process.is_none());
        assert!(restored.assigned_worker.is_none());
        Ok(())
    }

    #[test]
    fn registry_refuses_damaged_durable_file() -> Result<(), Box<dyn std::error::Error>> {
        check_registry_refusal("fleet.json")
    }

    #[test]
    fn registry_refuses_damaged_runtime_file() -> Result<(), Box<dyn std::error::Error>> {
        check_registry_refusal("fleet.runtime.json")
    }

    fn check_registry_rollback(name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, mol) = fixture();
        let state = dir.path().join("state");
        let worker = WorkerId::new("first")?;
        commit_dispatch(&store, &mol, &record(&worker, &adapter(), dir.path()))?;
        let before = truncate_registry(&state, name)?;

        rollback_dispatch(&store, &mol, &worker);
        assert_eq!(registry_bytes(&state), before);
        let restored = store.load_molecule(&mol.id)?;
        assert_eq!(restored.status, mol.status);
        assert!(restored.process.is_none());
        assert!(restored.assigned_worker.is_none());
        assert!(restored.tackled_at.is_none());
        Ok(())
    }

    #[test]
    fn registry_rollback_skips_damaged_durable_file() -> Result<(), Box<dyn std::error::Error>> {
        check_registry_rollback("fleet.json")
    }

    #[test]
    fn registry_rollback_skips_damaged_runtime_file() -> Result<(), Box<dyn std::error::Error>> {
        check_registry_rollback("fleet.runtime.json")
    }

    /// The qualified rollback reads the registry before rewriting it: a damaged
    /// runtime half must be reported, not overwritten with a partial fleet.
    #[test]
    fn registry_incarnation_rollback_reports_damaged_runtime_file(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, mol) = fixture();
        let state = dir.path().join("state");
        let worker = WorkerId::new("first")?;
        let (dispatched, _) =
            commit_dispatch(&store, &mol, &record(&worker, &adapter(), dir.path()))?;
        let expected = dispatched.process.as_ref().ok_or("missing dispatch")?;
        let before = truncate_registry(&state, "fleet.runtime.json")?;

        let result = rollback_dispatch_incarnation(&store, &mol, expected);
        let DispatchRollbackResult::MoleculeRestoredFleetCleanupFailed { error } = result else {
            return Err(format!("expected partial rollback, got {result:?}").into());
        };
        assert!(error.to_string().contains("fleet.runtime.json"), "{error}");
        assert_eq!(registry_bytes(&state), before);
        let restored = store.load_molecule(&mol.id)?;
        assert_eq!(restored.status, mol.status);
        assert!(restored.process.is_none());
        assert!(restored.assigned_worker.is_none());
        Ok(())
    }

    #[test]
    fn registry_first_dispatch_creates_files() -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, mol) = fixture();
        let state = dir.path().join("state");
        assert!(REGISTRY.iter().all(|name| !state.join(name).exists()));
        let worker = WorkerId::new("first")?;
        commit_dispatch(&store, &mol, &record(&worker, &adapter(), dir.path()))?;
        assert!(REGISTRY.iter().all(|name| state.join(name).is_file()));
        assert!(store.load_fleet()?.workers.contains_key(&worker));
        Ok(())
    }

    #[test]
    fn failed_launch_undo_preserves_a_same_worker_replacement(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa")?;
        let adapter = adapter();
        let (dispatched, _) =
            commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))?;
        let expected = dispatched.process.as_ref().ok_or("missing dispatch")?;
        let mut replacement = dispatched.clone();
        replacement
            .process
            .as_mut()
            .ok_or("missing dispatch")?
            .started_at += chrono::Duration::seconds(1);
        store.save_molecule(&mol.id, &replacement)?;
        assert!(matches!(
            rollback_dispatch_incarnation(&store, &mol, expected),
            DispatchRollbackResult::NotUndone
        ));
        assert_eq!(store.load_molecule(&mol.id)?.process, replacement.process);
        assert!(store.load_fleet()?.workers.contains_key(&worker));
        Ok(())
    }

    #[test]
    fn failed_fleet_save_reports_restored_molecule_and_leftover_worker(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa")?;
        let adapter = adapter();
        let (dispatched, _) =
            commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))?;
        let expected = dispatched.process.as_ref().ok_or("missing dispatch")?;
        let result =
            rollback_dispatch_incarnation_with_fleet_save(&store, &mol, expected, |fleet| {
                assert!(!fleet.workers.contains_key(&worker));
                Err(CosmonError::StateStore {
                    reason: "fleet save refused".into(),
                })
            });
        let DispatchRollbackResult::MoleculeRestoredFleetCleanupFailed { error } = result else {
            return Err(format!("expected partial rollback, got {result:?}").into());
        };
        assert!(error.to_string().contains("fleet save refused"));
        let restored = store.load_molecule(&mol.id)?;
        assert_eq!(restored.status, mol.status);
        assert_eq!(restored.process, mol.process);
        assert_eq!(restored.assigned_worker, mol.assigned_worker);
        assert_eq!(restored.session_name, mol.session_name);
        assert_eq!(restored.tackled_by, mol.tackled_by);
        assert_eq!(restored.tackled_at, mol.tackled_at);
        assert!(store.load_fleet()?.workers.contains_key(&worker));
        Ok(())
    }

    #[test]
    fn failed_launch_undo_restores_molecule_and_removes_worker(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa")?;
        let adapter = adapter();
        let (dispatched, _) =
            commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))?;
        let expected = dispatched.process.as_ref().ok_or("missing dispatch")?;
        assert!(matches!(
            rollback_dispatch_incarnation(&store, &mol, expected),
            DispatchRollbackResult::Undone
        ));
        assert_eq!(store.load_molecule(&mol.id)?.process, mol.process);
        assert!(!store.load_fleet()?.workers.contains_key(&worker));
        // A retry cannot undo another incarnation or invent another rollback.
        assert!(matches!(
            rollback_dispatch_incarnation(&store, &mol, expected),
            DispatchRollbackResult::NotUndone
        ));
        Ok(())
    }

    /// The defect, stated as a test: after the commit and BEFORE any spawn
    /// has happened, an independent reader of `state.json` already sees a
    /// dispatched molecule. This is the property whose absence lost the
    /// work of six molecules — every observer that looked between the spawn
    /// and the (never-reached) record saw `pending`.
    #[test]
    fn ledger_shows_the_dispatch_before_any_worker_exists() {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        let (_updated, token) =
            commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))
                .expect("commit must succeed");

        // A *fresh* read, as `cs observe` or the worker's own `cs evolve`
        // would do — not the in-memory value the committer happens to hold.
        let observed = store.load_molecule(&mol.id).expect("re-read");
        assert_eq!(observed.status, MoleculeStatus::Running);
        assert!(
            observed.tackled_at.is_some(),
            "tackled_at must be stamped before the spawn, not after"
        );
        assert_eq!(observed.tackled_by, Some(TackledBy::Human));
        assert_eq!(observed.worker(), Some(&worker));
        assert_eq!(observed.tmux_session(), Some("rewrite-briefing-aaaa"));
        assert_eq!(token.molecule(), &mol.id);
        assert_eq!(token.worker(), &worker);

        // And the fleet knows the worker, so `cs patrol` can supervise it
        // from this instant onwards.
        let fleet = store.load_fleet().expect("fleet");
        assert!(fleet.workers.contains_key(&worker));
    }

    /// Two tacklers can both read Pending before either records its worker.
    /// The second must lose loudly and leave the first model pin intact.
    #[test]
    fn stale_second_tackle_cannot_replace_winning_worker_or_model() {
        let (dir, store, pending) = fixture();
        let manual_worker = WorkerId::new("manual-aaaa").expect("worker id");
        let runtime_worker = WorkerId::new("runtime-bbbb").expect("worker id");
        let (adapter, _, _) =
            cosmon_core::spawn_seam::validate_adapter_name("local", &["local".to_owned()])
                .expect("built-in adapter");
        let mut manual = record(&manual_worker, &adapter, dir.path());
        manual.model = Some("model-pinned");
        commit_dispatch(&store, &pending, &manual).expect("manual dispatch");

        let mut runtime = record(&runtime_worker, &adapter, dir.path());
        runtime.model = Some("model-default");
        runtime.tackled_by = TackledBy::Runtime { pid: 42 };
        let error = commit_dispatch(&store, &pending, &runtime)
            .expect_err("stale runtime tackle must lose")
            .to_string();
        assert!(error.contains("manual-aaaa"), "{error}");
        assert!(error.contains("local"), "{error}");
        assert!(error.contains("model-pinned"), "{error}");

        let winner = store.load_molecule(&pending.id).expect("winner");
        assert_eq!(winner.worker(), Some(&manual_worker));
        assert_eq!(
            winner.process.as_ref().and_then(|p| p.model.as_deref()),
            Some("model-pinned")
        );
        assert!(!store
            .load_fleet()
            .expect("fleet")
            .workers
            .contains_key(&runtime_worker));
    }

    /// A lifecycle writer can act after the dispatch claim and before the
    /// ledger commit. Its decision must survive, with no worker registered.
    #[test]
    fn concurrent_terminal_or_freeze_transition_refuses_dispatch() {
        for status in [MoleculeStatus::Collapsed, MoleculeStatus::Frozen] {
            let (dir, store, claimed) = fixture();
            let mut current = claimed.clone();
            current.status = status;
            if status == MoleculeStatus::Collapsed {
                current.collapse_reason = Some("operator stopped the task".to_owned());
            }
            store
                .save_molecule(&claimed.id, &current)
                .expect("concurrent writer");

            let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
            let adapter = adapter();
            commit_dispatch(&store, &claimed, &record(&worker, &adapter, dir.path()))
                .expect_err("a stale claim cannot reverse a lifecycle decision");

            let observed = store.load_molecule(&claimed.id).expect("re-read");
            assert_eq!(observed.status, status);
            assert_eq!(observed.collapse_reason, current.collapse_reason);
            assert!(observed.process.is_none());
            assert!(!store
                .load_fleet()
                .expect("fleet")
                .workers
                .contains_key(&worker));
        }
    }

    /// Tags are operator state too: a late hold must stop the spawn rather
    /// than disappear when the tackler writes its older snapshot.
    #[test]
    fn concurrent_tag_change_refuses_dispatch_without_erasing_the_tag() {
        let (dir, store, claimed) = fixture();
        let mut current = claimed.clone();
        current
            .tags
            .insert(cosmon_core::tag::Tag::new("hold:pilot").expect("tag"));
        store
            .save_molecule(&claimed.id, &current)
            .expect("concurrent tag");

        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        commit_dispatch(&store, &claimed, &record(&worker, &adapter, dir.path()))
            .expect_err("a late pilot hold must prevent dispatch");

        let observed = store.load_molecule(&claimed.id).expect("re-read");
        assert_eq!(observed.tags, current.tags);
        assert_eq!(observed.status, MoleculeStatus::Pending);
        assert!(observed.process.is_none());
        assert!(!store
            .load_fleet()
            .expect("fleet")
            .workers
            .contains_key(&worker));
    }

    /// Spawn failure may race a second writer after the ledger commit.
    /// Rollback only owns the worker binding and claim it just wrote.
    #[test]
    fn rollback_preserves_concurrent_lifecycle_and_tag_changes() {
        for status in [MoleculeStatus::Collapsed, MoleculeStatus::Frozen] {
            let (dir, store, prior) = fixture();
            let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
            let adapter = adapter();
            commit_dispatch(&store, &prior, &record(&worker, &adapter, dir.path()))
                .expect("commit");

            let mut current = store.load_molecule(&prior.id).expect("read commit");
            current.status = status;
            current
                .tags
                .insert(cosmon_core::tag::Tag::new("hold:pilot").expect("tag"));
            if status == MoleculeStatus::Collapsed {
                current.collapse_reason = Some("operator stopped the task".to_owned());
                current.release_process();
            }
            store
                .save_molecule(&prior.id, &current)
                .expect("concurrent writer");

            rollback_dispatch(&store, &prior, &worker);

            let observed = store.load_molecule(&prior.id).expect("re-read");
            assert_eq!(observed.status, status);
            assert_eq!(observed.tags, current.tags);
            assert_eq!(observed.collapse_reason, current.collapse_reason);
            assert!(observed.process.is_none());
            assert!(!store
                .load_fleet()
                .expect("fleet")
                .workers
                .contains_key(&worker));
        }
    }

    /// A tag added after commit remains even when rollback restores Pending.
    #[test]
    fn rollback_preserves_a_tag_added_after_commit() {
        let (dir, store, prior) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        commit_dispatch(&store, &prior, &record(&worker, &adapter, dir.path())).expect("commit");

        let mut current = store.load_molecule(&prior.id).expect("read commit");
        current
            .tags
            .insert(cosmon_core::tag::Tag::new("priority:high").expect("tag"));
        store
            .save_molecule(&prior.id, &current)
            .expect("concurrent tag");

        rollback_dispatch(&store, &prior, &worker);
        let observed = store.load_molecule(&prior.id).expect("re-read");
        assert_eq!(observed.status, MoleculeStatus::Pending);
        assert_eq!(observed.tags, current.tags);
        assert!(observed.process.is_none());
    }

    /// The dispatch records **where the transcript will be**, in a file that
    /// outlives the fleet entry.
    ///
    /// Without this, the only locator was `fleet.workers[worker].repo`, and
    /// `cs done` deletes that — so the session read went `source: none` the
    /// moment a molecule closed normally, with the agent log still on disk.
    /// The second half of this test is the teardown itself.
    #[test]
    fn the_dispatch_records_a_transcript_locator_that_outlives_the_fleet_entry() {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))
            .expect("commit must succeed");

        let locator = store
            .load_session_locator(&mol.id)
            .expect("the dispatch writes the locator");
        assert_eq!(locator.cwd, dir.path().to_string_lossy());
        assert_eq!(locator.adapter.as_deref(), Some("claude"));

        // `cs done` step 4, reduced to the write that matters here.
        let mut fleet = store.load_fleet().expect("fleet");
        assert!(fleet.workers.remove(&worker).is_some());
        store.save_fleet(&fleet).expect("save fleet");

        assert_eq!(
            store.load_session_locator(&mol.id),
            Some(locator),
            "teardown removes the worker, never the molecule's own record"
        );
    }

    /// COSMON #35 §4 — a re-dispatch thaws.
    ///
    /// The reporter recovered a crashed worker with `cs tackle --force`, the
    /// new worker demonstrably ran (fresh persona responses landing on disk),
    /// and the molecule went on reading `frozen` — which `cs peek` renders as
    /// `◉ stuck`. Recording a dispatch and leaving the molecule parked is a
    /// contradiction in state: the seat is occupied by a live worker.
    #[test]
    fn a_recorded_dispatch_thaws_a_frozen_molecule() {
        let (dir, store, mut mol) = fixture();
        mol.status = MoleculeStatus::Frozen;
        store.save_molecule(&mol.id, &mol).expect("seed frozen");

        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))
            .expect("commit must succeed");

        assert_eq!(
            store.load_molecule(&mol.id).expect("re-read").status,
            MoleculeStatus::Running,
            "a frozen molecule handed a live worker must read `running`, not \
             `stuck`"
        );
    }

    /// The other half of the contract: a spawn that never happened must
    /// leave no trace. Otherwise "record first" would trade an invisible
    /// worker for a permanent phantom.
    #[test]
    fn rollback_restores_the_pre_dispatch_snapshot() {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))
            .expect("commit must succeed");

        rollback_dispatch(&store, &mol, &worker);

        let observed = store.load_molecule(&mol.id).expect("re-read");
        assert_eq!(observed.status, MoleculeStatus::Pending);
        assert!(observed.tackled_at.is_none(), "claim must be released");
        assert!(
            observed.worker().is_none(),
            "worker binding must be released"
        );
        let fleet = store.load_fleet().expect("fleet");
        assert!(!fleet.workers.contains_key(&worker));
    }

    /// The missing falsifier for the `?` on `emit_one`.
    ///
    /// Round 2 replaced a `let _ =` with a propagating `?` on the
    /// `WorkerSpawned` emit, and both referee seats measured the same thing:
    /// reverting it left all six `register_tackle_worker` tests green. A
    /// behaviour change that no test can see is not a closed finding.
    ///
    /// The unwritable event log is made unwritable by *type*, not by
    /// permission: `events.jsonl` is a directory, so the append fails with
    /// `EISDIR` for every user including root. A mode-bit fixture would have
    /// been inert under euid 0 — the same defect this round found next door
    /// in `demote_git_plumbing_scope.rs`, and it is not worth importing it
    /// here to save three lines.
    ///
    /// Two properties, both required:
    /// 1. the dispatch is **refused** — no token, hence no spawn, because
    ///    the spawn seam cannot be called without one; and
    /// 2. nothing is **left recorded** — the fleet holds no worker and the
    ///    molecule is not `Running`. Property 2 is the one that was missing
    ///    in code as well as in test: without the undo, this path produced a
    ///    phantom worker carrying the exact signature of the six lost
    ///    molecules.
    #[test]
    fn an_unwritable_event_log_refuses_the_dispatch_and_leaves_no_ledger_entry() {
        let (dir, store, mol) = fixture();
        // Occupy the event log path with a directory: `emit_one`'s append
        // cannot open it, and no uid can make it work.
        std::fs::create_dir_all(store.state_root().join("events.jsonl"))
            .expect("occupy the event log path");

        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        let err = commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))
            .expect_err("an unrecordable dispatch must be refused, not spawned");
        assert!(
            err.to_string().contains("WorkerSpawned"),
            "the refusal must name what could not be recorded: {err}"
        );

        // Property 2 — nothing survives the refusal.
        let observed = store.load_molecule(&mol.id).expect("re-read");
        assert_eq!(
            observed.status,
            MoleculeStatus::Pending,
            "a refused dispatch must not leave a Running molecule: that is \
             the `d62ba58` signature the propagation exists to protect"
        );
        assert!(
            observed.worker().is_none(),
            "a refused dispatch must not leave a bound worker"
        );
        assert!(
            observed.tackled_at.is_none(),
            "a refused dispatch must not leave the anti-preemption claim"
        );
        let fleet = store.load_fleet().unwrap_or_default();
        assert!(
            !fleet.workers.contains_key(&worker),
            "a refused dispatch must not leave a phantom worker in fleet.json"
        );
    }

    /// The PID witness lands on the already-committed record rather than
    /// replacing it — the adapter and session survive the second write.
    #[test]
    fn pid_witness_lands_without_disturbing_the_commit() {
        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa").expect("worker id");
        let adapter = adapter();
        commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))
            .expect("commit must succeed");

        assert!(stamp_pid_witness(&store, &mol.id, 4242, Some(99)));

        let observed = store.load_molecule(&mol.id).expect("re-read");
        let process = observed.process.as_ref().expect("process record");
        assert_eq!(process.pid, Some(4242));
        assert_eq!(process.pid_start_time, Some(99));
        assert_eq!(process.adapter_name.as_deref(), Some("claude"));
        assert_eq!(process.tmux_session, "rewrite-briefing-aaaa");
    }

    /// The detector reproduces the observed failure state: a `pending`
    /// molecule whose derived session name is alive. This is exactly what
    /// `task-20260727-bbaf` looked like from 10:24 to 10:43 on 2026-07-27,
    /// and what nothing in cosmon noticed.
    #[test]
    fn scan_names_a_live_session_on_a_pending_molecule() {
        let (_dir, _store, mol) = fixture();
        let found = scan_unrecorded_dispatches(
            std::slice::from_ref(&mol),
            |_| "rewrite-briefing-aaaa".to_owned(),
            |_| true,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].molecule, mol.id);
        assert_eq!(found[0].status, MoleculeStatus::Pending);
        let line = found[0].operator_line();
        assert!(line.contains("is alive and working"), "{line}");
        assert!(
            line.contains("feat/task-20260727-aaaa"),
            "the operator must be told where the worker's commits are: {line}"
        );
        assert!(
            line.contains("cs tackle task-20260727-aaaa --force"),
            "the operator must be given a move that exists: {line}"
        );
    }

    #[test]
    fn terminal_cas_requires_prepared_a_and_refuses_replacement_b(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use cosmon_core::terminal::TerminalIdentity;
        use cosmon_core::worker_exit::{LaunchIdentity, LaunchToken};

        let (dir, store, mol) = fixture();
        let worker = WorkerId::new("rewrite-briefing-aaaa")?;
        let adapter = adapter();
        let (mut bound, _) = commit_dispatch(&store, &mol, &record(&worker, &adapter, dir.path()))?;
        let pre_spawn = bound.process.clone();
        let process = bound.process.as_mut().ok_or("missing dispatch")?;
        process.worker_launch = Some(LaunchIdentity {
            schema: 1,
            molecule_id: mol.id.clone(),
            launch_id: LaunchToken::from_bytes([1; 16]),
            incarnation: LaunchToken::from_bytes([1; 16]),
            request_hash: "a".repeat(64),
        });
        let expected_a = process.clone();
        store.save_molecule(&mol.id, &bound)?;
        let terminal = TerminalIdentity::Tmux {
            socket_path: "/tmp/terminal-cas.sock".to_owned(),
            server_pid: 1,
            server_start: 1,
            session_id: 1,
            session_created: 1,
            pane_id: 1,
            pane_pid: 2,
            pane_start: 2,
        };
        assert!(!stamp_terminal_witness(
            &store,
            &mol.id,
            pre_spawn.as_ref(),
            &terminal
        ));
        assert!(stamp_terminal_witness(
            &store,
            &mol.id,
            Some(&expected_a),
            &terminal
        ));
        assert_eq!(
            store
                .load_molecule(&mol.id)?
                .process
                .as_ref()
                .and_then(|p| p.terminal.as_ref()),
            Some(&terminal)
        );

        // Same worker/session and all other fields: changing only the launch
        // incarnation is enough to refuse A's terminal evidence on B.
        let mut expected_b = expected_a.clone();
        expected_b
            .worker_launch
            .as_mut()
            .ok_or("missing launch")?
            .incarnation = LaunchToken::from_bytes([2; 16]);
        bound.process = Some(expected_b.clone());
        store.save_molecule(&mol.id, &bound)?;
        assert!(!stamp_terminal_witness(
            &store,
            &mol.id,
            Some(&expected_a),
            &terminal
        ));
        assert_eq!(store.load_molecule(&mol.id)?.process, Some(expected_b));
        Ok(())
    }

    /// A recorded dispatch is not a finding — otherwise every healthy
    /// worker on the fleet would be reported and the signal would be worth
    /// nothing.
    #[test]
    fn scan_ignores_molecules_that_admit_they_are_running() {
        let (_dir, _store, mut mol) = fixture();
        mol.status = MoleculeStatus::Running;
        let found =
            scan_unrecorded_dispatches(std::slice::from_ref(&mol), |_| "s".to_owned(), |_| true);
        assert!(found.is_empty());

        // Frozen keeps its pane on purpose (`cs freeze`), so it is not a
        // finding either.
        mol.status = MoleculeStatus::Frozen;
        let found =
            scan_unrecorded_dispatches(std::slice::from_ref(&mol), |_| "s".to_owned(), |_| true);
        assert!(found.is_empty());
    }

    /// No live session, no finding — a plain undispatched molecule is the
    /// normal resting state of the backlog.
    #[test]
    fn scan_ignores_pending_molecules_with_no_session() {
        let (_dir, _store, mol) = fixture();
        let found =
            scan_unrecorded_dispatches(std::slice::from_ref(&mol), |_| "s".to_owned(), |_| false);
        assert!(found.is_empty());
    }
}

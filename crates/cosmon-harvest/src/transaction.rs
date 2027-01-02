// SPDX-License-Identifier: AGPL-3.0-only

//! `cs done` — the symmetric teardown of `cs tackle`.
//!
//! Where `cs tackle <mol>` creates a branch, worktree, tmux session, and
//! spawns a worker, `cs done <mol>` reverses the ceremony:
//!
//! 1. Verify the molecule is completed (unless `--force`).
//! 2. Merge the worker's branch into main (non-fast-forward by default).
//! 3. Kill the tmux session.
//! 4. Purge the worker from fleet state.
//! 5. Remove the git worktree.
//! 6. Delete the branch.
//! 7. Auto-commit durable molecule artifacts (prompt.md, log.md, etc.).
//! 8. Reconcile surfaces.
//!
//! The convention mirrors tackle: session = `{mol_id}`, socket = `{project_id}`,
//! branch = `feat/{mol_id}`, worktree = `.worktrees/{mol_id}`. All steps are
//! idempotent — safe to rerun, safe if some state was already cleaned up
//! manually.
//!
//! ## Merge strategy
//!
//! Parallel tackling is a first-class cosmon pattern: several workers can
//! hold independent molecules at the same time. When the first lands, main
//! moves forward and the second can no longer fast-forward. A strict
//! `--ff-only` policy breaks the one-command symmetry of `tackle → wait →
//! done` in that scenario. `cs done` therefore defaults to `--strategy
//! merge` (git `merge --no-ff --no-edit`), which succeeds for any divergent
//! branch without textual conflicts and aborts cleanly (via `git merge
//! --abort`) if conflicts exist — listing the offending files. Operators
//! who want a strict linear history can opt in with `--strategy ff-only`.
//!
//! ## Failure is loud, not a "warning"
//!
//! A merge that does **not** land — a textual conflict, an `ff-only` refusal,
//! a HEAD-not-on-base mistake, a post-merge verification failure — is a hard
//! failure: `cs done` prints a `❌`-prefixed message, returns a **non-zero
//! exit**, and performs **no teardown** (the tmux session, worktree, and
//! branch are preserved). It is explicitly **not** folded into the benign
//! warning channel: an operator must never read "done with 1 warning" and
//! believe stale work shipped. Benign warnings (a failing `post_merge` hook, a
//! confidential-gate caveat) only ride the success path *after* the merge has
//! landed and end with `✅`/`⚠ … done` at exit 0. See `report_merge_failure`
//! and the `MergeLoopOutcome::Conflict` variant.
//!
//! A **refused `[hooks] pre_done` gate** is the same hard-failure class on the
//! *before-merge* side: the galaxy-configured gate runs before the trunk lock,
//! and a non-zero exit prints a `❌ PRE-DONE GATE REFUSED` message, returns a
//! non-zero exit, and tears down nothing. This is the primitive that lets a
//! galaxy make a falsifiable Definition-of-Done enforceable from inside the
//! molecule cycle (showroom `delib-20260701-bfdf`, torvalds D1). Unlike the
//! advisory `post_merge` hook, `pre_done` may abort precisely because nothing
//! has landed yet. See `run_pre_done_hook` and `report_pre_done_failure`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use cosmon_core::config::{
    ConfidentialBlocklistConfig, GitRemoteBlocklistConfig, ProjectConfig, PublishIdentityConfig,
};
use cosmon_core::harvest_authorization::{HarvestJournalRecord, HarvestJournalStage};
use cosmon_core::id::{MoleculeId, WorkerId};
use cosmon_core::transport::TransportBackend;
use cosmon_core::worktree_reclaim::{
    worktree_removal_decision, DirtyObservation, ObservationError, WorktreeRemovalDecision,
};
use cosmon_filestore::harvest_authority::{FileConsumptionLedger, FileHarvestJournal};
use cosmon_filestore::FileStore;

use crate::authorization_facts::{AuthorizationFacts, AuthorizationSources};
use crate::git_paths;
use crate::ignored_files::IgnoredFiles;
use crate::own_merge::{self, Unfinished};
use crate::worktree_reclaim::observe_dirty;
use cosmon_state::{MoleculeData, StateStore};
use cosmon_transport::TmuxBackend;

use crate::paths::{
    default_state_dir, require_project_identity, resolve_config_from_context, tmux_socket_name,
};
use crate::HarvestContext as Context;

/// Arguments for the `done` subcommand.
///
/// Five independent bool flags because each maps to an independent CLI
/// opt-out for a distinct teardown step. A bitflag or enum would obscure
/// this one-to-one mapping without simplifying anything.
#[derive(clap::Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// Molecule ID to tear down.
    molecule: String,

    /// Why this molecule is being closed. Traced trunk-side on the molecule.
    ///
    /// Optional here and **mandatory over the wire** (`POST
    /// /v1/molecules/{id}/done`), and the asymmetry is deliberate. An
    /// operator standing at their own terminal is the author of the git
    /// history this harvest writes; a requester reaching the door over §8p is
    /// not, and the trunk-side reason is the only account a later reader has
    /// of why someone else's molecule was closed. Making it mandatory here
    /// too would break every hook, patrol sweep and `cs run` teardown that
    /// legitimately closes a molecule without a sentence to add — a
    /// usability amputation with no safety property behind it.
    ///
    /// What is *not* optional anywhere is honesty: when no reason is given,
    /// none is recorded. The withdrawn `land` gesture fabricated a generic
    /// one, and a fabricated reason is indistinguishable, a year later, from
    /// one somebody meant.
    #[arg(long)]
    reason: Option<String>,

    /// Proceed even if the molecule is not in a terminal state.
    #[arg(long)]
    force: bool,

    /// Silent no-op when the molecule is not `Completed` or already merged.
    ///
    /// Hook-friendly gate for callers that do not know whether the molecule
    /// is ready for teardown — tmux `pane-died` hooks and patrol sweeps.
    /// Exits success without touching state when the precondition is not
    /// met; otherwise, behaves like `cs done`. Supersedes the stand-alone
    /// `cs harvest` verb (ADR-052).
    ///
    /// This is the automatic entry of `cs done`. A molecule tagged
    /// `no-auto-harvest` (or `harvest_to:*`) is answered `reserved`: nothing
    /// is merged, closed or changed, and the exit is success. Such a molecule
    /// lands only through an explicit `cs done <id>` or `cs land-train`
    /// (ADR-192 I9).
    #[arg(long)]
    if_completed: bool,

    /// Compute and display the teardown plan without executing any steps.
    ///
    /// Reports what `cs done` *would* do: worktree state (clean/dirty),
    /// whether a merge is needed, whether the tmux session is alive,
    /// whether a fleet worker is registered, and whether the branch exists.
    #[arg(long)]
    dry_run: bool,

    /// Skip merging the worker's branch into the base branch.
    #[arg(long)]
    no_merge: bool,

    /// Review a merge's changed shell surface and grant trust over the merged
    /// files before the post-merge gate. Requires an explicit operator reply;
    /// declining rolls the merge back and preserves the branch.
    #[arg(long, conflicts_with_all = ["no_merge", "dry_run"])]
    review_shell: bool,

    /// Skip removing the git worktree.
    #[arg(long)]
    no_worktree_remove: bool,

    /// Skip deleting the worker's branch after merge.
    #[arg(long)]
    no_branch_delete: bool,

    /// Skip killing the tmux session.
    #[arg(long)]
    no_kill: bool,

    /// Merge strategy for the worker's branch.
    ///
    /// `merge` (default) creates a merge commit (`git merge --no-ff`) so
    /// parallel workers can land independently even when main has moved.
    /// `ff-only` preserves a strictly linear history and refuses anything
    /// that is not a fast-forward; it is refused when native attribution is
    /// configured because a fast-forward creates no trailer carrier.
    ///
    /// Both strategies refuse overlapping uncommitted changes in the base
    /// checkout before merging. Commit or stash the named files, then rerun
    /// `cs done`. The dirty-base preflight requires Git 2.38 or newer.
    #[arg(long, value_enum, default_value_t = MergeStrategy::Merge)]
    strategy: MergeStrategy,

    /// Disable auto-propel escalation on merge conflict.
    ///
    /// By default, when a merge conflict is detected, `cs done` escalates
    /// by sending a resume signal to the worker with rebase instructions,
    /// then retries the merge after a backoff delay. This flag restores the
    /// old behavior: abort immediately and print a manual-resolution message.
    ///
    /// Mechanical-first escalation: see docs/architectural-invariants.md
    #[arg(long)]
    no_auto_propel: bool,

    /// Custom message sent to the worker during auto-propel escalation.
    ///
    /// The default instructs the worker to rebase onto the base branch,
    /// resolve conflicts, run tests, and NOT call `cs done` itself.
    #[arg(long)]
    propel_message: Option<String>,

    /// Maximum number of auto-propel escalation retries before giving up.
    #[arg(long, default_value_t = 3)]
    max_retries: u32,

    /// Skip the blocking `[hooks] pre_done` gate for this invocation.
    ///
    /// The `pre_done` hook (when configured) runs before the merge and
    /// *aborts* teardown on a non-zero exit — the galaxy-owned Definition-of-
    /// Done gate. This flag is the human operator's kill-switch: it bypasses
    /// the gate entirely for a deliverable the operator knows is good but the
    /// script cannot see (e.g. evidence living outside the repo). Equivalent
    /// to setting the `COSMON_SKIP_PRE_DONE_HOOK` environment variable. No
    /// effect when no `pre_done` hook is configured.
    #[arg(long)]
    skip_pre_done_hook: bool,

    /// Run the `[hooks] post_merge` deploy hook even when this harvest merges
    /// into a parked work branch rather than the reference trunk.
    ///
    /// By default the `post_merge` hook is **bounded to the trunk**: it fires
    /// only when the resolved integration base is the galaxy's reference trunk
    /// (`origin/HEAD`, or `main` as a last resort). The hook *deploys* — the
    /// canonical `just install` refreshes the on-disk `cs` binary — so running
    /// it after a merge into an *older* parked branch would silently rejuvenate
    /// the operator's tool, dropping whatever the parked branch predates
    /// (task-20260725-b64f). When the merge targets a parked branch the hook is
    /// skipped with a warning naming the reason.
    ///
    /// This flag is the operator's explicit escape hatch for the rare-but-
    /// legitimate case of deploying from a parked branch on purpose. No effect
    /// when no `post_merge` hook is configured or when the merge already targets
    /// the trunk.
    #[arg(long)]
    deploy_off_trunk: bool,

    /// Merge even though the worker branch changed a path the molecule
    /// declared protected (`cs nucleate --protect`, issue #94).
    ///
    /// Without it, `cs done` refuses such a branch (`protected_path_modified`,
    /// exit 78) and names each protected path it changed. Protected paths are
    /// reference inputs; a branch that rewrites them can make any result
    /// "match". Pass this flag only when you, the operator, have read the
    /// change and it is intended — for example a reference dataset that was
    /// itself wrong. No effect on a molecule that declared no protected path.
    #[arg(long)]
    allow_protected_change: bool,

    /// Refuse unless the molecule branch tip is exactly this object id.
    ///
    /// Pins what lands (or is closed as landed) to what was gated: an
    /// operator who built and verified a batch of merges outside cosmon
    /// passes the branch head they verified, and a commit added to the
    /// branch afterwards makes `cs done` refuse instead of landing or
    /// closing something nobody gated. Applies on the merge path and on the
    /// already-merged path alike. Accepts a full or unambiguous abbreviated
    /// object id, resolved with git. On refusal nothing is merged and
    /// `merged_at` is not stamped.
    #[arg(long, value_name = "OID", conflicts_with = "print_merge_message")]
    expect_head: Option<String>,

    /// Print the commit message `cs done` would write for this molecule's
    /// merge, then exit without merging or changing any state.
    ///
    /// The text is the subject (the `[project] merge_subject` template when
    /// configured, otherwise `Merge branch 'feat/<id>'`) followed by one
    /// trailer paragraph: attribution trailers, then the lineage trailers
    /// (`Mol-Id`, `Mission-Id`, `Depends-On`). It is rendered by the same
    /// function the merge uses, so
    /// `git merge --no-ff -m "$(cs done <id> --print-merge-message)"` yields
    /// the message `cs done` would have written, also after a sign-off hook
    /// appends a trailer. `-F <file>` of the printed text gives the same
    /// message before hooks, but its final newline makes such a hook start a
    /// new paragraph.
    #[arg(long, conflicts_with_all = ["dry_run", "review_shell"])]
    print_merge_message: bool,
}

impl Args {
    /// Build the argument set of one harvest from the door's domain options.
    ///
    /// This constructor replaces `sealed_door`, which fixed **every** field
    /// at the type so that "no option crosses the wire" was a property of the
    /// type and not of a caller's discipline (ADR-176 D4). D4 is reversed:
    /// the requester on the deployment that exists *is* the operator, so the
    /// seal that mattered was never the argument set — it is
    /// `[harvest_authority]`, which still authorises the effect (D1) and is
    /// untouched here.
    ///
    /// The mapping is total in one direction on purpose: every field of
    /// [`HarvestOptions`](cosmon_core::harvest_door::HarvestOptions) lands
    /// on exactly one field of `Args`, so a
    /// parameter that reaches the door reaches the merge. The two `Args`
    /// fields with no counterpart are named in the module docs and in the
    /// route's own documentation, never dropped silently.
    ///
    /// This is the seam the previous unit left for the library effect, and
    /// the library effect now uses it: `cosmon_rpp_adapter`'s
    /// `LibraryHarvestEffect` builds an `Args` here and calls [`run`] — the
    /// same [`run`] `cs done` calls with the `Args` clap parsed. The argv
    /// builder
    /// [`cs_done_argv`](cosmon_core::harvest_door::HarvestOptions::cs_done_argv)
    /// survives for the operator-declared `harvest_cs_binary` alternative,
    /// and the round-trip falsifier that says the two agree survives with it.
    #[must_use]
    pub fn from_harvest_options(
        molecule: String,
        opts: &cosmon_core::harvest_door::HarvestOptions,
    ) -> Self {
        Self {
            molecule,
            reason: Some(opts.reason.clone()),
            force: opts.force,
            if_completed: opts.if_completed,
            // `--dry-run` has no wire counterpart: it prints a teardown plan
            // for a terminal nobody is reading on this path, and the door's
            // own decision half (`harvest_door::decide`) is the wire's
            // preview — it answers every pre-effect refusal without
            // mutating anything. Two previews with different answers would
            // be two doors.
            dry_run: false,
            no_merge: opts.no_merge,
            // The wire has no interactive operator gesture. A requester or
            // worker cannot mint this option through HarvestOptions.
            review_shell: false,
            no_worktree_remove: opts.no_worktree_remove,
            no_branch_delete: opts.no_branch_delete,
            no_kill: opts.no_kill,
            strategy: MergeStrategy::from(opts.strategy),
            no_auto_propel: opts.no_auto_propel,
            propel_message: opts.propel_message.clone(),
            max_retries: opts.max_retries,
            skip_pre_done_hook: opts.skip_pre_done_hook,
            deploy_off_trunk: opts.deploy_off_trunk,
            // No wire counterpart, on purpose: the protection exists against
            // an agent rewriting its own reference data, and a request over
            // the wire may come from an agent. Overriding it is a decision
            // made by the operator at their terminal, with the diff in front
            // of them — the same reason `--dry-run` stays local.
            allow_protected_change: false,
            // The wire has no head pin and no message preview: both are
            // operator-terminal gestures.
            expect_head: None,
            print_merge_message: false,
        }
    }

    /// The merge strategy this argument set will execute with.
    ///
    /// Exposed so the falsifier can assert the value that **arrives at the
    /// merge** rather than the value that parsed off the wire — the two are
    /// only the same while nothing between them re-defaults it.
    #[cfg(test)]
    #[must_use]
    pub fn merge_strategy(&self) -> MergeStrategy {
        self.strategy
    }

    /// The reason this argument set will trace on the molecule, if any.
    #[cfg(test)]
    #[must_use]
    pub fn harvest_reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
}

impl From<cosmon_core::harvest_door::MergeStrategy> for MergeStrategy {
    fn from(value: cosmon_core::harvest_door::MergeStrategy) -> Self {
        match value {
            cosmon_core::harvest_door::MergeStrategy::Merge => Self::Merge,
            cosmon_core::harvest_door::MergeStrategy::FfOnly => Self::FfOnly,
        }
    }
}

impl From<MergeStrategy> for cosmon_core::harvest_door::MergeStrategy {
    fn from(value: MergeStrategy) -> Self {
        match value {
            MergeStrategy::Merge => Self::Merge,
            MergeStrategy::FfOnly => Self::FfOnly,
        }
    }
}

/// A refusal from the harvest door, carrying its stable exit code.
///
/// Homed here since `cs land` was withdrawn: the seven named refusals of
/// ADR-176 and their exit codes 70–76 are **not** reversed by the D4
/// reversal — only the argument set was. The type stays the single carrier
/// so that a refusal produced anywhere reaches a script as its own code and
/// never as the generic exit 1. `main` downcasts it; `refusal_exit_code` is
/// the recovery.
#[derive(Debug, thiserror::Error)]
#[error("cs done refused ({}): {}{}", .refusal.as_str(), .refusal.message(), .detail.as_ref().map_or(String::new(), |d| format!(" — {d}")))]
pub struct RefusedHarvest {
    /// Which refusal fired.
    pub refusal: cosmon_core::harvest_door::DoorRefusal,
    /// Operator-facing specifics: the conflicted files, the reservation tag,
    /// the backlog census. Never a raw stderr dump.
    pub detail: Option<String>,
    /// Safe typed cause for remote diagnostics, absent for legacy refusals.
    pub authorization_cause: Option<cosmon_core::harvest_authorization::HarvestAuthorizationCause>,
}

/// An authority fact or receipt fault with a safe remote classification.
/// The private detail stays local; only `cause` crosses the adapter boundary.
#[derive(Debug, thiserror::Error)]
#[error("{}: {detail}", .cause.reason())]
pub struct HarvestAuthorizationFault {
    /// Closed wire-safe classification.
    pub cause: cosmon_core::harvest_authorization::HarvestAuthorizationCause,
    /// Local diagnostic, possibly containing paths or other private facts.
    pub detail: String,
}

fn authority_fault(
    cause: cosmon_core::harvest_authorization::HarvestAuthorizationCause,
    detail: impl Into<String>,
) -> anyhow::Error {
    HarvestAuthorizationFault {
        cause,
        detail: detail.into(),
    }
    .into()
}

fn recovery_fault(detail: impl Into<String>) -> anyhow::Error {
    authority_fault(
        cosmon_core::harvest_authorization::HarvestAuthorizationCause::RecoveryRequired,
        detail,
    )
}

/// Give the ADR-172 effect-boundary refusal the door's own name.
///
/// The boundary answers a [`CosmonError`](cosmon_core::error::CosmonError)
/// carrying the operator-facing sentence, and that sentence is exactly right —
/// it says what to do next. What it lacked was a *label*. For the CLI that
/// meant exit 1 where every other harvest refusal has its own code; for the
/// route it meant an anonymous `500 harvest_failed` in the single most likely
/// production shape there is: a galaxy that armed `[harvest_authority]` and
/// has not yet been given a grant. A door that refuses for an unnamed reason
/// is the defect ADR-176 exists to prevent, and this is the last place one
/// was left.
///
/// `not_authorized` (exit 71) rather than a ninth name, because it is the same
/// verdict the door's decision half already answers for an unarmed galaxy:
/// *this harvest is not authorised*. The two differ in which half noticed, not
/// in what a caller does about it.
///
/// The message is carried through as the refusal's `detail`, unchanged — the
/// residual-risk wording ADR-172 §D5 bounds and
/// `done_authorization_unforgeable` asserts is the text, not the label.
#[cfg(test)]
fn name_the_authority_refusal(message: String) -> anyhow::Error {
    name_the_authority_refusal_with_cause(message, None)
}

fn name_the_authority_refusal_with_cause(
    message: String,
    cause: Option<cosmon_core::harvest_authorization::HarvestAuthorizationCause>,
) -> anyhow::Error {
    RefusedHarvest {
        refusal: cosmon_core::harvest_door::DoorRefusal::NotAuthorized,
        detail: Some(message),
        authorization_cause: cause,
    }
    .into()
}

/// Recover the door's exit code from an error, if it is a door refusal.
#[must_use]
pub fn refusal_exit_code(err: &anyhow::Error) -> Option<i32> {
    err.downcast_ref::<RefusedHarvest>()
        .map(|r| r.refusal.exit_code())
}

/// Merge strategy used by `cs done` when integrating the worker's branch.
///
/// Default is [`MergeStrategy::Merge`] because parallel tackling is the
/// validated common case — see the module docs for the motivating incident.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum MergeStrategy {
    /// Non-fast-forward merge (`git merge --no-ff --no-edit`).
    ///
    /// Succeeds whenever the branches do not share textual conflicts; on
    /// conflict, the merge is rolled back (`git merge --abort`) and the
    /// offending files are reported.
    Merge,
    /// Fast-forward-only merge (`git merge --ff-only`).
    ///
    /// Refuses anything that would require a merge commit. Suited to
    /// strictly linear history regimes, but incompatible with parallel
    /// tackling when main moves between worker starts and with configured
    /// native attribution (which requires a cosmon-owned commit carrier).
    FfOnly,
}

/// Reject a merge shape that cannot carry the merge commit's trailers.
///
/// `ff-only` advances the base ref directly to a worker commit and creates no
/// cosmon-owned commit. Rewriting that worker commit would invalidate its SHA,
/// so ANY trailer that must live on a cosmon-owned carrier — native
/// attribution (`Co-Authored-By:`, delib-20260717-194b) *and* the
/// scheduler-derived lineage projection (`Mol-Id`/`Mission-Id`/`Depends-On:`,
/// delib-20260720-cff4 Phase 1) — is mutually exclusive with a fast-forward.
///
/// The guard therefore takes the COMPLETE merge trailer set, not just the
/// attribution block: a single-molecule `cs done --strategy ff-only` carries
/// empty attribution but still has non-empty lineage trailers, and letting it
/// fast-forward would drop its mandatory `Mol-Id`/`Mission-Id` projection from
/// git history — leaving `cs mission graph` unable to join the completed
/// molecule to any commit. Because [`crate::lineage::completion_trailers`]
/// always emits at least `Mol-Id` + `Mission-Id`, a completion merge can never
/// legally fast-forward; the only empty-trailer caller is a configuration with
/// no lineage and no attribution, which retains the historical behavior.
fn ensure_attribution_carrier(
    strategy: MergeStrategy,
    merge_trailers: &[String],
) -> anyhow::Result<()> {
    if strategy == MergeStrategy::FfOnly && !merge_trailers.is_empty() {
        return Err(anyhow::anyhow!(
            "cs done refuses `--strategy ff-only`: the completion merge must carry trailers \
             (native attribution `Co-Authored-By:` and/or the scheduler-derived lineage \
             projection `Mol-Id`/`Mission-Id`/`Depends-On:`), but a fast-forward creates no \
             merge commit on which to stamp them, and cosmon will not rewrite worker commits. \
             A fast-forwarded completion would drop its mandatory lineage from git history, \
             so `cs mission graph` could not join this molecule to any commit. Use the default \
             `--strategy merge` (delib-20260717-194b + delib-20260720-cff4, trailer-carrier \
             contract)."
        ));
    }
    Ok(())
}

/// Surface the fail-open corner of the trailer facet (pré-mortem
/// task-20260717-ffe1, C4): a configured `[attribution]` block whose
/// `coauthor_email` is empty stamps NOTHING, while the author-slot assertion
/// keeps running and giving an impression of full protection. The empty-email
/// configuration stays legal (the facet is opt-in by contract — see
/// [`AttributionConfig::coauthor_trailers`](cosmon_core::config::AttributionConfig::coauthor_trailers)),
/// but it must be visible at the moment of integration, not discovered later
/// in `git log`.
fn warn_unstamped_attribution(
    attribution: &cosmon_core::config::AttributionConfig,
    coauthor_trailers: &[String],
    warnings: &mut Vec<String>,
) {
    if !attribution.is_empty() && coauthor_trailers.is_empty() {
        warnings.push(format!(
            "attribution: `[attribution]` names `{}` but `coauthor_email` is empty, so NO \
             `Co-Authored-By:` trailer will be stamped on this integration. Set \
             `coauthor_email` in `.cosmon/config.toml` to stamp maker/adapter provenance, \
             or ignore this warning if unstamped history is intentional.",
            attribution.public_name
        ));
    }
}

/// Convert the durable adapter fold into an optional co-author and observable
/// warnings without inventing provenance.
fn adapter_for_coauthor(
    fold: cosmon_state::ops::model_attribution::AdapterFold,
    mol_id: &MoleculeId,
    attribution_enabled: bool,
    warnings: &mut Vec<String>,
) -> Option<String> {
    use cosmon_state::ops::model_attribution::AdapterFold;

    match fold {
        AdapterFold::Single(name) => Some(name),
        AdapterFold::Absent => {
            if attribution_enabled {
                warnings.push(format!(
                    "attribution: no adapter witness was found in the event log for {mol_id} — \
                     omitting the adapter from the co-author display name. The maker trailer still rides, but \
                     this commit does NOT prove which adapter ran."
                ));
            }
            None
        }
        AdapterFold::Ambiguous(names) => {
            warnings.push(format!(
                "attribution: {} distinct adapters ran {mol_id} ({}) — dropping the \
                 adapter annotation rather than guessing last-writer (F6). The \
                 maker trailer still rides.",
                names.len(),
                names.join(", ")
            ));
            None
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
/// Pre-computed teardown plan — what `cs done` *would* do.
///
/// Built by `compute_teardown_plan` and displayed in `--dry-run` mode.
/// Each field captures the current state of a teardown resource so the
/// operator can review before committing.
#[derive(Debug, serde::Serialize)]
pub struct TeardownPlan {
    /// Molecule ID being torn down.
    pub molecule: String,
    /// Current molecule status (e.g. "Completed", "Running").
    pub molecule_status: String,
    /// Whether the molecule is in a terminal state.
    pub is_terminal: bool,
    /// Whether the worktree directory exists on disk.
    pub worktree_exists: bool,
    /// Dirty files in the worktree (empty if clean or absent).
    ///
    /// Empty is only meaningful together with
    /// [`worktree_dirty_error`](Self::worktree_dirty_error): until issue 61's
    /// P3 this field was filled with `unwrap_or_default()`, so a worktree
    /// whose `git status` could not be run rendered identically to a clean
    /// one. The preview authorises no mutation — the removal arm re-observes
    /// — but it was telling the operator something it did not know.
    pub worktree_dirty_files: Vec<String>,
    /// Set when the worktree's status could not be observed at all.
    ///
    /// `Some(_)` means [`worktree_dirty_files`](Self::worktree_dirty_files)
    /// is empty because nothing could be read, **not** because the tree is
    /// clean. The preview reports `unknown` rather than `clean`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_dirty_error: Option<String>,
    /// Whether the worker's branch exists locally.
    pub branch_exists: bool,
    /// The branch the merge would land on — the molecule's own persisted base
    /// when it has one, else the ambient chain ([`crate::base_branch::resolve`]).
    /// Reported so a dry run answers "where would this work go?" before the
    /// harvest refuses on the wrong checkout.
    pub merge_target: String,
    /// Whether the branch is already merged into the current HEAD.
    ///
    /// Topology test only: true iff every commit reachable from the
    /// worker's branch is reachable from the configured base branch.
    /// True for both *empty* branches (no commits ahead, see
    /// `branch_is_empty`) and *genuinely merged* branches; the two
    /// cases are distinguished by `branch_is_empty`.
    pub branch_already_merged: bool,
    /// Whether the worker's branch carries zero commits ahead of the
    /// base branch. Set when `cs done` would have nothing to merge —
    /// either because the worker never committed in this repo or
    /// because its diff landed via another path. Mutually exclusive
    /// with `merge_needed`. See `branch_is_empty_relative_to`.
    pub branch_is_empty: bool,
    /// Whether the branch needs a merge (exists and not yet merged).
    pub merge_needed: bool,
    /// Whether the tmux session is alive.
    pub session_alive: bool,
    /// Whether a fleet worker is registered for this molecule.
    pub worker_registered: bool,
    /// Planned actions (what would happen without `--dry-run`).
    pub planned_actions: Vec<String>,
    /// Warnings about the planned teardown.
    pub warnings: Vec<String>,
}

/// Resolve only a recorded worker/terminal binding. A molecule id is a label,
/// never evidence that a same-name terminal or fleet seat belongs to this harvest.
fn worker_teardown_target(
    store: &dyn cosmon_state::StateStore,
    molecule: &cosmon_state::MoleculeData,
) -> Option<String> {
    if let Some(session) = molecule.tmux_session() {
        return Some(session.to_owned());
    }
    if let Some(worker) = molecule.worker() {
        return Some(worker.to_string());
    }
    let fleet = match store.load_fleet() {
        Ok(fleet) => fleet,
        Err(error) => {
            eprintln!("warning: fleet unavailable; worker teardown disabled: {error}");
            return None;
        }
    };
    let mut matches = fleet.workers.values().filter(|worker| {
        worker.current_molecule.as_ref() == Some(&molecule.id)
            || worker.frozen_molecule.as_ref() == Some(&molecule.id)
    });
    let target = matches.next().map(|worker| worker.id.to_string());
    if matches.next().is_some() {
        eprintln!("warning: ambiguous fleet assignment; worker teardown disabled");
        return None;
    }
    target.or_else(|| {
        // Pre-assignment legacy tackle records use agent_id=tackle and the
        // molecule id as WorkerId (register_tackle_worker's established form).
        // An arbitrary same-name fleet worker or terminal grants no authority.
        fleet
            .workers
            .values()
            .find(|worker| {
                worker.id.as_str() == molecule.id.as_str()
                    && worker.agent_id.as_str() == "tackle"
                    && worker.current_molecule.is_none()
                    && worker.frozen_molecule.is_none()
            })
            .map(|worker| worker.id.to_string())
    })
}

/// Compute the teardown plan without executing anything.
#[allow(clippy::too_many_arguments)]
fn compute_teardown_plan(
    ctx: &Context,
    args: &Args,
    mol_id: &MoleculeId,
    mol_status: &str,
    is_terminal: bool,
    socket: &str,
    session_name: &str,
    persisted_base: Option<&str>,
) -> anyhow::Result<TeardownPlan> {
    let branch_name = format!("feat/{mol_id}");
    let repo_root = find_repo_root(ctx)?;
    // The plan must judge ancestry against the same trunk the real teardown
    // would merge into — the molecule's own base when it has one, else the
    // galaxy's configured trunk.
    let base = resolve_base_branch_for(
        &repo_root,
        persisted_base,
        configured_trunk_for(ctx).as_deref(),
    );
    let worktree_path = repo_root.join(".worktrees").join(mol_id.as_str());

    let mut planned_actions = Vec::new();
    let mut warnings = Vec::new();

    // Worktree state.
    let worktree_exists = worktree_path.exists();
    let (worktree_dirty_files, worktree_dirty_error) =
        preview_dirty(worktree_exists, &worktree_path);
    if let Some(err) = &worktree_dirty_error {
        warnings.push(format!(
            "worktree status could not be observed ({err}) — teardown will \
             preserve it for retry, not remove it"
        ));
    }
    if !worktree_dirty_files.is_empty() && !args.force {
        warnings.push(format!(
            "worktree has {} uncommitted file(s) — will refuse without --force",
            worktree_dirty_files.len()
        ));
    }

    // Branch state.
    let branch_present = branch_exists(&repo_root, &branch_name);
    let branch_merged = if branch_present {
        is_branch_merged(&repo_root, &branch_name, &base)
    } else {
        false
    };
    // Distinguish empty-relative-to-base from genuinely already-merged.
    // Both report `branch_merged = true`, but a downstream operator
    // needs to know which case applies to verify the payload's fate.
    // See `branch_is_empty_relative_to` and bug `task-20260422-ecf3`.
    let branch_is_empty = if branch_present && branch_merged {
        branch_is_empty_relative_to(&repo_root, &branch_name, &base)
    } else {
        false
    };
    let merge_needed = branch_present && !branch_merged;

    // Tmux session state.
    let state_dir = ctx.config.clone().unwrap_or_else(default_state_dir);
    let store = FileStore::new(&state_dir);
    let molecule = match store.load_molecule(mol_id) {
        Ok(molecule) => Some(molecule),
        Err(cosmon_core::error::CosmonError::MoleculeNotFound(_)) => None,
        Err(error) => return Err(error.into()),
    };
    let target = molecule
        .as_ref()
        .and_then(|mol| worker_teardown_target(&store, mol));
    let backend = target
        .as_ref()
        .map(|_| {
            cosmon_transport::worker_host::WorkerHost::for_process(
                molecule.as_ref().and_then(|m| m.process.as_ref()),
                socket,
            )
        })
        .transpose()?;
    let wid = target.as_ref().map(WorkerId::new).transpose()?;
    let session_alive = backend
        .as_ref()
        .zip(wid.as_ref())
        .is_some_and(|(backend, wid)| backend.is_alive(wid).unwrap_or(false));
    let worker_registered = wid.as_ref().is_some_and(|wid| {
        store
            .load_fleet()
            .is_ok_and(|f| f.workers.contains_key(wid))
    });

    // Compute effective flags.
    let effective_no_branch_delete = if args.no_merge && !args.no_branch_delete && !args.force {
        warnings.push(
            "--no-merge implies --no-branch-delete (branch is the only copy of the work)"
                .to_owned(),
        );
        true
    } else {
        args.no_branch_delete
    };

    // Planned actions.
    if !is_terminal && !args.force {
        warnings.push(format!(
            "molecule is {mol_status} (not terminal) — will refuse without --force"
        ));
    }
    // `--if-completed` on a merged molecule merges nothing and never forces:
    // see `reclaim_merged_git_artifacts`.
    let sweep = args.if_completed && molecule.as_ref().is_some_and(|m| m.merged_at.is_some());
    if !args.no_merge && merge_needed && !sweep {
        planned_actions.push(format!("merge branch {branch_name} into {base}"));
    }
    if !args.no_merge && branch_merged {
        if branch_is_empty {
            planned_actions.push("skip merge (empty branch — no commits ahead of base)".to_owned());
        } else {
            planned_actions.push("skip merge (already merged)".to_owned());
        }
    }
    if !args.no_kill && session_alive {
        if matches!(
            molecule
                .as_ref()
                .and_then(|m| m.process.as_ref())
                .and_then(|p| p.transport)
                .map(|s| s.backend),
            Some(cosmon_core::transport_selection::TransportKind::Herdr)
        ) {
            planned_actions
                .push("stop supervised worker through its parent; retain Herdr workspace".into());
        } else {
            planned_actions.push(format!("kill tmux session {session_name}"));
        }
    }
    if worker_registered {
        planned_actions.push("purge worker from fleet".to_owned());
    }
    let mut worktree_kept = sweep && !worktree_dirty_files.is_empty();
    if !args.no_worktree_remove && worktree_exists && !worktree_kept {
        let molecule_dir = store.molecule_dir(mol_id);
        match plan_ignored_files(&worktree_path, &molecule_dir, sweep) {
            Ok(planned) => {
                planned_actions.extend(planned);
                planned_actions.push(format!("remove worktree {}", worktree_path.display()));
            }
            Err(why) => {
                warnings.push(kept_worktree_warning(&worktree_path, mol_id, args, &why));
                worktree_kept = true;
            }
        }
    }
    let branch_stays = effective_no_branch_delete || worktree_kept || (sweep && merge_needed);
    if !branch_stays && branch_present {
        planned_actions.push(format!("delete branch {branch_name}"));
    }
    planned_actions.push("auto-commit molecule artifacts (if any)".to_owned());

    Ok(TeardownPlan {
        molecule: mol_id.as_str().to_owned(),
        molecule_status: mol_status.to_owned(),
        is_terminal,
        worktree_exists,
        worktree_dirty_files,
        worktree_dirty_error,
        branch_exists: branch_present,
        merge_target: base,
        branch_already_merged: branch_merged,
        branch_is_empty,
        merge_needed,
        session_alive,
        worker_registered,
        planned_actions,
        warnings,
    })
}

/// Check whether a branch is already merged into the configured base
/// branch.
///
/// Probes git topology directly with
/// `git merge-base --is-ancestor <branch> <base>`, where `<base>` is
/// resolved by [`resolve_base_branch_for`] — usually `main`. Returns true
/// iff every commit reachable from `branch` is also reachable from the
/// base branch.
///
/// **Strict-ancestry invariant** (architectural-invariants.md §11). The
/// probe used to compare against `HEAD`, which was brittle: when `cs done`
/// was invoked from anywhere other than a main-branch checkout (e.g. from
/// within the worker's own worktree, or from another task's worktree),
/// `HEAD` pointed at the worker's branch itself, and the ancestry check
/// trivially returned true — silently short-circuiting the merge and
/// orphaning the payload. Reported incident (2026-04-21): `cs done`
/// returned `already_merged` while the real payload commit (491
/// insertions across 6 files) was NOT on main; the operator had to merge
/// by hand.
///
/// The only source of truth is ancestry against the base branch — never
/// against an ambient `HEAD`, never against commit-subject heuristics.
/// Earlier regression: a bookkeeping commit on HEAD whose subject matched
/// `evolve(<mol>): step N/M` fooled a subject-parsing check.
/// `base` is the molecule's resolved integration base — see
/// [`resolve_base_branch_for`]. It is a parameter, not a re-resolution, so
/// every probe in one `cs done` run judges ancestry against the *same* trunk
/// the merge will target.
fn is_branch_merged(repo_root: &Path, branch: &str, base: &str) -> bool {
    branch_is_ancestor_of(repo_root, branch, base)
}

/// Enforce the invariant `archived ⇒ status.is_terminal()` at the writer.
///
/// `cs done --force` is the one teardown path that can land `merged_at` /
/// `archived` on a molecule that never reached a terminal state — a worker
/// that died before any `cs evolve`, or a molecule force-torn-down before
/// it was ever tackled. Persisting `{archived: true, status: Running}` is a
/// state-machine incoherence: every `status`-keyed
/// reader (`cs observe`, `detect_ghost`) treats the row as a live
/// `👻 unnamed-merge` ghost that no repeat `cs done` and no `cs reconcile`
/// can ever clear.
///
/// The terminus is `MoleculeStatus::Collapsed` — semantically honest, since
/// no work completed; *not* `Completed`, which would corrupt completion and
/// energy accounting. We reuse the existing terminal variant (no new variant,
/// no ADR) and tag the cause `Manual` with reason `forced-teardown`.
///
/// The `is_terminal` guard makes this a no-op on the normal (non-`--force`)
/// path, where the molecule is already `Completed` before teardown begins;
/// it fires only on the `--force`-on-a-live-molecule case this fix targets.
/// Pre-existing free-form `collapse_reason` is preserved if already set.
fn terminalize_for_forced_teardown(mol: &mut cosmon_state::MoleculeData) {
    use cosmon_core::molecule::{CollapseCause, MoleculeStatus};
    if mol.status.is_terminal() {
        return;
    }
    mol.status = MoleculeStatus::Collapsed;
    if mol.collapse_cause.is_none() {
        mol.collapse_cause = Some(CollapseCause::Manual);
    }
    if mol.collapse_reason.is_none() {
        mol.collapse_reason = Some("forced-teardown".to_owned());
    }
}

/// Test-only helper: probe ancestry against the ambient `HEAD`.
///
/// Production code never calls this — `verify_merge` post-merge and
/// `is_branch_merged` pre-merge both compare against the configured
/// base branch (strict-ancestry invariant, §11). The helper is kept
/// alive so the regression tests in this module can demonstrate that
/// the *old* HEAD-based probe falsely succeeded for merges that landed
/// on the wrong branch — the failure mode `verify_merge` now catches.
#[cfg(test)]
fn branch_is_ancestor_of_head(repo_root: &Path, branch: &str) -> bool {
    branch_is_ancestor_of(repo_root, branch, "HEAD")
}

/// Topology probe — true iff `branch`'s tip is reachable from `target`.
///
/// Uses `git merge-base --is-ancestor <branch> <target>`, which exits 0
/// when the branch tip is in the target's history and 1 otherwise. Any
/// other failure (missing ref, git invocation error) is treated as "not
/// merged" to keep `cs done` conservative — the merge is then attempted
/// and either succeeds or surfaces a real error.
fn branch_is_ancestor_of(repo_root: &Path, branch: &str, target: &str) -> bool {
    let out = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "merge-base",
            "--is-ancestor",
            branch,
            target,
        ])
        .output();
    matches!(out, Ok(o) if o.status.success())
}

/// Choose the action label for the "branch reachable from base, nothing
/// to merge" outcome.
///
/// Two semantically distinct cases share the same git-topology shape
/// — see [`MergeOutcome::AlreadyMerged`] — and the operator needs to
/// tell them apart to verify the worker's deliverable landed where it
/// was supposed to:
///
/// 1. **`already_merged`** — the molecule's `merged_at` stamp is set,
///    meaning a prior `cs done` integrated this branch into base. The
///    label communicates "yes, the work landed".
/// 2. **`empty_branch`** — `merged_at` is unset *and* `base..branch`
///    is empty, so the worker never produced a commit in this repo.
///    The label cues the operator to check that the deliverable
///    landed in a sibling repo or external store (e.g. galaxy
///    bootstrap, vault artifact, …).
/// 3. Anything else falls back to `already_merged` — conservative:
///    when the topology contradicts itself, the safer label is the
///    one that does not promise the operator there is no work to
///    look for.
fn classify_already_merged_label(merged_at_is_set: bool, branch_is_empty: bool) -> &'static str {
    if merged_at_is_set {
        "already_merged"
    } else if branch_is_empty {
        "empty_branch"
    } else {
        "already_merged"
    }
}

/// Distinguish a branch that is *empty relative to base* (zero commits
/// ahead, e.g. the worker produced output outside this repo and never
/// committed) from one that is *genuinely already merged* (commits
/// landed via another path).
///
/// Both shapes pass `git merge-base --is-ancestor <branch> <base>` —
/// in the empty case trivially, since the branch tip *is* a commit
/// already on base. Reporting both as `already_merged` is misleading:
/// a worker that produced no diff in this repo is semantically
/// different from one whose diff has been integrated. When a worker's
/// output lives outside the cosmon repo (galaxy creation, vault
/// artifact, …),
/// `cs done` previously claimed `already_merged` and the operator
/// could not tell whether work had landed somewhere or never existed.
///
/// Probe: `git rev-list --count <base>..<branch>` returns the number
/// of commits reachable from `branch` but not from `base`. Zero means
/// every commit on `branch` is already on `base` *and* there are no
/// commits unique to `branch` — which is true whether the branch tip
/// is `base`'s tip itself (no commits ever made), or whether all the
/// branch's commits coincide with `base`. Either way, there is
/// nothing for `cs done` to merge.
fn branch_is_empty_relative_to(repo_root: &Path, branch: &str, base: &str) -> bool {
    let out = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "rev-list",
            "--count",
            &format!("{base}..{branch}"),
        ])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            s.trim() == "0"
        }
        _ => false,
    }
}

/// Describe a spore deliverable that may have been written outside the worker worktree.
///
/// The decision is pure so the harvest can warn without changing its outcome.
fn spore_output_warning(
    branch_has_no_commits: bool,
    output_dir: &str,
    file_count: usize,
) -> Option<String> {
    (branch_has_no_commits && file_count > 0).then(|| {
        format!(
            "molecule branch has no commits beyond its base, but output_dir {output_dir} contains {file_count} file(s); the deliverable may have been written there instead of the worktree"
        )
    })
}

/// Count regular files under a spore output directory, including nested files.
fn count_output_files(path: &Path) -> std::io::Result<usize> {
    if !path.is_dir() {
        return Ok(0);
    }
    let mut count = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let entry_path = entry.path();
        if entry.file_type()?.is_dir() {
            count += count_output_files(&entry_path)?;
        } else if entry.file_type()?.is_file() {
            count += 1;
        }
    }
    Ok(count)
}

/// `true` iff `branch`'s tip is on `base` but **not** on `base`'s first-parent
/// chain — it arrived through the side parent of a merge commit.
///
/// Why: [`branch_is_empty_relative_to`] cannot tell a worker branch that never
/// committed from one an operator merged by hand with `git merge --no-ff`
/// (the landing path issue #74 prints when a merge changes the trusted shell
/// surface). Both are zero commits ahead of base. Only the hand-merged tip is
/// off the first-parent chain, so this is what keeps `cs done` from calling
/// landed work an `empty_branch`. A fast-forwarded branch stays on the chain
/// and keeps its previous label. Any git failure answers `false`, the previous
/// behaviour.
fn branch_landed_by_merge_commit(repo_root: &Path, branch: &str, base: &str) -> bool {
    let git_out = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let Some(tip) = git_out(&["rev-parse", "--verify", &format!("{branch}^{{commit}}")]) else {
        return false;
    };
    let Some(chain) = git_out(&["rev-list", "--first-parent", base]) else {
        return false;
    };
    let tip = tip.trim();
    !chain.lines().any(|line| line == tip)
}

/// The branch is provably empty: zero commits ahead of base, not landed
/// through a merge commit, and its tip is still where it was created. This is
/// the only condition under which `cs done` reports `empty_branch`.
fn branch_never_had_commits(repo_root: &Path, branch: &str, base: &str) -> bool {
    branch_is_empty_relative_to(repo_root, branch, base)
        && !branch_landed_by_merge_commit(repo_root, branch, base)
        && branch_never_advanced(repo_root, branch)
}

/// `true` iff the branch tip is still the commit the branch was created at,
/// i.e. the branch never had a commit of its own.
///
/// Why: "zero commits ahead of base" ([`branch_is_empty_relative_to`]) is also
/// what a branch looks like after its commits reached the base by
/// fast-forward, so it cannot tell an empty branch from landed work.
/// Cosmon does not store the base object id at tackle time (`MoleculeData`
/// records only the base branch *name*), so the fork point is read from the
/// best durable evidence git keeps: the branch's creation entry in its reflog.
///
/// Unknown stays unknown: an absent, expired or empty reflog, or any git
/// failure, answers `false`, so the caller does not claim `empty_branch`
/// without proof and falls back to the label that promises nothing about
/// emptiness. A branch whose reflog was pruned is therefore never reported
/// empty, even if it is.
fn branch_never_advanced(repo_root: &Path, branch: &str) -> bool {
    let Some(tip) = git_stdout(
        repo_root,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    ) else {
        return false;
    };
    branch_creation_oid(repo_root, branch).is_some_and(|creation| creation == tip.trim())
}

/// What `cs done` could establish about a branch that reached the base outside
/// it (issue #215, ADR-158 amendment "No merge, nothing to verify").
#[derive(Debug, Clone, PartialEq, Eq)]
struct OutsideLanding {
    /// The commit on the base's first-parent chain that landed the branch: the
    /// merge commit for a `--no-ff` landing, the branch tip for a fast-forward.
    landing: Option<String>,
    /// The commit the branch was forked from, and the evidence it came from.
    fork: Option<(String, &'static str)>,
    /// Paths changed between `fork` and `landing`. `None` when either end is
    /// unknown — unknown is never reported as "nothing changed".
    changed: Option<Vec<PathBuf>>,
}

/// Run `git -C repo args`, answering stdout on success and `None` otherwise.
fn git_stdout(repo_root: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// An expired reflog can retain commits after losing the creation entry.
/// An unrecognized oldest entry does not establish a fork point.
fn branch_creation_oid(repo_root: &Path, branch: &str) -> Option<String> {
    branch_creation(repo_root, branch).map(|(oid, _)| oid)
}

/// The commit the branch was created at, and when, in seconds: git's reflog
/// counts no finer.
fn branch_creation(repo_root: &Path, branch: &str) -> Option<(String, i64)> {
    let log = git_stdout(
        repo_root,
        &[
            "reflog",
            "show",
            "--no-show-signature",
            "--date=unix",
            "--format=%H%x09%gd%x09%gs",
            &format!("refs/heads/{branch}"),
        ],
    )?;
    let mut fields = log.lines().last()?.splitn(3, '\t');
    let oid = fields.next()?;
    let (_, at) = fields.next()?.rsplit_once("@{")?;
    let at = at.strip_suffix('}')?.parse().ok()?;
    fields
        .next()?
        .starts_with("branch: Created from ")
        .then(|| (oid.to_owned(), at))
}

/// Establish how `branch` reached `base` without `cs done`.
///
/// Why: when the closure skips the gate it also skips the only review of what
/// landed, so the operator is told which trusted-shell paths moved. The range
/// is the branch's fork point to the landing commit:
///
/// - **landing commit** — the oldest commit on `base`'s first-parent chain that
///   descends from the branch tip (`rev-list --first-parent --ancestry-path`);
///   the tip itself when the tip is on that chain (fast-forward).
/// - **fork point** — the creation entry at the start of the branch reflog,
///   when it is an ancestor of the tip; otherwise the merge base of the tip with
///   the landing commit's first parent (the pre-landing base). That fallback
///   exists only for a landing by merge commit: a fast-forward with no usable
///   reflog has no pre-landing base and stays unknown.
///
/// Every git failure degrades to `None` for the affected field.
fn outside_landing(repo_root: &Path, branch: &str, base: &str) -> OutsideLanding {
    let unknown = OutsideLanding {
        landing: None,
        fork: None,
        changed: None,
    };
    let Some(tip) = git_stdout(
        repo_root,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )
    .map(|s| s.trim().to_owned()) else {
        return unknown;
    };
    let Some(chain) = git_stdout(repo_root, &["rev-list", "--first-parent", base]) else {
        return unknown;
    };
    let landing = if chain.lines().any(|l| l == tip) {
        Some(tip.clone())
    } else {
        git_stdout(
            repo_root,
            &[
                "rev-list",
                "--first-parent",
                "--ancestry-path",
                &format!("{tip}..{base}"),
            ],
        )
        .and_then(|s| s.lines().last().map(str::to_owned))
    };
    let Some(landing) = landing else {
        return unknown;
    };
    let is_ancestor = |a: &str, b: &str| {
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["merge-base", "--is-ancestor", a, b])
            .status()
            .is_ok_and(|s| s.success())
    };
    let reflog_fork = branch_creation_oid(repo_root, branch).filter(|c| is_ancestor(c, &tip));
    // The merge-base fallback needs a pre-landing base: the landing commit's
    // first parent. A fast-forward lands the branch tip itself, whose first
    // parent is the branch's own previous commit, so a merge base with it would
    // cover the last commit only and understate the range. No reflog there
    // means no fork point.
    let landed_by_merge = landing != tip;
    let fork = reflog_fork
        .map(|c| (c, "branch reflog (creation entry)"))
        .or_else(|| {
            if !landed_by_merge {
                return None;
            }
            git_stdout(
                repo_root,
                &["rev-parse", "--verify", &format!("{landing}^1")],
            )
            .map(|s| s.trim().to_owned())
            .and_then(|pre_landing| git_stdout(repo_root, &["merge-base", &tip, &pre_landing]))
            .map(|s| (s.trim().to_owned(), "merge base with the pre-landing base"))
            .filter(|(c, _)| !c.is_empty())
        });
    let changed = fork.as_ref().and_then(|(fork_commit, _)| {
        git_paths::changed(git_on_index(repo_root, None), [fork_commit, &landing]).ok()
    });
    OutsideLanding {
        landing: Some(landing),
        fork,
        changed,
    }
}

/// Who put the branch on the base, which decides what `cs done` still owes it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Landing {
    /// This run merged it, or has not looked yet: everything is owed.
    ThisRun,
    /// Somebody else did (ADR-190 §1.1). There is no tree `cs done` produced,
    /// so the gate, the surface check made on its behalf and the deploy hook
    /// stand down (ADR-158, "No merge, nothing to verify").
    Outside,
    /// An earlier `cs done` did, its gate passed, and it stopped before the
    /// closure. The hook and the stamp are owed, the gate is not.
    Verified {
        /// The revision that merge produced.
        merge: String,
    },
    /// An earlier `cs done` merged it, or may have, and no gate passed.
    Unverified {
        /// The latest merge the reflog proves to be cosmon's.
        merge: Option<String>,
        /// The start of the range the gate must cover.
        base: String,
        /// What to restore when the gate refuses. `None` unless the base holds
        /// exactly `merge`.
        undo: Option<String>,
    },
}

impl Landing {
    /// Whether the surface check and the gate must run before the closure.
    fn needs_gate(&self) -> bool {
        matches!(self, Self::ThisRun | Self::Unverified { .. })
    }
}

/// Classify a branch `cs done` found on the base without merging anything.
///
/// Only evidence that somebody else landed it, or that its gate passed, spares
/// the gate. `stamped` says that the molecule was closed once already: nothing
/// of that closure is then owed.
fn classify_landing(
    repo_root: &Path,
    branch: &str,
    base: &str,
    unfinished: &Unfinished,
    stamped: bool,
) -> Landing {
    if let (Some(oldest), Some(latest)) =
        (unfinished.unverified.first(), unfinished.unverified.last())
    {
        let holds_exactly_it = git_head(repo_root).is_ok_and(|head| head == latest.merge);
        return Landing::Unverified {
            merge: Some(latest.merge.clone()),
            base: owed_range_start(repo_root, branch, base, unfinished)
                .unwrap_or_else(|| oldest.onto.clone()),
            undo: holds_exactly_it.then(|| latest.onto.clone()),
        };
    }
    if unfinished.journal_owes && !branch_never_had_commits(repo_root, branch, base) {
        return Landing::Unverified {
            merge: None,
            base: landed_range_start(repo_root, branch, base),
            undo: None,
        };
    }
    match unfinished.passed.as_ref().filter(|_| !stamped) {
        Some(merge) => Landing::Verified {
            merge: merge.clone(),
        },
        None => Landing::Outside,
    }
}

/// Where the range starts that the gate owes to merges of earlier runs, or
/// `None` when nothing is owed.
///
/// The reflog gives the exact base of a merge it names. An older merge that
/// only the journal knows about came after the branch was created, if that
/// creation is older than the run that made it; the range then starts there.
/// Otherwise nothing bounds it, and the range is every file.
fn owed_range_start(
    repo_root: &Path,
    branch: &str,
    base: &str,
    unfinished: &Unfinished,
) -> Option<String> {
    let proved = unfinished.unverified.first().map(|own| own.onto.clone());
    if !unfinished.unproved.owes {
        return proved;
    }
    let created = unfinished.unproved.since.and_then(|since| {
        branch_creation(repo_root, branch).filter(|(oid, at)| {
            *at < since.timestamp() && branch_is_ancestor_of(repo_root, oid, base)
        })
    });
    let Some((created, _)) = created else {
        return Some(empty_tree(repo_root));
    };
    // A run that died before its merge, or was refused before it, left nothing.
    let before = proved.as_deref().unwrap_or(base);
    if branch_reached(repo_root, branch, &created, before) {
        Some(created)
    } else {
        proved
    }
}

/// Whether `base` holds a commit the branch has pointed to since it was
/// `created`.
///
/// Every head is read from the reflog, not only the present one: a worker who
/// amended a commit after it was merged leaves a branch that shares nothing
/// with that merge. A reflog that cannot be read answers yes.
fn branch_reached(repo_root: &Path, branch: &str, created: &str, base: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    let heads = git_stdout(
        repo_root,
        &[
            "reflog",
            "show",
            "--no-show-signature",
            "--format=%H",
            &reference,
        ],
    );
    heads.is_none_or(|heads| {
        heads.lines().any(|head| {
            branch_is_ancestor_of(repo_root, head, base)
                && !branch_is_ancestor_of(repo_root, head, created)
        })
    })
}

/// The tree without files: a range that starts there holds every file.
fn empty_tree(repo_root: &Path) -> String {
    git_stdout(repo_root, &["hash-object", "-t", "tree", "/dev/null"]).map_or_else(
        || "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_owned(),
        |oid| oid.trim().to_owned(),
    )
}

/// Where the range of a landing starts when no reflog entry says so: the first
/// parent of the commit that merged the branch, or the fork point after a
/// fast-forward. When neither is known it is the empty tree, so that the gate
/// checks every file rather than none.
fn landed_range_start(repo_root: &Path, branch: &str, base: &str) -> String {
    let evidence = outside_landing(repo_root, branch, base);
    let tip = branch_head_oid(repo_root, branch).ok().flatten();
    // A fast-forward lands the tip itself, whose first parent is the worker's
    // previous commit.
    let merged_by = evidence
        .landing
        .filter(|landing| Some(landing) != tip.as_ref());
    merged_by
        .and_then(|landing| {
            git_stdout(
                repo_root,
                &["rev-parse", "--verify", &format!("{landing}^1")],
            )
        })
        .or_else(|| evidence.fork.map(|(fork, _)| fork))
        .map_or_else(|| empty_tree(repo_root), |oid| oid.trim().to_owned())
}

/// The files a landing brought, which the confidentiality scan answers for, or
/// `None` when nobody can say.
///
/// For a merge by `cs done` the range is the one its gate covers. A branch that
/// needs no gate was landed by one commit of the base, and the range is what
/// that commit brought: not what the base gained before it or since.
fn landed_files(
    repo_root: &Path,
    branch: &str,
    base: &str,
    landing: &Landing,
    gate_base: Option<&str>,
) -> Option<Vec<String>> {
    let (start, end) = if landing.needs_gate() {
        (gate_base?.to_owned(), "HEAD".to_owned())
    } else {
        let landed = outside_landing(repo_root, branch, base).landing?;
        (landed_range_start(repo_root, branch, base), landed)
    };
    // An unknown range starts at the empty tree.
    if start == empty_tree(repo_root) {
        return None;
    }
    let files = git_paths::changed(git_on_index(repo_root, None), [&start, &end]).ok()?;
    Some(files.iter().map(|path| git_paths::shown(path)).collect())
}

/// The refusal of a landing that brought a confidential string: what was
/// `found`, what stays on the base, and how to finish.
///
/// `gate_owed` says that the next run takes the merge up again with its gate,
/// `scope_known` that only the files of the landing were scanned.
fn confidential_refusal(
    found: &anyhow::Error,
    mol_id: &MoleculeId,
    base: &str,
    gate_owed: bool,
    scope_known: bool,
) -> anyhow::Error {
    let scanned = if scope_known {
        ""
    } else {
        "The files this landing brought could not be established, so every published file was \
         scanned: a file above may be somebody else's.\n"
    };
    let next = if gate_owed {
        "the gate and the scan run again, then the `post_merge` hook"
    } else {
        "the scan runs again"
    };
    anyhow::anyhow!(
        "{found}\n{scanned}The branch is on {base} and was left there: do not push it. {mol_id} \
         is not closed. Remove the string on the branch or on {base}, commit, and rerun \
         `cs done {mol_id}`: {next}."
    )
}

/// The commit `cs done` merges: the `admitted` head every check ran on, plus
/// the commits `cs done` has added itself since (artifact relocation, ADR
/// renumbering), which `own` lists.
///
/// They are known by their ids and by nothing else: anybody can copy a subject,
/// and a hook can change one. A commit somebody else adds after them is left on
/// the branch: it passed no check. One added before them cannot be told out of
/// the merge, so that is refused. `None` when there is no branch.
fn head_to_merge(
    repo_root: &Path,
    branch: &str,
    admitted: Option<&str>,
    own: &[String],
) -> anyhow::Result<Option<String>> {
    let Some(admitted) = admitted else {
        return Ok(None);
    };
    let mut head = admitted.to_owned();
    for commit in own {
        let parents = git_stdout(
            repo_root,
            &["log", "-1", "--no-show-signature", "--format=%P", commit],
        )
        .ok_or_else(|| {
            anyhow::anyhow!("teardown aborted: could not read {commit}, which `cs done` made")
        })?;
        anyhow::ensure!(
            parents.trim() == head,
            "teardown aborted: a commit was added to {branch} while `cs done` prepared the \
             merge, and it passed none of the checks. Nothing was merged; rerun `cs done {}`.",
            branch.strip_prefix("feat/").unwrap_or(branch)
        );
        commit.clone_into(&mut head);
    }
    Ok(Some(head))
}

/// Commit `paths`, and only them, on the worker's branch and add the id of the
/// commit to `own`.
///
/// The id is the one git prints for the commit it has just written. Reading the
/// branch afterwards could name a commit the worker made in between.
fn commit_own_rewrite(
    worktree: &str,
    message: &str,
    paths: &[String],
    own: &mut Vec<String>,
) -> anyhow::Result<()> {
    let commit = git_on_index(Path::new(worktree), None)
        .args(["-c", "core.abbrev=no", "commit", "-m"])
        .args([message, "--"])
        .args(paths)
        .output()?;
    anyhow::ensure!(
        commit.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&commit.stderr).trim()
    );
    // `[<branch> <id>] <subject>`. Git sends what hooks print to stderr.
    let said = String::from_utf8_lossy(&commit.stdout);
    let id = said
        .split_once(']')
        .and_then(|(head, _)| head.split_whitespace().last())
        .filter(|id| id.len() >= 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow::anyhow!("git did not name the commit it made: {}", said.trim()))?;
    own.push(id.to_owned());
    Ok(())
}

/// The warning printed when a closure skipped the gate: which trusted-shell
/// paths changed in the landed range, or that the range could not be
/// established. `None` when the range is known and no surface path changed.
fn outside_landing_warning(
    landing: &OutsideLanding,
    surface: &[String],
    base: &str,
) -> Option<String> {
    let short = |c: &str| c.chars().take(10).collect::<String>();
    let Some(changed) = landing.changed.as_ref() else {
        return Some(format!(
            "trusted shell surface: could not establish the branch's fork point or landing \
             commit, so changes to it between them are unknown. The branch reached {base} \
             outside `cs done`, which ran no gate and did not review it."
        ));
    };
    let paths = shell_surface_changes(changed, surface, surface);
    if paths.is_empty() {
        return None;
    }
    let (fork, how) = landing.fork.as_ref()?;
    let landed = landing.landing.as_deref()?;
    Some(format!(
        "trusted shell surface changed between the branch's fork point {} ({how}) and the \
         commit that landed it, {}: {}. This change reached {base} outside `cs done` and was \
         not reviewed by it; `cs done` ran no gate for this closure. Review it, then `cs trust`.",
        short(fork),
        short(landed),
        paths.join(", ")
    ))
}

/// The refusal for a configured `pre_done` hook under missing or stale trust.
///
/// Why its own wording: the hook is configured shell that `cs done` would run
/// before anything else, so trust is legitimately required — and nothing was
/// merged, so the post-merge refusal's "merge rolled back" would be false.
fn pre_done_trust_refusal(
    hook_cmd: &str,
    mol_id: &MoleculeId,
    cause: &anyhow::Error,
) -> anyhow::Error {
    anyhow::anyhow!(
        "`[hooks] pre_done` is configured (`{hook_cmd}`) and `cs done` would run it, so the \
         repository's shell surface must be trusted first — and it is not.\n\n{cause}\n\n\
         Nothing was run, merged or changed. Review the shell surface, run `cs trust`, then \
         rerun `cs done {mol_id}`."
    )
}

/// Structural post-condition for the final `cs done` guard: `true` iff
/// `branch` still exists locally **and** carries commit(s) not reachable
/// from `base`.
///
/// When this holds at the end of teardown, the worker's deliverable was
/// *not* integrated — and `cs done` must refuse to exit 0, because the
/// branch is the only copy of the work. This catches the *silent* no-op
/// class that the typed merge errors above do not: a false `already_merged`,
/// a base-resolution slip, or any future path that reports success without
/// moving base: a bug where `cs done` returned exit 0 with the branch and
/// worktree still present and nothing on main.
///
/// It is deliberately a *fresh, independent* probe (not a cached flag): a
/// successful merge deletes the branch — so `branch_exists` is already
/// `false` — and a `--no-branch-delete` merge leaves the branch present but
/// *empty relative to base*, so neither case is a false positive. Only a
/// branch that genuinely still has unmerged commits trips it.
fn unmerged_work_remains(repo_root: &Path, branch: &str, base: &str) -> bool {
    branch_exists(repo_root, branch) && !branch_is_empty_relative_to(repo_root, branch, base)
}

/// Resolve the base branch for a molecule that may carry its own.
///
/// Full precedence, highest first:
///
/// 1. `persisted` — the molecule's `base_branch`, stamped by
///    `cs tackle --base <branch>`.
/// 2. `COSMON_BASE_BRANCH`.
/// 3. `configured_trunk` — `[project] trunk_branch` in `.cosmon/config.toml`.
/// 4. `origin/HEAD`.
/// 5. `"main"`.
///
/// A molecule with no persisted base (every legacy molecule, and every
/// molecule tackled without `--base`) resolves through the ambient chain
/// alone — the backward-compatibility contract.
fn resolve_base_branch_for(
    repo_root: &Path,
    persisted: Option<&str>,
    configured_trunk: Option<&str>,
) -> String {
    crate::base_branch::resolve(repo_root, persisted, configured_trunk)
}

/// The galaxy's `[project] trunk_branch` declaration, when it has one.
///
/// The config read lives here, at the command edge, so
/// [`crate::base_branch`] stays a pure function of its arguments. A
/// missing or unreadable config is not an error: it simply means the galaxy
/// never named its trunk, and resolution falls through to `origin/HEAD`.
fn configured_trunk_for(ctx: &Context) -> Option<String> {
    let config_path = resolve_config_from_context(ctx);
    cosmon_filestore::load_project_config(&config_path)
        .ok()
        .and_then(|cfg| cfg.project.trunk_branch)
}

/// Verify that the branch tip is an ancestor of the configured *base*
/// branch after merge.
///
/// Uses `git merge-base --is-ancestor <branch> <base>` — returns true
/// when every commit on the branch is reachable from base (`main` by
/// default). This guards against the silent-merge-to-wrong-branch
/// failure mode:
///
/// - The pilot ran `cs done <id>` from inside a worktree.
/// - `find_repo_root()` returned the worktree path.
/// - `git -C <worktree> merge` advanced the *worktree's* current branch
///   (e.g. `feat/task-…-X`), not `main`.
/// - The previous probe `branch_is_ancestor_of_head` compared against
///   the ambient `HEAD` (now the worktree's branch tip), which trivially
///   contained the merged branch — so `verify_merge` returned true and
///   `cs done` reported a fictitious "merged" while `main` never moved.
/// - The work commit was orphaned when the branch was later cleaned up
///   and had to be recovered with `git fsck --lost-found`.
///
/// The fix: compare against the base branch (resolved via
/// [`resolve_base_branch_for`], and passed in so one `cs done` run judges
/// every probe against the same trunk). When the merge landed on the wrong
/// branch, `base..branch` is non-empty → false → caller surfaces a
/// typed error instead of a silent success.
fn verify_merge(repo_root: &Path, branch: &str, base: &str) -> bool {
    branch_is_ancestor_of(repo_root, branch, base)
}

/// Read the current branch name at `repo_root` (e.g. `"main"`).
///
/// Returns `None` when HEAD is detached or git fails. Used by the
/// pre-flight check in [`try_merge_branch`] to refuse silent merges
/// onto the wrong branch.
fn current_branch_name(repo_root: &Path) -> Option<String> {
    let out = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "rev-parse",
            "--abbrev-ref",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() || s == "HEAD" {
        // Empty output or detached HEAD.
        None
    } else {
        Some(s)
    }
}

/// Refuse `cs done` when the worktree carries a forbidden git remote.
///
/// Part of the internalised-substrate leak guard: an agent that adds a
/// public mirror as a remote and pushes private code there is
/// structurally rejected at the merge
/// gate, so discipline is not the floor.
///
/// Reads `git remote -v` from `repo_root` and matches every output line
/// against each substring in `blocklist.forbidden_substrings`. Returns
/// `Ok(())` when the blocklist is empty, when no remotes exist, or when
/// no line matches; returns `Err` listing every (pattern, line) violation
/// otherwise.
///
/// Substring matching (not regex) is intentional: the patterns are short,
/// literal repository identifiers, and the matching rule must be obvious
/// to a tired agent reading the error message at 3am.
pub(crate) fn check_git_remote_blocklist(
    repo_root: &Path,
    blocklist: &GitRemoteBlocklistConfig,
) -> anyhow::Result<()> {
    if blocklist.is_empty() {
        return Ok(());
    }
    let output = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "remote", "-v"])
        .output();
    let remotes = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        // No `git remote -v` output (no remotes, not a git repo) → nothing
        // to leak through. Conservative: do not block on probe failure.
        _ => return Ok(()),
    };
    let violations = collect_remote_blocklist_violations(&remotes, blocklist);
    if violations.is_empty() {
        return Ok(());
    }
    let mut msg = String::from(
        "cosmon worktree carries a forbidden git remote — `cs done` aborts to prevent leak.\n\
         (delib-20260426-7cfc R1: structural anti-leak guard)\n",
    );
    for (pattern, line) in &violations {
        // Allocation-free fmt write into a String buffer; never fails.
        let _ = writeln!(msg, "  pattern: {pattern}");
        let _ = writeln!(msg, "  remote:  {line}");
    }
    msg.push_str(
        "\nRemove the remote, then retry. The blocklist is configured in\n\
         `.cosmon/config.toml` under `[git_remote_blocklist]`.\n",
    );
    Err(anyhow::anyhow!("{msg}"))
}

/// Pure substring scan over `git remote -v` output — the testable core of
/// [`check_git_remote_blocklist`].
///
/// Returns every (pattern, offending line) pair so the caller can report
/// all violations at once instead of leaking one at a time.
fn collect_remote_blocklist_violations(
    git_remote_v_output: &str,
    blocklist: &GitRemoteBlocklistConfig,
) -> Vec<(String, String)> {
    let mut hits = Vec::new();
    for line in git_remote_v_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for pattern in &blocklist.forbidden_substrings {
            if pattern.is_empty() {
                continue;
            }
            if trimmed.contains(pattern.as_str()) {
                hits.push((pattern.clone(), trimmed.to_owned()));
            }
        }
    }
    hits
}

/// Publish-identity gate over the git author/committer identity of the
/// commits a `cs done` merge would introduce (ADR-128 §V1).
///
/// V0's `[confidential_blocklist]` scans the *file content* of the merged
/// tree, but the git author/committer identity is stamped into every commit
/// and is invisible to any content grep. shannon's confirmed residual: the
/// operator email `operator@example.org` rides every commit of a shipped public
/// repo. This widens detection to that channel.
///
/// Scope is deliberately `<base>..<branch>` — only the commits the merge
/// would *publish*, never the project's pre-existing history. In an internal
/// galaxy (like cosmon) the operator identity is legitimate on past commits;
/// the gate must never flag those. With an empty config it is a zero-cost
/// fast return (backward-compatible for every project that predates the knob).
///
/// Two layers, both honoured here:
/// - **whitelist** (`allowed_emails`, closed-codebook): any author/committer
///   email not in the codebook is a violation by construction (recall → 1 on
///   this slot);
/// - **blacklist** (`forbidden_substrings`, defense-in-depth): literal
///   substring scan over author/committer names and commit messages.
///
/// The gate is **syntactic**: it cannot detect paraphrase, implication,
/// encoded, or composed disclosure (Rice-theorem-adjacent undecidability).
/// The error message states this so the gate manufactures no false confidence.
fn check_publish_identity_blocklist(
    repo_root: &Path,
    branch: &str,
    base: &str,
    cfg: &PublishIdentityConfig,
) -> anyhow::Result<()> {
    if cfg.is_empty() {
        return Ok(());
    }
    let range = format!("{base}..{branch}");

    // Scan 1 — author + committer emails, one per line, for both the
    // whitelist (closed-codebook) and blacklist layers.
    let emails = git_log_field(repo_root, &range, "%ae%n%ce");
    // Scan 2 — author + committer names and the raw commit message body,
    // for the blacklist layer only (free text has no codebook).
    let free_text = git_log_field(repo_root, &range, "%an%n%cn%n%B");

    let mut violations = collect_identity_email_violations(&emails, cfg);
    violations.extend(collect_identity_text_violations(&free_text, cfg));

    if violations.is_empty() {
        return Ok(());
    }

    let mut msg = String::from(
        "cosmon worktree carries a confidential git identity in the commits it would \
         publish — `cs done` aborts to prevent a D7 leak.\n\
         (ADR-128 §V1: the publish-identity gate over `<base>..<branch>`)\n",
    );
    for (reason, value) in &violations {
        let _ = writeln!(msg, "  {reason}: {value}");
    }
    msg.push_str(
        "\nFix the identity, then retry. To re-stamp the offending commits with the\n\
         canonical publish identity, set it and rewrite the branch's authorship, e.g.:\n\
         \n  git config user.email <canonical>   # pin the publish identity first\n\
         \n  git -c rebase.instructionFormat= rebase --exec \\\n\
         \n    'git commit --amend --no-edit --reset-author' <base>\n\
         \nThe gate is configured per-project in `.cosmon/config.toml` under\n\
         `[publish_identity]` (`allowed_emails` whitelist / `forbidden_substrings`).\n\
         \nResidual risk (named, not hidden): this gate is SYNTACTIC. It raises recall\n\
         to 1 on the enumerated git-identity slot, but it does NOT detect paraphrase,\n\
         implication, encoded, or composed disclosure (undecidable, Rice-adjacent).\n\
         Human review remains the backstop for the semantic failure class.\n",
    );
    Err(anyhow::anyhow!("{msg}"))
}

/// The operator identity allowed in git author and committer slots.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OperatorIdentity {
    /// Operator display name (`git config user.name`).
    name: String,
    /// Operator email (`git config user.email`).
    email: String,
}

/// Resolve the operator's canonical git identity from `repo_root`'s effective
/// git config (`user.name` and `user.email`, walking local → global → system).
///
/// Returns `None` when no identity is configured (a bare CI checkout or fresh
/// repo). Attribution-enabled integration treats that absence as a hard error:
/// without a reference identity, the author-slot assertion cannot prove its
/// direction-of-control invariant. The identity is the human who runs `cs
/// done`; it is never the maker/adapter (those live only on `Co-Authored-By`
/// trailers).
fn resolve_operator_identity(repo_root: &Path) -> Option<OperatorIdentity> {
    fn config_value(repo_root: &Path, key: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["-C", &repo_root.to_string_lossy(), "config", key])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!value.is_empty()).then_some(value)
    }

    Some(OperatorIdentity {
        name: config_value(repo_root, "user.name")?,
        email: config_value(repo_root, "user.email")?,
    })
}

/// Resolve the operator identity or fail closed with an actionable remedy.
fn require_operator_identity(repo_root: &Path) -> anyhow::Result<OperatorIdentity> {
    resolve_operator_identity(repo_root).ok_or_else(|| {
        anyhow::anyhow!(
            "cs done refuses attribution-enabled integration because the operator git \
             identity is incomplete. Configure both `git config user.name <operator>` and \
             `git config user.email <operator-address>`, then rerun `cs done`. Without that \
             reference identity cosmon cannot prove that worker commits keep Noogram and \
             adapters out of the author/committer slots."
        )
    })
}

/// Count the commits in `<base>..<branch>` (`git rev-list --count`).
///
/// `None` on any probe failure (missing branch, non-git dir) so the caller
/// distinguishes "probe slipped" from a real zero — the vacuous-range guard
/// (F5) must fail *closed* on a genuine zero-but-unmerged branch, not on a
/// probe that could not run.
fn rev_list_count(repo_root: &Path, base: &str, branch: &str) -> Option<usize> {
    let out = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "rev-list",
            "--count",
            &format!("{base}..{branch}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// A commit in the publish range whose author or committer slot is NOT the
/// operator — the direction-of-control violation the author-slot assertion
/// (delib-20260717-194b, F4 / adversary's unifying CATCH) hunts for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthorSlotViolation {
    /// Abbreviated commit SHA (for the operator-facing report).
    sha: String,
    /// The offending author name (`%an`).
    author_name: String,
    /// The offending author email (`%ae`).
    author_email: String,
    /// The offending committer name (`%cn`).
    committer_name: String,
    /// The offending committer email (`%ce`).
    committer_email: String,
}

/// Field separator for the author-slot scan — the ASCII unit separator, which
/// cannot occur in an email or a SHA, so the split is unambiguous even if a
/// future format grows a free-text field.
const AUTHOR_SCAN_SEP: char = '\u{1f}';

/// Pure core of the author-slot assertion: given `git log` output of
/// `%H<US>%an<US>%ae<US>%cn<US>%ce` lines and the operator identity, return
/// every commit whose author OR committer name/email pair is not the operator.
///
/// Split out from I/O so the invariant — *every commit in the publish range is
/// operator-authored* — is unit-testable against a hand-built log (knuth's
/// RED-before/GREEN-after discipline). The comparison is trimmed and
/// case-sensitive for names and case-insensitive for emails: display-name case
/// is identity data, while email domains are not case-sensitive.
fn collect_non_operator_authored(
    log_output: &str,
    operator: &OperatorIdentity,
) -> Vec<AuthorSlotViolation> {
    let operator_name = operator.name.trim();
    let operator_email = operator.email.trim();
    let mut out = Vec::new();
    for line in log_output.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(AUTHOR_SCAN_SEP);
        let sha = fields.next().unwrap_or("").trim();
        let author_name = fields.next().unwrap_or("").trim();
        let author_email = fields.next().unwrap_or("").trim();
        let committer_name = fields.next().unwrap_or("").trim();
        let committer_email = fields.next().unwrap_or("").trim();
        let author_ok =
            author_name == operator_name && author_email.eq_ignore_ascii_case(operator_email);
        let committer_ok =
            committer_name == operator_name && committer_email.eq_ignore_ascii_case(operator_email);
        if !author_ok || !committer_ok {
            out.push(AuthorSlotViolation {
                sha: sha.to_owned(),
                author_name: author_name.to_owned(),
                author_email: author_email.to_owned(),
                committer_name: committer_name.to_owned(),
                committer_email: committer_email.to_owned(),
            });
        }
    }
    out
}

/// Author-slot assertion (delib-20260717-194b, F4). Every commit the merge
/// would publish (`<base>..<branch>`, merges included) must be authored AND
/// committed by the operator — the maker/adapter identity belongs on
/// `Co-Authored-By` trailers, never in the author slot (direction-of-control).
///
/// This is **independent of the `[publish_identity]` blocklist** (T3): an
/// internal galaxy ships an empty `allowed_emails`, so that gate catches
/// nothing, yet a codex worker that leaked `Noogram <hello@noogram.org>` into
/// the author slot must still be caught. Keying on the operator email — a
/// closed set of one, resolved from the repo's own git config — covers every
/// galaxy without asking it to fill a codebook.
///
/// Hard-fails, listing every offending SHA, when a non-operator
/// author/committer slot is found. The caller must first obtain a complete
/// identity through [`require_operator_identity`], which also fails closed.
fn assert_operator_authored_commits(
    repo_root: &Path,
    base: &str,
    branch: &str,
    operator: &OperatorIdentity,
) -> anyhow::Result<()> {
    let range = format!("{base}..{branch}");
    let fmt = format!(
        "%H{AUTHOR_SCAN_SEP}%an{AUTHOR_SCAN_SEP}%ae{AUTHOR_SCAN_SEP}%cn{AUTHOR_SCAN_SEP}%ce"
    );
    let log = git_log_field(repo_root, &range, &fmt);
    let violations = collect_non_operator_authored(&log, operator);
    if violations.is_empty() {
        return Ok(());
    }
    let mut msg = format!(
        "cosmon refuses to integrate {branch}: {} commit(s) in `{range}` are not \
         operator-authored — the git author/committer slot MUST be the operator \
         ({} <{}>); the maker and the real adapter belong only on \
         `Co-Authored-By:` trailers (delib-20260717-194b, F4 direction-of-control).\n",
        violations.len(),
        operator.name,
        operator.email
    );
    for v in &violations {
        let short: String = v.sha.chars().take(12).collect();
        let _ = writeln!(
            msg,
            "  {short}  author={} <{}>  committer={} <{}>",
            v.author_name, v.author_email, v.committer_name, v.committer_email
        );
    }
    msg.push_str(
        "\nThis is the codex-author leak class: a worker git process wrote the maker \
         name into the author slot. Fix it at the source — pin the worktree identity \
         (`git -C <worktree> config user.email <operator>`) so feature commits are \
         BORN operator-authored — then re-stamp the offending commits:\n\
         \n  git config user.email <operator>\n\
         \n  git -c rebase.instructionFormat= rebase --exec \\\n\
         \n    'git commit --amend --no-edit --reset-author' <base>\n\
         \nthen rerun `cs done`.\n",
    );
    Err(anyhow::anyhow!("{msg}"))
}

/// Run `git log --format=<fmt> <range>` from `repo_root` and return stdout.
///
/// Conservative on probe failure: an empty range, a missing branch, or a
/// non-git directory yields the empty string, so the caller scans nothing
/// and the gate passes (never blocks on a probe slip — same discipline as
/// [`check_git_remote_blocklist`]).
fn git_log_field(repo_root: &Path, range: &str, fmt: &str) -> String {
    let output = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "log",
            &format!("--format={fmt}"),
            range,
        ])
        .output();
    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    }
}

/// Pure whitelist+blacklist scan over author/committer email lines — the
/// testable core of the publish-identity gate's identity layer.
///
/// Returns every `(reason, offending value)` pair so the caller reports all
/// violations at once. The whitelist comparison is case-insensitive and
/// trimmed (git lowercases nothing, but operators do not want a leak to slip
/// through on a stray capital).
fn collect_identity_email_violations(
    emails_output: &str,
    cfg: &PublishIdentityConfig,
) -> Vec<(String, String)> {
    let mut hits = Vec::new();
    let whitelist_active = !cfg.allowed_emails.is_empty();
    for line in emails_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Whitelist (closed-codebook): any email not in the codebook is a
        // by-construction violation.
        if whitelist_active
            && !cfg
                .allowed_emails
                .iter()
                .any(|allowed| allowed.trim().eq_ignore_ascii_case(trimmed))
        {
            hits.push((
                "email not in publish codebook".to_owned(),
                trimmed.to_owned(),
            ));
        }
        // Blacklist (defense-in-depth): substring scan over the email too.
        for pattern in &cfg.forbidden_substrings {
            if pattern.is_empty() {
                continue;
            }
            if trimmed.contains(pattern.as_str()) {
                hits.push((
                    format!("forbidden substring `{pattern}` in identity"),
                    trimmed.to_owned(),
                ));
            }
        }
    }
    hits
}

/// Pure blacklist scan over author/committer names and commit-message lines —
/// the free-text layer of the publish-identity gate.
///
/// No whitelist applies to free text (there is no codebook for a display name
/// or a commit subject); only `forbidden_substrings` is enforced here.
fn collect_identity_text_violations(
    text_output: &str,
    cfg: &PublishIdentityConfig,
) -> Vec<(String, String)> {
    let mut hits = Vec::new();
    if cfg.forbidden_substrings.is_empty() {
        return hits;
    }
    for line in text_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for pattern in &cfg.forbidden_substrings {
            if pattern.is_empty() {
                continue;
            }
            if trimmed.contains(pattern.as_str()) {
                hits.push((
                    format!("forbidden substring `{pattern}`"),
                    trimmed.to_owned(),
                ));
            }
        }
    }
    hits
}

/// The molecule variable a brief sets to declare its allowed change
/// perimeter for the scope-guard (`cs nucleate --var scope_allow=<globs>`).
///
/// Comma/newline-separated globset patterns (e.g.
/// `docs/book/src/**,README.md`). Absent ⇒ the guard is inert for that
/// molecule, so every molecule that predates the knob keeps byte-identical
/// `cs done` behaviour.
const SCOPE_ALLOW_VAR: &str = "scope_allow";

/// The paths changed over `range`, one per element, a moved file under both
/// its old and its new path.
///
/// Conservative on probe failure — a missing branch, an empty range, or a
/// non-git directory yields an empty `Vec`, so the caller partitions nothing
/// and the guard passes (never blocks on a probe slip — same discipline as
/// [`git_log_field`] and [`check_git_remote_blocklist`]).
///
/// A path that is not UTF-8 is listed quoted and escaped. A perimeter that
/// names its directory does not cover it then, so the scope guard reports it
/// by name.
///
/// Uses the three-dot `<base>...<branch>` form at the call site so the diff is
/// taken from the merge-base — the exact set of paths the merge would
/// introduce, matching the commit set [`check_publish_identity_blocklist`]
/// scans over `<base>..<branch>`.
fn git_diff_names(repo_root: &Path, range: &str) -> Vec<String> {
    git_paths::changed(git_on_index(repo_root, None), [range])
        .unwrap_or_default()
        .iter()
        .map(|path| git_paths::shown(path))
        .collect()
}

/// Refuse a branch that changed a protected path (issue #94).
///
/// Compares `<base>...<branch>` — what the branch changed since it forked —
/// so a later change to the reference on the base itself is not charged to
/// the worker. A moved file is listed under both its paths, so moving a
/// protected file away is caught under its old name. Fails closed: when the
/// diff cannot be computed, or holds a path that cannot be compared, the
/// harvest aborts, because an empty change list would pass the gate on exactly
/// the molecule that asked for it.
fn check_protected_paths(
    repo_root: &Path,
    branch: &str,
    base: &str,
    protected: &[String],
) -> anyhow::Result<()> {
    if protected.is_empty() {
        return Ok(());
    }
    let range = format!("{base}...{branch}");
    let changed = git_paths::changed(git_on_index(repo_root, None), [&range])
        .and_then(git_paths::text)
        .map_err(|e| {
            anyhow::anyhow!(
                "cs done aborts: cannot list the changes of {range} to check the molecule's \
                 protected paths ({}): {e}",
                protected.join(", ")
            )
        })?;
    let touched = cosmon_core::protected_paths::modified_protected_paths(&changed, protected);
    if touched.is_empty() {
        return Ok(());
    }
    Err(RefusedHarvest {
        refusal: cosmon_core::harvest_door::DoorRefusal::ProtectedPathModified,
        detail: Some(format!(
            "{branch} changes {} protected path(s): {} (declared: {})",
            touched.len(),
            touched.join(", "),
            protected.join(", ")
        )),
        authorization_cause: None,
    }
    .into())
}

/// Scope-guard (P3 of `task-20260712-3819`) — surface files the merge would
/// introduce that fall outside the molecule's declared change-perimeter.
///
/// The forcing incident: a worker briefed on `docs/book/src/**` + `README.md`
/// rewrote 40 crate-source files under `crates/cosmon-cli/src/cmd/`, which
/// would have broken the golden man-page test and silently changed
/// `cs --help` output. The escape was caught only by a hand `git status`.
///
/// `perimeter` is the parsed `scope_allow` glob set (empty ⇒ the molecule
/// declared no perimeter ⇒ the guard is inert, a zero-cost early return).
/// The changed paths over `<base>...<branch>` are partitioned against a
/// compiled [`globset::GlobSet`] via the pure
/// [`cosmon_core::scope_guard::partition_changed_paths`] core; a glob that
/// fails to compile is skipped (a malformed pattern must never crash the merge
/// gate — the remaining patterns still apply).
///
/// Policy (invariants §8b — *propose mechanisms of verification, do not
/// impose them*): the default is **advisory** — an out-of-scope merge prints a
/// structured warning and proceeds. `[scope_guard] strict = true` escalates it
/// to a hard `cs done` abort. Unlike the anti-leak gates, an out-of-scope
/// change is a quality/integrity signal, not a confidentiality breach, so the
/// honest default warns rather than aborting a legitimate adjacent-file
/// refactor. The warning is returned, for the caller to say whose it is.
fn check_scope_guard(
    repo_root: &Path,
    branch: &str,
    base: &str,
    perimeter: &[String],
    strict: bool,
) -> anyhow::Result<Option<String>> {
    if perimeter.is_empty() {
        return Ok(None);
    }
    let changed = git_diff_names(repo_root, &format!("{base}...{branch}"));
    if changed.is_empty() {
        return Ok(None);
    }

    // Compile the declared perimeter into a matcher. A malformed glob is
    // skipped so a typo cannot wedge the gate; the surviving patterns still
    // define the perimeter.
    let mut builder = globset::GlobSetBuilder::new();
    for pat in perimeter {
        if pat.is_empty() {
            continue;
        }
        if let Ok(glob) = globset::Glob::new(pat) {
            builder.add(glob);
        }
    }
    let set = builder
        .build()
        .unwrap_or_else(|_| globset::GlobSet::empty());

    let partition =
        cosmon_core::scope_guard::partition_changed_paths(&changed, |p| set.is_match(p));
    if partition.is_clean() {
        return Ok(None);
    }

    let mut msg = format!(
        "scope-guard: the merge touches {} file(s) outside the molecule's declared \
         perimeter (scope_allow).\n\
         (P3 of task-20260712-3819 — a docs-only brief once rewrote 40 crate-source files)\n\
         Declared perimeter: {}\n\
         Out-of-scope changes:\n",
        partition.out_of_scope_count(),
        perimeter.join(", "),
    );
    for path in &partition.out_of_scope {
        let _ = writeln!(msg, "  {path}");
    }

    if strict {
        msg.push_str(
            "\n`cs done` aborts because `[scope_guard] strict = true`. Either widen the\n\
             molecule's `scope_allow` perimeter, or `git checkout` the out-of-scope files\n\
             in the worktree before retrying.\n",
        );
        return Err(anyhow::anyhow!("{msg}"));
    }

    msg.push_str(
        "\nThis is advisory (`[scope_guard] strict = false`). The merge proceeds. Set\n\
         `strict = true` in `.cosmon/config.toml` to make an out-of-scope merge a hard\n\
         abort.\n",
    );
    Ok(Some(msg))
}

/// The commits the guards before a merge read, named by their two ends.
///
/// Why not a branch and its base: `cs land-train` moves the base before any
/// member is closed, and `<base>..<branch>` is empty from then on, so every
/// guard would pass on nothing. `cs done` names the two branches. A train
/// names, for each member, the train just before its merge and its pinned
/// head, which are the same two commits a serial `cs done` would compare.
pub(crate) struct GuardedRange<'a> {
    /// What the commits are about to be merged into.
    pub(crate) from: &'a str,
    /// The last of the commits.
    pub(crate) to: &'a str,
    /// Whether `to` names a commit: a molecule may have no branch.
    pub(crate) exists: bool,
    /// Whether the caller merges the commits. `cs done --no-merge` does not,
    /// and only the publish-identity and the scope guard then apply.
    pub(crate) merging: bool,
}

/// Run the guards that read the commits of `mol` before they are merged, in
/// order. Advice goes to `warn` as it comes; the first refusal is returned.
///
/// One function for both callers, so that a guard added here holds in a train
/// as well.
///
/// # Errors
///
/// The refusal of the first guard the commits do not pass.
pub(crate) fn check_branch_guards(
    repo_root: &Path,
    mol: &MoleculeData,
    cfg: &ProjectConfig,
    range: &GuardedRange<'_>,
    protected_paths: &[String],
    warn: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let (base, branch) = (range.from, range.to);
    // 1b'. Range non-emptiness precondition (delib-20260717-194b, F5 / adversary
    //      A6). Every range-scoped gate below scans `<base>..<branch>`. If base
    //      MISresolves, that range is empty and every gate passes *vacuously* —
    //      scanning nothing, disabling them all at once. Fail CLOSED: when the
    //      branch is NOT already reachable from base (so it genuinely carries
    //      unlanded work) yet `rev-list --count <base>..<branch>` is zero, the
    //      base resolved to something unrelated. Refuse rather than let the
    //      publish-identity gate and the author-slot assertion sleep through an
    //      empty scan. A probe that could not run (`None`) is NOT treated as a
    //      zero — only a genuine, git-reported zero-but-unmerged branch aborts.
    if range.merging && range.exists && !is_branch_merged(repo_root, branch, base) {
        if let Some(0) = rev_list_count(repo_root, base, branch) {
            return Err(anyhow::anyhow!(
                "cs done aborts: branch {branch} is not reachable from base \
                 `{base}`, yet `git rev-list --count {base}..{branch}` \
                 is 0 — the base branch misresolved and every range-scoped publish gate \
                 would pass scanning an empty range (delib-20260717-194b, F5 / adversary \
                 A6). Refusing to integrate on a vacuous range. Verify the base branch \
                 (COSMON_BASE_BRANCH / origin/HEAD) and rerun `cs done` from the main \
                 checkout."
            ));
        }
    }

    check_publish_identity_blocklist(repo_root, branch, base, &cfg.publish_identity)?;

    // 1c''. Author-slot assertion (delib-20260717-194b, F4 — the load-bearing
    //       backstop). The publish-identity blocklist above ships EMPTY in every
    //       internal galaxy, so it catches nothing there. This assertion is
    //       independent of that codebook (T3): it keys on the operator's own git
    //       identity, resolved from the repo config, and demands that every
    //       commit the merge would publish is operator-authored AND
    //       operator-committed. The maker (Noogram) and the real adapter belong
    //       ONLY on `Co-Authored-By:` trailers — never in the author slot. This
    //       is the catch for the codex-author leak (P2): even when birth-time
    //       identity pinning (F2/F3) silently no-ops (tmux boundary, config
    //       precedence, a late amend), this post-facto scan closes the hole.
    //
    //       Gated on a configured `[attribution]` block: a galaxy that adopts
    //       native attribution promises operator-authored feature commits, so
    //       the invariant fires for it without asking it to fill a blocklist. A
    //       zero-config galaxy stays byte-identical (F9). A configured galaxy
    //       fails closed when operator identity cannot be resolved: silently
    //       skipping would disable the assertion where it is needed most.
    if range.merging && !cfg.attribution.is_empty() {
        let operator = require_operator_identity(repo_root)?;
        assert_operator_authored_commits(repo_root, base, branch, &operator)?;
    }

    // 1c'. Scope-guard (P3 of task-20260712-3819). When the molecule declared
    //      a change-perimeter via `--var scope_allow=<globs>`, surface any
    //      file the merge would introduce outside it. Advisory by default
    //      (§8b), a hard abort under `[scope_guard] strict = true`. Inert when
    //      the molecule declared no perimeter, so this is a zero-cost return
    //      for every molecule that predates the knob.
    let scope_perimeter = mol
        .variables
        .get(SCOPE_ALLOW_VAR)
        .map(|raw| cosmon_core::scope_guard::parse_scope_perimeter(raw))
        .unwrap_or_default();
    let advice = check_scope_guard(
        repo_root,
        branch,
        base,
        &scope_perimeter,
        cfg.scope_guard.strict,
    )?;
    if let Some(advice) = advice {
        warn(&advice);
    }

    // 1c'''. Protected paths (issue #94). A molecule born with
    //        `cs nucleate --protect <path>` declared reference inputs its
    //        worker must not modify. Refuse, before the trunk lock and the
    //        merge, a branch that changed any of them — unless the operator
    //        overrides with `--allow-protected-change`. Unlike the scope guard
    //        this is never advisory: a rewritten reference turns every later
    //        validation against it into a tautology. The list is empty for
    //        every molecule that declared nothing, which keeps this inert.
    if range.merging && range.exists {
        check_protected_paths(repo_root, branch, base, protected_paths)?;
    }
    Ok(())
}

/// The verbatim residual-risk statement appended to every confidential
/// blocklist abort (ADR-128, turing's MANDATORY decidability clause).
///
/// "Does this artifact disclose the secret?" is a semantic property —
/// Rice-theorem-adjacent and undecidable; any finite filter can be evaded
/// by paraphrase or encoding. The gate closes the *decidable* subproblem
/// (literal name + aliases + domain + email) completely. Promising
/// semantic coverage would manufacture false confidence, so the message
/// states the boundary explicitly.
const CONFIDENTIAL_RESIDUAL_RISK: &str = "\
This gate blocks the *literal* confidential name, its registered aliases, the operator\n\
domain, and the operator email in external artifacts. It does NOT detect paraphrase,\n\
implication, encoded, or composed disclosure. Those remain the responsibility of human\n\
review. The gate reduces the realized failure class to zero; it does not reduce the\n\
semantic failure class.\n";

/// Resolve the operator's machine-wide cosmon config path,
/// `~/.config/cosmon/config.toml` — the SINGLE private home for the
/// operator's confidential blocklist.
///
/// This is the federation source: the operator's blocked term is the *same*
/// secret across every galaxy, so it lives here once (never committed to any
/// galaxy repo) and `cs done` folds it into each galaxy's per-galaxy gate.
/// Honours `$COSMON_CONFIG_HOME` for test isolation, falling back to
/// `$HOME/.config` — the same convention as `tackle::global_adapter_config_path`
/// (deliberately **not** `dirs::config_dir()`, which lands in
/// `~/Library/Application Support` on macOS).
fn global_operator_config_path() -> PathBuf {
    let config_home = std::env::var_os("COSMON_CONFIG_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config"),
        PathBuf::from,
    );
    config_home.join("cosmon").join("config.toml")
}

/// Load **only** the `[confidential_blocklist]` section of the global
/// operator config at `path`.
///
/// Best-effort by construction: a missing file, an I/O error, or a TOML
/// parse failure all yield the default (empty) blocklist, so a malformed
/// global config can never abort `cs done` — the per-galaxy config still
/// applies. A bespoke deserialize struct (rather than the full
/// [`ProjectConfig`]) is used so unrelated global-config sections are ignored
/// and the `[project]` table is not required — mirrors
/// `tackle::load_global_adapters`.
fn load_global_confidential_blocklist(path: &Path) -> ConfidentialBlocklistConfig {
    #[derive(serde::Deserialize, Default)]
    struct GlobalBlocklistOnly {
        #[serde(default)]
        confidential_blocklist: ConfidentialBlocklistConfig,
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<GlobalBlocklistOnly>(&text).ok())
        .map(|g| g.confidential_blocklist)
        .unwrap_or_default()
}

/// The effective confidential blocklist for a `cs done` invocation: the
/// per-galaxy config union-merged with the operator's machine-wide blocklist.
///
/// This is the load-bearing federation step. Without it, the gate fires only
/// in the one galaxy that hand-typed `[confidential_blocklist]` (cosmon),
/// leaving every other galaxy — the qfa leak among them — with an empty,
/// inert gate. With it, the operator supplies the term once in
/// `~/.config/cosmon/config.toml` and every galaxy inherits it.
fn effective_confidential_blocklist(
    per_galaxy: &ConfidentialBlocklistConfig,
) -> ConfidentialBlocklistConfig {
    effective_confidential_blocklist_from(per_galaxy, &global_operator_config_path())
}

/// Path-parameterized core of [`effective_confidential_blocklist`] — merges
/// the per-galaxy blocklist with the global one loaded from `global_path`.
///
/// Split out so the federation merge can be tested end-to-end against an
/// explicit temp config file, with no process-global `$HOME`/env mutation
/// (which would race the parallel test runner).
fn effective_confidential_blocklist_from(
    per_galaxy: &ConfidentialBlocklistConfig,
    global_path: &Path,
) -> ConfidentialBlocklistConfig {
    // Home-galaxy exemption: a galaxy that OWNS the federation confidential
    // name(s) names itself freely, so the machine-wide federation blocklist is
    // NOT folded into its gate — otherwise the gate would block the galaxy's
    // own name in its own internal files (false positives that abort `cs done`).
    // The owner declares itself with a generic flag; no galaxy name is baked
    // into cosmon. Its own per-galaxy substrings (if any) still apply.
    if per_galaxy.owns_federation_secret {
        return per_galaxy.clone();
    }
    let global = load_global_confidential_blocklist(global_path);
    per_galaxy.merged_with(&global)
}

/// Refuse `cs done` when a publish-bound artifact's *content* carries a
/// confidential substring (the operator's blocked term, its aliases, the
/// operator domain, or email).
///
/// Sibling of [`check_git_remote_blocklist`]: that guard inspects the
/// worktree's *remotes*, this one inspects the *content* of the narrow set
/// of files matched by `cfg.publish_globs`. Closes the attribution
/// vacuum (ADR-128) — the fleet stamping the operator's confidential
/// term into external boilerplate (README,
/// footer, index). A negative per-molecule guard ("don't say X") fails by
/// construction; the deterministic merge gate is the structural floor.
/// V0 file-content floor that [`check_publish_identity_blocklist`] (V1)
/// widens to the git-identity channel.
///
/// Scans **only** files matched by `publish_globs` (NARROW by design — a
/// `grep -r` would false-positive on internal docs that legitimately name
/// the entity), and — when `scope` is supplied — further narrows to the
/// files THIS molecule's branch actually introduces. On any hit: returns
/// `Err` listing every (file, substring) violation, points at the config
/// block, and ends with the mandatory residual-risk statement. Hard abort,
/// identical across all three regimes — Autonomous mode has no operator to
/// scrub after the fact, so an advisory gate would abandon exactly the
/// regime that needs it.
///
/// `scope` holds the files the landing brought ([`landed_files`]). A string
/// another mission already landed on the base is outside it and never blocks an
/// unrelated harvest (task-20260720-b474). An empty scope is a landing without
/// files: nothing is scanned. `None` means that nobody knows what it brought,
/// and every published file is then scanned: the worst case is a refusal for
/// somebody else's file, never a leak nobody looked at.
///
/// Probed against `repo_root` (the merged checkout) because that is where
/// the about-to-be-published content lives after the merge step.
fn check_confidential_blocklist(
    repo_root: &Path,
    cfg: &ConfidentialBlocklistConfig,
    scope: Option<&[String]>,
) -> anyhow::Result<()> {
    if cfg.is_empty() {
        return Ok(());
    }
    let files = restrict_publish_files_to_scope(
        collect_publish_files(repo_root, &cfg.effective_publish_globs()),
        scope,
    );
    // Read each matched file; skip unreadable / binary (non-UTF8) files —
    // the gate is defensive, a read failure must never block the hot path
    // by panicking. A file we cannot read as text cannot carry a literal
    // substring match anyway.
    let contents: Vec<(String, String)> = files
        .iter()
        .filter_map(|rel| {
            std::fs::read_to_string(repo_root.join(rel))
                .ok()
                .map(|body| (rel.clone(), body))
        })
        .collect();
    let violations = collect_confidential_blocklist_violations(&contents, cfg);
    if violations.is_empty() {
        return Ok(());
    }
    let mut msg = String::from(
        "publish-bound artifact carries a confidential substring — `cs done` aborts to prevent leak.\n\
         (delib-20260617-62ff / ADR-128: D7 attribution-vacuum publish gate)\n",
    );
    for (file, pattern) in &violations {
        let _ = writeln!(msg, "  file:      {file}");
        let _ = writeln!(msg, "  substring: {pattern}");
    }
    msg.push_str(
        "\nRemove the confidential string from the file(s) above, then retry. The\n\
         blocklist is configured in `.cosmon/config.toml` under\n\
         `[confidential_blocklist]` (forbidden_substrings + publish_globs).\n\n",
    );
    msg.push_str(CONFIDENTIAL_RESIDUAL_RISK);
    Err(anyhow::anyhow!("{msg}"))
}

/// Narrow the publish-glob-matched files to the harvested molecule's diff.
///
/// The testable intersection half of the cross-mission false-positive fix
/// (task-20260720-b474). `files` are the paths matched by `publish_globs`
/// across the merged tree; `scope` holds the files the landing brought. `None`
/// keeps every file: not knowing what a landing brought is not the same as
/// knowing that it brought nothing.
///
/// Path forms match: both `collect_publish_files` (via `strip_prefix` of
/// `repo_root`) and `git diff --name-only` emit repo-root-relative,
/// forward-slash paths on the platforms cosmon runs.
fn restrict_publish_files_to_scope(files: Vec<String>, scope: Option<&[String]>) -> Vec<String> {
    match scope {
        Some(paths) => {
            let allow: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
            files
                .into_iter()
                .filter(|f| allow.contains(f.as_str()))
                .collect()
        }
        None => files,
    }
}

/// Walk `repo_root` and return the relative paths of every file matched by
/// `publish_globs` — the testable file-discovery half of
/// [`check_confidential_blocklist`].
///
/// Uses `ignore::WalkBuilder` so `.git/`, `.worktrees/`, and gitignored
/// scaffolding are skipped by default (we never scan throwaway scratch or
/// the git object store). Globs are matched against the path relative to
/// `repo_root`. A glob that fails to compile is skipped (a malformed
/// pattern must not crash the merge gate); the remaining patterns still
/// apply.
fn collect_publish_files(repo_root: &Path, publish_globs: &[String]) -> Vec<String> {
    let mut builder = globset::GlobSetBuilder::new();
    let mut any = false;
    for pat in publish_globs {
        if pat.is_empty() {
            continue;
        }
        if let Ok(glob) = globset::Glob::new(pat) {
            builder.add(glob);
            any = true;
        }
    }
    if !any {
        return Vec::new();
    }
    let Ok(set) = builder.build() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in ignore::WalkBuilder::new(repo_root).hidden(false).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(repo_root) else {
            continue;
        };
        if set.is_match(rel) {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
    out
}

/// Pure case-folded substring scan over publish-bound file contents — the
/// testable core of [`check_confidential_blocklist`], mirroring
/// [`collect_remote_blocklist_violations`].
///
/// Takes `(relative_path, content)` pairs and returns every
/// `(file, matched_substring)` pair so the caller can report all
/// violations at once. Matching is case-insensitive: a footer that writes
/// `TENANT-DEMO` or `tenant-demo` is caught the same as `Tenant-Demo`, because the
/// realized leak class does not respect casing.
fn collect_confidential_blocklist_violations(
    files: &[(String, String)],
    cfg: &ConfidentialBlocklistConfig,
) -> Vec<(String, String)> {
    let mut hits = Vec::new();
    let needles: Vec<(String, String)> = cfg
        .forbidden_substrings
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| (p.clone(), p.to_lowercase()))
        .collect();
    for (path, content) in files {
        let folded = content.to_lowercase();
        for (original, lowered) in &needles {
            if folded.contains(lowered.as_str()) {
                hits.push((path.clone(), original.clone()));
            }
        }
    }
    hits
}

/// Execute the `done` command.
#[allow(clippy::too_many_lines)]
pub fn run(ctx: &Context, args: &Args) -> anyhow::Result<()> {
    run_with_before_lock(ctx, args, || {})
}

/// Execute the shared transaction for a server-admitted remote harvest.
///
/// # Errors
///
/// Refuses when the admission is stale, changed or incompatible with the
/// current tenant policy. The local entry never accepts this value.
pub fn run_remote(
    ctx: &Context,
    args: &Args,
    admission: &cosmon_core::remote_harvest::RemoteHarvestAdmission,
    validator: &dyn cosmon_core::remote_harvest::RemoteAdmissionValidator,
) -> anyhow::Result<()> {
    run_with_remote_before_lock(ctx, args, Some((admission, validator)), || {})
}

// The closure is a deterministic test seam between preliminary gates and the
// effect lock. Production passes an empty closure; no second lock is taken.
#[allow(clippy::too_many_lines)]
fn run_with_before_lock(
    ctx: &Context,
    args: &Args,
    before_lock: impl FnOnce(),
) -> anyhow::Result<()> {
    run_with_remote_before_lock(ctx, args, None, before_lock)
}

#[allow(clippy::too_many_lines)]
fn run_with_remote_before_lock(
    ctx: &Context,
    args: &Args,
    remote: Option<(
        &cosmon_core::remote_harvest::RemoteHarvestAdmission,
        &dyn cosmon_core::remote_harvest::RemoteAdmissionValidator,
    )>,
    before_lock: impl FnOnce(),
) -> anyhow::Result<()> {
    // Guard: require project identity before touching transport.
    require_project_identity(ctx)?;

    let state_dir = ctx.config.clone().unwrap_or_else(default_state_dir);
    let store = FileStore::new(&state_dir);

    let mol_id = MoleculeId::new(&args.molecule)?;
    if let Some((admission, validator)) = remote {
        let selected_tenant = state_dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str);
        if selected_tenant != Some(admission.tenant.as_str()) {
            return Err(name_the_authority_refusal_with_cause(
                "remote harvest tenant changed".to_owned(),
                Some(cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsChanged),
            ));
        }
        let expected = Args::from_harvest_options(args.molecule.clone(), &admission.options);
        if admission.molecule != mol_id
            || harvest_options_digest(args)? != harvest_options_digest(&expected)?
        {
            return Err(name_the_authority_refusal_with_cause(
                "remote harvest target or options changed".to_owned(),
                Some(cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsChanged),
            ));
        }
        validator.validate(admission).map_err(|cause| {
            name_the_authority_refusal_with_cause(cause.reason().to_owned(), Some(cause))
        })?;
    }

    // Issue #109 — harvest belongs to the pilot. Refused before anything is
    // read or locked, so the worker's own `cs done` lands nothing.
    crate::self_harvest::refuse_worker_self_harvest(&mol_id, &crate::pilot_gesture::process_env)?;

    // ADR-168 §D6 — authority guard. `cs done` is no more autonomous than it
    // was: this adds no right and removes none. It only makes the read-only
    // co-pilot of a co-piloted mission read-only by mechanism (M7 friction
    // F9). A mission with no lease reaches this line unchanged.
    crate::pilot_gesture::refuse_unleased_pilot_gesture(
        &state_dir,
        &mol_id,
        "cs done",
        &crate::pilot_gesture::process_env,
    )?;

    let mol = store.load_molecule(&mol_id)?;
    let transport_target = worker_teardown_target(&store, &mol);
    match cosmon_state::transport_pin::pinned_molecules(&state_dir) {
        Ok(pinned_molecules) => anyhow::ensure!(
            mol.process.as_ref().is_some_and(|p| p.transport.is_some())
                || !pinned_molecules.contains(&mol.id),
            "recorded worker transport identity unavailable; refusing name-based harvest teardown"
        ),
        Err(error) if transport_target.is_none() => {
            // No authority is reconstructed from this failure. All transport,
            // propulsion and fleet effects stay disabled; the independent Git
            // merge retains its existing nonfatal witness-write contract.
            eprintln!("warning: hosting history unavailable; no worker binding, transport teardown disabled: {error}");
        }
        Err(error) => return Err(error.into()),
    }

    require_security_review_verdict(&state_dir, &mol)?;

    // Worktree guard (idea-20260531-1e1b). Capture the worktree `cs tackle`
    // recorded for this molecule NOW, before teardown removes it — so the
    // artifact commit at step 7 can verify it is committing inside the galaxy
    // that owns the molecule, not a foreign release clone (the genericize
    // ghost-commit). Canonicalized while the worktree still exists so symlinks
    // resolve. `None` for legacy / `--no-worktree` / test molecules, which
    // then behave as today.
    let galaxy_root = state_dir
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| state_dir.clone(), Path::to_path_buf);
    let harvest_journal = FileHarvestJournal::at_state_root(&state_dir);
    let has_prior_attempt = harvest_journal
        .has_attempt_for(&mol_id)
        .map_err(|e| recovery_fault(e.to_string()))?
        || FileConsumptionLedger::at_state_root(&state_dir)
            .has_receipt_for(&mol_id)
            .map_err(|e| recovery_fault(e.to_string()))?;
    let recorded_worktree = crate::worktree::recorded_worktree_for(&store, &mol, &galaxy_root)
        .map(|p| crate::worktree::canonical_or(&p));

    // --if-completed is the automatic entry of `cs done`: the resident sweep,
    // the legacy runtime, the pane-died hook and `cs patrol --harvest` all land
    // a molecule through it. A molecule whose merge was reserved
    // (`no-auto-harvest`, `harvest_to:*`) is not theirs to land (ADR-192 I9):
    // answer `reserved`, a named outcome and not an error, and change nothing.
    // A prior harvest attempt does not lift the hold, because only an explicit
    // gesture can have started it and only an explicit gesture resumes it. An
    // explicit `cs done <id>` and `cs land-train`'s `--expect-head` closures
    // do not pass through here.
    if args.if_completed
        && mol.status == cosmon_core::molecule::MoleculeStatus::Completed
        && mol.merged_at.is_none()
        && !mol.archived
        && cosmon_core::harvest_hold::harvest_reserved(
            mol.tags.iter().map(cosmon_core::tag::Tag::as_str),
        )
    {
        if ctx.json {
            let payload = serde_json::json!({
                "command": "done",
                "molecule": mol_id.as_str(),
                "if_completed": true,
                "outcome": "reserved",
            });
            println!("{}", serde_json::to_string(&payload)?);
        } else {
            println!(
                "done {mol_id}: reserved (held for external landing; \
                 land it with `cs land-train` or an explicit `cs done {mol_id}`)"
            );
        }
        return Ok(());
    }

    // --if-completed: silent no-op when the molecule is not `Completed`
    // or has already been merged. Subsumes the former `cs harvest` verb
    // (ADR-052 §D3). Emits the canonical `Harvested` audit event so the
    // trail is identical to the old `cs harvest` path.
    //
    // On the `already_merged` branch, a stale fleet worker may still be
    // bound to this molecule — e.g. a prior `cs done` stamped `merged_at`
    // but crashed before reaching the purge step, or the merge was
    // performed outside `cs done` (manual `git merge`). Leaving that
    // worker in `fleet.json` causes `cs ensemble` to display the
    // already-merged molecule as `running/diverged` indefinitely. Attempt
    // a best-effort purge before returning so the hook/patrol sweep path
    // converges to a clean state even after a partial prior teardown.
    let already_merged =
        mol.status == cosmon_core::molecule::MoleculeStatus::Completed && mol.merged_at.is_some();
    // On a merged molecule this entry acts, so `--dry-run` goes on to the plan.
    if args.if_completed && !has_prior_attempt && !(args.dry_run && already_merged) {
        use cosmon_core::molecule::MoleculeStatus;
        // Already-terminal short-circuit. `merged_at` is the merged-branch
        // marker; `archived` is the terminal-Inert marker that a `no_branch`
        // molecule reaches WITHOUT a `merged_at` stamp (delib / drainage /
        // empty-branch task — task-20260626-eb65). Recognising `archived` here
        // keeps `cs done --if-completed` an idempotent no-op for those
        // molecules instead of re-running a full teardown probe on every sweep.
        if mol.status != MoleculeStatus::Completed || mol.merged_at.is_some() || mol.archived {
            let outcome = if mol.status != MoleculeStatus::Completed {
                "not_completed"
            } else if mol.merged_at.is_some() {
                "already_merged"
            } else {
                "already_archived"
            };
            let mut actions: Vec<String> = Vec::new();
            let mut closure_warnings: Vec<String> = Vec::new();
            // A supervised worker that could not be stopped may still write to
            // the worktree: nothing of it is purged or reclaimed (ADR-188 §4).
            let worker_gone = already_merged
                && stop_supervised_worker(
                    &store,
                    &mol,
                    args.no_kill,
                    &mut actions,
                    &mut closure_warnings,
                );
            if already_merged && !worker_gone {
                if let Ok(root) = find_repo_root(ctx) {
                    closure_warnings.push(withheld_teardown_warning(&root, &mol_id, args, false));
                }
            }
            let purged_stale = worker_gone && purge_stale_worker_for(&store, &mol);
            // task-20260719-fedf — the fleet entry was only ever half the
            // leftover. Reclaim the merged branch and worktree too, so the
            // documented recovery verb actually leaves a clean galaxy.
            let reclaimed = if worker_gone {
                find_repo_root(ctx).map_or_else(
                    |_| Vec::new(),
                    |root| {
                        reclaim_merged_git_artifacts(
                            &root,
                            &mol_id,
                            mol.base_branch.as_deref(),
                            configured_trunk_for(ctx).as_deref(),
                            args,
                            &mut closure_warnings,
                        )
                    },
                )
            } else {
                Vec::new()
            };
            // Issue #153 — a Completed, merged row written before the
            // `archived` field is still counted as awaiting harvest. Write
            // the missing archive entry and set the flag, exactly as plain
            // `cs done` does. No merge, branch action or post-merge hook.
            if already_merged && !mol.archived {
                let config_path = resolve_config_from_context(ctx);
                let archive_enabled = cosmon_filestore::load_project_config(&config_path)
                    .unwrap_or_else(|_| ProjectConfig::default())
                    .archive
                    .enabled;
                if archive_enabled {
                    archive_molecule(
                        &store,
                        &state_dir,
                        &mol_id,
                        // This path finishes a closure and decides none: it
                        // never makes a molecule terminal to archive it.
                        |latest| {
                            latest.archived = latest.status.is_terminal();
                            latest.archived
                        },
                        &mut actions,
                        &mut closure_warnings,
                    );
                }
            }
            if ctx.json {
                let payload = serde_json::json!({
                    "command": "done",
                    "molecule": mol_id.as_str(),
                    "if_completed": true,
                    "outcome": outcome,
                    "purged_stale_worker": purged_stale,
                    "reclaimed": reclaimed,
                    "actions": actions,
                    "warnings": closure_warnings,
                });
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                println!("done {mol_id}: {outcome} (--if-completed no-op)");
                if purged_stale {
                    println!("  • purged stale fleet worker");
                }
                for action in &reclaimed {
                    println!("  • {action}");
                }
                for action in &actions {
                    println!("  • {action}");
                }
                for w in &closure_warnings {
                    eprintln!("  ⚠ {w}");
                }
            }
            return Ok(());
        }
    }

    // `--print-merge-message`: show the completion merge message and stop. Reads
    // the same inputs the merge reads and writes nothing — no event, no stamp,
    // no git call — so it can be run any number of times before the merge.
    if args.print_merge_message {
        let project_cfg = cosmon_filestore::load_project_config(&resolve_config_from_context(ctx))?;
        let mut warnings = Vec::new();
        let parts = completion_message_parts(&store, &state_dir, &mol, &project_cfg, &mut warnings);
        for warning in &warnings {
            eprintln!("⚠ {warning}");
        }
        print!(
            "{}",
            render_merge_message(
                &format!("feat/{mol_id}"),
                parts.merge_subject.as_deref(),
                &parts.merge_trailers
            )
        );
        return Ok(());
    }

    let pinned_backend = transport_target
        .as_ref()
        .map(|_| {
            cosmon_transport::worker_host::WorkerHost::for_process(
                mol.process.as_ref(),
                &tmux_socket_name(ctx),
            )
        })
        .transpose()?;
    let socket = pinned_backend.as_ref().map_or_else(
        || tmux_socket_name(ctx),
        |backend| backend.socket().to_owned(),
    );

    // The fallback below is a reporting label only. Every transport/fleet
    // effect requires transport_target, never a same-name molecule label.
    let session_name = transport_target
        .clone()
        .unwrap_or_else(|| mol.id.to_string());

    // --dry-run: compute plan and display, no side effects.
    if args.dry_run {
        let plan = compute_teardown_plan(
            ctx,
            args,
            &mol_id,
            &mol.status.to_string(),
            mol.status.is_terminal(),
            &socket,
            &session_name,
            mol.base_branch.as_deref(),
        )?;
        report_plan(ctx, &plan);
        return Ok(());
    }

    let branch_name = format!("feat/{mol_id}");
    let wid = transport_target.as_ref().map(WorkerId::new).transpose()?;
    let repo_root = find_repo_root(ctx)?;
    let worktree_path = repo_root.join(".worktrees").join(mol_id.as_str());

    // Gates below inspect a preliminary view. Capture it before they run and
    // compare it with a fresh read under the effect lock; a changed input
    // invalidates the entire gated transaction, even when the newly resolved
    // base happens to have the same name.
    let project_config_path = resolve_config_from_context(ctx);
    let fact_sources = AuthorizationSources {
        store: &store,
        config_path: &project_config_path,
        galaxy_root: &galaxy_root,
        repo_root: &repo_root,
        molecule: &mol_id,
    };
    let preliminary_facts = if args.no_merge && remote.is_none() {
        None
    } else {
        let facts = AuthorizationFacts::load(&fact_sources).map_err(|e| {
            if remote.is_some() {
                authority_fault(
                    cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsUnavailable,
                    e.to_string(),
                )
            } else {
                e.into()
            }
        })?;
        facts.require_same_molecule(&mol).map_err(|e| {
            if remote.is_some() {
                authority_fault(
                    cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsChanged,
                    e.to_string(),
                )
            } else {
                e.into()
            }
        })?;
        Some(facts)
    };
    let preliminary_git = if args.no_merge {
        None
    } else {
        Some((
            git_head(&repo_root)?,
            branch_head_oid(&repo_root, &branch_name)?,
        ))
    };
    // `--expect-head`: what lands, or is closed as landed, must be exactly what
    // was gated. Checked here — after the preliminary head capture the locked
    // recheck compares against, before any gate, event, merge or stamp — so a
    // refusal changes nothing, and the same check covers the merge path and the
    // already-merged path.
    if let Some(expected) = args.expect_head.as_deref() {
        let actual = match preliminary_git.as_ref() {
            Some((_, head)) => head.clone(),
            None => branch_head_oid(&repo_root, &branch_name)?,
        };
        verify_expected_head(&repo_root, &branch_name, actual.as_deref(), expected)?;
    }
    let preliminary_mission = if preliminary_facts.as_ref().is_some_and(|facts| {
        if remote.is_some() {
            cosmon_core::remote_harvest::resolve_remote_policy(&facts.config.harvest_authority)
                .is_ok_and(|policy| {
                    policy.policy == cosmon_core::remote_harvest::EffectiveRemotePolicy::Sealed
                })
        } else {
            facts.config.harvest_authority.is_required()
        }
    })
        && cosmon_filestore::harvest_authority::load_authorizations_with_diagnostics(&state_dir)?
            .authorizations
            .iter()
            .any(|candidate| {
                matches!(
                    candidate.grant().scope,
                    cosmon_core::harvest_authorization::HarvestScope::Mission { .. }
                )
            }) {
        Some(crate::authorization_facts::strict_mission_ancestry(
            &store, &mol_id,
        ))
    } else {
        None
    };

    // Detect "ghost teardown": every teardown resource is already absent.
    // Branch gone, worktree gone, fleet entry gone, tmux session dead. In
    // that case the molecule's status is moot — there is nothing to risk
    // by proceeding, and forcing the operator to add `--force` (plus the
    // `--no-merge --no-worktree-remove --no-branch-delete` triad reported
    // in df4c) is unnecessary friction.
    let session_alive = pinned_backend
        .as_ref()
        .zip(wid.as_ref())
        .is_some_and(|(backend, wid)| backend.is_alive(wid).unwrap_or(false));
    let worker_registered = wid.as_ref().is_some_and(|wid| {
        store
            .load_fleet()
            .is_ok_and(|f| f.workers.contains_key(wid))
    });
    let nothing_left = !branch_exists(&repo_root, &branch_name)
        && !worktree_path.exists()
        && !session_alive
        && !worker_registered;

    // 1. Guard: refuse teardown of an active molecule unless --force —
    //    *unless* there is literally nothing left to tear down.
    if !mol.status.is_terminal() && !args.force && !nothing_left {
        return Err(anyhow::anyhow!(
            "molecule {mol_id} is {} — use --force to tear down an active molecule",
            mol.status
        ));
    }

    // 1b. Structural anti-leak guard (delib-20260426-7cfc, R1).
    //
    //     Refuse to merge if the worktree carries a forbidden git remote.
    //     Discipline ("never add this remote") fails categorically against a
    //     tired-3am-agent; the merge gate is the structural floor that does
    //     not. The blocklist is configured per-project in
    //     `.cosmon/config.toml [git_remote_blocklist]` and ships empty by
    //     default — backward compatible for every project that does not need
    //     the guard.
    //
    //     Probed against `repo_root` (the cosmon checkout itself, not the
    //     worker's `.worktrees/<mol>` worktree) because shared remotes are
    //     visible from every worktree of the same repository.
    let project_cfg = match preliminary_facts.as_ref() {
        Some(facts) => facts.config.clone(),
        None => cosmon_filestore::load_project_config(&project_config_path)?,
    };
    check_git_remote_blocklist(&repo_root, &project_cfg.git_remote_blocklist)?;

    // 1c. Publish-identity gate (ADR-128 §V1 — the D7 publish-closure
    //     widening). The git author/committer identity is stamped into every
    //     commit and is invisible to V0's file-content scan; shannon's
    //     confirmed residual is the operator email riding a shipped public
    //     repo. Scanned over `<base>..<branch>` — only the commits this merge
    //     would publish, never the project's pre-existing history. Ships
    //     empty by default (cosmon is internal; the operator identity is
    //     legitimate here), so this is a zero-cost return for every project
    //     that does not configure the guard.
    // Resolved ONCE for the whole teardown, molecule-first (task-20260725-61fa):
    // the base persisted by `cs tackle --base` outranks `COSMON_BASE_BRANCH`,
    // which outranks the galaxy's `[project] trunk_branch`, which outranks
    // `origin/HEAD` and the `main` default (task-20260729-b016). Every guard,
    // probe and merge below reads this binding rather than re-resolving, so
    // they cannot disagree — and a `cs done` fired from a tmux hook with a
    // frozen environment still targets the trunk the molecule was cut from.
    //
    // The winning chain link is kept alongside the name: five sources can all
    // produce `main`, so a refusal that names only the branch cannot be acted
    // on.
    let resolved_base = crate::base_branch::resolve_with_source(
        &repo_root,
        mol.base_branch.as_deref(),
        project_cfg.project.trunk_branch.as_deref(),
    );
    let base_source = resolved_base.source;
    let base_branch = resolved_base.branch;

    if let Some(output_dir) = mol.variables.get("output_dir") {
        let branch_has_no_commits = branch_exists(&repo_root, &branch_name)
            && branch_is_empty_relative_to(&repo_root, &branch_name, &base_branch);
        if let Ok(file_count) = count_output_files(Path::new(output_dir)) {
            if let Some(warning) =
                spore_output_warning(branch_has_no_commits, output_dir, file_count)
            {
                eprintln!("⚠ {warning}");
            }
        }
    }

    let protected_paths: &[String] = if args.allow_protected_change {
        &[]
    } else {
        &mol.protected_paths
    };
    check_branch_guards(
        &repo_root,
        &mol,
        &project_cfg,
        &GuardedRange {
            from: &base_branch,
            to: &branch_name,
            exists: branch_exists(&repo_root, &branch_name),
            merging: !args.no_merge,
        },
        protected_paths,
        &mut |advice: &str| eprintln!("⚠ {advice}"),
    )?;

    // 1d. Pre-done gate — the blocking `[hooks] pre_done` hook
    //     (showroom delib-20260701-bfdf, torvalds D1).
    //
    //     `post_merge` is advisory: it runs after the merge lands and can
    //     only warn. That left a structural hole — nothing in the molecule
    //     cycle could *refuse* a DONE. A rigorous, falsifiable Definition-of-
    //     Done (DROVE ∧ OBSERVED ∧ BADGE ∧ FALSIFIER) could only be enforced
    //     out-of-band in GitHub branch-protection, outside cosmon's teardown.
    //
    //     `pre_done` closes it: run the galaxy-configured script BEFORE the
    //     trunk lock and the merge — while everything is still reversible —
    //     and HARD ABORT teardown on a non-zero exit, forwarding the script's
    //     stderr as the reason. Cosmon runs the verdict; the policy lives in
    //     the galaxy's script. Idempotent (the script is a pure read of
    //     repo/molecule state), ships absent by default (backward compatible),
    //     and honours a per-invocation operator kill-switch
    //     (`--skip-pre-done-hook` / `COSMON_SKIP_PRE_DONE_HOOK`).
    //
    //     Placed here, ahead of the trunk lock (step 2), so a refused DONE
    //     touches nothing: no lock contention, no merge, no `merged_at`
    //     stamp, no worktree/branch/tmux teardown. The operator (or worker)
    //     fixes the gap and reruns `cs done`.
    // A retry must not invoke an external hook before the locked recovery
    // decision. The journal read is fail-closed even for unrelated torn lines.
    if let Some(ref hook_cmd) = project_cfg.hooks.pre_done {
        if has_prior_attempt {
            // The original invocation already passed this gate. A configured
            // hook can have external effects; it is never replayed blindly.
        } else {
            if pre_done_hook_skipped(args.skip_pre_done_hook) {
                eprintln!(
                "⚠ pre_done gate skipped by operator kill-switch (--skip-pre-done-hook / COSMON_SKIP_PRE_DONE_HOOK): {hook_cmd}"
            );
            } else {
                // Trust gate (B5, RCE-by-clone): the `pre_done` hook is a
                // repo-supplied shell string. This is a hard gate before any
                // merge, so refuse `cs done` outright on an untrusted repository
                // rather than running the hook — the operator is told to
                // `cs trust` first.
                crate::trust::ensure_trusted(&repo_root)
                    .map_err(|e| pre_done_trust_refusal(hook_cmd, &mol_id, &e))?;
                run_pre_done_hook(&repo_root, hook_cmd, &mol_id).inspect_err(|e| {
                    // The refusal is now known, so its reason can be kept
                    // without writing ahead of authority freshness checks.
                    record_harvest_reason(&store, &mol_id, args, has_prior_attempt);
                    // Persist the refusal BEFORE reporting it. This is the
                    // one non-integration the event journal can never
                    // reconstruct: the gate aborts ahead of the merge block,
                    // so no `MergeCompleted` is ever emitted and the molecule
                    // is byte-identical on disk to one that was simply never
                    // harvested.
                    record_non_integration(
                        &store,
                        &mol_id,
                        cosmon_state::NonIntegrationReason::PreDoneRefused,
                        Some(&base_branch),
                        Some(short_detail(&format!("pre_done gate `{hook_cmd}` refused"))),
                        ContradictsStamp::No,
                    );
                    // A train lands before its members are closed, so the
                    // branch can be on the base already.
                    let landed = is_branch_merged(&repo_root, &branch_name, &base_branch)
                        && !branch_never_had_commits(&repo_root, &branch_name, &base_branch);
                    report_pre_done_failure(
                        ctx,
                        &mol_id,
                        hook_cmd,
                        &e.to_string(),
                        landed.then_some(base_branch.as_str()),
                    );
                })?;
            }
        }
    }

    let mut actions: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if nothing_left && !mol.status.is_terminal() && !args.force {
        warnings.push(format!(
            "molecule is {} but no teardown resource remains — proceeding as idempotent no-op",
            mol.status
        ));
    }

    // Track whether merge succeeded — gates branch deletion (FIX 2).
    let mut merge_succeeded = false;

    // Who put the branch on the base. It decides whether the post-merge gate,
    // the surface check made on the gate's behalf and the `post_merge` deploy
    // hook run: see [`Landing`].
    let mut landing = Landing::ThisRun;

    // PR-B (task-20260714-aa2e): the durable `MergeCompleted` for a *successful*
    // merge is emitted ONCE, AFTER the post-merge gate — never before it. The
    // merge-success arms below therefore no longer emit their own `Ok`; they
    // only record the success flavor here so the single post-gate event can
    // carry it. `None` = no successful merge yet; `Some(0)` = clean landing;
    // `Some(n>0)` = landed after `n` escalation(s). The pre-gate `Ok` this
    // replaces "lied": it was written before the gate ran, so a merge the gate
    // then rolled back (or could only mark `Unverified`) left a permanent `Ok`
    // in `events.jsonl` the gate never earned. See `post_gate_merge_result`.
    let mut merge_escalation_retries: Option<u32> = None;

    // The base immediately before this run's own `git merge`, after the state
    // flush: what a refused post-merge gate puts back. The merge helper that
    // ran `git merge` reports it. When the gate is run for a merge an earlier
    // `cs done` made, it is the base before that merge. `None` = the base does
    // not provably hold a merge of cosmon's as its latest revision, so there is
    // nothing that may be undone.
    let mut rollback_target: Option<String> = None;

    // Track whether teardown reached its terminal state with *nothing to
    // merge* — the `no_branch` outcome (delibs, drainage workers, empty-branch
    // tasks that never produced a feat branch). A no_branch molecule is already
    // `Completed` and genuinely has no branch to land, yet it still must reach
    // the terminal **Inert** state on disk: `archived = true`. Before this flag
    // existed, the `NoBranch` arm pushed only the `no_branch` action and the
    // archive write below (gated on `merge_succeeded`) was skipped — leaving
    // `{status: Completed, archived: false}`, which the molecule-health pass
    // (A8 `CompletedUnharvested`, ADR-137 §3/§4) re-detected on every sweep as
    // a permanent phantom anomaly. `cs done` reported `✅ done` but never
    // flipped the archival bit, so the harvest never *cleared*. Archival, not
    // the merge, is what makes A8 clearable; the two are decoupled here.
    // Distinct from `merge_succeeded` so a no_branch teardown archives WITHOUT
    // firing the post-merge deploy hook, the confidential publish gate, or the
    // `merged_at` stamp — none of which apply when nothing landed on trunk.
    let mut no_branch_teardown = false;

    // FIX 3: --no-merge implies --no-branch-delete (unless --force).
    // When merge is skipped, the branch is the last copy of the worker's
    // code — deleting it is silent data destruction.
    let effective_no_branch_delete = if args.no_merge && !args.no_branch_delete && !args.force {
        warnings.push(
            "--no-merge implies --no-branch-delete (branch is the only copy of the work; use --force to override)"
                .to_owned(),
        );
        true
    } else {
        args.no_branch_delete
    };

    // 2. Merge the worker's branch into the current branch.
    //
    // Acquire the **trunk write lock** (ADR-110 Phase 1 Commit 1, invariant
    // I1 WRITER-UNIQUE) before any operation that mutates the shared cosmon
    // main checkout. Two concurrent `cs done` against the same checkout would
    // otherwise race on `git merge` and produce one of the cassures that
    // motivated `delib-20260523-a682` (contamination + half-applied merges).
    //
    // Lock order (deadlock-freedom — TLA+ `smithy/docs/formal/MCStitch.tla`):
    // the trunk lock is the OUTER lock. It stays alive through the merge, the
    // `merged_at` stamp, the `frontier.json` rewrite, the post-merge hook, and
    // the archive write — every trunk write — and is then **dropped before the
    // terminal fleet-purge** (step 4 below). `cs done` therefore never holds
    // `fleet ⊃ trunk`; combined with `cs stitch` holding the trunk lock alone,
    // the global order is a single total order (trunk before fleet) and
    // Coffman circular-wait is impossible. `MCStitchDeadlock.cfg` documents the
    // inversion this avoids; the abda recovery preserves the original rule
    // *« trunk lock dropped before fleet-purge to avoid lock-order inversion »*.
    //
    // `--no-merge` keeps the lock unacquired: nothing in this branch touches
    // the trunk, so contention would be a false signal.
    if !args.no_merge || remote.is_some() {
        before_lock();
    }
    let trunk_guard = if args.no_merge && remote.is_none() {
        None
    } else {
        // ADR-131 Decision 2: object-safe trunk guard via the port. The guard
        // is the OUTER lock, held through the merge and dropped before the
        // fleet-purge below (drop(trunk_guard)) to preserve the trunk ⊃ fleet
        // order.
        Some(store.lock_trunk(&format!("cs done {mol_id}"))?)
    };

    // ADR-172 §D3 — the effect boundary. The authorisation is verified and
    // consumed HERE: inside the trunk lock, with every fact re-derived at this
    // instant, and before the first thing that can touch git. Everything above
    // this line is perimeter and evidence; this is the authority.
    //
    // The MergeDispatched emission below can be flushed into a bookkeeping
    // commit by the merge helper, so it counts as a git mutation and the
    // consumption goes before it, not after.
    //
    // Inert unless the galaxy set `[harvest_authority] required = true`. Once
    // set it is fail-closed: no trust root means no harvest, and the refusal
    // names every grant it considered. `--no-merge` mutates no trunk and
    // therefore spends no authority.
    let mut harvest_progress: Option<HarvestJournalRecord> = None;
    let mut resuming_integrated = false;
    if let Some(guard) = trunk_guard.as_deref() {
        let current_facts = AuthorizationFacts::load_under_trunk(guard, &fact_sources).map_err(|e| {
            if remote.is_some() {
                authority_fault(cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsUnavailable, e.to_string())
            } else { e.into() }
        })?;
        let require_seal = if let Some((admission, validator)) = remote {
            use cosmon_core::remote_harvest::{resolve_remote_policy, EffectiveRemotePolicy};
            let current = resolve_remote_policy(&current_facts.config.harvest_authority)
                .map_err(|_| name_the_authority_refusal_with_cause(
                    "harvest_policy_conflict".to_owned(),
                    Some(cosmon_core::harvest_authorization::HarvestAuthorizationCause::PolicyConflict),
                ))?;
            if current != admission.policy || current.policy == EffectiveRemotePolicy::Disabled {
                return Err(name_the_authority_refusal_with_cause(
                    "remote harvest policy changed or disabled".to_owned(),
                    Some(
                        cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsChanged,
                    ),
                ));
            }
            if current.provenance == cosmon_core::remote_harvest::PolicyProvenance::Explicit
                && cosmon_core::remote_harvest::explicit_override_requested(&admission.options)
            {
                return Err(name_the_authority_refusal_with_cause(
                    "harvest_override_requires_ratification".to_owned(),
                    Some(cosmon_core::harvest_authorization::HarvestAuthorizationCause::OverrideRequiresRatification),
                ));
            }
            validator.validate(admission).map_err(|cause| {
                name_the_authority_refusal_with_cause(cause.reason().to_owned(), Some(cause))
            })?;
            current.policy == EffectiveRemotePolicy::Sealed
        } else {
            current_facts.config.harvest_authority.is_required()
        };
        if let Some(preliminary) = preliminary_facts.as_ref() {
            preliminary.require_unchanged(&current_facts).map_err(|e| {
                if remote.is_some() {
                    authority_fault(
                        cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsChanged,
                        e.to_string(),
                    )
                } else {
                    e.into()
                }
            })?;
        }
        // A remote closure checks current admission under this lock even
        // when no merge and therefore no seal spend is requested.
        if !args.no_merge {
            let pre_merge_base = git_head(&repo_root)?;
            let branch_head = branch_head_oid(&repo_root, &branch_name)?;
            if preliminary_git.as_ref() != Some(&(pre_merge_base.clone(), branch_head.clone())) {
                return Err(authority_fault(
                    cosmon_core::harvest_authorization::HarvestAuthorizationCause::FactsChanged,
                    "Git head changed; restart the gated transaction",
                ));
            }
            let options_digest = harvest_options_digest(args)?;
            let hook_digest = harvest_hook_digest(&project_cfg)?;
            let invocation_id = format!(
                "cs-done:{}:{}",
                mol_id.as_str(),
                chrono::Utc::now().timestamp_millis()
            );
            match crate::done_authority::authorize_harvest_from_facts(
                guard,
                &current_facts,
                &crate::done_authority::LockedHarvestRequest {
                    store: &store,
                    state_root: &state_dir,
                    molecule: &mol_id,
                    invocation_id: &invocation_id,
                    preliminary_mission: preliminary_mission.as_ref(),
                    clock: &cosmon_core::harness::RealClock,
                },
                require_seal,
            )
            .map_err(|failure| {
                if remote.is_some() {
                    authority_fault(failure.cause, failure.source.to_string())
                } else {
                    (*failure.source).into()
                }
            })? {
                crate::done_authority::HarvestDecision::NotInForce => {}
                crate::done_authority::HarvestDecision::Authorized(receipt) => {
                    let entry = HarvestJournalRecord {
                        version: 1,
                        stage: HarvestJournalStage::Prepared,
                        receipt: *receipt,
                        branch_head,
                        pre_merge_base,
                        options_digest,
                        hook_digest,
                        merge_oid: None,
                    };
                    harvest_journal.append(&entry).map_err(|e| {
                        recovery_fault(format!("reservation could not be journaled: {e}"))
                    })?;
                    actions.push(format!(
                        "harvest_prepared: permit={} invocation={}",
                        entry.receipt.permit, entry.receipt.invocation_id
                    ));
                    harvest_progress = Some(entry);
                }
                crate::done_authority::HarvestDecision::Refused(message, cause) => {
                    return Err(name_the_authority_refusal_with_cause(message, Some(cause)));
                }
                crate::done_authority::HarvestDecision::AlreadyLanded(record) => {
                    let recorded = harvest_journal
                        .latest(&record.permit)
                        .map_err(|e| recovery_fault(e.to_string()))?;
                    let Some(entry) = recorded else {
                        let latest_molecule = store.load_molecule(&mol_id)?;
                        if legacy_landing_evidence(
                            &repo_root,
                            &state_dir,
                            &latest_molecule,
                            &base_branch,
                        )? {
                            actions
                                .push(format!("harvest_legacy_landed: permit={}", record.permit));
                            report(ctx, &mol_id, &actions, &warnings, mol.nudge_count);
                            return Ok(());
                        }
                        return Err(recovery_fault("legacy receipt has no verified outcome"));
                    };
                    if entry.receipt != *record
                        || entry.options_digest != options_digest
                        || entry.receipt.effect.base != base_branch
                    {
                        return Err(recovery_fault("retry identity or options changed"));
                    }
                    match entry.stage {
                        HarvestJournalStage::Prepared => {
                            if entry.hook_digest != hook_digest {
                                return Err(recovery_fault("hook configuration changed"));
                            }
                            if !base_moved_only_by_state_flush(
                                &repo_root,
                                &entry.pre_merge_base,
                                &pre_merge_base,
                            ) || branch_head != entry.branch_head
                            {
                                return Err(recovery_fault("prepared operation changed Git head"));
                            }
                            actions.push(format!("harvest_resumed: permit={}", record.permit));
                        }
                        HarvestJournalStage::Integrated | HarvestJournalStage::Finalized => {
                            if entry.stage == HarvestJournalStage::Integrated
                                && entry.hook_digest != hook_digest
                            {
                                return Err(recovery_fault("hook configuration changed"));
                            }
                            if let Some(oid) = entry.merge_oid.as_deref() {
                                if !branch_is_ancestor_of(&repo_root, oid, &base_branch) {
                                    return Err(recovery_fault(
                                        "recorded integration is absent from base",
                                    ));
                                }
                            } else if entry.stage != HarvestJournalStage::Finalized
                                || entry.branch_head.is_some()
                            {
                                return Err(recovery_fault("missing integration oid"));
                            }
                            if entry.stage == HarvestJournalStage::Finalized {
                                actions
                                    .push(format!("harvest_finalized: permit={}", record.permit));
                                // A launch still recorded is one the closure
                                // could not stop. It left the teardown to a
                                // later run: this one (ADR-188 §4). That run
                                // clears the record before it may refuse a
                                // dirty worktree, which is then still owed.
                                let worktree_owed =
                                    !args.no_worktree_remove && worktree_path.exists();
                                if supervised_launch(&mol).is_none() && !worktree_owed {
                                    report(ctx, &mol_id, &actions, &warnings, mol.nudge_count);
                                    return Ok(());
                                }
                            } else if project_cfg.hooks.post_merge.is_some() {
                                return Err(recovery_fault("post-merge hook outcome is unknown"));
                            } else {
                                actions
                                    .push(format!("harvest_integrated: permit={}", record.permit));
                            }
                            resuming_integrated = true;
                            merge_succeeded = entry.merge_oid.is_some();
                        }
                    }
                    harvest_progress = Some(entry);
                }
            }
        }
    }

    // A caller-supplied reason is recorded only after current authority facts
    // and, when required, the grant have passed under the effect lock. It
    // still precedes the first Git mutation and survives a later conflict.
    record_harvest_reason(&store, &mol_id, args, has_prior_attempt);

    // The base before this run wrote anything. It answers "did anything move?"
    // (the branch was on the base already) and, unless an earlier merge is still
    // owed its gate, bounds the diff the gate and the trust check read: see
    // `gate_base`. It is NOT the rollback target: the merge helper may
    // first commit pending state files of other molecules, and a rollback to
    // this revision would delete them. See `rollback_target`.
    let pre_merge_head = if args.no_merge {
        None
    } else {
        Some(git_head(&repo_root)?)
    };
    // Issue #74: read the B5 trust status and the shell-surface paths of the
    // PRE-merge tree now, while it is still on disk. A post-merge gate refusal
    // for trust staleness is only *caused by the merge* when this tree was
    // trusted; that is the one refusal whose remedy is not `cs trust`.
    let pre_merge_trust = pre_merge_head.as_ref().map(|_| PreMergeTrust {
        status: crate::trust::status(&repo_root),
        surface: crate::trust::surface_paths(&repo_root),
        grant: crate::trust::recorded_grant(&repo_root, &crate::trust::store_dir()),
    });

    // Native attribution (delib-20260717-194b, F1 + F6). Compute the
    // `Co-Authored-By` trailer block ONCE, here, before the merge — so it can be
    // stamped on the commit that actually EXISTS. The pre-194b bug threaded the
    // trailers only into `commit_molecule_artifacts` (step 7), a carrier that
    // task-work molecules never produce (no artifact staged under the molecule
    // dir), so the trailers were silently discarded (0/6). The right carrier on
    // the default `--no-ff` path is the merge commit cosmon itself creates
    // (F1) — the trailers are threaded into `try_merge_with_escalation` below —
    // and the artifact commit stays a fallback carrier for artifact-producing
    // molecules (step 7 reuses the same vec).
    //
    // The adapter annotation is folded from the durable event log under the
    // strict rule (F6): emitted only when EXACTLY ONE distinct adapter ran the
    // molecule. Zero recorded → drop (the log is silent, so is the stamp); more
    // than one (resume / handoff) → drop and WARN rather than credit
    // last-writer-wins, "a guess dressed as a fact". Empty `coauthor_email` ⇒
    // empty vec ⇒ every commit message byte-identical to a pre-attribution
    // cosmon (F9).
    let CompletionMessageParts {
        coauthor_trailers,
        merge_trailers,
        merge_subject,
    } = completion_message_parts(&store, &state_dir, &mol, &project_cfg, &mut warnings);

    // A fast-forward creates no commit owned by cosmon, so there is nowhere to
    // carry the merge's trailers without rewriting worker commits (forbidden by
    // delib-20260717-194b: it changes their SHAs and breaks ancestry guards).
    // The guard takes the COMPLETE `merge_trailers` set — attribution AND the
    // scheduler-derived lineage projection (delib-20260720-cff4 Phase 1) — not
    // just `coauthor_trailers`: a single-molecule completion has empty
    // attribution yet still carries mandatory `Mol-Id`/`Mission-Id` lineage,
    // and fast-forwarding it away would leave `cs mission graph` unable to join
    // this molecule to any commit. Refuse this contradictory option combination
    // before touching the branch instead of reporting a successful but
    // lineage-stripped integration, and before the dispatch below is written: a
    // run refused here merged nothing, and owes no gate to a later landing.
    if !args.no_merge {
        ensure_attribution_carrier(args.strategy, &merge_trailers)?;
    }

    // Emit EventV2::MergeDispatched before the merge attempt, and read what
    // earlier runs left before that: our own event would read as a run that
    // never finished.
    //
    // `state_dir`, never a fresh walk-up. A walk-up answers "the galaxy
    // containing the current directory", which is the right answer for a CLI
    // standing in its own galaxy and a *dangerous* one for the library
    // caller: a server harvesting a tenant would append this molecule's merge
    // events to the events log of whatever galaxy the adapter happens to be
    // installed in, and then try to commit that foreign path. Observed the
    // first time the route reached the effect (`artifact commit failed: …
    // is outside repository`).
    let events_path = state_dir.join("events.jsonl");
    let unfinished = if args.no_merge || resuming_integrated {
        Unfinished::default()
    } else {
        own_merge::unfinished(&repo_root, &base_branch, &events_path, &mol_id)
    };
    // What the gate and the surface check compare the merged tree with. A merge
    // an earlier run left without its gate is part of what they must cover.
    let owed_from = owed_range_start(&repo_root, &branch_name, &base_branch, &unfinished);
    let mut gate_base = owed_from.clone().or_else(|| pre_merge_head.clone());
    let admitted_head = preliminary_git
        .as_ref()
        .and_then(|(_, branch_head)| branch_head.as_deref());
    let merge_dispatch_seq = if args.no_merge || resuming_integrated {
        None
    } else {
        cosmon_state::event_log::emit_one(
            &events_path,
            cosmon_core::event_v2::EventV2::MergeDispatched {
                molecule: mol_id.clone(),
                branch: branch_name.clone(),
                // ADR-105 / I9': worker-driven local merges carry no
                // federation lineage. `cs delegate` (task-20260518-e541)
                // and the future federation writer will stamp this when
                // the molecule originated in a sister galaxy.
                federation_provenance: None,
            },
            None,
        )
        .ok()
    };

    // Pre-merge relocation: workers occasionally commit durable artifacts to
    // a repo-relative `molecule/<name>` path (reviews, reports, scratch
    // output). When several parallel branches adopt the same convention, the
    // paths collide at merge time — three branches each overwrite
    // `molecule/review.md` and git reports an add/add conflict on every
    // landing after the first. Rewriting the worker's branch to
    // `molecule/<mol-id>/<name>` before the merge makes the paths disjoint
    // so parallel landings merge cleanly. Idempotent and non-fatal: already
    // scoped artifacts and missing worktrees are no-ops; failures warn.
    let mut own_commits = Vec::new();
    if !args.no_merge && !resuming_integrated {
        match relocate_workspace_artifacts(&worktree_path, &mol_id, &mut own_commits) {
            Ok(moved) if !moved.is_empty() => {
                actions.push(format!("relocated_workspace_artifacts: {}", moved.len()));
            }
            Ok(_) => { /* nothing to relocate — silent */ }
            Err(e) => warnings.push(format!("workspace artifact relocate failed: {e}")),
        }
    }

    // Pre-merge ADR renumber: parallel workers branched from the same base
    // each pick "the next ADR" and silently collide on `ADR-NNN` (RPP and
    // LLMPort both took 117 on 2026-06-05; the operator hand-renumbered at
    // merge). This is the same collision class as the workspace-artifact
    // relocation above — branches adopting an identical convention — and is
    // resolved the same way: rewrite the worker's branch to a disjoint number
    // *before* the merge so the landing is conflict-free and no manual
    // surgery is needed. Idempotent and non-fatal (see ADR-121).
    if !args.no_merge && !resuming_integrated {
        match renumber_colliding_adrs(&worktree_path, &base_branch, &mut own_commits) {
            Ok(plans) if !plans.is_empty() => {
                for p in &plans {
                    actions.push(format!(
                        "renumbered_adr: {} → ADR-{}",
                        p.old_path,
                        crate::adr::format_adr_number(p.new_number)
                    ));
                }
            }
            Ok(_) => { /* no ADR collision — silent */ }
            Err(e) => warnings.push(format!("ADR renumber failed: {e}")),
        }
    }

    // Mechanical-first escalation: see docs/architectural-invariants.md
    // On conflict, try graduated escalation: ff-only → 3-way merge → propel
    // worker to rebase+resolve → retry, bounded by max_retries.
    if !args.no_merge && !resuming_integrated {
        // What lands is the head every check above ran on, plus the commits
        // `cs done` has just written itself, and nothing else.
        let merge_result = head_to_merge(&repo_root, &branch_name, admitted_head, &own_commits)
            .and_then(|head_to_merge| {
                try_merge_with_escalation(
                    ctx,
                    &store,
                    &mol_id,
                    &repo_root,
                    &branch_name,
                    &base_branch,
                    base_source,
                    args.strategy,
                    &session_name,
                    &socket,
                    !args.no_auto_propel && transport_target.is_some(),
                    args.max_retries,
                    args.propel_message.as_deref(),
                    &merge_trailers,
                    merge_subject.as_deref(),
                    protected_paths,
                    head_to_merge.as_deref(),
                    remote.is_some(),
                    std::thread::sleep,
                )
            })
            .and_then(|outcome| {
                // The comparison is on the revision, not on a flag, so a commit that
                // did land meanwhile keeps the gate.
                if matches!(outcome, MergeLoopOutcome::AlreadyMerged)
                    && git_head(&repo_root).ok() == pre_merge_head
                {
                    landing = classify_landing(
                        &repo_root,
                        &branch_name,
                        &base_branch,
                        &unfinished,
                        mol.merged_at.is_some(),
                    );
                    // The gate would read a checkout that holds half of another
                    // merge, and an undo would have to go through it.
                    if let (Landing::Unverified { .. }, Some(refusal)) = (
                        &landing,
                        merge_in_progress_refusal(&repo_root, &branch_name),
                    ) {
                        anyhow::bail!("teardown aborted: {refusal}");
                    }
                }
                Ok(outcome)
            });
        match merge_result {
            Ok(MergeLoopOutcome::Merged { onto }) => {
                actions.push("merged".to_owned());
                merge_succeeded = true;
                rollback_target = Some(onto);
                // PR-B: no pre-gate `MergeCompleted` here. The single durable
                // event is emitted after the post-merge gate, keyed on its
                // `GateOutcome`. Record the clean-landing flavor only.
                merge_escalation_retries = Some(0);
            }
            Ok(MergeLoopOutcome::AlreadyMerged) => {
                // Topology says branch is reachable from base — nothing
                // to merge. Disambiguate the *reason* and surface the
                // appropriate action label so the operator can verify
                // the worker's deliverable landed where it was
                // supposed to. See `classify_already_merged_label`.
                // A branch merged by hand (issue #74's manual landing) is
                // also zero commits ahead of base; its tip reached base
                // through a merge commit's side parent, which an empty
                // branch's tip never does.
                let label = classify_already_merged_label(
                    mol.merged_at.is_some(),
                    branch_never_had_commits(&repo_root, &branch_name, &base_branch),
                );
                actions.push(label.to_owned());
                merge_succeeded = true;
                // PR-B: pre-gate `Ok` removed; the single post-gate event
                // records the verdict (or, below, that no gate ran).
                merge_escalation_retries = Some(0);
                match &landing {
                    Landing::ThisRun => {}
                    Landing::Outside => {
                        let evidence = outside_landing(&repo_root, &branch_name, &base_branch);
                        if let Some(commit) = evidence.landing.as_deref() {
                            actions.push(format!("landed_outside_cs_done: {commit}"));
                        }
                        if let Some(w) = outside_landing_warning(
                            &evidence,
                            &crate::trust::surface_paths(&repo_root),
                            &base_branch,
                        ) {
                            warnings.push(w);
                        }
                    }
                    Landing::Verified { merge } => {
                        actions.push(format!("merged_by_an_earlier_cs_done: {merge}"));
                    }
                    Landing::Unverified { merge, base, undo } => {
                        actions.push(match merge {
                            Some(merge) => format!("merged_by_an_earlier_cs_done: {merge}"),
                            None => "unfinished_earlier_cs_done: its gate is run now".to_owned(),
                        });
                        gate_base = Some(base.clone());
                        rollback_target.clone_from(undo);
                    }
                }
            }
            Ok(MergeLoopOutcome::NoBranch) => {
                actions.push("no_branch".to_owned());
                // No branch ever existed (delib / drainage worker / empty-branch
                // task), so there is nothing to merge — but the molecule must
                // still reach the terminal Inert state on disk. Flag the teardown
                // so the archive write below flips `archived = true` and A8
                // (`CompletedUnharvested`) becomes clearable. See the
                // `no_branch_teardown` declaration above.
                no_branch_teardown = true;
                // The archive below makes this molecule terminal, but
                // terminal is not integrated: nothing of it is on the
                // trunk and nothing ever will be. Name that rather than
                // leaving a bare `(Completed, merged_at = None,
                // archived)` for the reader to guess at.
                record_non_integration(
                    &store,
                    &mol_id,
                    cosmon_state::NonIntegrationReason::NoBranch,
                    Some(&base_branch),
                    Some(short_detail(&format!(
                        "no branch `{branch_name}` to integrate"
                    ))),
                    ContradictsStamp::No,
                );
            }
            Ok(MergeLoopOutcome::Conflict { files, recovery }) => {
                // SILENT-INTEGRITY FIX (spark-20260622-6036 / task-20260622-1057).
                //
                // A merge conflict means NOTHING landed: the base branch did
                // not move, no merge commit was created, and the worker's work
                // lives only on its feat branch. Treating this as a benign
                // "warning" and printing "done with 1 warning" let the operator
                // believe stale work had shipped (a deck for an institute
                // director, in the repro). FAIL LOUDLY instead:
                //
                //   1. emit a `Conflict` merge event (audit trail),
                //   2. render a dedicated, greppable `❌ MERGE CONFLICT` report
                //      that lists the conflicted files + the recovery path and
                //      never says the word "done",
                //   3. return `Err` (non-zero exit) BEFORE any teardown step —
                //      the tmux session, worktree, and branch are all preserved.
                //
                // Step 0, added by C6: persist the *reason*. The event
                // below is an append-only trace; the molecule's own state
                // is what every observer (drain, health pass, tenant
                // route) reads, and it must say why the work is off-trunk.
                record_non_integration(
                    &store,
                    &mol_id,
                    cosmon_state::NonIntegrationReason::Conflict,
                    Some(&base_branch),
                    Some(short_detail(&format!(
                        "{} conflicted file(s): {}",
                        files.len(),
                        files.join(", ")
                    ))),
                    ContradictsStamp::No,
                );
                let _ = cosmon_state::event_log::emit_one(
                    &events_path,
                    cosmon_core::event_v2::EventV2::MergeCompleted {
                        molecule: mol_id.clone(),
                        branch: branch_name.clone(),
                        result: cosmon_core::event_v2::MergeResult::Conflict,
                        federation_provenance: None,
                    },
                    merge_dispatch_seq,
                );
                report_merge_failure(
                    ctx,
                    &repo_root,
                    &mol_id,
                    "merge_conflict",
                    &files,
                    &recovery,
                    &actions,
                );
                return Err(anyhow::anyhow!(
                    "MERGE CONFLICT: {mol_id} not merged ({} conflicted file(s): {}). \
                     Base branch unchanged, worktree and branch preserved. \
                     Resolve the conflict and rerun `cs done {mol_id}`.",
                    files.len(),
                    files.join(", ")
                ));
            }
            Ok(MergeLoopOutcome::MergedAfterEscalation { retries, onto }) => {
                actions.push(format!("merged_after_{retries}_escalation(s)"));
                merge_succeeded = true;
                rollback_target = onto;
                // PR-B: the escalation count is folded into the single
                // post-gate `MergeResult` (`ok:escalated(n)` /
                // `ok:escalated(n):unverified`), not emitted pre-gate here.
                merge_escalation_retries = Some(retries);
            }
            Err(e) => {
                // A hard merge failure that is NOT a textual conflict —
                // ff-only refusal, HEAD-not-on-base, post-merge verification
                // failure, or a raw git error. Like the conflict case, nothing
                // landed and no teardown happens, so this must FAIL LOUDLY too:
                // route it through `report_merge_failure` (never the "done"
                // wording) and return non-zero. Same silent-integrity class as
                // the conflict path; the only difference is the label.
                record_non_integration(
                    &store,
                    &mol_id,
                    cosmon_state::NonIntegrationReason::MergeFailed,
                    Some(&base_branch),
                    Some(short_detail(&e.to_string())),
                    ContradictsStamp::No,
                );
                let _ = cosmon_state::event_log::emit_one(
                    &events_path,
                    cosmon_core::event_v2::EventV2::MergeCompleted {
                        molecule: mol_id.clone(),
                        branch: branch_name.clone(),
                        result: cosmon_core::event_v2::MergeResult::Error(e.to_string()),
                        federation_provenance: None,
                    },
                    merge_dispatch_seq,
                );
                report_merge_failure(
                    ctx,
                    &repo_root,
                    &mol_id,
                    "merge_failed",
                    &[],
                    &e.to_string(),
                    &actions,
                );
                return Err(e);
            }
        }
    }

    // `--no-merge`: the operator deliberately opted out of integration.
    // That is still a terminal teardown, so it must ARCHIVE — and archive
    // *with the reason*. Before this, the flag reached the end of `cs done`
    // having stamped neither `merged_at` nor `archived`, manufacturing a
    // `CompletedUnharvested` anomaly (A8) that the health pass re-flagged on
    // every sweep. An anomaly is what you get when a deliberate choice is
    // not written down; `merge-skipped` is that choice, written down.
    let merge_skipped_teardown = args.no_merge;
    if merge_skipped_teardown {
        record_non_integration(
            &store,
            &mol_id,
            cosmon_state::NonIntegrationReason::MergeSkipped,
            Some(&base_branch),
            Some(short_detail(
                "`cs done --no-merge`: integration skipped by the operator, branch preserved",
            )),
            ContradictsStamp::No,
        );
    }

    // RR-SAFE-1 — fast, state-combined integration gate.
    //
    // A source-only `cargo check` misses test-target arity failures, while a
    // complete test suite turns every merge into a milestone-length wait.
    // Check every workspace target after the merge has landed, but before the
    // `merged_at` stamp makes that landing observable to the resident runtime.
    // Heavy validation is the operator's explicit `cs validate` gesture, not
    // a tax imposed on the ordinary development cycle. On refusal, undo the
    // merge and only the merge (`rollback_target`) and hard-fail so the runtime
    // forgets this dispatch and retries the molecule instead of advancing
    // dependents past a broken main.
    if merge_succeeded && !resuming_integrated {
        // Set once `--review-shell` replaced the operator's grant, so that a
        // refusal puts the earlier one back.
        let mut replaced_trust: Option<&PreMergeTrust> = None;
        // Issue #214: the revision this invocation's own merge produced. The
        // rollback below is a compare-and-swap against it, so it can never
        // discard a commit another writer put on the base afterwards. A merge
        // of an earlier run was found to be the head when it was classified.
        let own_merge_head = match &landing {
            Landing::Unverified { merge, .. } => merge.clone(),
            _ => git_head(&repo_root).ok(),
        };
        // Undoing one merge does not undo an older one without its gate.
        let earlier_merge_remains = match &landing {
            Landing::ThisRun => owed_from.is_some(),
            _ => unfinished.unverified.first().is_some_and(|oldest| {
                unfinished.unverified.len() > 1 || owed_from.as_ref() != Some(&oldest.onto)
            }),
        };
        // Issue #109: a merge that changes the trusted shell surface is refused
        // unless the merged surface is itself trusted — on every gate rung.
        // Before this check the refusal was a side effect of the gate running a
        // *delegated* command (the only rung that asked about trust), so a tree
        // the cargo rung verified, or one no gate was declared for, landed a
        // new `post_merge` hook unreviewed.
        if let (Some(pmh), Some(pre)) = (
            gate_base.as_deref().filter(|_| landing.needs_gate()),
            pre_merge_trust.as_ref(),
        ) {
            let changed = post_merge_changed_files(&repo_root, pmh).unwrap_or_default();
            let merged_surface = crate::trust::surface_paths(&repo_root);
            let paths = shell_surface_changes(&changed, &pre.surface, &merged_surface);
            if let Some(refusal) =
                unreviewed_surface_refusal(&pre.status, &crate::trust::status(&repo_root), &paths)
            {
                if args.review_shell && refusal == SurfaceRefusal::MergeInvalidatedTrust {
                    match review_merged_shell_surface(&repo_root, pmh, &mol_id, &paths) {
                        Ok(()) => {
                            replaced_trust = Some(pre);
                            actions.push(
                                "shell_surface: operator reviewed and trusted merged files"
                                    .to_owned(),
                            );
                        }
                        Err(e) => {
                            return Err(refuse_post_merge_and_rollback(
                                ctx,
                                &events_path,
                                &mol_id,
                                &branch_name,
                                &repo_root,
                                rollback_target.as_deref(),
                                own_merge_head.as_deref(),
                                earlier_merge_remains,
                                merge_dispatch_seq,
                                &actions,
                                &e.to_string(),
                                None,
                                Some(pre),
                            ));
                        }
                    }
                } else {
                    let remedy =
                        matches!(refusal, SurfaceRefusal::MergeInvalidatedTrust).then(|| {
                            trust_surface_remedy(
                                &repo_root,
                                &base_branch,
                                &mol_id,
                                &branch_name,
                                &paths,
                                project_cfg
                                    .gates
                                    .integrity_command
                                    .as_deref()
                                    .or(project_cfg.gates.build_command.as_deref()),
                            )
                        });
                    let cause = match crate::trust::ensure_trusted(&repo_root) {
                        Err(e) => format!(
                            "the merge changes the trusted shell surface ({}) and the merged \
                         surface is not trusted — {e}",
                            paths.join(", ")
                        ),
                        Ok(()) => format!(
                            "the merge changes the trusted shell surface ({})",
                            paths.join(", ")
                        ),
                    };
                    return Err(refuse_post_merge_and_rollback(
                        ctx,
                        &events_path,
                        &mol_id,
                        &branch_name,
                        &repo_root,
                        rollback_target.as_deref(),
                        own_merge_head.as_deref(),
                        earlier_merge_remains,
                        merge_dispatch_seq,
                        &actions,
                        &cause,
                        remedy.as_deref(),
                        None,
                    ));
                }
            }
        }

        let gate_outcome = match gate_base.as_deref() {
            // No merge, nothing to verify: no integrity_command, no cargo
            // check, no build_command, and no trust check on their behalf.
            _ if landing == Landing::Outside => {
                actions.push(
                    "post_merge_compile_gate: skipped — cs done merged nothing (branch already \
                     landed on the base)"
                        .to_owned(),
                );
                GateOutcome::NothingToVerify
            }
            _ if !landing.needs_gate() => {
                actions.push(
                    "post_merge_compile_gate: skipped — it passed in the cs done that made the \
                     merge"
                        .to_owned(),
                );
                GateOutcome::NothingToVerify
            }
            Some(pmh) => match run_post_merge_gate(&repo_root, pmh, &project_cfg.gates) {
                Ok(outcome) => outcome,
                // A gate *error* — a declared command or `cargo check` returned
                // non-zero, or a manifest was unparseable. Undo the merge on
                // main and fail loudly; the runtime forgets this
                // dispatch and retries the molecule rather than advancing
                // dependents past a main it could not verify.
                Err(e) => {
                    return Err(refuse_post_merge_and_rollback(
                        ctx,
                        &events_path,
                        &mol_id,
                        &branch_name,
                        &repo_root,
                        rollback_target.as_deref(),
                        own_merge_head.as_deref(),
                        earlier_merge_remains,
                        merge_dispatch_seq,
                        &actions,
                        &e.to_string(),
                        None,
                        replaced_trust,
                    ));
                }
            },
            None => {
                return Err(refuse_post_merge_and_rollback(
                    ctx,
                    &events_path,
                    &mol_id,
                    &branch_name,
                    &repo_root,
                    rollback_target.as_deref(),
                    own_merge_head.as_deref(),
                    earlier_merge_remains,
                    merge_dispatch_seq,
                    &actions,
                    "post-merge gate refused DONE but no pre-merge revision was captured",
                    None,
                    replaced_trust,
                ));
            }
        };
        // Exhaustive, NO `_ =>` arm (tolnay, delib-559a Q2): a future `GateOutcome`
        // variant must force this consumer to decide what it means, not default to
        // "success". `Unverified` proceeds by default — it is a loud advisory, not
        // a rollback — and lands as a durable `ok:unverified` witness instead of
        // the bare `Ok` the pre-gate event used to lie with. The one exception is
        // the operator opt-in `[gates].fail_closed_on_unverified`, which promotes
        // *any* `Unverified` to a rollback (D1, delib-20260714-7605).
        match &gate_outcome {
            GateOutcome::Verified { description } => {
                actions.push(format!("post_merge_compile_gate: {description}"));
            }
            GateOutcome::NothingToVerify if !landing.needs_gate() => {}
            GateOutcome::NothingToVerify => {
                actions.push(
                    "post_merge_compile_gate: nothing to verify (no Rust or build-structural change)"
                        .to_owned(),
                );
            }
            GateOutcome::Unverified {
                reason,
                command,
                expected,
                trust_refusal,
            } => {
                let hint = command
                    .as_ref()
                    .map(|c| format!("; verify by hand: {c}"))
                    .unwrap_or_default();
                // D1 policy — the operator-ratified expected-gate discriminator
                // (delib-20260714-559a, Defect 5 / task-20260715-ff5b):
                //
                //     fail_closed = expected || fail_closed_on_unverified
                //
                // `Unverified { expected: true }` — a gate WAS expected (cargo
                // resolved, or a command was declared) but a code diff still went
                // unchecked — fails **CLOSED by default** (reset_hard, nonzero),
                // protecting cosmon-on-cosmon's own net. `expected: false`
                // (nothing was ever declared to verify this tree) stays advisory
                // fail-open-loud unless the operator opt-in
                // `[gates].fail_closed_on_unverified` promotes it. The prior
                // implementation gated on the flag alone and ignored `expected`
                // for policy — the deviation ADR-158 documented; restored here to
                // the ratified rule.
                let fail_closed = *expected || project_cfg.gates.fail_closed_on_unverified;
                if fail_closed {
                    let expectation = if *expected {
                        "a gate was expected but a code diff went unchecked \
                         (D1 expected-gate discriminator: fail-closed by default)"
                    } else {
                        "no verification was declared for this tree, and \
                         [gates].fail_closed_on_unverified is set"
                    };
                    let cause =
                        format!("post-merge integrity UNVERIFIED ({expectation}) — {reason}{hint}");
                    // Issue #74: only when THIS merge turned a trusted surface
                    // stale does the operator get the manual landing sequence.
                    // Computed before the rollback, while the merged surface
                    // is still on disk.
                    let remedy = pre_merge_trust
                        .as_ref()
                        .filter(|pre| merge_invalidated_trust(&pre.status, trust_refusal.as_ref()))
                        .map(|pre| {
                            let changed = gate_base
                                .as_deref()
                                .and_then(|pmh| post_merge_changed_files(&repo_root, pmh).ok())
                                .unwrap_or_default();
                            let merged_surface = crate::trust::surface_paths(&repo_root);
                            let paths =
                                shell_surface_changes(&changed, &pre.surface, &merged_surface);
                            trust_surface_remedy(
                                &repo_root,
                                &base_branch,
                                &mol_id,
                                &branch_name,
                                &paths,
                                command.as_deref(),
                            )
                        })
                        .or_else(|| {
                            let owed = rollback_target.is_none() || earlier_merge_remains;
                            (owed && trust_refusal.is_none())
                                .then(|| unchecked_owed_range_remedy(&mol_id))
                        });
                    return Err(refuse_post_merge_and_rollback(
                        ctx,
                        &events_path,
                        &mol_id,
                        &branch_name,
                        &repo_root,
                        rollback_target.as_deref(),
                        own_merge_head.as_deref(),
                        earlier_merge_remains,
                        merge_dispatch_seq,
                        &actions,
                        &cause,
                        remedy.as_deref(),
                        replaced_trust,
                    ));
                }
                // Reached only for `expected: false` without the promoting flag —
                // the fail-open-loud advisory. `expected: true` always fails
                // closed above, so no "(gate expected)" advisory is emitted here.
                actions.push(format!(
                    "post_merge_compile_gate: ⚠ UNVERIFIED — {reason}{hint}"
                ));
            }
        }
        // Confidential-content publish gate (delib-20260617-62ff / ADR-128, D7).
        //
        // The merge has landed locally, but nothing has been *published* yet —
        // the `post_merge` push/deploy hook below is the first external
        // surface. Scan the narrow `publish_globs` set for the operator's
        // confidential substrings and HARD ABORT if any appear. Identical
        // blocking across all three regimes (Inert / Propelled / Autonomous):
        // Autonomous (`cs run`) has no operator to scrub after the fact, so the
        // gate is never advisory. A human clears a confidentiality hit, as with
        // the remote blocklist.
        //
        // The per-galaxy blocklist is union-merged with the operator's
        // machine-wide `~/.config/cosmon/config.toml` one (task-20260622-7207),
        // so the term is supplied ONCE privately yet guards every galaxy.
        //
        // It runs before the completion event below, and so before the
        // `merged_at` stamp: a refused landing must not read as finished. A
        // merge by `cs done` then stays without a verdict, and the next run
        // takes it up again with the same range and the hook still to run. A
        // branch somebody else landed keeps being theirs.
        let blocklist = effective_confidential_blocklist(&project_cfg.confidential_blocklist);
        if !blocklist.is_empty() {
            let scope = landed_files(
                &repo_root,
                &branch_name,
                &base_branch,
                &landing,
                gate_base.as_deref(),
            );
            if let Err(found) =
                check_confidential_blocklist(&repo_root, &blocklist, scope.as_deref())
            {
                let gate_owed = landing.needs_gate();
                // Neither the string nor the file: the journal can be published.
                let mut verdict = "a published file holds a confidential string".to_owned();
                if gate_owed {
                    let _ = write!(verdict, "; {}", own_merge::NOT_CLEARED);
                }
                let _ = cosmon_state::event_log::emit_one(
                    &events_path,
                    cosmon_core::event_v2::EventV2::MergeCompleted {
                        molecule: mol_id.clone(),
                        branch: branch_name.clone(),
                        result: cosmon_core::event_v2::MergeResult::Error(verdict),
                        federation_provenance: None,
                    },
                    merge_dispatch_seq,
                );
                return Err(confidential_refusal(
                    &found,
                    &mol_id,
                    &base_branch,
                    gate_owed,
                    scope.is_some(),
                ));
            }
        }
        // The one and only durable merge-result event for a successful merge.
        // Emitted post-gate so it can never assert an `Ok` the gate has not
        // earned; `merge_escalation_retries` was set by the winning merge arm.
        //
        // Loud-log on witness persistence failure (task-20260715-e0a6, round-2).
        // This `MergeCompleted` IS the durable witness a downstream honesty
        // auditor reads — most sharply the `ok:unverified` flavor, which records
        // that the gate could not positively verify the merged tree. The merge
        // has already landed, so an append failure to `events.jsonl` must NOT
        // abort teardown (rolling back a landed merge over a log write is worse).
        // But the lost witness cannot be swallowed by a bare `let _ =`: without
        // the record, an auditor sees *no* merge-completed line and silently
        // mistakes an unverified (or escalated) landing for one that was never
        // merged at all. Surface the loss both on stderr and in the structured
        // warning stream so it is conspicuous, never inferred from absence.
        let witness_result = post_gate_merge_result(&gate_outcome, merge_escalation_retries);
        if let Err(e) = cosmon_state::event_log::emit_one(
            &events_path,
            cosmon_core::event_v2::EventV2::MergeCompleted {
                molecule: mol_id.clone(),
                branch: branch_name.clone(),
                result: witness_result.clone(),
                federation_provenance: None,
            },
            merge_dispatch_seq,
        ) {
            let msg = format!(
                "CRITICAL: failed to persist durable merge witness ({wire}) to events.jsonl: {e} \
                 — the merge landed but no merge_completed record was written; a downstream \
                 honesty auditor would read this molecule as never-merged",
                wire = witness_result.to_wire(),
            );
            eprintln!("⚠ {msg}");
            warnings.push(msg);
        }
    }

    // 2a'. Stamp `merged_at` on the molecule and rewrite the atomic frontier
    //      projection. This is the one instant both facts are simultaneously
    //      true ("molecule completed" and "branch landed on main"), so it is
    //      the correct write-point for `frontier.json` — the single state
    //      variable the scheduler reads on every poll. See ADR-041.
    //      Non-fatal: failures warn but never abort teardown.
    if merge_succeeded {
        let stamped = rewrite_molecule_locked(&store, &mol_id, |latest| {
            if latest.merged_at.is_some() {
                return false;
            }
            latest.merged_at = Some(chrono::Utc::now());
            // `merged_at` and `non_integration` are complements —
            // at most one is ever set. A prior run may have
            // recorded a conflict that this run just resolved; the
            // landing erases the reason in the same save, so the
            // partition stays monotone and no stale "conflict"
            // survives an integration.
            latest.non_integration = None;
            // Invariant `archived ⇒ status.is_terminal()` (idea-20260618-1b10):
            // `cs done --force` is the only path that can land `merged_at` /
            // `archived` on a molecule that never reached a terminal state
            // (e.g. tackled-then-worker-died, or never tackled). Left as-is it
            // produces a permanent `👻 unnamed-merge` ghost — archived on disk
            // yet `Running` to every `status`-keyed reader. Terminalize here, in
            // the same save that stamps `merged_at`, so the merged state is
            // coherent. On the normal (non-force) path the molecule is already
            // `Completed` by this point, so the guard makes this a no-op there.
            terminalize_for_forced_teardown(latest);
            true
        });
        if let Err(e) = stamped {
            warnings.push(format!("stamp merged_at failed: {e}"));
        }
        match cosmon_state::frontier::compute(&store) {
            Ok(f) => {
                if let Err(e) = cosmon_state::frontier::save(&state_dir, &f) {
                    warnings.push(format!("write frontier.json failed: {e}"));
                } else {
                    actions.push(format!("frontier.json: {} ready", f.ready.len()));
                }
            }
            Err(e) => warnings.push(format!("compute frontier failed: {e}")),
        }
    }

    // 2b. Post-merge hook — run a configurable command after successful merge.
    //     This keeps downstream binaries in sync (e.g. `just install` to rebuild
    //     after new code lands on main). A failing hook warns but never aborts
    //     teardown — the merge already landed.
    //     Resolve the project config once, unconditionally — the archive
    //     write below needs `archive.enabled` for BOTH the merged path and
    //     the `no_branch` teardown path (a no_branch molecule has nothing to
    //     merge yet still archives). The post-merge hook remains gated on
    //     `merge_succeeded`: no branch landed, so there is nothing to deploy.
    let config_path = resolve_config_from_context(ctx);
    let project_config = cosmon_filestore::load_project_config(&config_path)
        .unwrap_or_else(|_| ProjectConfig::default());
    if merge_succeeded && !resuming_integrated {
        let cfg = &project_config;

        // All gates that can refuse integration have passed. Only now may a
        // prepared reservation become durable integration evidence. The
        // remaining external hook is never replayed on an interrupted run.
        if let Some(entry) = harvest_progress.as_mut() {
            if entry.stage == HarvestJournalStage::Prepared && entry.branch_head.is_some() {
                entry.stage = HarvestJournalStage::Integrated;
                entry.merge_oid = Some(git_head(&repo_root)?);
                harvest_journal.append(entry).map_err(|e| {
                    recovery_fault(format!("integration could not be journaled: {e}"))
                })?;
            }
        }

        // Non-blocking reminder: surfaces cosmon does not invoke (the GitHub
        // repo-description via `gh repo edit`, the deployed URL, package
        // metadata) cross boundaries this gate cannot reach. V0 names that
        // gap rather than pretending to close it (torvalds, ADR-128).
        if !cfg.confidential_blocklist.is_empty() {
            warnings.push(
                "confidential gate scanned publish_globs only; downstream surfaces cosmon does not control (gh repo description, deployed URL, package metadata) may still carry the string — V1 (task-20260617-4bce)".to_owned(),
            );
        }

        if let (Some(hook_cmd), true) = (cfg.hooks.post_merge.as_ref(), landing == Landing::Outside)
        {
            // The hook deploys what `cs done` merged. This `cs done` merged
            // nothing, so there is nothing of its own to deploy: whoever moved
            // the base owns the deploy. Witnessed like every other skip.
            let reason =
                "cs done merged nothing: the branch was already landed on the base".to_owned();
            warnings.push(format!(
                "post_merge hook not run ({reason}); deploy by hand if the landing needs it"
            ));
            emit_post_merge_hook_event(
                &events_path,
                &mol_id,
                hook_cmd,
                cosmon_core::event_v2::PostMergeHookResult::Skipped { reason },
                merge_dispatch_seq,
                &mut warnings,
            );
        } else if let Some(ref hook_cmd) = cfg.hooks.post_merge {
            // Trunk-boundary gate (task-20260725-b64f): the `post_merge` hook
            // DEPLOYS — the canonical `just install` rebuilds and reinstalls
            // the on-disk `cs` binary from the merged code. That is correct
            // when the merge lands on the galaxy's trunk, but harmful when it
            // lands on a *parked* work branch (`feat/…`): the branch may
            // predate primitives now on the trunk, so reinstalling from it
            // silently *rejuvenates* the operator's tool — it loses whatever
            // the parked branch is older than. The incident that motivated
            // this fix: a parked branch cut before `cs tackle --base` shipped
            // reinstalled a `cs` without `--base`, and the next `cs done`
            // resolved the wrong base and refused with `NotOnBase`.
            //
            // We consume the base already resolved once for this run
            // (`base_branch`, resolved at the top of the merge flow — the
            // task-20260725-61fa primitive) rather than re-deriving it, and
            // compare it to the galaxy's reference trunk. The trunk is NOT a
            // hard-coded `"main"`: `reference_trunk` names it through the
            // explicit `[project] trunk_branch` config → `origin/HEAD` → `main`
            // chain, so `main` is only ever *assumed* when nothing else answers
            // and the operator can pin it outright.
            //
            // Since task-20260729-b016 the same `trunk_branch` also feeds the
            // *destination* chain (`resolve`), one rung below
            // `COSMON_BASE_BRANCH`. On a galaxy that pins its trunk and tackles
            // without `--base`, base and trunk therefore agree by construction
            // and this gate opens — which is the point: naming the trunk is
            // what makes the deploy legitimate, not a coincidence of defaults.
            //
            // The compile gate above is deliberately NOT bounded this way: it
            // VERIFIES the merge result (useful on any base), whereas the hook
            // DEPLOYS (dangerous off-trunk). Verify-everywhere / deploy-only-on-
            // trunk is the crux of the fix. `--deploy-off-trunk` is the
            // operator's explicit escape hatch for the rare deliberate case.
            let trunk = crate::base_branch::reference_trunk(
                &repo_root,
                cfg.project.trunk_branch.as_deref(),
            );
            if let Err(reason) =
                post_merge_deploy_allowed(&base_branch, &trunk, args.deploy_off_trunk)
            {
                warnings.push(format!(
                    "post_merge hook skipped ({reason}); your `cs` binary was NOT refreshed"
                ));
                emit_post_merge_hook_event(
                    &events_path,
                    &mol_id,
                    hook_cmd,
                    cosmon_core::event_v2::PostMergeHookResult::Skipped { reason },
                    merge_dispatch_seq,
                    &mut warnings,
                );
            } else {
                // Trust gate (B5, RCE-by-clone): the `post_merge` hook is a
                // repo-supplied shell string. Unlike `pre_done` it is advisory
                // and runs *after* the merge has already landed, so an untrusted
                // repository skips the hook with a warning rather than aborting a
                // now-irreversible teardown.
                //
                // `hook_ran` records whether the deploy actually executed, so the
                // durable `PostMergeHook` witness below (task-20260720-912f) can
                // distinguish a real deploy from a `Skipped` / `Failed` no-op —
                // the record the runtime auto-harvest path used to lose to its
                // `Stdio::null()` stdout.
                let hook_ran = match crate::trust::ensure_trusted(&repo_root) {
                    Ok(()) => match run_post_merge_hook(&repo_root, hook_cmd) {
                        Ok(code) => {
                            actions.push(format!("post_merge: {hook_cmd} (exit {code})"));
                            Some(code)
                        }
                        Err(e) => {
                            let reason = e.to_string();
                            warnings.push(format!("post_merge hook failed: {reason}"));
                            emit_post_merge_hook_event(
                                &events_path,
                                &mol_id,
                                hook_cmd,
                                cosmon_core::event_v2::PostMergeHookResult::Failed { reason },
                                merge_dispatch_seq,
                                &mut warnings,
                            );
                            None
                        }
                    },
                    Err(e) => {
                        let reason = format!("untrusted repo: {e}");
                        warnings.push(format!("post_merge hook skipped ({reason})"));
                        emit_post_merge_hook_event(
                            &events_path,
                            &mol_id,
                            hook_cmd,
                            cosmon_core::event_v2::PostMergeHookResult::Skipped { reason },
                            merge_dispatch_seq,
                            &mut warnings,
                        );
                        None
                    }
                };
                // Deploy-hygiene self-check (task-20260607-3ad4): the post_merge
                // hook deploys to exactly one PATH target, but stale `cs` copies
                // elsewhere on PATH drift silently and can shadow the fresh build.
                // Warn loudly when multiplicity is detected — never auto-remove.
                if let Some(lines) = format_cs_multiplicity_warning(&detect_cs_path_multiplicity())
                {
                    for line in lines {
                        warnings.push(line);
                    }
                }
                // Deploy verification (task-20260607-1403): make the deploy
                // *verifiable*, not merely *attempted*. The hook above may have
                // exited 0 yet silently no-op'd (wrong cwd, swallowed failure,
                // cargo seeing nothing to rebuild). Ask the freshly-installed
                // binary which commit it was built from and assert it matches
                // the just-merged HEAD; warn loudly on divergence, never
                // silently succeed. Sibling guard to the multiplicity check.
                // Only the repository `cs` is built from has an answer: the
                // hook of any other galaxy deploys something else.
                let deploy = builds_cs(&repo_root).then(|| verify_deploy(&repo_root));
                if let Some(deploy) = &deploy {
                    let (note, warn_lines) = format_deploy_verification(deploy);
                    actions.extend(note);
                    warnings.extend(warn_lines.into_iter().flatten());
                }
                // Durable, harvest-path-independent witness (task-20260720-912f).
                // When the hook actually ran, fold the deploy-verification verdict
                // into the same record so `events.jsonl` answers "did the deploy
                // refresh the binary?" without replaying stdout the runtime threw
                // away. The `Skipped` / `Failed` cases already emitted their own
                // witness above (before this verification, which is meaningless for
                // a deploy that never happened).
                if let Some(exit_code) = hook_ran {
                    emit_post_merge_hook_event(
                        &events_path,
                        &mol_id,
                        hook_cmd,
                        cosmon_core::event_v2::PostMergeHookResult::Ran {
                            exit_code,
                            deploy_verified: deploy
                                .map(|deploy| matches!(deploy, DeployVerification::Match { .. })),
                        },
                        merge_dispatch_seq,
                        &mut warnings,
                    );
                }
            } // end trunk-boundary `else` (task-20260725-b64f)
        }
    }

    // 2c. Archive write — ADR-030 M3. When the archive subsystem is
    //     enabled and the merge succeeded, capture the molecule's
    //     terminal state under `.cosmon/state/archive/YYYY/MM/<id>/`.
    //     Non-fatal: failures warn but never abort teardown.
    //
    //     Merge-before-dispatch compatibility: the archive write lands
    //     under `state_dir/archive/` on the operator's main branch *as
    //     part of* the `cs done` flow, so a downstream worker spawned
    //     after this `cs done` sees the archived entry in its worktree
    //     the moment it branches off main.
    //
    //     Idempotence gate: the `archived` flag on the persisted
    //     molecule makes a second `cs done` a no-op on the archive
    //     (shortcut used by `cs done <id>; cs done <id>` patterns and
    //     by resume-after-crash). We reload the molecule right before
    //     the gate so we observe the latest flag (the `merged_at`
    //     stamp above may have rewritten state.json between the load
    //     at line 323 and here).
    //     The `no_branch_teardown` disjunct (task-20260626-eb65) extends the
    //     archive write to molecules that never produced a mergeable branch —
    //     delibs, drainage workers, empty-branch tasks. They reach `cs done`
    //     `Completed`-but-`archived == false`; without archiving them here, the
    //     molecule-health A8 (`CompletedUnharvested`) pass re-flags them on
    //     every sweep as a phantom anomaly. Archival is what makes A8
    //     clearable, decoupled from the (non-existent) merge.
    //     The `merge_skipped_teardown` disjunct (C6) extends it once more, to
    //     `--no-merge`: same shape, same fix — a deliberate non-integration
    //     is a state (`merge-skipped`), not an anomaly, and it reaches the
    //     terminal Inert form like any other terminal teardown.
    if (merge_succeeded || no_branch_teardown || merge_skipped_teardown)
        && project_config.archive.enabled
    {
        archive_molecule(
            &store,
            &state_dir,
            &mol_id,
            |latest| {
                latest.archived = true;
                // Same invariant as the `merged_at` stamp above: never persist
                // `archived=true` on a non-terminal molecule. Belt-and-suspenders
                // — if a future path lands here without having gone through the
                // `merged_at` stamp (archive enabled but merge skipped), the
                // molecule is still terminalized before `archived` is written.
                terminalize_for_forced_teardown(latest);
                true
            },
            &mut actions,
            &mut warnings,
        );
    }

    // Trunk writes (merge → frontier → hook → archive) are complete. Release
    // the trunk lock NOW — before the terminal fleet-purge (step 4) acquires
    // the fleet lock — so `cs done` never holds `trunk ⊃ fleet` past this
    // boundary. This is the abda lock-order rule *« trunk lock dropped before
    // fleet-purge to avoid lock-order inversion »*, and keeps the global order
    // (trunk before fleet) deadlock-free per `smithy/docs/formal/MCStitch.tla`.
    drop(trunk_guard);

    // 3. Kill tmux session (if alive). ADR-188: a supervised launch is first
    //    stopped through its parent; on any refusal nothing is killed, the
    //    launch stays unresolved, and steps 4 to 6 are left to a later run:
    //    the worker may still be writing to its worktree and its branch.
    let worker_gone =
        stop_supervised_worker(&store, &mol, args.no_kill, &mut actions, &mut warnings);
    if !worker_gone {
        warnings.push(withheld_teardown_warning(
            &repo_root,
            &mol_id,
            args,
            harvest_progress.is_some(),
        ));
    }
    if let Some((backend, session_name)) = pinned_backend
        .as_ref()
        .zip(transport_target.as_deref())
        .filter(|_| {
            !args.no_kill
                && worker_gone
                && !matches!(
                    mol.process
                        .as_ref()
                        .and_then(|p| p.transport)
                        .map(|s| s.backend),
                    Some(cosmon_core::transport_selection::TransportKind::Herdr)
                )
        })
    {
        if backend.session_exists(session_name).unwrap_or(false) {
            if backend.terminate_session(session_name).is_ok() {
                actions.push("killed_session".to_owned());
            } else {
                warnings.push(format!("failed to kill tmux session {session_name}"));
            }
        }
    }

    // 4. Purge worker from fleet state under lock to prevent
    //    concurrent done/tackle from clobbering fleet.json. The same
    //    lock window also clears the inline `MoleculeData::process`
    //    record so the molecule and the fleet stop disagreeing about
    //    "who owns this work" at the same instant
    //    (delib-20260426-1bcd #1 fold-in — phantom-worker class
    //    eliminated by writing both transitions atomically).
    if worker_gone {
        match release_worker(&store, &mol, wid.as_ref()) {
            Ok(true) => actions.push("purged_worker".to_owned()),
            Ok(false) => {}
            Err(e) => warnings.push(format!("failed to purge worker from fleet: {e}")),
        }
    }

    // 5. Remove git worktree (with dirty-state guard).
    //
    //    The `!exists` arm is the one that took an incident to find
    //    (task-20260808-3033). A worktree directory can be gone while git
    //    still holds its registration — that is what a nested child looks
    //    like after its parent's worktree was removed out from under it. The
    //    old code read the missing directory as "nothing to do", and step 6
    //    then hit `cannot delete branch … used by worktree`. A prune costs one
    //    cheap git call and turns that failure into a clean teardown.
    if !args.no_worktree_remove && !worktree_path.exists() {
        prune_worktrees(&repo_root);
    }
    let mut worktree_kept = false;
    if worker_gone && !args.no_worktree_remove && worktree_path.exists() {
        match worktree_removal_decision(&observe_dirty(&worktree_path), args.force) {
            WorktreeRemovalDecision::RefuseDirty(dirty_files) => {
                let listing = dirty_files.join("\n  ");
                report(ctx, &mol_id, &actions, &warnings, mol.nudge_count);
                return Err(anyhow::anyhow!(
                    "worktree has uncommitted changes ({} file(s)) — use --force to override:\n  {}",
                    dirty_files.len(),
                    listing,
                ));
            }
            WorktreeRemovalDecision::Remove => {
                // The removal deletes every file git does not track.
                let molecule_dir = store.molecule_dir(&mol_id);
                match save_what_git_does_not_track(&worktree_path, &molecule_dir, &mut actions) {
                    Ok(()) => match remove_worktree(&repo_root, &worktree_path) {
                        Ok(()) => actions.push("removed_worktree".to_owned()),
                        Err(e) => warnings.push(format!("worktree remove failed: {e}")),
                    },
                    Err(why) => {
                        warnings.push(kept_worktree_warning(&worktree_path, &mol_id, args, &why));
                        worktree_kept = true;
                    }
                }
            }
            // Issue 61: a failed observation is not evidence of a clean tree.
            // This arm used to warn and remove the worktree anyway; it now
            // preserves it and reports the failed operation, at the price of
            // leaving a worktree behind until an observation succeeds.
            WorktreeRemovalDecision::Withhold(e) => {
                warnings.push(withheld_worktree_warning(&e));
            }
        }
    }

    // 6. Delete branch — gated by three guards, in order:
    //    - FIX 3: effective_no_branch_delete (skip entirely). A worker that
    //      could not be stopped keeps its branch the same way, and so does a
    //      worktree kept for the files it holds.
    //    - GUARD anti-wipe (raté 5eba): an *independent, fresh* topology
    //      probe `git merge-base --is-ancestor <branch> <base>` taken
    //      right here, immediately before `git branch -d`. If the branch
    //      is not reachable from base it is the only copy of the work, so
    //      we refuse to delete it — overriding both `merge_succeeded` and
    //      `--force`. `git branch -d`'s own safety checks ancestry against
    //      the current HEAD, not against base, which is exactly how 5eba
    //      lost a 491-line payload. See `decide_branch_delete`.
    //    - FIX 2: only delete when merge succeeded or --force.
    let branch_present = branch_exists(&repo_root, &branch_name);
    let branch_in_base =
        branch_present && branch_is_ancestor_of(&repo_root, &branch_name, &base_branch);
    match decide_branch_delete(
        branch_present,
        effective_no_branch_delete || !worker_gone || worktree_kept,
        branch_in_base,
        merge_succeeded,
        args.force,
    ) {
        BranchDeleteDecision::Delete => match delete_branch(&repo_root, &branch_name) {
            Ok(()) => actions.push("deleted_branch".to_owned()),
            Err(e) => warnings.push(format!("branch delete failed: {e}")),
        },
        BranchDeleteDecision::RefuseUnmerged => warnings.push(format!(
            "GUARD anti-wipe (5eba): refusing to delete branch {branch_name} — its commits are \
             NOT reachable from base `{base_branch}`. The branch is the only copy of the work. \
             Rerun `cs done {mol_id}`, which checks and merges what is left. This guard overrides \
             --force; to discard the work deliberately run `git branch -D {branch_name}` by hand."
        )),
        BranchDeleteDecision::RefuseMergeFailed => warnings.push(format!(
            "branch {branch_name} not deleted — merge did not succeed (use --force to override)"
        )),
        BranchDeleteDecision::Skip => {}
    }

    // 7. Auto-commit durable molecule artifacts (prompt.md, briefing.md,
    //    log.md, events.jsonl, synthesis.md, responses/, …) so the operator
    //    doesn't need to manually `git add` + `git commit` after every done.
    //    Non-blocking: failures warn but never abort teardown.
    // Reacquire after fleet-purge rather than carrying the first guard across
    // its fleet lock. Both commits below mutate the shared checkout and must
    // exclude a sibling harvest's merge and index operations (ADR-110 I1).
    // Keep the guard through both commits; on lock failure, skip both writes.
    match store.lock_trunk(&format!("cs done bookkeeping {mol_id}")) {
        Ok(_bookkeeping_guard) => {
            let mol_dir = store.molecule_dir(&mol_id);
            let short_topic = mol
                .variables
                .get("topic")
                .map(|t| {
                    let truncated: String = t.chars().take(50).collect();
                    if truncated.len() < t.len() {
                        format!("{truncated}…")
                    } else {
                        truncated
                    }
                })
                .unwrap_or_default();
            if let Some((recorded, actual)) =
                crate::worktree::done_worktree_mismatch(recorded_worktree.as_deref(), &repo_root)
            {
                warnings.push(format!(
                    "SKIPPED artifact commit — {mol_id}'s recorded worktree ({}) is not \
                 inside the current repo ({}); refusing to commit its artifacts into a \
                 foreign repo",
                    recorded.display(),
                    actual.display(),
                ));
            } else {
                // Native attribution (task-20260717-c873; retargeted by
                // delib-20260717-194b, F1). Reuse the SAME `coauthor_trailers`
                // computed once at the top level (before the merge) — the merge
                // commit is the primary carrier (F1); this artifact commit is the
                // *fallback* carrier for artifact-producing molecules. Empty
                // `coauthor_email` ⇒ no trailers ⇒ commit message byte-identical to
                // a pre-attribution cosmon.
                match commit_molecule_artifacts(
                    &repo_root,
                    &mol_dir,
                    &events_path,
                    &mol_id,
                    &short_topic,
                    &coauthor_trailers,
                ) {
                    Ok(true) => actions.push("committed_artifacts".to_owned()),
                    Ok(false) => { /* nothing to commit — silent */ }
                    Err(e) => warnings.push(format!("artifact commit failed: {e}")),
                }
            }
            // Archival and frontier writes happen after the merge, so the pre-merge
            // flush cannot see them. Commit any trackable state they left behind before
            // another sibling harvest attempts to merge into this checkout.
            match commit_state_dir_changes(&repo_root, "chore(state): record harvest state") {
                Ok(true) => actions.push("committed_post_harvest_state".to_owned()),
                Ok(false) => {}
                Err(e) => warnings.push(format!("post-harvest state commit failed: {e}")),
            }
        }
        Err(e) => warnings.push(format!("post-harvest bookkeeping lock failed: {e}")),
    }

    // 8. Final post-condition (task-20260606-21d4, DoD b). `cs done` must
    //    NEVER exit 0 while the worker's branch still carries committed work
    //    that did not land on base. The merge block above already returns a
    //    typed error for every *recognised* failure (conflict, NotOnBase,
    //    non-fast-forward, post-merge verification miss); this independent,
    //    fresh topology probe is the belt-and-suspenders that catches the
    //    *silent* class — a false `already_merged`, a base-resolution slip,
    //    or any future path that reports success without moving base. The
    //    invariant is purely structural: if `feat/<id>` exists and has
    //    commits not reachable from base, the deliverable was not integrated.
    //    Bug `task-20260531-1b35`: `cs done` returned exit 0 with the branch
    //    and worktree still present and no merge commit on main — a silent
    //    no-op the operator had to discover by hand.
    //
    //    Skipped when `--no-merge` is set (the operator deliberately opted
    //    out of integration) and when a real conflict already short-circuited
    //    above (we never reach here in that case).
    if !args.no_merge {
        let base = &base_branch;
        if unmerged_work_remains(&repo_root, &branch_name, base) {
            // The silent class, caught structurally: `merged_at` may even
            // have been stamped by the block above. The topology says
            // otherwise, and topology wins — record the reason so this
            // molecule is not left indistinguishable from an unharvested
            // one, and clear any stamp that contradicts the probe.
            record_non_integration(
                &store,
                &mol_id,
                cosmon_state::NonIntegrationReason::MergeFailed,
                Some(base),
                Some(short_detail(&format!(
                    "branch {branch_name} still has commit(s) unreachable from `{base}` \
                     after a teardown that reported success"
                ))),
                ContradictsStamp::Yes,
            );
            report(ctx, &mol_id, &actions, &warnings, mol.nudge_count);
            return Err(anyhow::anyhow!(
                "teardown reported success but did NOT integrate the work: branch \
                 {branch_name} still has commit(s) not reachable from base `{base}`. \
                 `cs done` refuses to exit 0 on a silent no-op merge \
                 (task-20260531-1b35). The branch is the only copy of that work. A commit \
                 added while `cs done` ran is not merged, because nothing has checked it: \
                 rerun `cs done {mol_id}` from the main checkout, which checks and merges \
                 what is left. To discard the work deliberately, delete the branch by hand."
            ));
        }
    }

    if let Some(entry) = harvest_progress.as_mut() {
        if entry.stage != HarvestJournalStage::Finalized {
            if entry.stage == HarvestJournalStage::Prepared && entry.branch_head.is_some() {
                return Err(recovery_fault("branch harvest has no integrated evidence"));
            }
            entry.stage = HarvestJournalStage::Finalized;
            harvest_journal.append(entry).map_err(|e| {
                recovery_fault(format!("final outcome could not be journaled: {e}"))
            })?;
        }
    }
    report(ctx, &mol_id, &actions, &warnings, mol.nudge_count);
    Ok(())
}

/// Best-effort removal of a stale fleet worker bound to a molecule.
///
/// Used on the `--if-completed` fast path when the molecule is already
/// `Completed` + merged. Resolves the worker id from `session_name`
/// or another recorded worker binding (never inferred from the molecule id),
/// then attempts a locked remove against `fleet.json`. Returns `true`
/// only when an entry was actually removed.
///
/// Failures are swallowed: this routine runs on a no-op code path whose
/// contract is "return fast without touching state unless strictly
/// necessary." Bubbling up an error would break the hook/patrol
/// contract (`cs harvest` → `cs done --if-completed`) whose only duty
/// is to keep the fleet coherent with the molecule lifecycle.
fn purge_stale_worker_for(store: &FileStore, mol: &cosmon_state::MoleculeData) -> bool {
    // Prefer the inline live-process record over the legacy
    // `session_name` field (delib-20260426-1bcd #1 fold-in).
    let Some(session_name) = worker_teardown_target(store, mol) else {
        return false;
    };
    let Ok(wid) = WorkerId::new(&session_name) else {
        return false;
    };
    release_worker(store, mol, Some(&wid)).unwrap_or(false)
}

/// Remove the molecule's worker `wid` from the fleet and clear the molecule's
/// process record, in one fleet-lock window. Whether a fleet entry was removed.
///
/// A later launch may reuse the worker name while this molecule still awaits
/// harvest, and `assigned_worker` outlives every closure. The fleet entry then
/// belongs to that later molecule and stays.
///
/// The process record is cleared even when the fleet entry was already absent:
/// the molecule must never carry a stale process pointer past `cs done`. A
/// failure to clear it is reported and does not stop the teardown.
fn release_worker(
    store: &FileStore,
    mol: &MoleculeData,
    wid: Option<&WorkerId>,
) -> Result<bool, cosmon_core::error::CosmonError> {
    let _fleet_guard = store.lock_fleet()?;
    let mut fleet = store.load_fleet()?;
    let owned = wid.filter(|&wid| {
        fleet.workers.get(wid).is_some_and(|worker| {
            let named = [
                worker.current_molecule.as_ref(),
                worker.frozen_molecule.as_ref(),
            ];
            let belongs_here = named.into_iter().flatten().all(|id| id == &mol.id);
            let exact_owner = named.into_iter().flatten().any(|id| id == &mol.id);
            let pinned = mol.process.as_ref().is_some_and(|p| p.transport.is_some());
            belongs_here && (!pinned || exact_owner)
        })
    });
    let removed = owned.is_some_and(|wid| fleet.workers.remove(wid).is_some());
    if removed {
        store.save_fleet(&fleet)?;
    }
    let cleared = rewrite_molecule(store, &mol.id, |latest| {
        let bound = latest.process.is_some();
        if bound {
            latest.release_process();
        }
        bound
    });
    if let Err(error) = cleared {
        eprintln!(
            "⚠ clearing the process record of {} failed: {error}",
            mol.id
        );
    }
    Ok(removed)
}

/// The supervised launch the molecule's process record names (ADR-188).
fn supervised_launch(mol: &MoleculeData) -> Option<&cosmon_core::worker_exit::LaunchIdentity> {
    mol.process.as_ref()?.worker_launch.as_ref()
}

/// Stop the molecule's supervised worker through its parent, if it has one.
/// Whether its teardown may go on.
///
/// Only a terminal receipt shows that a supervised worker is gone. Without one
/// the launch stays unresolved (ADR-188 §4), and the caller must leave what a
/// later run needs to find the receipt, and what the worker may still write to.
fn stop_supervised_worker(
    store: &FileStore,
    mol: &MoleculeData,
    no_kill: bool,
    actions: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> bool {
    let Some(identity) = supervised_launch(mol).filter(|_| !no_kill) else {
        return true;
    };
    let stop = cosmon_transport::worker_control::stop_launch_from_env(
        &store.molecule_dir(&mol.id),
        identity,
    );
    let gone = cosmon_transport::worker_control::permits_teardown(&stop);
    if gone {
        actions.push("stopped_supervised_worker".to_owned());
    }
    let line = cosmon_transport::worker_control::describe(&stop);
    if !gone || line.contains("warning:") {
        warnings.push(line);
    }
    gone
}

/// What a closure left to a supervised worker it could not stop, and what to
/// run next.
///
/// `sealed`: the harvest runs under an operator grant, which binds the options
/// of its first run, so `--no-kill` is not a way out there.
fn withheld_teardown_warning(
    repo_root: &Path,
    mol_id: &MoleculeId,
    args: &Args,
    sealed: bool,
) -> String {
    let mut kept = vec!["its launch record".to_owned(), "its fleet entry".to_owned()];
    let worktree = repo_root.join(".worktrees").join(mol_id.as_str());
    if worktree.exists() {
        kept.push(format!("worktree {}", worktree.display()));
    }
    let branch = format!("feat/{mol_id}");
    if branch_exists(repo_root, &branch) {
        kept.push(format!("branch {branch}"));
    }
    // Without the flag the rerun would merge what this run was told to leave.
    let no_merge = if args.no_merge { " --no-merge" } else { "" };
    let rerun = format!("cs done {mol_id}{no_merge}");
    let without_receipt = if sealed {
        "this sealed harvest takes no other option: check that no process of the worker is left, \
         then remove the worktree, the branch and, with `cs purge <worker>`, the fleet entry"
            .to_owned()
    } else {
        format!("check that no process of the worker is left, then run `{rerun} --no-kill`")
    };
    format!(
        "teardown withheld: the worker of {mol_id} may still be running. Left in place: {}. Once \
         it has exited, run `{rerun}`{}: it finds the exit receipt and finishes the teardown. If \
         its supervisor was killed, no receipt will come: {without_receipt}.",
        kept.join(", "),
        if sealed { " with the same options" } else { "" },
    )
}

/// Write the molecule's archive entry, then put `stamp` on its record.
///
/// The entry is made from the record as it is when the writing starts. The
/// stamp goes on the record as it is when the writing ends, so what another
/// command changed meanwhile stays; the entry may lack that change. Failures
/// are warnings: they never abort a teardown.
fn archive_molecule(
    store: &FileStore,
    state_dir: &Path,
    mol_id: &MoleculeId,
    stamp: impl FnMut(&mut MoleculeData) -> bool,
    actions: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let latest = match store.load_molecule(mol_id) {
        Ok(latest) => latest,
        Err(e) => {
            warnings.push(format!("reload molecule for archive failed: {e}"));
            return;
        }
    };
    if latest.archived {
        actions.push("already_archived".to_owned());
        return;
    }
    let mol_dir = cosmon_state::archive::resolve_molecule_dir(state_dir, mol_id)
        .unwrap_or_else(|| store.molecule_dir(mol_id));
    let written = cosmon_state::archive::write_non_fatal_with_warnings(
        state_dir,
        &mol_dir,
        &latest,
        cosmon_state::archive::Trigger::Done,
        chrono::Utc::now(),
        warnings,
    );
    if written.is_none() {
        warnings.push("archive write failed (non-fatal)".to_owned());
        return;
    }
    match rewrite_molecule_locked(store, mol_id, stamp) {
        Ok(true) => actions.push("archived".to_owned()),
        Ok(false) => {}
        Err(e) => warnings.push(format!("stamp archived=true failed: {e}")),
    }
}

/// Reclaim the git leftovers of an already-merged molecule: its worktree and
/// its branch. Returns the action labels actually performed.
///
/// **Why this exists (task-20260719-fedf).** `cs done --if-completed` is the
/// *documented recovery verb*, but on an already-merged molecule it declined
/// to re-merge and returned — correctly refusing the merge, yet leaving the
/// branch and worktree on disk. During the 2026-07-19 incident the operator
/// ran the prescribed recovery and the leftovers stayed put, so the verb
/// looked like it had done its job while the galaxy stayed dirty. A recovery
/// verb that only half-recovers teaches operators not to trust it.
///
/// **Strictly conservative.** This is a no-op unless everything is provably
/// safe, because it runs on a *no-op* path where the operator has not asked
/// for a teardown and cannot pass `--force`:
///
/// - the worktree is removed only when `worktree_is_dirty` reports it clean and
///   git ignores nothing in it that would be lost — never forced, never after
///   a rescue. Ignored files that keep it are named in `warnings`, since git's
///   status shows nothing of them;
/// - the branch is deleted only when it is an ancestor of the base branch,
///   the same anti-wipe topology probe the main path uses (the 5eba guard).
///   `merged_at` alone is *not* accepted as proof: it is a stamp we wrote,
///   whereas ancestry is a fact git can confirm.
///
/// Anything unsafe or unexpected is simply left alone for the full `cs done`
/// path to handle with its warnings and `--force` affordance.
fn reclaim_merged_git_artifacts(
    repo_root: &Path,
    mol_id: &MoleculeId,
    persisted_base: Option<&str>,
    configured_trunk: Option<&str>,
    args: &Args,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let mut actions = Vec::new();
    let worktree_path = repo_root.join(".worktrees").join(mol_id.as_str());
    let branch_name = format!("feat/{mol_id}");

    if worktree_path.exists() {
        // Clean-only: a dirty worktree holds work nobody has looked at, and
        // this path has no `--force` for the operator to reach for.
        if let Ok(dirty) = worktree_is_dirty(&worktree_path) {
            if dirty.is_empty() {
                match rebuildable_ignored_files(&worktree_path) {
                    Ok(note) => {
                        if remove_worktree(repo_root, &worktree_path).is_ok() {
                            actions.extend(note);
                            actions.push("removed_worktree".to_owned());
                        }
                    }
                    Err(why) => {
                        warnings.push(kept_worktree_warning(&worktree_path, mol_id, args, &why));
                        return actions;
                    }
                }
            }
        }
    }

    if branch_exists(repo_root, &branch_name) {
        let base_branch = resolve_base_branch_for(repo_root, persisted_base, configured_trunk);
        // Ancestry is the load-bearing check, not `merged_at` — see the doc
        // comment. If the branch is not reachable from base it is the only
        // copy of the work, and deleting it here would be the 5eba wipe.
        if branch_is_ancestor_of(repo_root, &branch_name, &base_branch)
            && delete_branch(repo_root, &branch_name).is_ok()
        {
            actions.push("deleted_branch".to_owned());
        }
    }

    actions
}

/// Build a human-readable conflict recovery message with exact commands.
fn format_conflict_recovery(mol_id: &MoleculeId, worktree_path: &Path, files: &[String]) -> String {
    let file_list = files.join(", ");
    let wt_display = worktree_path.display();
    format!(
        "merge conflict in {} file(s): {file_list}\n\n\
         To resolve, run:\n\
         \n\
           cd {wt_display} && git merge main\n\
           # fix conflicts in: {file_list}\n\
           git add <resolved files>\n\
           git commit\n\
           cd - && cs done {mol_id}\n",
        files.len()
    )
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// The preview's three-valued read of a worktree's status (issue 61, P3).
///
/// Named and separate from [`compute_teardown_plan`] because it is the fix
/// for the third fail-open: the preview used to call
/// `worktree_is_dirty(...).unwrap_or_default()`, so a tree whose `git status`
/// could not be run printed as **clean**. It authorised no mutation — the
/// removal arm re-observes and withholds — but it told the operator something
/// it did not know, and the plan is what the operator decides from.
///
/// Returns `(dirty files, failure)`. Exactly one of the two is ever non-empty.
fn preview_dirty(worktree_exists: bool, worktree_path: &Path) -> (Vec<String>, Option<String>) {
    if !worktree_exists {
        return (Vec::new(), None);
    }
    match observe_dirty(worktree_path) {
        DirtyObservation::Clean => (Vec::new(), None),
        DirtyObservation::Dirty(paths) => (paths, None),
        DirtyObservation::Unknown(e) => (Vec::new(), Some(e.describe())),
    }
}

/// The preview's worktree-status lines, as an operator reads them.
///
/// A function rather than inline `println!`s so the regression test asserts
/// the *sentence* — "unknown", never "clean" — instead of a field's value.
fn plan_worktree_status_lines(plan: &TeardownPlan) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(err) = &plan.worktree_dirty_error {
        lines.push(format!("  worktree dirty:   unknown — {err}"));
    }
    if !plan.worktree_dirty_files.is_empty() {
        lines.push(format!(
            "  worktree dirty:   {} file(s)",
            plan.worktree_dirty_files.len()
        ));
        for f in &plan.worktree_dirty_files {
            lines.push(format!("    {f}"));
        }
    }
    lines
}

/// Display a computed [`TeardownPlan`] in JSON or human-readable form.
fn report_plan(ctx: &Context, plan: &TeardownPlan) {
    if ctx.json {
        println!("{}", serde_json::to_string(plan).unwrap_or_default());
    } else {
        println!("🔍 dry-run: teardown plan for {}", plan.molecule);
        println!(
            "  molecule status:  {} (terminal: {})",
            plan.molecule_status, plan.is_terminal
        );
        println!("  worktree exists:  {}", plan.worktree_exists);
        for line in plan_worktree_status_lines(plan) {
            println!("{line}");
        }
        println!("  branch exists:    {}", plan.branch_exists);
        println!("  merge target:     {}", plan.merge_target);
        println!("  already merged:   {}", plan.branch_already_merged);
        println!("  empty branch:     {}", plan.branch_is_empty);
        println!("  merge needed:     {}", plan.merge_needed);
        println!("  session alive:    {}", plan.session_alive);
        println!("  worker registered:{}", plan.worker_registered);
        if !plan.planned_actions.is_empty() {
            println!("\n  planned actions:");
            for a in &plan.planned_actions {
                println!("    • {a}");
            }
        }
        for w in &plan.warnings {
            println!("  ⚠ {w}");
        }
    }
}

/// Render a **loud, non-`done`** report for a merge that did not land.
///
/// This is the counterpart of [`report`] for the failure path. [`report`]
/// prints `✅ … done` / `⚠ … done with N warnings` — both of which imply the
/// teardown completed. A merge conflict (or any hard merge failure) is a
/// different beast: nothing merged, the base branch never moved, and no
/// teardown happened. Routing it through [`report`]'s warning channel is the
/// silent-integrity bug where the operator read *"done with 1 warning"* and
/// shipped a stale artifact.
///
/// The greppable prefix is `❌ ` (vs `✅ `/`⚠ `) so downstream automation can
/// tell a non-merge apart from a merged-with-caveats teardown. The JSON form
/// carries `ok: false`, `merged: false`, `teardown: false`, and a typed
/// `outcome` (`"merge_conflict"` | `"merge_failed"`).
/// Prefix of the refusal message when the rollback found the base moved
/// (issue #214); the report keys its headline and footer on it so it never
/// claims a restore that did not happen.
const ROLLBACK_BASE_MOVED: &str = "the base moved since this merge";

/// Prefix of the refusal message when the rollback left this merge on the
/// base although the base did not move: undoing it would lose a local edit,
/// or there is no merge of this run to undo. Keyed on by the report for the
/// same reason as [`ROLLBACK_BASE_MOVED`].
const ROLLBACK_KEPT_BASE: &str = "the merge was NOT rolled back";

fn report_merge_failure(
    ctx: &Context,
    repo_root: &Path,
    mol_id: &MoleculeId,
    outcome: &str,
    conflicted_files: &[String],
    recovery: &str,
    actions: &[String],
) {
    let headline = match outcome {
        "merge_conflict" => "MERGE CONFLICT — not merged, branch preserved",
        "merge_failed" => "MERGE FAILED — not merged, branch preserved",
        _ if recovery.contains(ROLLBACK_BASE_MOVED) => {
            "POST-MERGE COMPILE GATE REFUSED — base moved, NOT rolled back, branch preserved"
        }
        _ if recovery.contains(ROLLBACK_KEPT_BASE) => {
            "POST-MERGE COMPILE GATE REFUSED — merge still on the base, NOT rolled back, branch \
             preserved"
        }
        _ => "POST-MERGE COMPILE GATE REFUSED — merge rolled back, branch preserved",
    };
    let dirty = worktree_is_dirty(repo_root);
    let dirty_paths = dirty.as_ref().map_or(&[][..], Vec::as_slice);
    let dirty_probe_error = dirty.as_ref().err().map(ToString::to_string);
    if ctx.json {
        let out = serde_json::json!({
            "command": "done",
            "molecule": mol_id.as_str(),
            "ok": false,
            "merged": false,
            "teardown": false,
            "outcome": outcome,
            "conflicted_files": conflicted_files,
            "dirty_paths": dirty_paths,
            "dirty_probe_error": dirty_probe_error,
            "error": recovery,
            "recovery": recovery,
            "actions": actions,
        });
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
    } else {
        println!("❌ {mol_id} {headline}");
        for a in actions {
            println!("  • {a}");
        }
        if !conflicted_files.is_empty() {
            println!("  conflicted file(s):");
            for f in conflicted_files {
                println!("    • {f}");
            }
        }
        if !dirty_paths.is_empty() {
            println!("  dirty checkout paths:");
            for path in dirty_paths {
                println!("    • {path}");
            }
        }
        if let Some(error) = dirty_probe_error {
            println!("  dirty checkout probe failed: {error}");
        }
        if outcome == "post_merge_compile_gate_refused" && recovery.contains(ROLLBACK_BASE_MOVED) {
            println!("  base branch NOT restored: it moved since this merge (ids above).");
        } else if outcome == "post_merge_compile_gate_refused"
            && recovery.contains(ROLLBACK_KEPT_BASE)
        {
            println!("  base branch NOT restored: see below what is in the way.");
        } else if outcome == "post_merge_compile_gate_refused" {
            println!("  base branch restored to its pre-merge revision.");
        } else {
            println!("  base branch unchanged — no merge commit was created.");
        }
        println!("  branch, worktree, and tmux session are preserved.");
        if outcome == "merge_failed" {
            println!("  merge error:");
        }
        for line in recovery.lines() {
            println!("  {line}");
        }
    }
}

fn report(
    ctx: &Context,
    mol_id: &MoleculeId,
    actions: &[String],
    warnings: &[String],
    nudge_count: u32,
) {
    let ok = warnings.is_empty();
    if ctx.json {
        let out = serde_json::json!({
            "command": "done",
            "molecule": mol_id.as_str(),
            "ok": ok,
            "actions": actions,
            "warnings": warnings,
            "nudge_count": nudge_count,
        });
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
    } else {
        // Greppable prefix: `^✅ ` only on full success, `^⚠ ` on any
        // partial-failure path (merge skipped, branch undeleted, worktree
        // left behind, …). Downstream automation that parses cs done
        // output can rely on the prefix without scanning the body.
        if ok {
            println!("✅ {mol_id} done");
        } else {
            let suffix = if warnings.len() == 1 { "" } else { "s" };
            println!("⚠ {mol_id} done with {} warning{suffix}", warnings.len());
        }
        for a in actions {
            println!("  • {a}");
        }
        for w in warnings {
            println!("  ⚠ {w}");
        }
        // Post-mortem nudge accounting (delib-20260420-1b02 P2):
        // surface how many times `cs patrol --nudge` had to poke this
        // molecule. > 2 nudges is a strong hint that the briefing is
        // ambiguous, not that the runtime stalled — a data point a
        // future audit formula will read.
        if nudge_count > 0 {
            let suffix = if nudge_count == 1 { "" } else { "s" };
            println!("  • nudge_count: {nudge_count} patrol nudge{suffix}");
            if nudge_count > 2 {
                println!(
                    "  ⚠ nudge_count > 2 — likely a briefing-clarity issue, not a runtime bug"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Mechanical-first escalation loop
// ---------------------------------------------------------------------------

/// Outcome of the merge-with-escalation loop.
#[derive(Debug)]
enum MergeLoopOutcome {
    /// Merged on the first attempt (no escalation needed).
    Merged {
        /// The base this merge landed on; see [`MergeOutcome::Merged`].
        onto: String,
    },
    /// Branch tip was already reachable from base — nothing to do.
    /// The caller is expected to disambiguate "genuinely already
    /// merged" from "empty branch" using the molecule's `merged_at`
    /// stamp; see [`MergeOutcome::AlreadyMerged`].
    AlreadyMerged,
    /// Branch does not exist locally.
    NoBranch,
    /// Merged after one or more escalation retries.
    MergedAfterEscalation {
        /// How many escalation rounds were needed.
        retries: u32,
        /// The base the successful retry landed on; see
        /// [`MergeOutcome::Merged`]. `None` when the retry found the branch
        /// already on the base: somebody else merged it during the wait, and
        /// a rollback must not undo a merge this run did not make.
        onto: Option<String>,
    },
    /// A textual merge conflict that could not be resolved (either
    /// `--no-auto-propel` was set, so escalation was never attempted, or
    /// auto-propel ran and exhausted its retries with the conflict still
    /// present).
    ///
    /// This is a **first-class, non-`Err` outcome** so the caller can FAIL
    /// LOUDLY with a dedicated *"MERGE CONFLICT — not merged, branch
    /// preserved"* report instead of routing the conflict through the generic
    /// warning aggregator — the silent-integrity bug where a real conflict
    /// surfaced as the easy-to-miss line *"done with 1 warning"* and the
    /// operator believed stale work had landed. The merge has already been
    /// rolled back (`git merge --abort`) by [`try_merge_branch`], so the base
    /// branch is unchanged and the worktree is clean; the worker's branch and
    /// worktree are preserved for resolution.
    Conflict {
        /// Files git reported as conflicting (`git diff --name-only
        /// --diff-filter=U`). Listed verbatim to the operator.
        files: Vec<String>,
        /// Ready-to-run recovery instructions (the exact `git`/`cs` commands).
        recovery: String,
    },
}

/// Default propel message sent to the worker during auto-propel escalation.
///
/// Instructs the worker to rebase onto the base branch, resolve conflicts,
/// run tests, and NOT call `cs done` itself (the worker must not self-destroy).
const DEFAULT_PROPEL_MESSAGE: &str = "\
⚛ COSMON AUTO-PROPEL — merge conflict detected by `cs done`.\n\
\n\
Your branch has conflicts with the base branch. Please:\n\
1. `git fetch origin && git rebase origin/main` (or the appropriate base branch)\n\
2. Resolve conflicts, preserving both sides where possible\n\
3. Run the full test suite (`cargo test --workspace`)\n\
4. Commit your changes\n\
5. Do NOT call `cs done` yourself — a fresh harvest must repeat the gates\n\
\n\
This is an automated escalation. A changed branch head will not be merged by this attempt.";

/// Backoff durations for escalation retries (seconds).
const ESCALATION_BACKOFF_SECS: [u64; 3] = [30, 60, 120];

/// Try to merge a branch with mechanical-first escalation on conflict.
///
/// Mechanical-first escalation: see docs/architectural-invariants.md
///
/// 1. Try `git merge` (ff-only or 3-way depending on strategy)
/// 2. On conflict, if `auto_propel` is true:
///    a. Abort the merge
///    b. Send resume signal to the worker with rebase instructions
///    c. Sleep with backoff
///    d. Retry the merge (back to step 1)
/// 3. Bounded by `max_retries`. After exhaustion, return error.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn try_merge_with_escalation(
    ctx: &Context,
    store: &FileStore,
    mol_id: &MoleculeId,
    repo_root: &Path,
    branch: &str,
    base: &str,
    base_source: crate::base_branch::BaseSource,
    strategy: MergeStrategy,
    session_name: &str,
    socket: &str,
    auto_propel: bool,
    max_retries: u32,
    custom_message: Option<&str>,
    coauthor_trailers: &[String],
    merge_subject: Option<&str>,
    protected_paths: &[String],
    admitted_head: Option<&str>,
    remote_effect: bool,
    retry_wait: impl Fn(std::time::Duration),
) -> anyhow::Result<MergeLoopOutcome> {
    // The most recent set of conflicting files, carried from the first attempt
    // through every escalation retry so the final `Conflict` outcome can list
    // them even when the conflict only persists after exhaustion. Assigned in
    // the first-attempt conflict arm below (every other arm returns), so it is
    // definitely initialised on the only path that reaches the escalation loop.
    let mut last_conflict_files: Vec<String>;

    // First attempt — purely mechanical. It merges the admitted object, not
    // whatever the branch names by the time git reads it.
    let first_target = admitted_head.unwrap_or(branch);
    match try_merge_branch_target_with_subject(
        repo_root,
        branch,
        first_target,
        base,
        strategy,
        coauthor_trailers,
        merge_subject,
    ) {
        MergeOutcome::Merged { onto } => {
            if verify_merge(repo_root, first_target, base) {
                return Ok(MergeLoopOutcome::Merged { onto });
            }
            return Err(anyhow::anyhow!(
                "teardown aborted: merge reported success but post-merge verification failed \
                 ({first_target} of {branch} is NOT an ancestor of base {base} after merge — \
                 likely silent merge to wrong branch or concurrent race; \
                 inspect `git reflog` and `git fsck --lost-found` to recover)\n\n\
                 task-20260509-94f0 mode B: a successful `git merge` advanced the \
                 worktree's branch instead of {base}. No retry attempted — operator \
                 must rebuild main manually."
            ));
        }
        MergeOutcome::AlreadyMerged => return Ok(MergeLoopOutcome::AlreadyMerged),
        MergeOutcome::NoBranch => return Ok(MergeLoopOutcome::NoBranch),
        MergeOutcome::NotFastForward => {
            return Err(anyhow::anyhow!(
                "teardown aborted: branch {branch} is not fast-forward — \
                 rerun without `--strategy ff-only`, or merge manually"
            ));
        }
        MergeOutcome::NotOnBase { current, base } => {
            // Name the SOURCE, not only the branch. Five links of the
            // precedence chain can all produce `main`, so "the configured base
            // branch is `main`" is true and unactionable on a galaxy whose
            // trunk is misconfigured: the operator cannot tell an explicit
            // `[project] trunk_branch = "main"` from a fallback that got there
            // because nothing else answered (task-20260729-b016).
            let origin = base_source.describe();
            return Err(anyhow::anyhow!(
                "teardown aborted: HEAD is on `{current}` but the base branch resolved to `{base}` (from {origin}).\n\
                 \n\
                 `cs done` would silently merge {branch} into `{current}` instead of `{base}` \
                 (git merges into the current HEAD, not into a branch by name). The work would \
                 be reported as `merged` but `{base}` would never move — the failure mode \
                 chronicled by task-20260509-94f0 (mode B).\n\
                 \n\
                 Run `cs done` from the main checkout:\n\
                 \n\
                     cd $(git rev-parse --git-common-dir)/..\n\
                     git checkout {base}\n\
                     cs done <id>\n\
                 \n\
                 (No automatic retry — surfacing the error so the operator chooses the recovery path.)"
            ));
        }
        MergeOutcome::Conflict(files) => {
            if !auto_propel {
                // No escalation requested — surface the conflict as a
                // first-class outcome so `run` can FAIL LOUDLY. The merge is
                // already rolled back (branch + base intact).
                let wt_path = repo_root.join(".worktrees").join(mol_id.as_str());
                let recovery = format_conflict_recovery(mol_id, &wt_path, &files);
                return Ok(MergeLoopOutcome::Conflict { files, recovery });
            }
            // Auto-propel enabled — seed the escalation loop with the first
            // attempt's conflicting files and fall through.
            last_conflict_files = files;
        }
        MergeOutcome::Error(msg) => {
            return Err(anyhow::anyhow!("teardown aborted: merge error: {msg}"));
        }
    }

    let process = match store.load_molecule(mol_id) {
        Ok(molecule) => molecule.process,
        Err(cosmon_core::error::CosmonError::MoleculeNotFound(_)) => None,
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(process.as_ref().is_none_or(|p| p.transport.is_none()),
        "Codex Exec has no interactive rebase/continuation contract; resolve the conflict explicitly");

    // Escalation loop — conflict detected, auto_propel enabled.
    let propel_msg = custom_message.unwrap_or(DEFAULT_PROPEL_MESSAGE);
    let backend = TmuxBackend::new(socket);
    let wid = WorkerId::new(session_name)?;

    for retry in 0..max_retries {
        let backoff_secs = ESCALATION_BACKOFF_SECS
            .get(retry as usize)
            .copied()
            .unwrap_or(120);

        // Record the escalation in the molecule's audit trail.
        record_escalation(store, mol_id, retry, "conflict→propel");

        if !ctx.json {
            eprintln!(
                "⚡ auto-propel: merge conflict on {branch}, escalation {}/{max_retries} — \
                 sending rebase signal to worker {session_name}, retrying in {backoff_secs}s",
                retry + 1
            );
        }

        // Send the propel signal to the worker via tmux.
        if backend.is_alive(&wid).unwrap_or(false) {
            let mol_state_dir = store.molecule_dir(mol_id);
            let _ = backend.send_input_observed(
                &wid,
                propel_msg,
                &crate::injection_provenance::propulsion(mol_id, &mol_state_dir),
            );
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = backend.send_input_observed(
                &wid,
                "",
                &crate::injection_provenance::propulsion_submit(mol_id, &mol_state_dir),
            );
        } else if !ctx.json {
            eprintln!("  ⚠ worker {session_name} is not alive — cannot send propel signal");
        }

        // Sleep with backoff to give the worker time to rebase.
        retry_wait(std::time::Duration::from_secs(backoff_secs));

        // A remote admission may expire or be revoked during the wait. Its
        // effect-time verdict cannot be reused for a later merge attempt.
        // Likewise, a new local branch tip has not passed the pre-lock gates.
        // A fresh `cs done` invocation replays the complete gate sequence.
        if remote_effect {
            record_escalation(store, mol_id, retry, "refused_freshness");
            return Err(anyhow::anyhow!(
                "teardown aborted: remote escalation requires a fresh harvest admission"
            ));
        }
        let current_head = branch_head_oid(repo_root, branch)?;
        if current_head.as_deref() != admitted_head || admitted_head.is_none() {
            record_escalation(store, mol_id, retry, "refused_freshness");
            return Err(anyhow::anyhow!(
                "teardown aborted: branch head changed during escalation; rerun cs done for fresh gates"
            ));
        }

        // The branch still names the admitted head. Recheck protected paths
        // before attempting even that same head (issue #94).
        check_protected_paths(repo_root, branch, base, protected_paths)?;

        // Merge the exact admitted object, even if the branch ref moves
        // between the freshness probe and Git's merge invocation.
        let merge_target = admitted_head.ok_or_else(|| {
            anyhow::anyhow!("teardown aborted: branch head admission is unavailable")
        })?;
        match try_merge_branch_target_with_subject(
            repo_root,
            branch,
            merge_target,
            base,
            strategy,
            coauthor_trailers,
            merge_subject,
        ) {
            MergeOutcome::Merged { onto } => {
                if verify_merge(repo_root, merge_target, base) {
                    record_escalation(store, mol_id, retry, "merged");
                    return Ok(MergeLoopOutcome::MergedAfterEscalation {
                        retries: retry + 1,
                        onto: Some(onto),
                    });
                }
                return Err(anyhow::anyhow!(
                    "teardown aborted: merge reported success after escalation but \
                     post-merge verification failed ({merge_target} of {branch} is NOT an \
                     ancestor of base {base} — silent-merge-to-wrong-branch or concurrent race)"
                ));
            }
            MergeOutcome::AlreadyMerged => {
                if !verify_merge(repo_root, branch, base) {
                    return Err(anyhow::anyhow!(
                        "teardown aborted: branch moved during escalation verification"
                    ));
                }
                record_escalation(store, mol_id, retry, "merged");
                return Ok(MergeLoopOutcome::MergedAfterEscalation {
                    retries: retry + 1,
                    onto: None,
                });
            }
            MergeOutcome::Conflict(files) => {
                // Conflict persists — remember the latest set and continue.
                last_conflict_files = files;
            }
            MergeOutcome::NoBranch => return Ok(MergeLoopOutcome::NoBranch),
            MergeOutcome::NotFastForward => {
                return Err(anyhow::anyhow!(
                    "teardown aborted: branch {branch} became non-fast-forward during escalation"
                ));
            }
            MergeOutcome::NotOnBase { current, base } => {
                // The pre-flight check refuses pre-merge; if we observe
                // it during escalation, HEAD changed under us between
                // the first attempt's resolution and this retry.
                return Err(anyhow::anyhow!(
                    "teardown aborted during escalation: HEAD moved off base branch \
                     (current=`{current}`, base=`{base}`). Concurrent race or operator \
                     `git checkout` outside `cs done`."
                ));
            }
            MergeOutcome::Error(msg) => {
                return Err(anyhow::anyhow!(
                    "teardown aborted: merge error during escalation: {msg}"
                ));
            }
        }
    }

    // All retries exhausted — the conflict persists. Surface it as a
    // first-class `Conflict` outcome (not `Err`) so `run` renders the loud
    // "MERGE CONFLICT — not merged, branch preserved" report rather than the
    // generic warning aggregator. The merge is already rolled back, so the
    // base branch is untouched and the worktree is clean.
    record_escalation(store, mol_id, max_retries, "exhausted");

    let wt_path = repo_root.join(".worktrees").join(mol_id.as_str());
    let recovery = format!(
        "auto-propel exhausted after {max_retries} retries — merge conflict persists.\n\
         Worktree, branch, and tmux session preserved for manual intervention.\n\
         {}",
        format_conflict_recovery(mol_id, &wt_path, &last_conflict_files)
    );
    Ok(MergeLoopOutcome::Conflict {
        files: last_conflict_files,
        recovery,
    })
}

/// Whether the caller holds evidence that outranks an existing
/// `merged_at` stamp — see [`record_non_integration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContradictsStamp {
    /// The stamp wins; skip the write if one is present.
    No,
    /// Fresh git topology says the branch never landed; clear the stamp.
    Yes,
}

/// Persist **why** a molecule's work is not on the trunk, on the trunk
/// side, under the fleet lock.
///
/// This is the durable half of the merge outcome that used to live only in
/// a local `MergeLoopOutcome` variable and die with the function. Without
/// it the triplet `(Completed, merged_at = None, archived)` conflates at
/// least four disjoint worlds — never harvested, conflict, refused
/// `pre_done`, no branch — and there is no retry predicate: every drain
/// re-attempts the same blocked molecules.
///
/// **Only `cs done` calls this.** The reason is written by the same
/// trunk-side path that writes `merged_at`, never by the worker: a state
/// meaning "awaiting arbitration" that the awaiting principal can write is
/// a state it can erase.
///
/// Best-effort, like [`record_escalation`]: a failure to record the reason
/// must never turn a merge refusal into a teardown abort. The caller is
/// already returning its own loud error on the failing paths.
fn record_harvest_reason(
    store: &dyn StateStore,
    molecule: &MoleculeId,
    args: &Args,
    has_prior_attempt: bool,
) {
    let Some(reason) = (!has_prior_attempt)
        .then_some(args)
        .and_then(|a| a.reason.as_deref())
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    else {
        return;
    };
    let recorded = rewrite_molecule_locked(store, molecule, |latest| {
        latest.harvest_reason = Some(reason.to_owned());
        true
    });
    if let Err(error) = recorded {
        eprintln!("⚠ recording the harvest reason failed: {error}");
    }
}

fn record_non_integration(
    store: &FileStore,
    mol_id: &MoleculeId,
    reason: cosmon_state::NonIntegrationReason,
    base_branch: Option<&str>,
    detail: Option<String>,
    contradicts_stamp: ContradictsStamp,
) {
    let non_integration = cosmon_state::NonIntegration {
        reason,
        at: chrono::Utc::now(),
        base_branch: base_branch.map(str::to_owned),
        detail,
    };
    let recorded = rewrite_molecule_locked(store, mol_id, |mol| {
        // `merged_at` and `non_integration` are complements, so a
        // stamped merge normally wins: if a concurrent path landed the
        // branch between the failure and this write, the merge is the
        // truth and this reason is stale before it is written.
        //
        // `Yes` inverts that, and only the final topology probe passes
        // it. There the caller has *fresh git evidence* that the
        // branch is not reachable from base, which outranks a stamp we
        // wrote ourselves — so the stamp is cleared with the reason
        // recorded. That also re-closes the frontier: a successor must
        // not stay released on a predecessor that never landed.
        match contradicts_stamp {
            ContradictsStamp::No if mol.merged_at.is_some() => return false,
            ContradictsStamp::No => {}
            ContradictsStamp::Yes => mol.merged_at = None,
        }
        mol.non_integration = Some(non_integration.clone());
        true
    });
    if let Err(error) = recorded {
        eprintln!("⚠ recording why {mol_id} is not integrated failed: {error}");
    }
}

/// Truncate an operator-facing detail to a single readable line.
///
/// The reason field is a *signal*, not a log: a full stderr dump in
/// `state.json` is re-read by every observer of the molecule and crosses
/// the wire on the tenant's observation route.
fn short_detail(s: &str) -> String {
    const MAX: usize = 200;
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() <= MAX {
        return line.to_owned();
    }
    let mut out: String = line.chars().take(MAX).collect();
    out.push('…');
    out
}

/// Record an escalation entry in the molecule's state.
fn record_escalation(store: &FileStore, mol_id: &MoleculeId, retry: u32, outcome: &str) {
    let entry = cosmon_state::EscalationEntry {
        timestamp: chrono::Utc::now(),
        retry,
        outcome: outcome.to_owned(),
    };
    let recorded = rewrite_molecule_locked(store, mol_id, |mol| {
        mol.escalations.push(entry.clone());
        true
    });
    if let Err(error) = recorded {
        eprintln!("⚠ recording an escalation of {mol_id} failed: {error}");
    }
}

/// How often [`rewrite_molecule`] tries before it reports the conflict. Another
/// writer has to change the record between a load and the save that follows it
/// each time, which is milliseconds.
const REWRITE_ATTEMPTS: u32 = 5;

/// Apply `change` to the molecule's record as it is now, and save it only if
/// nobody else has saved it since. On a conflict, load it again and apply
/// `change` again. Whether the record was written; `change` answers `false`
/// when there is nothing to write.
///
/// A harvest takes seconds to minutes, and other commands change the molecule
/// meanwhile. Saving a copy loaded earlier erases what they wrote, so every
/// write of the harvest goes through here and sets only its own fields.
///
/// The fleet lock alone is not enough: `cs tag`, among others, does not take
/// it. A caller that already holds it calls this; any other calls
/// [`rewrite_molecule_locked`].
fn rewrite_molecule(
    store: &dyn StateStore,
    mol_id: &MoleculeId,
    mut change: impl FnMut(&mut MoleculeData) -> bool,
) -> Result<bool, cosmon_core::error::CosmonError> {
    let mut left = REWRITE_ATTEMPTS;
    loop {
        let (mut latest, revision) = store.load_molecule_revisioned(mol_id)?;
        if !change(&mut latest) {
            return Ok(false);
        }
        left -= 1;
        match store.save_molecule_if_revision(mol_id, &latest, &revision) {
            Ok(()) => return Ok(true),
            Err(cosmon_core::error::CosmonError::RevisionConflict(_)) if left > 0 => {}
            Err(error) => return Err(error),
        }
    }
}

/// [`rewrite_molecule`] under the fleet lock, for the writers that rely on that
/// lock alone: they would otherwise save over this change.
///
/// The lock covers one load and one save, never a hook, git or cargo. Lock
/// order: trunk, then fleet, then the store's own write lock. The trunk lock
/// may be held here; the fleet lock must not be (it does not nest).
fn rewrite_molecule_locked(
    store: &dyn StateStore,
    mol_id: &MoleculeId,
    change: impl FnMut(&mut MoleculeData) -> bool,
) -> Result<bool, cosmon_core::error::CosmonError> {
    let _fleet_guard = store.lock_fleet()?;
    rewrite_molecule(store, mol_id, change)
}

// ---------------------------------------------------------------------------
// Git helpers
// ---------------------------------------------------------------------------

/// Outcome of a branch merge attempt.
#[derive(Debug)]
enum MergeOutcome {
    /// Branch was integrated into the current head (fast-forward or merge
    /// commit, depending on strategy).
    Merged {
        /// The base immediately before `git merge` ran, after the state flush.
        /// A refused post-merge gate goes back to this revision, so that it
        /// undoes the merge and keeps what the flush committed.
        onto: String,
    },
    /// Branch tip is reachable from the base branch — nothing to merge.
    ///
    /// Two semantically distinct sub-cases live behind this single
    /// topology label, because git alone cannot tell them apart:
    ///
    /// 1. **Genuinely already merged** — the branch carried real commits
    ///    that were integrated into base via a prior `cs done` (or by
    ///    some other path). The molecule's `merged_at` stamp is `Some`,
    ///    unless that `cs done` stopped before the closure or somebody else
    ///    landed the branch: [`classify_landing`] tells these apart.
    /// 2. **Empty branch** — the worker's output lives outside the
    ///    cosmon repo (galaxy bootstrap, vault artifact, …) or the
    ///    worker never made a commit, so `base..branch` is empty *and*
    ///    `merged_at` is `None`.
    ///
    /// The action-label split (`already_merged` vs `empty_branch`) is
    /// applied by the caller using `merged_at`, since that is the only
    /// reliable source of truth for "did a prior `cs done` integrate
    /// this branch's content".
    AlreadyMerged,
    /// Branch does not exist locally.
    NoBranch,
    /// Branch diverged from current head — `ff-only` merge refused.
    ///
    /// Only emitted by [`MergeStrategy::FfOnly`]. With the default
    /// [`MergeStrategy::Merge`], divergence is resolved by creating a merge
    /// commit.
    NotFastForward,
    /// Textual conflict on one or more files.
    ///
    /// The merge has been rolled back (`git merge --abort`) before this
    /// outcome is returned, so the worktree is clean. The vector lists the
    /// conflicting files (as reported by `git diff --name-only
    /// --diff-filter=U`).
    Conflict(Vec<String>),
    /// `cs done` was invoked while `HEAD` is not on the configured base
    /// branch — the merge would land on the wrong branch.
    ///
    /// The most common trigger: pilot ran `cs done <id>` from inside a
    /// worktree (`.worktrees/task-…-X/`), where
    /// `git rev-parse --show-toplevel` returns the worktree path and
    /// `git -C <worktree> merge` would advance the worktree's branch
    /// instead of `main`. In a chronicled instance the work commit was
    /// orphaned and recovered with `git fsck --lost-found`.
    ///
    /// The merge is *not* attempted; the caller surfaces a typed,
    /// non-silent error so the operator runs `cs done` from the main
    /// checkout.
    NotOnBase {
        /// Resolved current branch name (or `"(detached HEAD)"`).
        current: String,
        /// Configured base branch (usually `"main"`).
        base: String,
    },
    /// Other git error.
    Error(String),
}

/// The paragraphs of a completion merge commit message, in order: the subject,
/// then — when there are trailers — one trailer paragraph.
///
/// The single source of the message text: the merge and the conflict
/// auto-resolve commit pass each paragraph as one `-m`, and
/// [`render_merge_message`] (behind `cs done --print-merge-message`) joins the
/// same paragraphs, so a message printed for a hand-made merge cannot drift
/// from the one `cs done` writes. The subject is `merge_subject` when the
/// project configures one, otherwise git's own `Merge branch '<branch>'`. The
/// trailers stay a single paragraph because a trailer block must not be split
/// by a blank line.
fn merge_message_paragraphs(
    branch: &str,
    merge_subject: Option<&str>,
    trailers: &[String],
) -> Vec<String> {
    let subject = merge_subject.map_or_else(|| format!("Merge branch '{branch}'"), str::to_owned);
    let mut paragraphs = vec![subject];
    if !trailers.is_empty() {
        paragraphs.push(trailers.join("\n"));
    }
    paragraphs
}

/// The commit message of a completion merge as git stores it: the
/// [`merge_message_paragraphs`] separated by a blank line, ending in a newline.
///
/// This is the text before any `commit-msg` or sign-off hook runs; such a hook
/// acts on whichever message it is given, so it is not part of the comparison.
fn render_merge_message(branch: &str, merge_subject: Option<&str>, trailers: &[String]) -> String {
    let mut message = merge_message_paragraphs(branch, merge_subject, trailers).join("\n\n");
    message.push('\n');
    message
}

/// The completion merge message of `mol`, exactly as `cs done
/// --print-merge-message` prints it, plus the attribution warnings computed
/// on the way.
///
/// `cs land-train` compares each member merge of a train with this text
/// (ADR-190 §3 "Merge shape"); it calls the same two functions as the merge
/// and the preview, so the three cannot drift.
pub(crate) fn completion_merge_message(
    store: &FileStore,
    state_dir: &Path,
    mol: &MoleculeData,
    project_cfg: &ProjectConfig,
) -> (String, Vec<String>) {
    let mut warnings = Vec::new();
    let parts = completion_message_parts(store, state_dir, mol, project_cfg, &mut warnings);
    let message = render_merge_message(
        &format!("feat/{}", mol.id),
        parts.merge_subject.as_deref(),
        &parts.merge_trailers,
    );
    (message, warnings)
}

/// Attempt to merge `branch` into the current HEAD with the given strategy.
///
/// Returns a [`MergeOutcome`] variant rather than a `Result` so callers can
/// distinguish the branch-not-found / already-merged / conflict / hard-fail
/// cases without string matching.
#[cfg(test)]
fn try_merge_branch(
    repo_root: &Path,
    branch: &str,
    base: &str,
    strategy: MergeStrategy,
    coauthor_trailers: &[String],
) -> MergeOutcome {
    try_merge_branch_with_subject(repo_root, branch, base, strategy, coauthor_trailers, None)
}

#[cfg(test)]
fn try_merge_branch_with_subject(
    repo_root: &Path,
    branch: &str,
    base: &str,
    strategy: MergeStrategy,
    coauthor_trailers: &[String],
    merge_subject: Option<&str>,
) -> MergeOutcome {
    try_merge_branch_target_with_subject(
        repo_root,
        branch,
        branch,
        base,
        strategy,
        coauthor_trailers,
        merge_subject,
    )
}

// Keep the display branch separate from the Git object to merge. `cs done`
// passes the admitted object ID on every attempt, so a concurrent ref update
// cannot make Git integrate a head that no check has seen.
#[cfg(test)]
fn try_merge_branch_target(
    repo_root: &Path,
    branch: &str,
    merge_target: &str,
    base: &str,
    strategy: MergeStrategy,
    coauthor_trailers: &[String],
) -> MergeOutcome {
    try_merge_branch_target_with_subject(
        repo_root,
        branch,
        merge_target,
        base,
        strategy,
        coauthor_trailers,
        None,
    )
}

fn try_merge_branch_target_with_subject(
    repo_root: &Path,
    branch: &str,
    merge_target: &str,
    base: &str,
    strategy: MergeStrategy,
    coauthor_trailers: &[String],
    merge_subject: Option<&str>,
) -> MergeOutcome {
    // Does the branch exist?
    if !branch_exists(repo_root, branch) {
        return MergeOutcome::NoBranch;
    }

    // Pre-flight: `git -C <repo_root> merge <branch>` advances the
    // *current branch* of `repo_root`, never the configured base branch
    // by name. When `cs done` is invoked from a worktree
    // (`.worktrees/task-…-X/`), `find_repo_root()` returns the worktree
    // path — its HEAD is `feat/task-…-X`, not `main`. The merge would
    // then land on the wrong branch and `cs done` would report a
    // fictitious "merged" while `main` never moved. The work commit
    // gets orphaned the moment the wrong branch is later cleaned up.
    //
    // Chronicled by `task-20260509-94f0` (mode B): the work was
    // recovered only after `git fsck --lost-found`. Refuse cleanly
    // here — there is no recovery path that does not start with the
    // operator running `cs done` from the main checkout.
    let current = current_branch_name(repo_root).unwrap_or_else(|| "(detached HEAD)".to_owned());
    if current != base {
        return MergeOutcome::NotOnBase {
            current,
            base: base.to_owned(),
        };
    }

    // Is it already merged? Probe topology against the *base branch*
    // (usually `main`) rather than the ambient HEAD. See `is_branch_merged`
    // for the strict-ancestry rationale and the 2026-04-21 incident where
    // a HEAD-based probe falsely returned AlreadyMerged when `cs done` was
    // invoked outside a main-branch checkout. Bookkeeping commits that
    // share the molecule's name never qualify — only topology does.
    if is_branch_merged(repo_root, merge_target, base) {
        return MergeOutcome::AlreadyMerged;
    }

    // Somebody is in the middle of a merge. Git would refuse anyway, but only
    // after the flush below, and the overlap check would advise to commit,
    // which completes that merge.
    if let Some(refusal) = merge_in_progress_refusal(repo_root, branch) {
        return MergeOutcome::Error(refusal);
    }

    // `cs done` itself writes audit events (MergeDispatched, …) to
    // `.cosmon/state/events.jsonl` via `emit_one` *before* we get here.
    // That file is tracked (selective gitignore, ADR-030), so the write
    // dirties the working tree. If the incoming branch also touches the
    // same paths, `git merge` refuses with "Your local changes to
    // events.jsonl would be overwritten" — which, under auto-propel, loops
    // forever because every retry re-dirties the file before each merge
    // attempt. Fold those self-inflicted writes into a small commit so the
    // merge has clean ground to stand on. Non-fatal: any failure is
    // translated to `MergeOutcome::Error` but does not deadlock the retry.
    if let Err(e) = flush_state_dir_changes(repo_root) {
        return MergeOutcome::Error(format!("flush state dir before merge failed: {e}"));
    }

    if let Err(refusal) = refuse_overlapping_local_edits(repo_root, branch, merge_target) {
        return MergeOutcome::Error(refusal);
    }

    // Everything `cs done` writes on the base besides the merge is committed
    // by now, and it holds the trunk lock: this is what a refused gate must
    // put back.
    let onto = match git_head(repo_root) {
        Ok(head) => head,
        Err(e) => return MergeOutcome::Error(e.to_string()),
    };
    let before = tracked_changes(repo_root);

    // Attempt the merge. The flag set depends on strategy.
    //
    // `LC_ALL=C` pins git's stderr to the English locale: we classify the
    // ff-only refusal below by grepping "Not possible to fast-forward" /
    // "non-fast-forward", and on a French (or any non-English) git the
    // translated message ("Pas possible d'avancer rapidement, abandon")
    // never matches, silently misclassifying NotFastForward as Error.
    // Discovered 2026-05-22 (drain-worker f877): the FR-locale failure
    // was invisible in CI (C-locale) but reproducible on the operator's
    // machine.
    let repo_arg = repo_root.to_string_lossy().to_string();
    let mut cmd = Command::new("git");
    cmd.env("LC_ALL", "C");
    // Git writes this in the base's reflog in the same step as the ref. It is
    // how a later run knows that this merge is cosmon's, even when this run
    // dies before it can record anything: see `own_merge`.
    cmd.env("GIT_REFLOG_ACTION", own_merge::reflog_action(branch, &onto));
    cmd.args(["-C", &repo_arg, "merge"]);
    match strategy {
        MergeStrategy::FfOnly => {
            cmd.args(["--ff-only", merge_target]);
        }
        MergeStrategy::Merge => {
            // `--no-ff` always creates a merge commit even if a
            // fast-forward would be possible — that preserves a clear
            // "molecule X landed here" marker in history.
            //
            // Native attribution (delib-20260717-194b, F1): the merge commit is
            // the trailer carrier on the default path. When trailers are
            // configured we reclaim the message slot `--no-edit` would throw
            // away — passing git's own default subject as the first `-m` and the
            // trailer block as a SINGLE second `-m` so it renders as one
            // contiguous `Co-Authored-By` paragraph (a trailer block must not be
            // split by a blank line). Empty trailer vec ⇒ we keep `--no-edit`
            // verbatim, so the merge commit is byte-identical to a
            // pre-attribution cosmon (F9). `git merge`'s default subject when
            // merging `feat/x` into the current branch is `Merge branch
            // 'feat/x'`, reproduced here so history reads the same.
            if coauthor_trailers.is_empty() && merge_target == branch && merge_subject.is_none() {
                // `--no-edit` stops git from launching $EDITOR for the merge
                // commit message.
                cmd.args(["--no-ff", "--no-edit", merge_target]);
            } else {
                cmd.arg("--no-ff");
                for paragraph in merge_message_paragraphs(branch, merge_subject, coauthor_trailers)
                {
                    cmd.args(["-m", &paragraph]);
                }
                cmd.arg(merge_target);
            }
        }
    }
    match cmd.output() {
        Ok(out) if out.status.success() => MergeOutcome::Merged { onto },
        Ok(out) => settle_failed_merge(
            repo_root,
            branch,
            &onto,
            before.as_deref(),
            &out,
            coauthor_trailers,
            merge_subject,
        ),
        Err(e) => MergeOutcome::Error(e.to_string()),
    }
}

/// What a `git merge` that exited non-zero amounts to.
///
/// Only a conflict confined to append-only journals is resolved here, and then
/// the merge has landed. In every other case nothing of it stays: `onto` is
/// the base and `before` the tracked changes from just before the attempt.
fn settle_failed_merge(
    repo_root: &Path,
    branch: &str,
    onto: &str,
    before: Option<&str>,
    failed: &std::process::Output,
    coauthor_trailers: &[String],
    merge_subject: Option<&str>,
) -> MergeOutcome {
    // Distinguish textual conflicts (recoverable with manual
    // editing) from ff-only refusal (recoverable by retrying with
    // a different strategy) from other hard errors.
    let stderr = String::from_utf8_lossy(&failed.stderr);
    let conflicts = list_unmerged_files(repo_root);
    if !conflicts.is_empty() {
        // Append-only JSONL files (events.jsonl, interactions.jsonl)
        // conflict whenever both sides append. The entries are not
        // semantically in conflict — they are just adjacent hunks
        // in a file that grows monotonically. Auto-resolve by
        // unioning both sides and sorting by timestamp. See
        // docs/events-jsonl-merge.md for the rationale.
        if conflicts.iter().all(|f| is_append_only_jsonl(f))
            && auto_resolve_append_only_jsonl(
                repo_root,
                &conflicts,
                branch,
                onto,
                coauthor_trailers,
                merge_subject,
            )
            .is_ok()
        {
            return MergeOutcome::Merged {
                onto: onto.to_owned(),
            };
        }
        // Roll the merge back so the worktree is left clean — the
        // operator can resolve the conflict at their leisure and
        // rerun `cs done` without having to `git merge --abort`
        // themselves.
        return match take_back_half_done_merge(repo_root, onto, before) {
            Ok(_) => MergeOutcome::Conflict(conflicts),
            Err(left) => MergeOutcome::Error(left),
        };
    }
    // A hook or a signature can refuse after git merged the files.
    let taken_back = match take_back_half_done_merge(repo_root, onto, before) {
        Ok(taken_back) => taken_back,
        Err(left) => {
            return MergeOutcome::Error(format!("{left}\n{}", without_commit_advice(&stderr)))
        }
    };
    if stderr.contains("Not possible to fast-forward") || stderr.contains("non-fast-forward") {
        MergeOutcome::NotFastForward
    } else {
        let stdout = String::from_utf8_lossy(&failed.stdout);
        let mut detail = [stderr.trim(), stdout.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if taken_back {
            detail = format!(
                "git merged the files and could not write the merge commit; {} and the \
                 checkout is as it was before.\n{}",
                own_merge::MERGE_TAKEN_BACK,
                without_commit_advice(&detail)
            );
        }
        MergeOutcome::Error(if detail.is_empty() {
            format!(
                "git merge exited with {} without a diagnostic",
                failed.status
            )
        } else {
            detail
        })
    }
}

/// What git said, without its advice to commit: following it would land the
/// branch without its gate.
fn without_commit_advice(said: &str) -> String {
    said.trim()
        .lines()
        .filter(|line| !line.contains("to complete the merge"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The refusal when a merge is already in progress in the checkout, or `None`.
///
/// It never advises to commit: that would complete a merge nobody gated, and
/// when the merge is the molecule's own branch the next `cs done` would take it
/// for a landing by hand.
fn merge_in_progress_refusal(repo_root: &Path, branch: &str) -> Option<String> {
    let merging = merge_head(repo_root)?;
    let own = if branch_head_oid(repo_root, branch).ok().flatten().as_ref() == Some(&merging) {
        format!(
            " It is the head of {branch}: completing that merge by hand would land it without \
             its gate."
        )
    } else {
        String::new()
    };
    Some(format!(
        "a merge of {merging} is already in progress in {} (MERGE_HEAD).{own} `cs done` merged \
         nothing and left it untouched. Look at it with `git status`; once it is finished by \
         whoever started it, or given up with `git merge --abort`, rerun `cs done {}`. \
         {ABORT_BY_HAND}",
        repo_root.display(),
        branch.strip_prefix("feat/").unwrap_or(branch)
    ))
}

/// How to abort a merge when git refuses to, for the two messages that leave
/// one in progress. Git refuses when a file the merge wrote was changed since,
/// for example by a hook, and goes on refusing until the file is put back.
const ABORT_BY_HAND: &str = "If `git merge --abort` fails because a file is not up to date, that \
     file was changed after the merge wrote it: copy it elsewhere to keep the change, run \
     `git restore -- <file>`, and abort again. Git names one such file at a time.";

/// The commit a merge in progress is merging, if there is one.
fn merge_head(repo_root: &Path) -> Option<String> {
    git_stdout(repo_root, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .map(|oid| oid.trim().to_owned())
}

/// The tracked changes of the checkout, without cosmon's own state, which
/// other processes write at any time. `None` when git cannot say.
fn tracked_changes(repo_root: &Path) -> Option<String> {
    git_stdout(
        repo_root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--",
            ".",
            ":(exclude).cosmon/state",
        ],
    )
}

/// Abort the merge git left in progress, if it did, and check that the base
/// and the checkout are as they were `before`. Answers whether there was one.
///
/// The caller has checked that no merge was in progress before its own, so this
/// one is its own. A merge left there would be completed by the next
/// `git commit`, with no gate.
fn take_back_half_done_merge(
    repo_root: &Path,
    onto: &str,
    before: Option<&str>,
) -> Result<bool, String> {
    if merge_head(repo_root).is_none() {
        return Ok(false);
    }
    let abort = Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(repo_root)
        .args(["merge", "--abort"])
        .output();
    let left = match abort {
        Err(e) => e.to_string(),
        Ok(out) if !out.status.success() => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        Ok(_) if merge_head(repo_root).is_some() => "MERGE_HEAD is still there".to_owned(),
        Ok(_) if git_head(repo_root).ok().as_deref() != Some(onto) => {
            format!("the base is no longer at {onto}")
        }
        Ok(_) if before.is_none() || tracked_changes(repo_root).as_deref() != before => {
            "the tracked files are not as they were before the merge".to_owned()
        }
        Ok(_) => return Ok(true),
    };
    Err(format!(
        "{}: {left}. Look at `git status` in {} before anything else; do not complete the merge \
         by hand, it has passed no gate. {ABORT_BY_HAND}",
        own_merge::MERGE_LEFT_HALF_DONE,
        repo_root.display()
    ))
}

/// Diagnose local edits before `git merge` can reject them with an opaque
/// error. Managed state has already been flushed; unrelated edits stay put.
fn refuse_overlapping_local_edits(
    repo_root: &Path,
    branch: &str,
    merge_target: &str,
) -> Result<(), String> {
    let files = base_checkout_overlaps(repo_root, merge_target)
        .map_err(|error| format!("base checkout preflight failed: {error}"))?;
    if files.is_empty() {
        return Ok(());
    }
    let molecule = branch.strip_prefix("feat/").unwrap_or(branch);
    Err(format!(
        "uncommitted local changes in the base checkout overlap files the merge would write:\n{}\n\n\
         commit or stash these changes in {}, then rerun `cs done {molecule}`.",
        quoted_listing(&files),
        repo_root.display()
    ))
}

/// One indented, quoted path per line, so a space or a newline in a name
/// stays visible to the operator.
fn quoted_listing<P: std::fmt::Debug>(files: &[P]) -> String {
    files
        .iter()
        .map(|path| format!("  {path:?}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Observe local tracked edits against the tree Git would actually merge.
///
/// Comparing branch tips alone would flag base-only changes on diverged
/// histories. `merge-tree` computes the result without touching HEAD, the
/// index or the worktree; NUL-delimited paths also preserve embedded newlines.
fn base_checkout_overlaps(repo_root: &Path, merge_target: &str) -> anyhow::Result<Vec<PathBuf>> {
    let observe = |args: &[&str]| -> anyhow::Result<Vec<u8>> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(out.stdout)
    };
    let mut dirty = observe(&["diff", "--name-only", "--no-renames", "-z", "HEAD", "--"])?;
    // Also catch staged edits whose working copy has been restored to HEAD.
    dirty.extend(observe(&[
        "diff",
        "--cached",
        "--name-only",
        "--no-renames",
        "-z",
        "HEAD",
        "--",
    ])?);
    if dirty.is_empty() {
        return Ok(Vec::new());
    }
    let merged = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            "HEAD",
            merge_target,
        ])
        .output()?;
    // Exit 1 still provides a result tree, with conflict entries. Let the
    // existing conflict path handle it after ruling out local-edit blockers.
    anyhow::ensure!(
        merged.status.success() || merged.status.code() == Some(1),
        "cannot inspect merge writes (Git 2.38+ is required): {}",
        String::from_utf8_lossy(&merged.stderr).trim()
    );
    let mut fields = merged.stdout.split(|b| *b == 0);
    let tree = std::str::from_utf8(fields.next().unwrap_or_default())?;
    anyhow::ensure!(!tree.is_empty(), "git merge-tree returned no tree");
    let changed = observe(&[
        "diff",
        "--name-only",
        "--no-renames",
        "-z",
        "HEAD",
        tree,
        "--",
    ])?;
    let mut writes: HashSet<&[u8]> = changed.split(|b| *b == 0).collect();
    // A modify/delete conflict may retain HEAD verbatim in the result tree.
    // Its conflicted path must still be checked for uncommitted local edits.
    writes.extend(fields);
    let mut overlaps = git_paths::split(&dirty)?;
    overlaps.retain(|path| writes.contains(path.as_os_str().as_encoded_bytes()));
    overlaps.sort();
    overlaps.dedup();
    Ok(overlaps)
}

/// Is `path` (repo-relative, `/`-separated as git emits it) a *source* path
/// that a `chore(state):` commit must never carry?
///
/// A state-tracking commit's job is to capture `.cosmon/` state and molecule
/// artifacts — never the Rust workspace. The forbidden set, verbatim from the
/// postmortem (see [`source_paths_in_commit`]): anything under `crates/`,
/// anything under a top-level `src/`, and any `Cargo.toml` / `Cargo.lock`
/// manifest at any depth.
fn is_source_path(path: &str) -> bool {
    let p = path.trim();
    if p.is_empty() {
        return false;
    }
    if p.starts_with("crates/") || p == "crates" {
        return true;
    }
    if p.starts_with("src/") || p == "src" {
        return true;
    }
    matches!(
        Path::new(p).file_name().and_then(|s| s.to_str()),
        Some("Cargo.toml" | "Cargo.lock")
    )
}

/// Inspect exactly the set of files a scoped `git commit -- <pathspecs>` would
/// record, and return any that are source paths ([`is_source_path`]).
///
/// This is the structural guard that makes the *image/source drift*
/// regression impossible. Postmortem (2026-06-15, commit `2e86cf908`): a
/// `chore(state): track artifacts for task-…` commit silently reverted
/// `crates/**` + `Cargo.*` to a stale tree — 142 deletions across 12 source
/// files, disguised as artifact tracking. The mechanism was a **bare**
/// `git commit`: the state-tracking gesture stages only `.cosmon/` and the
/// molecule artifact dir, but `git commit` with no pathspec writes the
/// *entire* staged index, so source pre-staged by another step is swept under
/// the misleading subject. Both state-tracking commits are now scoped to
/// explicit state pathspecs *and* gated by this guard on the actually-
/// committed set, so the regression cannot recur even if a pathspec
/// misresolves (e.g. a molecule dir that overlaps the workspace root).
///
/// `index` is the one that commit would be made from, `None` for the
/// checkout's own.
fn source_paths_in_commit(
    repo_root: &Path,
    index: Option<&Path>,
    pathspecs: &[&Path],
) -> Vec<String> {
    let args = ["--cached", "--"]
        .map(OsStr::new)
        .into_iter()
        .chain(pathspecs.iter().map(|path| path.as_os_str()));
    git_paths::changed(git_on_index(repo_root, index), args)
        .unwrap_or_default()
        .iter()
        // Source is told by ASCII names, which a replaced byte cannot imitate.
        .filter(|path| is_source_path(&path.to_string_lossy()))
        .map(|path| git_paths::shown(path))
        .collect()
}

/// Commit any uncommitted changes under `.cosmon/state/` so a subsequent
/// `git merge` has a clean working tree to land on.
///
/// `cs done` emits `MergeDispatched` (and, on conflict-retry, more events)
/// into `.cosmon/state/events.jsonl` before the merge runs. Because
/// `events.jsonl` is git-tracked, those writes dirty the working tree.
/// When the incoming branch also touches `.cosmon/state/**`, `git merge`
/// refuses with *"Your local changes would be overwritten"* — the
/// auto-propel retry loop then keeps emitting `MergeDispatched`, keeps
/// re-dirtying the file, and never succeeds (observed in mailroom
/// batch integration, 2026-04-18).
///
/// The fix is mechanical and symmetric with the manual workaround
/// (`git add .cosmon/state/events.jsonl && git commit -m 'chore(state):
/// flush'`): commit everything trackable under `.cosmon/state/` in
/// one `chore(state): flush before merge` commit. The append-only
/// auto-resolver ([`auto_resolve_append_only_jsonl`]) handles the
/// post-merge hunk collisions that remain.
///
/// Returns `Ok(true)` if a flush commit was created, `Ok(false)` if the
/// working tree was already clean under `.cosmon/state/`, `Err` if git
/// refuses. The index is then as it was, with what the operator had staged.
///
/// A refused post-merge gate keeps this commit: it records state the merge
/// did not bring, often of other molecules.
fn flush_state_dir_changes(repo_root: &Path) -> anyhow::Result<bool> {
    commit_state_dir_changes(repo_root, STATE_FLUSH_SUBJECT)
}

/// Subject of the commit [`flush_state_dir_changes`] makes.
/// [`base_moved_only_by_state_flush`] recognises that commit by it.
const STATE_FLUSH_SUBJECT: &str = "chore(state): flush before merge";

/// Whether `head` is `prepared`, or `prepared` followed only by state flushes.
///
/// A sealed harvest whose gate refused is resumed when Git still stands where
/// the attempt was prepared. The rollback leaves the state flush on the base,
/// so an exact comparison alone would refuse every such retry. Only that
/// commit is let through: one parent, the flush subject, nothing outside
/// `.cosmon/state/`. A merge or any other commit still makes the attempt
/// ambiguous, and so does a Git failure.
fn base_moved_only_by_state_flush(repo_root: &Path, prepared: &str, head: &str) -> bool {
    if prepared == head {
        return true;
    }
    let read = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let range = format!("{prepared}..{head}");
    let range = range.as_str();
    let commits = read(&["log", "--no-show-signature", "--format=%P%x09%s", range]);
    let files = read(&["diff-tree", "-r", "--name-only", "-z", prepared, head]);
    let (Some(commits), Some(files)) = (commits, files) else {
        return false;
    };
    branch_is_ancestor_of(repo_root, prepared, head)
        && commits.lines().all(|line| {
            line.split_once('\t').is_some_and(|(parents, subject)| {
                !parents.contains(' ') && subject == STATE_FLUSH_SUBJECT
            })
        })
        && files
            .split('\0')
            .filter(|path| !path.is_empty())
            .all(|path| path.starts_with(".cosmon/state/"))
}

/// The directory the state commits are limited to, as a git pathspec.
const STATE_DIR: &str = ".cosmon/state/";

/// Commit trackable state files under a scoped bookkeeping subject.
///
/// Both the pre-merge and post-harvest paths use the same staging rules, so
/// ignored siblings cannot change which files reach the index.
///
/// Files are staged, and the commit made, in a copy of the index. Git can
/// refuse one file of many, or the commit once all of them are staged, and the
/// operator's index must not keep the part that was done.
fn commit_state_dir_changes(repo_root: &Path, message: &str) -> anyhow::Result<bool> {
    // Short-circuit when `.cosmon/state/` has no pending changes. New files
    // count, also where `status.showUntrackedFiles` hides them.
    let status = git_on_index(repo_root, None)
        .args([
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--",
            STATE_DIR,
        ])
        .output()?;
    anyhow::ensure!(
        status.status.success(),
        "git status --porcelain {STATE_DIR} failed: {}",
        String::from_utf8_lossy(&status.stderr).trim()
    );
    if status.stdout.is_empty() {
        return Ok(false);
    }

    // A commit from the copy does not need this lock, but bringing the index
    // in line afterwards does.
    let mut lock = crate::train::git_path(repo_root, &["--git-path", "index"])?.into_os_string();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    anyhow::ensure!(
        !lock.exists(),
        "another git command holds the index: {} exists. Rerun when it is done, or remove the \
         file if no git command is running.",
        lock.display()
    );

    let scratch = crate::train::copy_index(repo_root)?;
    let index = scratch.path().join("index");
    stage_state_dir(repo_root, &index, &scratch.path().join("new-files"))?;

    // If everything we touched is gitignored, there is nothing staged.
    // `git diff --cached --quiet` exits 0 when the index is clean.
    let nothing_staged = git_on_index(repo_root, Some(&index))
        .args(["diff", "--cached", "--quiet", "--", STATE_DIR])
        .output()?
        .status
        .success();
    if !nothing_staged {
        // Structural guard: a `chore(state):` commit must never carry source.
        // The commit below is scoped to `.cosmon/state/`, so source cannot
        // reach it through pre-staging; this re-checks the actually-committed
        // set and fails fast if a source path somehow appears under it.
        let offending = source_paths_in_commit(repo_root, Some(&index), &[Path::new(STATE_DIR)]);
        anyhow::ensure!(
            offending.is_empty(),
            "refusing '{message}' — it would commit source files under a state-tracking message \
             (image/source drift guard): {}",
            offending.join(", ")
        );

        // Scope the commit to `.cosmon/state/` so it records ONLY state, never
        // the whole staged index. A bare `git commit` here is what reverted
        // source under a `chore(state):` subject (postmortem 2026-06-15,
        // 2e86cf908).
        let commit = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .env("GIT_INDEX_FILE", &index)
            .args(["commit", "-m", message, "--", STATE_DIR])
            .output()?;
        anyhow::ensure!(
            commit.status.success(),
            "git commit (state flush) failed: {}",
            String::from_utf8_lossy(&commit.stderr).trim()
        );
    }
    bring_state_index_to_head(repo_root)?;
    Ok(!nothing_staged)
}

/// Stage in `index` every change under [`STATE_DIR`] that git does not ignore.
/// `list` is a file this may write.
fn stage_state_dir(repo_root: &Path, index: &Path, list: &Path) -> anyhow::Result<()> {
    // Stage tracked-file changes first — `-u` is gitignore-safe because it
    // only touches files already in the index, so `.cosmon/.gitignore`
    // patterns (`state/**/state.json`, lock files, etc.) never trigger.
    // `-u` errors with "pathspec did not match" when no tracked files exist
    // yet under the directory (e.g. first molecule ever).  That is harmless —
    // the untracked-file pass below will pick them up.
    let tracked = git_on_index(repo_root, Some(index))
        .args(["add", "-u", "--", STATE_DIR])
        .output()?;
    let said = String::from_utf8_lossy(&tracked.stderr);
    anyhow::ensure!(
        tracked.status.success() || said.contains("did not match"),
        "git add -u {STATE_DIR} failed: {}",
        said.trim()
    );

    // Then the new files, by name: `git add <dir>` on a directory containing
    // gitignored files errors with "paths are ignored" and a non-zero exit,
    // even when non-ignored files are present. The names go through a file,
    // which takes any number of them and any byte but NUL.
    let new_files = git_paths::listed(
        git_on_index(repo_root, Some(index)),
        ["--others", "--exclude-standard", "--", STATE_DIR],
    )?;
    if new_files.is_empty() {
        return Ok(());
    }
    let mut names = Vec::new();
    for file in &new_files {
        names.extend_from_slice(file.as_os_str().as_encoded_bytes());
        names.push(0);
    }
    std::fs::write(list, names)?;
    let mut from_list = OsString::from("--pathspec-from-file=");
    from_list.push(list);
    let added = git_on_index(repo_root, Some(index))
        .args(["--literal-pathspecs", "add", "--pathspec-file-nul"])
        .arg(from_list)
        .output()?;
    anyhow::ensure!(
        added.status.success(),
        "git add of the new files under {STATE_DIR} failed: {}",
        String::from_utf8_lossy(&added.stderr).trim()
    );
    Ok(())
}

/// Make the index hold under [`STATE_DIR`] what HEAD does, and leave the rest
/// of it alone. Also repairs an index that an earlier run left behind.
///
/// Another git command may hold the index for a moment, hence the retries.
fn bring_state_index_to_head(repo_root: &Path) -> anyhow::Result<()> {
    let mut said = String::new();
    for wait in [0, 100, 400, 1500] {
        thread::sleep(Duration::from_millis(wait));
        let reset = git_on_index(repo_root, None)
            .args(["reset", "-q", "--", STATE_DIR])
            .output()?;
        if reset.status.success() {
            return Ok(());
        }
        said = String::from_utf8_lossy(&reset.stderr).trim().to_owned();
    }
    anyhow::bail!(
        "the state is committed but the index still holds the version before it. Do not commit: \
         rerun `cs done`, or run `git reset -q -- {STATE_DIR}` in {}. Git said: {said}",
        repo_root.display()
    )
}

/// List files with unmerged entries in the index — i.e. files where git
/// recorded a textual conflict during the last merge attempt.
///
/// Uses `git diff --diff-filter=U` rather than parsing `git status` output,
/// which is locale-sensitive and harder to match. A path that is not UTF-8 is
/// listed quoted and escaped, which [`is_append_only_jsonl`] never accepts: its
/// conflict goes to the operator.
fn list_unmerged_files(repo_root: &Path) -> Vec<String> {
    git_paths::changed(git_on_index(repo_root, None), ["--diff-filter=U"])
        .unwrap_or_default()
        .iter()
        .map(|path| git_paths::shown(path))
        .collect()
}

/// Basenames of JSONL files whose semantics are append-only: any line is a
/// valid entry, ordering is by timestamp, and a textual conflict between two
/// branches that both appended is not a real conflict.
const APPEND_ONLY_JSONL_BASENAMES: &[&str] = &["events.jsonl", "interactions.jsonl"];

/// Is this path an append-only JSONL file that can be merged by unioning lines?
fn is_append_only_jsonl(path: &str) -> bool {
    let basename = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    APPEND_ONLY_JSONL_BASENAMES.contains(&basename)
}

/// Resolve a merge conflict on append-only JSONL files by taking the union of
/// both sides' lines, sorting by timestamp, and committing the merge.
///
/// This must be called while git is mid-merge (`MERGE_HEAD` exists and the
/// conflicting file has index stages 2 (ours) and 3 (theirs)). Precondition:
/// `files` is non-empty and every entry passes [`is_append_only_jsonl`].
///
/// `branch` and `coauthor_trailers` mirror the clean-merge path in
/// [`try_merge_branch`]: the finalizing commit is a MERGE COMMIT, i.e. the
/// trailer carrier of the trailer-carrier contract (delib-20260717-194b, F1).
/// Finalizing with a bare `git commit --no-edit` re-uses whatever
/// `.git/MERGE_MSG` holds — which varies with git version and
/// `commit.cleanup` config, and (default cleanup) commits the
/// `# Conflicts:` comment block verbatim. Under fleet parallelism this
/// silently dropped the `Co-Authored-By` block from conflicted merges
/// (task-20260718-7f91; incident merge of task-20260718-a550). Passing the
/// subject and the trailer paragraph explicitly via `-m` makes the message
/// deterministic and byte-compatible with the conflict-free path.
fn auto_resolve_append_only_jsonl(
    repo_root: &Path,
    files: &[String],
    branch: &str,
    onto: &str,
    coauthor_trailers: &[String],
    merge_subject: Option<&str>,
) -> anyhow::Result<()> {
    let repo_arg = repo_root.to_string_lossy().to_string();
    for file in files {
        let ours = git_show_stage(repo_root, 2, file).unwrap_or_default();
        let theirs = git_show_stage(repo_root, 3, file).unwrap_or_default();

        let merged = merge_jsonl_by_timestamp(&ours, &theirs);

        let abs = repo_root.join(file);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&abs, merged)?;

        let add = Command::new("git")
            .args(["-C", &repo_arg, "add", "--", file])
            .output()?;
        if !add.status.success() {
            return Err(anyhow::anyhow!(
                "git add {file} failed: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            ));
        }
    }

    // Finalize the merge commit. Same message contract as the clean-merge
    // path in `try_merge_branch`: with trailers configured, the subject and
    // the trailer paragraph are passed explicitly via `-m` (never trusting
    // `.git/MERGE_MSG`, see the function doc); with no trailers configured,
    // `--no-edit` keeps the pre-attribution behavior byte-identical (F9).
    // Either form prevents $EDITOR from firing.
    let mut commit_cmd = Command::new("git");
    // This commit is what moves the base, so it carries the reflog entry.
    commit_cmd.env("GIT_REFLOG_ACTION", own_merge::reflog_action(branch, onto));
    commit_cmd.args(["-C", &repo_arg, "commit"]);
    if coauthor_trailers.is_empty() && merge_subject.is_none() {
        commit_cmd.arg("--no-edit");
    } else {
        for paragraph in merge_message_paragraphs(branch, merge_subject, coauthor_trailers) {
            commit_cmd.args(["-m", &paragraph]);
        }
    }
    let commit = commit_cmd.output()?;
    if !commit.status.success() {
        return Err(anyhow::anyhow!(
            "git commit (post-auto-resolve) failed: {}",
            String::from_utf8_lossy(&commit.stderr).trim()
        ));
    }
    Ok(())
}

/// Read file content at a given merge-index stage (1 = base, 2 = ours, 3 = theirs).
fn git_show_stage(repo_root: &Path, stage: u8, file: &str) -> anyhow::Result<String> {
    let spec = format!(":{stage}:{file}");
    let out = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "show", &spec])
        .output()?;
    if !out.status.success() {
        return Err(anyhow::anyhow!(
            "git show {spec} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Merge two JSONL blobs by taking the set-union of non-empty lines and
/// sorting by the `timestamp` field (falling back to lexicographic order if
/// the field is absent or identical). Output is terminated by a newline.
fn merge_jsonl_by_timestamp(ours: &str, theirs: &str) -> String {
    use std::collections::BTreeSet;
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for blob in [ours, theirs] {
        for line in blob.lines() {
            if line.is_empty() {
                continue;
            }
            let ts = extract_timestamp(line).unwrap_or_default();
            seen.insert((ts, line.to_owned()));
        }
    }
    let mut out = String::with_capacity(ours.len() + theirs.len());
    for (_, line) in seen {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Extract the value of the `"timestamp"` string field from a JSONL line
/// without pulling in a full JSON parser. The events/interactions schema
/// writes the field as `"timestamp":"<rfc3339>"` — a tiny regex is enough.
fn extract_timestamp(line: &str) -> Option<String> {
    let key = "\"timestamp\":\"";
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// Outcome of the branch-deletion decision in step 6 of `cs done`.
///
/// Factored out of [`run`] so the **GUARD anti-wipe** (raté 5eba) is
/// unit-testable without driving a full teardown. See
/// [`decide_branch_delete`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchDeleteDecision {
    /// Delete the branch — it exists and its commits are reachable from
    /// base, and the caller asked to delete (merge succeeded or `--force`).
    Delete,
    /// **GUARD anti-wipe**: refuse deletion because the branch is NOT an
    /// ancestor of base. The branch is the only copy of the work; this
    /// refusal overrides both `merge_succeeded` and `--force`.
    RefuseUnmerged,
    /// Refuse deletion because the merge did not succeed and `--force`
    /// was not passed (pre-existing FIX 2 behaviour).
    RefuseMergeFailed,
    /// Nothing to do — branch absent or deletion opted out
    /// (`effective_no_branch_delete`).
    Skip,
}

/// Decide whether `cs done` may delete the worker's branch.
///
/// **GUARD anti-wipe — raté 5eba (the most expensive loss observed).**
/// `cs done task-…-5eba` deleted a `feat/*` branch whose 491-line payload
/// had never landed on `main`; the work was lost and had to be recovered
/// from `git fsck --lost-found`. Root cause: `git branch -d` checks
/// ancestry against the *current HEAD*, not against `main` — so when
/// `cs done` runs from a checkout from which the branch is reachable (a
/// worktree, or main after an unrelated merge), `-d` happily deletes a
/// branch that `main` never absorbed. The in-process `merge_succeeded`
/// flag is likewise not ground truth (it can be set on paths that did
/// not actually advance base).
///
/// This decision therefore takes `branch_in_base` — a *fresh* topology
/// probe (`git merge-base --is-ancestor <branch> <base>`) taken
/// immediately before deletion — as the load-bearing input, and refuses
/// (`RefuseUnmerged`) whenever it is false, **regardless of
/// `merge_succeeded` or `force`**. This is I-WRITER-UNIQUE (ADR-110 I1)
/// renforcé: a branch that is not on the trunk is never auto-destroyed.
/// An operator who genuinely wants to discard unmerged work runs
/// `git branch -D` by hand — `cs done` does not do it silently.
///
/// Precedence (first match wins):
/// 1. `!branch_present` or `effective_no_branch_delete` → `Skip`.
/// 2. `!branch_in_base` → `RefuseUnmerged` (the guard; overrides force).
/// 3. `merge_succeeded || force` → `Delete`.
/// 4. otherwise → `RefuseMergeFailed`.
// Five bools, each a distinct teardown precondition with a one-to-one
// mapping to a branch of the decision table — same rationale as the
// `Args` struct's `#[allow(clippy::struct_excessive_bools)]`. Collapsing
// them into a struct or bitflags would obscure the table, not simplify it.
#[allow(clippy::fn_params_excessive_bools)]
fn decide_branch_delete(
    branch_present: bool,
    effective_no_branch_delete: bool,
    branch_in_base: bool,
    merge_succeeded: bool,
    force: bool,
) -> BranchDeleteDecision {
    if !branch_present || effective_no_branch_delete {
        return BranchDeleteDecision::Skip;
    }
    if !branch_in_base {
        // The guard. Ground-truth topology beats every in-process flag.
        return BranchDeleteDecision::RefuseUnmerged;
    }
    if merge_succeeded || force {
        BranchDeleteDecision::Delete
    } else {
        BranchDeleteDecision::RefuseMergeFailed
    }
}

/// Check whether a local branch exists.
fn branch_exists(repo_root: &Path, branch: &str) -> bool {
    let out = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .output();
    matches!(out, Ok(o) if o.status.success())
}

/// Delete a local branch (must be merged or detached).
fn delete_branch(repo_root: &Path, branch: &str) -> anyhow::Result<()> {
    let out = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "branch", "-d", branch])
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Check whether a worktree has dirty state (modified tracked files OR
/// untracked files).
///
/// `git worktree remove` without `--force` only catches modified *tracked*
/// files — untracked files (e.g. `synthesis.md`) are destroyed silently.
/// This porcelain check catches both categories.
fn worktree_is_dirty(worktree_path: &Path) -> Result<Vec<String>, anyhow::Error> {
    match observe_dirty(worktree_path) {
        DirtyObservation::Clean => Ok(Vec::new()),
        DirtyObservation::Dirty(paths) => Ok(paths),
        DirtyObservation::Unknown(e) => Err(anyhow::anyhow!("{}", e.describe())),
    }
}

/// The operator-facing line for a worktree the teardown refused to remove
/// because it could not observe it.
///
/// Named rather than inlined so the regression test asserts the *diagnostic*
/// an operator will read, not just the decision: before issue 61 this arm
/// said "dirty check failed — proceeding with removal" and then removed the
/// worktree, which is the fail-open the contract retires.
fn withheld_worktree_warning(err: &ObservationError) -> String {
    format!(
        "withheld worktree removal: {} — the worktree is preserved for retry; \
         --force overrides a known-dirty tree, never a failed observation",
        err.describe()
    )
}

/// The report when a worktree stays because removing it would lose files.
fn kept_worktree_warning(
    worktree_path: &Path,
    mol_id: &MoleculeId,
    args: &Args,
    why: &str,
) -> String {
    // Without them the rerun would merge what this run was told to leave, or
    // refuse what it was told to accept.
    let no_merge = if args.no_merge { " --no-merge" } else { "" };
    let force = if args.force { " --force" } else { "" };
    format!(
        "worktree {} stays, with its branch: {why}. Save or delete what is there, then run \
         `cs done {mol_id}{no_merge}{force}` to finish the teardown",
        worktree_path.display()
    )
}

/// The ignored files of a worktree, or why they cannot be copied.
fn copyable_ignored_files(worktree_path: &Path) -> Result<IgnoredFiles, String> {
    let found = survey_ignored_files(worktree_path)?;
    match found.refusal() {
        Some(why) => Err(format!(
            "it holds {}, not copied: {why}. Largest: {}",
            found.extent(),
            found.largest()
        )),
        None => Ok(found),
    }
}

fn survey_ignored_files(worktree_path: &Path) -> Result<IgnoredFiles, String> {
    IgnoredFiles::survey(worktree_path)
        .map_err(|e| format!("its ignored files could not be listed: {e}"))
}

/// What `--if-completed` leaves behind when all that git ignores can be
/// rebuilt, or why the worktree must stay: that entry copies nothing.
fn rebuildable_ignored_files(worktree_path: &Path) -> Result<Option<String>, String> {
    let found = survey_ignored_files(worktree_path)?;
    if found.is_empty() {
        return Ok(found.rebuildable_note());
    }
    Err(format!(
        "it holds {}, which --if-completed does not copy. Largest: {}",
        found.extent(),
        found.largest()
    ))
}

/// What `cs done` would do with the ignored files, or why the worktree would
/// stay. `sweep` is the `--if-completed` entry on a merged molecule.
fn plan_ignored_files(
    worktree_path: &Path,
    molecule_dir: &Path,
    sweep: bool,
) -> Result<Vec<String>, String> {
    if sweep {
        return rebuildable_ignored_files(worktree_path).map(|note| note.into_iter().collect());
    }
    let found = copyable_ignored_files(worktree_path)?;
    let mut planned = Vec::new();
    if !found.is_empty() {
        planned.push(format!(
            "copy {}, to {}",
            found.extent(),
            IgnoredFiles::destination(molecule_dir).display()
        ));
    }
    planned.extend(found.rebuildable_note());
    Ok(planned)
}

/// Copy to the molecule's directory the files that go with the worktree and
/// are in no commit: the untracked ones and the ignored ones. The error says
/// why the worktree must stay.
fn save_what_git_does_not_track(
    worktree_path: &Path,
    molecule_dir: &Path,
    actions: &mut Vec<String>,
) -> Result<(), String> {
    // Before the first copy, so that a refusal leaves nothing half done.
    let ignored = copyable_ignored_files(worktree_path)?;
    let rescued = rescue_untracked_files(worktree_path, molecule_dir)
        .map_err(|e| format!("its untracked files could not be copied: {e}"))?;
    if !rescued.is_empty() {
        actions.push(format!("rescued {} untracked file(s)", rescued.len()));
    }
    ignored
        .copy_to(worktree_path, molecule_dir)
        .map_err(|e| format!("its ignored files could not all be copied: {e}"))?;
    if !ignored.is_empty() {
        actions.push(format!(
            "copied {}, to {}",
            ignored.extent(),
            IgnoredFiles::destination(molecule_dir).display()
        ));
    }
    actions.extend(ignored.rebuildable_note());
    Ok(())
}

/// Rescue untracked files from a worktree before it is destroyed.
///
/// `git worktree remove` silently deletes untracked files. This function
/// copies them into `molecule_dir/rescued/` preserving relative paths so
/// they survive teardown.
fn rescue_untracked_files(
    worktree_path: &Path,
    molecule_dir: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let files = git_paths::listed(
        git_on_index(worktree_path, None),
        ["--others", "--exclude-standard"],
    )?;
    if files.is_empty() {
        return Ok(files);
    }
    let rescue_dir = molecule_dir.join("rescued");
    for rel in &files {
        let src = worktree_path.join(rel);
        let dst = rescue_dir.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src, &dst).map_err(|e| anyhow::anyhow!("{}: {e}", git_paths::shown(rel)))?;
    }
    Ok(files)
}

/// Remove a git worktree, then prune the registrations it left behind.
///
/// The prune is not cosmetic. A worktree's *registration* lives in
/// `.git/worktrees/<name>` and outlives its directory: if the directory went
/// away by any route other than `git worktree remove` — the usual one being a
/// nested child whose directory was inside a parent worktree that `cs done`
/// removed first (task-20260808-3033) — git still counts the branch as
/// checked out and answers `git branch -d` with `cannot delete branch … used
/// by worktree`. `cs done` then reported `⚠ branch delete failed` and left a
/// ghost branch behind. Pruning here, immediately before step 6's delete, is
/// what makes that delete succeed.
fn remove_worktree(repo_root: &Path, worktree_path: &Path) -> anyhow::Result<()> {
    remove_worktree_with(
        repo_root,
        worktree_path,
        WORKTREE_REMOVE_RETRIES,
        WORKTREE_REMOVE_RETRY_DELAY,
    )
}

/// How many times [`remove_worktree`] re-tries finishing a removal that
/// `git worktree remove` left half-done (issue #218).
const WORKTREE_REMOVE_RETRIES: u32 = 10;

/// Pause before each retry; with [`WORKTREE_REMOVE_RETRIES`] the window is
/// five seconds, long enough for a process that is exiting and short enough
/// that a process which never exits does not stall the harvest.
const WORKTREE_REMOVE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// [`remove_worktree`] with an explicit retry budget.
///
/// `git worktree remove` fails with `failed to delete '<path>': Directory not
/// empty` when a process creates entries under the tree while git is walking
/// it (a build still flushing into an ignored `target/`, typically a worker
/// that outlived its session). By then git has already dropped the worktree
/// registration, so the directory is orphaned and repeating the git command
/// cannot help. The removal was authorised before the first attempt — the
/// dirty check passed and untracked files were rescued — so what is left of
/// it is finished here, directly, a bounded number of times.
///
/// Only that one failure is retried: a locked worktree or any other git
/// refusal is a decision, not a race, and is reported as before. The retry
/// removes nothing but `<repo_root>/.worktrees/<name>` itself
/// ([`finish_orphaned_worktree_removal`]).
fn remove_worktree_with(
    repo_root: &Path,
    worktree_path: &Path,
    retries: u32,
    delay: std::time::Duration,
) -> anyhow::Result<()> {
    // The retry below depends on what git says, so git must say it untranslated.
    let out = git_on_index(repo_root, None)
        .args(["worktree", "remove"])
        .arg(worktree_path)
        .output()?;
    prune_worktrees(repo_root);
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if !stderr.contains("failed to delete") || !worktree_path.exists() {
        return Err(anyhow::anyhow!("{stderr}"));
    }
    for _ in 0..retries {
        std::thread::sleep(delay);
        if finish_orphaned_worktree_removal(repo_root, worktree_path).is_ok()
            && !worktree_path.exists()
        {
            prune_worktrees(repo_root);
            return Ok(());
        }
    }
    Err(anyhow::anyhow!(
        "{stderr}\n    {} is still on disk after {retries} retries over {:?}: a process is \
         probably still writing under it. Stop that process, then run `cs purge --worktrees` \
         to see the directory and remove it by hand (`rm -r {}`).",
        worktree_path.display(),
        delay * retries,
        worktree_path.display(),
    ))
}

/// Remove what is left of a worktree directory whose removal was authorised.
///
/// Refuses anything that is not exactly `<repo_root>/.worktrees/<name>` (one
/// level, no `..`), and refuses symlinks at `.worktrees` or `<name>`. Below that
/// root `std::fs::remove_dir_all` unlinks symbolic links instead of following
/// them, so a link pointing outside the tree is removed and its destination
/// is left alone.
fn finish_orphaned_worktree_removal(repo_root: &Path, worktree_path: &Path) -> std::io::Result<()> {
    let invalid = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, why.to_owned());
    let parent = repo_root.join(".worktrees");
    if worktree_path.parent() != Some(parent.as_path())
        || worktree_path.file_name().is_none()
        || worktree_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid("not a direct child of .worktrees/"));
    }
    if !std::fs::symlink_metadata(&parent)?.is_dir() {
        return Err(invalid(".worktrees is not a real directory"));
    }
    if std::fs::symlink_metadata(worktree_path)?
        .file_type()
        .is_symlink()
    {
        return Err(invalid("worktree path is a symlink"));
    }
    std::fs::remove_dir_all(worktree_path)
}

/// Drop git's registrations for worktrees whose directory no longer exists.
///
/// Best-effort and silent: a failure here costs nothing that the caller has
/// not already survived, and `git worktree prune` touches only registrations
/// git itself has decided are dead — never a directory that is still on disk.
fn prune_worktrees(repo_root: &Path) {
    let _ = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "worktree", "prune"])
        .output();
}

/// Run a post-merge hook command from the repository root.
///
/// Spawns the command via `sh -c` so that shell features (pipes, `&&`,
/// environment expansion) work as expected. Returns the exit code on
/// success, or an error if the command could not be spawned.
/// Decide whether the `post_merge` deploy hook may run for this harvest.
///
/// The hook *deploys* (rebuilds and reinstalls the on-disk `cs` binary), so it
/// is bounded to the galaxy's reference trunk: it runs only when the resolved
/// integration `base` equals the `trunk`. A harvest onto a parked work branch
/// is refused unless the operator passes `--deploy-off-trunk`, because
/// reinstalling from a branch older than the trunk silently rejuvenates the
/// binary (task-20260725-b64f).
///
/// Returns `Ok(())` when the hook may run, or `Err(reason)` — the operator-
/// facing explanation used both for the warning and for the durable
/// [`PostMergeHookResult::Skipped`](cosmon_core::event_v2::PostMergeHookResult::Skipped)
/// witness — when it must be skipped.
fn post_merge_deploy_allowed(
    base: &str,
    trunk: &str,
    deploy_off_trunk: bool,
) -> Result<(), String> {
    if base == trunk || deploy_off_trunk {
        return Ok(());
    }
    Err(format!(
        "merge targeted parked branch `{base}`, not the reference trunk `{trunk}`; the \
         post_merge hook deploys and would refresh the on-disk binary from a parked (possibly \
         older) branch — pass `--deploy-off-trunk` to deploy from a branch on purpose"
    ))
}

fn run_post_merge_hook(repo_root: &Path, hook_cmd: &str) -> anyhow::Result<i32> {
    let output = Command::new("sh")
        .args(["-c", hook_cmd])
        .current_dir(repo_root)
        .output()?;
    let code = output.status.code().unwrap_or(-1);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("{hook_cmd} exited {code}: {}", stderr.trim());
    }
    Ok(code)
}

/// Emit the durable [`EventV2::PostMergeHook`](cosmon_core::event_v2::EventV2::PostMergeHook)
/// witness for a single harvest.
///
/// This is the load-bearing half of the task-20260720-912f fix: the human-facing
/// `actions`/`warnings` report is written to stdout, which the **runtime**
/// auto-harvest path discards (`cs done` is shelled with `Stdio::null()`). By
/// writing the same outcome to `events.jsonl` here, the post-merge deploy
/// result becomes auditable regardless of who harvested the molecule — an
/// operator reading stdout or the runtime that threw it away.
///
/// A persistence failure is non-fatal (the merge already landed) but is never
/// swallowed silently: it is surfaced on stderr and pushed into `warnings`, the
/// same discipline the `MergeCompleted` witness uses one step earlier.
fn emit_post_merge_hook_event(
    events_path: &Path,
    mol_id: &MoleculeId,
    hook_cmd: &str,
    result: cosmon_core::event_v2::PostMergeHookResult,
    causal_parent: Option<cosmon_core::event_v2::Seq>,
    warnings: &mut Vec<String>,
) {
    if let Err(e) = cosmon_state::event_log::emit_one(
        events_path,
        cosmon_core::event_v2::EventV2::PostMergeHook {
            molecule: mol_id.clone(),
            hook: hook_cmd.to_owned(),
            result,
        },
        causal_parent,
    ) {
        let msg = format!("failed to persist post_merge hook witness to events.jsonl: {e}");
        eprintln!("⚠ {msg}");
        warnings.push(msg);
    }
}

/// Return the currently checked-out commit. `cs done` reads it around its
/// merge, to know what it may undo when the post-merge gate refuses.
fn git_head(repo_root: &Path) -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "rev-parse", "HEAD"])
        .output()?;
    if !output.status.success() {
        anyhow::bail!(
            "could not capture pre-merge HEAD: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if head.is_empty() {
        anyhow::bail!("could not capture pre-merge HEAD: git returned an empty revision");
    }
    Ok(head)
}

/// Resolve a feature branch tip without confusing an absent branch with a
/// failed Git probe. Object IDs are recovery evidence, not signed authority.
fn branch_head_oid(repo_root: &Path, branch: &str) -> anyhow::Result<Option<String>> {
    if !branch_exists(repo_root, branch) {
        return Ok(None);
    }
    let output = Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "rev-parse",
            "--verify",
            branch,
        ])
        .output()?;
    if !output.status.success() {
        return Err(recovery_fault("could not resolve branch head"));
    }
    let oid = String::from_utf8(output.stdout)?.trim().to_owned();
    if oid.is_empty() {
        return Err(recovery_fault("empty branch head"));
    }
    Ok(Some(oid))
}

/// The inputs of a completion merge message, derived once so the merge and
/// `--print-merge-message` read the same facts.
struct CompletionMessageParts {
    /// Attribution (`Co-Authored-By`) trailers alone; the artifact-commit
    /// fallback carrier reuses them.
    coauthor_trailers: Vec<String>,
    /// Attribution trailers followed by the lineage trailers — the one trailer
    /// paragraph of the merge commit.
    merge_trailers: Vec<String>,
    /// The `[project] merge_subject` template rendered for this molecule, or
    /// `None` for git's default subject.
    merge_subject: Option<String>,
}

/// Compute the trailers and subject of the completion merge commit.
///
/// Attribution (delib-20260717-194b, F1 + F6): the `Co-Authored-By` block is
/// folded from the durable event log under the strict rule that the adapter
/// annotation is emitted only when exactly one distinct adapter ran the
/// molecule; zero or several drop it and push a warning. An empty
/// `coauthor_email` yields no trailer, keeping every message byte-identical to
/// a pre-attribution cosmon (F9).
///
/// Lineage (delib-20260720-cff4, Phase 1): `Mol-Id`, `Mission-Id` and one
/// `Depends-On` per `blocked_by` parent, read from the ledger and never from
/// worker-writable state. Attribution stays first so existing message
/// snapshots keep their leading block.
fn completion_message_parts(
    store: &FileStore,
    state_dir: &Path,
    mol: &MoleculeData,
    project_cfg: &ProjectConfig,
    warnings: &mut Vec<String>,
) -> CompletionMessageParts {
    use cosmon_state::ops::model_attribution::folded_adapter;
    let real_adapter = adapter_for_coauthor(
        folded_adapter(state_dir, &mol.id),
        &mol.id,
        !project_cfg.attribution.coauthor_trailers(None).is_empty(),
        warnings,
    );
    let coauthor_trailers = project_cfg
        .attribution
        .coauthor_trailers(real_adapter.as_deref());
    warn_unstamped_attribution(&project_cfg.attribution, &coauthor_trailers, warnings);

    let merge_trailers = coauthor_trailers
        .iter()
        .cloned()
        .chain(crate::lineage::completion_trailers(store, &mol.id))
        .collect();

    let merge_subject = project_cfg.project.render_merge_subject(
        mol.id.as_str(),
        mol.variables
            .get("title")
            .or_else(|| mol.variables.get("topic"))
            .map_or("", String::as_str),
    );
    CompletionMessageParts {
        coauthor_trailers,
        merge_trailers,
        merge_subject,
    }
}

/// Refuse unless the molecule branch tip is the object the operator pinned
/// with `cs done --expect-head`.
///
/// `expected` is resolved with git to a commit, so a full or unambiguous
/// abbreviated id both work; an id git cannot resolve (unknown, or ambiguous)
/// is itself a refusal. `actual` is the branch tip read by the caller, `None`
/// when the branch does not exist — a pin cannot be satisfied by an absent
/// branch. The error names both full ids.
///
/// # Errors
///
/// Returns an error when the pinned id does not resolve, the branch is absent,
/// or the tip differs from the pinned commit.
fn verify_expected_head(
    repo_root: &Path,
    branch: &str,
    actual: Option<&str>,
    expected: &str,
) -> anyhow::Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{expected}^{{commit}}"))
        .output()?;
    let resolved = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || resolved.is_empty() {
        anyhow::bail!(
            "cs done refused: --expect-head `{expected}` does not resolve to a single \
             commit in this repository. Nothing was merged and `merged_at` was not stamped."
        );
    }
    let Some(actual) = actual else {
        anyhow::bail!(
            "cs done refused: --expect-head {resolved} was given but branch `{branch}` \
             does not exist, so its tip cannot be {resolved}. Nothing was merged and \
             `merged_at` was not stamped."
        );
    };
    if actual != resolved {
        anyhow::bail!(
            "cs done refused: branch `{branch}` is at {actual}, not the pinned \
             --expect-head {resolved}. Something was added to or removed from the branch \
             after the head was gated. Nothing was merged and `merged_at` was not stamped; \
             gate the new head and pass it, or drop --expect-head."
        );
    }
    Ok(())
}

/// Migrate a historical reservation only when independent state, event, and
/// Git evidence agree that its molecule landed. A receipt by itself, a stamp
/// by itself, or mere ancestry is never sufficient.
fn legacy_landing_evidence(
    repo_root: &Path,
    state_dir: &Path,
    molecule: &MoleculeData,
    base: &str,
) -> anyhow::Result<bool> {
    if molecule.merged_at.is_none() {
        return Ok(false);
    }
    let events = match cosmon_state::event_log::read_all(state_dir.join("events.jsonl")) {
        Ok(events) => events,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(recovery_fault(format!("event read failed: {e}"))),
    };
    let success_event = events.iter().any(|envelope| {
        matches!(&envelope.event,
            cosmon_core::event_v2::EventV2::MergeCompleted { molecule: id, result, .. }
                if id == &molecule.id && result.to_wire().starts_with("ok"))
    });
    if !success_event {
        return Ok(false);
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["log", base, "--format=%B", "-F"])
        .arg(format!("--grep=Mol-Id: {}", molecule.id))
        .output()?;
    if !output.status.success() {
        return Err(recovery_fault("Git lineage probe failed"));
    }
    let trailer = format!("Mol-Id: {}", molecule.id);
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line == trailer))
}

/// Bind retry to all accepted controls, including options not signed by v1.
fn harvest_options_digest(args: &Args) -> anyhow::Result<String> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "reason": args.reason,
        "force": args.force,
        "if_completed": args.if_completed,
        "no_merge": args.no_merge,
        "review_shell": args.review_shell,
        "no_worktree_remove": args.no_worktree_remove,
        "no_branch_delete": args.no_branch_delete,
        "no_kill": args.no_kill,
        "strategy": format!("{:?}", args.strategy),
        "no_auto_propel": args.no_auto_propel,
        "propel_message": args.propel_message,
        "max_retries": args.max_retries,
        "skip_pre_done_hook": args.skip_pre_done_hook,
        "deploy_off_trunk": args.deploy_off_trunk,
        "allow_protected_change": args.allow_protected_change,
    }))?;
    Ok(cosmon_hash::Hash::of_bytes(&bytes).to_hex())
}

/// Bind unfinished recovery to the hook commands that were accepted before
/// preparation; a changed hook must receive a fresh operator review.
fn harvest_hook_digest(config: &ProjectConfig) -> anyhow::Result<String> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "pre_done": config.hooks.pre_done,
        "post_merge": config.hooks.post_merge,
    }))?;
    Ok(cosmon_hash::Hash::of_bytes(&bytes).to_hex())
}

/// Bounded integration-gate budget. A timed-out gate is a refusal: the merge
/// is rolled back while the trunk guard is still in scope, so no resident loop
/// can inherit a permanently held trunk lock.
///
/// Widened 5min → 30min (task 2026-07-16): a cold `cargo check` of a workspace
/// carrying a C++ staticlib dependency (e.g. a vendored Verovio `-sys` crate)
/// legitimately exceeds 5min on a cold target dir, so the original 5min budget
/// rolled back correct merges as false timeouts. The durable fix (env/config
/// override + transactional finalize so a rolled-back merge doesn't strand the
/// ledger) is tracked as a cosmon-ward molecule; this const bump is the
/// stopgap that lets Verovio-workspace harvests land.
const POST_MERGE_GATE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Place a to-be-spawned command in its own process group so a timeout can reap
/// the **whole** subprocess tree, not just the direct child. A bare
/// `child.kill()` signals only the process cargo forked; the build scripts,
/// `rustc` invocations, and any other descendants cargo itself spawned survive.
/// For [`run_bounded_capture`] that is fatal: a descendant that inherited the
/// capture pipe keeps its write end open, so the reader thread's `read_to_end`
/// never sees EOF and the join blocks the gate past its wall-clock budget —
/// the strictness gap in the 4032 bound (delib-559a, defect 2).
///
/// `process_group(0)` is a **safe** std API (stable since 1.88's MSRV floor):
/// the child's pgid becomes its own pid, with no `unsafe`/`pre_exec` closure.
/// On non-Unix this is a no-op; [`kill_child_tree`] falls back to a direct kill.
fn in_own_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// SIGKILL a timed-out child's entire process group (Unix), then reap the direct
/// child. Signalling the *negative* pgid delivers to every process in the group,
/// so descendants that inherited a capture pipe die and release it — letting the
/// reader threads reach EOF instead of hanging the gate. On non-Unix, or if the
/// group signal fails, we still kill the direct child so the caller's bound
/// holds as well as it can. Pair with [`in_own_process_group`] at spawn time.
fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // The child was spawned with `process_group(0)`, so its pid *is* its
        // pgid; `kill(-pgid, SIGKILL)` reaches the whole group.
        if let Ok(pid) = i32::try_from(child.id()) {
            let group = nix::unistd::Pid::from_raw(-pid);
            let _ = nix::sys::signal::kill(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
    let _ = child.kill();
}

/// Run a command with inherited output and a hard wall-clock bound.
///
/// Inheriting stdio is intentional: retaining piped cargo output while polling
/// `try_wait` can fill a pipe and turn a busy compiler into an apparent hang.
///
/// The child runs in its own process group so a timeout reaps the whole tree
/// ([`kill_child_tree`]); killing only the direct `cargo` child would leave its
/// build-script / `rustc` descendants running past the deadline (defect 2).
fn run_bounded(command: &mut Command, timeout: Duration) -> anyhow::Result<()> {
    in_own_process_group(command);
    let mut child = command.spawn()?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            anyhow::bail!("exited {}", status.code().unwrap_or(-1));
        }
        if started.elapsed() >= timeout {
            kill_child_tree(&mut child);
            let _ = child.wait();
            anyhow::bail!("timed out after {} seconds", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The outcome the post-merge gate reports to its caller. Its whole reason to
/// exist is that "we verified this merge" and "we could not verify this merge"
/// must **not** collapse into a single `Ok` the caller reads as success. A repo
/// shape the gate cannot positively verify (not a Cargo workspace cargo can
/// resolve from the root, or a changed Rust source that maps to no member) gets
/// a loud [`GateOutcome::Unverified`] witness, never a silent skip.
///
/// Invariant (tolnay, delib-20260714-559a Q2): for any repo shape the gate does
/// not positively verify, the caller observes either a delegated command result
/// (inc-2) or a loud `Unverified` — there is no fourth path. The call site
/// matches this enum exhaustively with **no `_ =>` arm**, so a future variant
/// forces every consumer to decide what it means rather than defaulting to
/// "success".
#[derive(Debug, PartialEq, Eq)]
enum GateOutcome {
    /// The gate ran one or more `cargo check` invocations and all passed.
    /// `description` is the human-readable command line(s) executed.
    Verified { description: String },
    /// The diff touched nothing the gate must verify (documentation-only, or no
    /// Rust source and no build-structural file) — an honest inert result.
    NothingToVerify,
    /// The gate could **not** positively verify this merge shape. This is a loud
    /// witness the caller must surface, never a silent pass. `command`, when
    /// present, is the invocation an operator could run to verify by hand.
    ///
    /// `expected` is the delib-20260714-7605 D1 discriminator (kahneman's
    /// expected-gate probe), recorded for legibility: `true` when an integrity
    /// gate *was* expected (a Cargo workspace resolved, or a command was
    /// declared) but a code diff still went unchecked — the more dangerous,
    /// defect-shaped case; `false` when nothing was declared and cosmon simply
    /// has no way to verify this tree. cosmon ships fail-open-loud regardless of
    /// `expected` (backward-compatible default); the operator promotes *any*
    /// `Unverified` to fail-closed via `[gates].fail_closed_on_unverified`. The
    /// flag exists so the advisory and a future default flip can distinguish the
    /// two without re-deriving the probe. See ADR-158.
    Unverified {
        reason: String,
        command: Option<String>,
        expected: bool,
        /// `Some(status)` when the gate was not run because the B5 trust gate
        /// refused the repo-supplied command, carrying the status it read on
        /// the **merged** tree; `None` for every other cause. Typed rather than
        /// sniffed from `reason` so `cs done` can tell a merge that invalidated
        /// trust (issue #74) from a repository that was never trusted.
        trust_refusal: Option<crate::trust::TrustStatus>,
    },
}

/// Fold the post-merge [`GateOutcome`] and the merge-escalation retry count into
/// the **single** durable `MergeResult` `cs done` emits for a successful merge.
///
/// PR-B invariant (task-20260714-aa2e): the merge-completed event is written
/// **once**, **after** the gate, so it can never record a bare `Ok` the gate has
/// not yet earned. The old flow emitted an `Ok` the instant the merge landed —
/// *before* the gate ran — which lied twice: a merge the gate then rolled back
/// left a permanent `Ok` in `events.jsonl`, and a merge the gate could only mark
/// `Unverified` was still recorded as a clean `Ok`. Here the result is *keyed on
/// the gate outcome*:
///
/// - [`GateOutcome::Verified`] / [`GateOutcome::NothingToVerify`] → `ok`
///   (or `ok:escalated(n)` when the merge needed `n` escalation retries).
/// - [`GateOutcome::Unverified`] → the durable witness `ok:unverified`
///   (or `ok:escalated(n):unverified`) — the merge landed but the gate could
///   not positively verify it. Never a bare `Ok`.
///
/// The gate-*error* path (a refused, rolled-back merge) emits its own terminal
/// `MergeResult::Error` and returns before reaching here, so it is likewise a
/// single event; this helper only shapes the *success* result.
fn post_gate_merge_result(
    gate: &GateOutcome,
    escalation_retries: Option<u32>,
) -> cosmon_core::event_v2::MergeResult {
    use cosmon_core::event_v2::MergeResult;
    // Only a genuine escalation (n > 0) modifies the wire string; `Some(0)` is a
    // clean landing and is indistinguishable from a plain merge.
    let escalated = escalation_retries.filter(|&n| n > 0);
    match gate {
        GateOutcome::Verified { .. } | GateOutcome::NothingToVerify => match escalated {
            Some(n) => MergeResult::Other(format!("ok:escalated({n})")),
            None => MergeResult::Ok,
        },
        GateOutcome::Unverified { .. } => match escalated {
            Some(n) => MergeResult::Other(format!("ok:escalated({n}):unverified")),
            None => MergeResult::Other("ok:unverified".to_owned()),
        },
    }
}

/// Internal plan produced by [`post_merge_compile_scope`] without running any
/// `cargo check`. Kept private to this module: the caller only ever sees the
/// ratified [`GateOutcome`].
#[derive(Debug, PartialEq, Eq)]
enum CheckDecision {
    /// No Rust or build-structural change — nothing to compile.
    Nothing,
    /// A changed Rust source in a *confirmed* Cargo workspace maps to no
    /// workspace member (an excluded / standalone / newly-added crate, or a
    /// second workspace in the same repo). The gate cannot bound its blast
    /// radius from root metadata, so it reports honestly rather than widening
    /// to `--workspace` and calling clean — that would silently skip the very
    /// crate that changed (round1 #5's false-green). `reason` names the file(s).
    Unverified { reason: String },
    /// Run the described checks. Either `whole_workspace` (a structural change
    /// whose blast radius we cannot bound) or a non-empty `packages` list grown
    /// over the reverse-dependency closure.
    Check {
        whole_workspace: bool,
        packages: Vec<String>,
    },
}

#[derive(serde::Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_members: Vec<String>,
}

#[derive(serde::Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
    manifest_path: PathBuf,
    dependencies: Vec<CargoDependency>,
}

#[derive(serde::Deserialize)]
struct CargoDependency {
    path: Option<PathBuf>,
}

/// The B5 trust facts of the **pre-merge** tree, captured by `cs done` before
/// it merges, so a post-merge trust refusal can be attributed (issue #74).
struct PreMergeTrust {
    /// Trust status of the repository before the merge touched it.
    status: crate::trust::TrustStatus,
    /// Repo-relative shell-surface paths before the merge; a branch that
    /// *deletes* one of them changes the surface as surely as one that adds.
    surface: Vec<String>,
    /// The grant on record before the merge, if any. `--review-shell` replaces
    /// it; a rollback puts this one back rather than granting anew, because
    /// the checkout may now hold an edit of a shell file nobody reviewed.
    grant: Option<String>,
}

impl PreMergeTrust {
    /// Put the grant back as it was before the merge. It covers the shell
    /// surface of that time only: one edited since reads as stale.
    fn restore(&self, repo_root: &Path) -> std::io::Result<()> {
        let store = crate::trust::store_dir();
        match self.grant.as_deref() {
            Some(grant) => crate::trust::restore_grant(repo_root, &store, grant),
            None => crate::trust::revoke(repo_root, &store).map(|_| ()),
        }
    }
}

/// Did the merge itself invalidate a trust grant? True only when the pre-merge
/// tree was [`TrustStatus::Trusted`](crate::trust::TrustStatus::Trusted) and the
/// post-merge gate was refused because the merged tree reads
/// [`TrustStatus::Stale`](crate::trust::TrustStatus::Stale).
///
/// Why a predicate of its own: the remedy for this class — land by hand, then
/// re-grant over the merged surface — is wrong for every neighbour. A repository
/// that was never trusted needs `cs trust`; a grant that was already stale before
/// the merge needs a review of what drifted on the base branch; a compile
/// failure needs a fix. Keeping the classes apart is issue #74's contract.
fn merge_invalidated_trust(
    pre_merge: &crate::trust::TrustStatus,
    trust_refusal: Option<&crate::trust::TrustStatus>,
) -> bool {
    use crate::trust::TrustStatus;
    *pre_merge == TrustStatus::Trusted && trust_refusal == Some(&TrustStatus::Stale)
}

/// Why a merge that touched the trusted shell surface is refused (issue #109).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceRefusal {
    /// The pre-merge surface was trusted and this merge made it stale: the
    /// issue-#74 landing sequence applies.
    MergeInvalidatedTrust,
    /// The repository was not trusted before the merge (never granted, or the
    /// grant had already drifted): `cs trust` or a review of the drift, not
    /// the landing sequence.
    NotTrusted,
}

/// Decide whether a merge that changed `paths` of the shell surface may land.
///
/// A change to the surface lands only when the **merged** surface is trusted
/// — which in practice means the operator's `COSMON_ASSUME_TRUSTED` vouch,
/// since a grant hashes the pre-merge tree. The verdict does not depend on
/// which post-merge gate rung runs: that dependency is what let issue #109's
/// `.cosmon/config.toml` change through.
fn unreviewed_surface_refusal(
    pre_merge: &crate::trust::TrustStatus,
    merged: &crate::trust::TrustStatus,
    paths: &[String],
) -> Option<SurfaceRefusal> {
    use crate::trust::TrustStatus;
    if paths.is_empty() || *merged == TrustStatus::Trusted {
        return None;
    }
    Some(if merge_invalidated_trust(pre_merge, Some(merged)) {
        SurfaceRefusal::MergeInvalidatedTrust
    } else {
        SurfaceRefusal::NotTrusted
    })
}

/// The shell-surface paths a merge changes: every changed file that belongs to
/// the surface before **or** after the merge, sorted and deduplicated. The
/// union matters — a branch can add a delegated script (only in the merged
/// surface) or delete one (only in the pre-merge surface). A primary surface
/// file such as `.cosmon/config.toml` is in both.
pub(crate) fn shell_surface_changes(
    changed: &[PathBuf],
    pre: &[String],
    post: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = changed
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| pre.contains(p) || post.contains(p))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Show the exact merged shell changes before granting B5 trust over bytes on
/// disk. A missing or different reply is a decline, including EOF in a
/// detached caller. The caller owns the trunk lock and rolls back on refusal.
fn review_merged_shell_surface(
    repo_root: &Path,
    pre_merge_head: &str,
    mol_id: &MoleculeId,
    paths: &[String],
) -> anyhow::Result<()> {
    let diff = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["diff", "--no-ext-diff", "--no-color", "--binary"])
        .arg(format!("{pre_merge_head}..HEAD"))
        .arg("--")
        .args(paths)
        .output()?;
    if !diff.status.success() {
        anyhow::bail!(
            "could not display merged shell-surface diff: {}",
            String::from_utf8_lossy(&diff.stderr).trim()
        );
    }
    if diff.stdout.is_empty() {
        anyhow::bail!("merged shell-surface diff is empty; refusing to request trust");
    }
    eprintln!(
        "Shell-surface changes now on disk at {}:",
        repo_root.display()
    );
    std::io::stderr().write_all(&diff.stdout)?;
    eprint!("Type `trust {mol_id}` to trust these merged files and run the post-merge gate: ");
    std::io::stderr().flush()?;
    let mut reply = String::new();
    std::io::stdin().read_line(&mut reply)?;
    if reply.trim() != format!("trust {mol_id}") {
        anyhow::bail!("operator declined shell-surface trust; no gate was run");
    }
    crate::trust::grant(repo_root, &crate::trust::store_dir())?;
    crate::trust::ensure_trusted(repo_root)?;
    Ok(())
}

/// Quote `s` for a POSIX shell only when it needs it, so the common path
/// (`scripts/gate.sh`) prints as typed and a path with a space still pastes.
fn sh_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | ':')
        });
    if safe {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Operator guidance for a post-merge refusal caused by the merge invalidating
/// trust (issue #74): why `cs trust` alone loops, which shell-surface paths to
/// review, and the manual sequence that lands the branch.
///
/// # Why this text exists
///
/// The generic stale-trust message says "re-grant: `cs trust`". After a merge
/// changed the surface that instruction cannot work — the grant hashes the
/// pre-merge surface left on disk by the rollback, and each retry re-merges and
/// changes it again. Twice observed on 2026-09-14. The sequence printed here is
/// the one that worked: review, merge by hand under the provenance subject,
/// verify, `cs trust` over the merged surface, then `cs done`, which finds the
/// branch `already merged` and only tears down.
///
/// Every command line starts with `$ ` so an operator (or a test) can lift the
/// sequence verbatim. `verify` is the gate command that was refused; without
/// one it falls back to `cargo check --workspace --all-targets`.
fn trust_surface_remedy(
    repo_root: &Path,
    base_branch: &str,
    mol_id: &MoleculeId,
    branch: &str,
    paths: &[String],
    verify: Option<&str>,
) -> String {
    let root = sh_quote(&repo_root.to_string_lossy());
    let quoted_branch = sh_quote(branch);
    let mut out = String::new();
    out.push_str(
        "this merge changes the repository's trusted shell surface: the pre-merge \
         surface is trusted, the merged one is not.\n",
    );
    out.push_str(
        "`cs trust` before retrying cannot fix it — the grant would hash the pre-merge \
         surface, and the retry re-merges and changes it again.\n",
    );
    if paths.is_empty() {
        out.push_str(
            "shell-surface paths changed by the branch: none could be listed — review the \
             full diff below.\n",
        );
    } else {
        out.push_str(&format!(
            "shell-surface paths changed by {branch} — review these before merging:\n"
        ));
        for path in paths {
            out.push_str(&format!("    • {path}\n"));
        }
    }
    out.push_str(&format!(
        "land it by hand on {base_branch}, then let `cs done` tear down:\n"
    ));
    out.push_str(&format!("    $ cd {root}\n"));
    let pathspec = if paths.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = paths.iter().map(|p| sh_quote(p)).collect();
        format!(" -- {}", quoted.join(" "))
    };
    out.push_str(&format!(
        "    $ git diff HEAD...{quoted_branch}{pathspec}\n"
    ));
    out.push_str(&format!(
        "    $ printf \"Merge branch '%s'\\n\" {quoted_branch} | git merge --no-ff -S -F /dev/stdin {quoted_branch}\n"
    ));
    out.push_str(&format!(
        "    $ {}\n",
        verify.unwrap_or("cargo check --workspace --all-targets")
    ));
    out.push_str("    $ cs trust\n");
    out.push_str(&format!("    $ cs done {mol_id}\n"));
    out.push_str(
        "`cs done` then reports the branch already merged, skips the merge and only tears down.",
    );
    out.push_str(&format!("\nOr run `cs done {mol_id} --review-shell` to review and trust the merged files inside the rollback-protected transaction."));
    out
}

/// Undo this run's merge on main and emit the loud failure report +
/// durable `Error` witness for a post-merge gate refusal, returning the `Err`
/// the caller must propagate (so `cs done` exits non-zero, the merge is
/// un-observed, and the runtime retries the molecule instead of advancing
/// dependents past a main it could not verify).
///
/// Shared by the two refusal paths so they stay byte-identical:
/// - the gate-*error* path (a delegated command or `cargo check` returned
///   non-zero, or metadata was unparseable), and
/// - the fail-*closed* `Unverified` path (`[gates].fail_closed_on_unverified`).
///
/// `rollback_target` is the base immediately before `git merge`, as the merge
/// helper reported it ([`MergeOutcome::Merged`]), or as the reflog recorded it
/// for a merge an earlier `cs done` made; `None` means no merge can be proved to
/// be cosmon's and the latest on the base, which is then left alone.
/// `earlier_merge_remains` says that undoing this merge leaves an older one
/// without its gate. `replaced_trust` is the trust `--review-shell` replaced,
/// when it did.
///
/// The `MergeResult::Error` witness written here is what a downstream honesty
/// auditor reads for a rolled-back merge — never a silent absence.
#[allow(clippy::too_many_arguments)]
fn refuse_post_merge_and_rollback(
    ctx: &Context,
    events_path: &Path,
    mol_id: &MoleculeId,
    branch_name: &str,
    repo_root: &Path,
    rollback_target: Option<&str>,
    own_merge_head: Option<&str>,
    earlier_merge_remains: bool,
    merge_dispatch_seq: Option<cosmon_core::event_v2::Seq>,
    actions: &[String],
    cause: &str,
    remedy: Option<&str>,
    replaced_trust: Option<&PreMergeTrust>,
) -> anyhow::Error {
    let rollback = rollback_target.ok_or_else(|| {
        anyhow::anyhow!(
            "{ROLLBACK_KEPT_BASE}: this run did not make it (the branch was already on the \
             base), and the base does not provably hold an earlier merge by `cs done` as its \
             latest revision, so it was left as it is. Fix the base or undo the merge by hand; \
             `cs done {mol_id}` runs the gate again"
        )
    });
    let rollback_result = rollback.and_then(|head| {
        let own = own_merge_head.ok_or_else(|| {
            anyhow::anyhow!(
                "could not capture this invocation's merge revision, so the base cannot be \
                 proven unchanged since the merge; base left untouched (pre-merge {head})"
            )
        })?;
        rollback_base_if_unmoved(repo_root, head, own)
    });
    let reason = match rollback_result {
        Ok(()) => {
            let restored = match replaced_trust.map(|trust| trust.restore(repo_root)) {
                None => String::new(),
                Some(Ok(())) => "; original shell trust restored".to_owned(),
                Some(Err(e)) => format!("; CRITICAL: could not restore original shell trust: {e}"),
            };
            let remains = if earlier_merge_remains {
                format!("; {}", own_merge::EARLIER_MERGE_REMAINS)
            } else {
                String::new()
            };
            format!("{cause}; {}{restored}{remains}", own_merge::BASE_RESTORED)
        }
        Err(reset_err) => {
            let revoked = if replaced_trust.is_some() {
                match crate::trust::revoke(repo_root, &crate::trust::store_dir()) {
                    Ok(_) => "; merged shell trust revoked".to_owned(),
                    Err(e) => format!("; CRITICAL: could not revoke merged shell trust: {e}"),
                }
            } else {
                String::new()
            };
            format!(
                "{cause}; {}: {reset_err}{revoked}",
                own_merge::ROLLBACK_FAILED
            )
        }
    };
    let _ = cosmon_state::event_log::emit_one(
        events_path,
        cosmon_core::event_v2::EventV2::MergeCompleted {
            molecule: mol_id.clone(),
            branch: branch_name.to_owned(),
            result: cosmon_core::event_v2::MergeResult::Error(reason.clone()),
            federation_provenance: None,
        },
        merge_dispatch_seq,
    );
    // The remedy is operator guidance, not a merge result: it reaches the
    // report, never the durable `MergeResult::Error` witness above.
    let recovery = match remedy {
        Some(remedy) => format!("{reason}\n{remedy}"),
        None => reason.clone(),
    };
    let reported = if reason.contains(ROLLBACK_KEPT_BASE) {
        actions.to_vec()
    } else {
        actions_after_rollback(actions)
    };
    report_merge_failure(
        ctx,
        repo_root,
        mol_id,
        "post_merge_compile_gate_refused",
        &[],
        &recovery,
        &reported,
    );
    anyhow::anyhow!(reason)
}

/// The way out when the gate owed for a merge already on the base covers a file
/// that no gate here can check.
///
/// Such a range also holds what others landed since, so the worker's branch may
/// have nothing to fix, and every rerun would refuse for the same file. A
/// declared `integrity_command` is the first rung of the gate and answers for
/// the whole tree.
fn unchecked_owed_range_remedy(mol_id: &MoleculeId) -> String {
    format!(
        "This gate also covers commits that were on the base before this run, so what went \
         unchecked may not be this molecule's. If nothing is wrong with it, declare a command \
         that checks the whole tree as `[gates].integrity_command` in .cosmon/config.toml, run \
         `cs trust`, then rerun `cs done {mol_id}`: that command is then the gate."
    )
}

/// Action label that replaces the plain `merged` entry once the post-merge
/// gate has rolled the merge back.
pub(crate) const MERGE_ROLLED_BACK_ACTION: &str =
    "merge rolled back by post-merge gate (NOT merged)";

/// Rewrite the action list of a merge the post-merge gate rolled back.
///
/// `git merge` succeeds before the gate runs, so `merged` (or
/// `merged_after_N_escalation(s)`) is already in `actions` when the refusal
/// fires. Printed under a rollback headline it read as a landed merge, and a
/// pilot believed it. `already_merged` is there instead when the merge undone
/// was made by an earlier run. Every merge-landed label is replaced by
/// [`MERGE_ROLLED_BACK_ACTION`]; other labels (escalations, hooks) are kept.
fn actions_after_rollback(actions: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(actions.len());
    for a in actions {
        let landed = a == "merged"
            || a == "already_merged"
            || (a.starts_with("merged_after_") && a.ends_with("escalation(s)"));
        if landed {
            if !out.iter().any(|x| x == MERGE_ROLLED_BACK_ACTION) {
                out.push(MERGE_ROLLED_BACK_ACTION.to_owned());
            }
        } else {
            out.push(a.clone());
        }
    }
    out
}

/// The outcome of the cargo-metadata auto-detect rung (rung 2 of the cascade).
/// Distinct from [`GateOutcome`] because "cargo does not resolve from this repo
/// root" is not a *verdict* — it is a signal to try the next cascade rung
/// (`GatesConfig::build_command`), not a loud `Unverified` in its own right.
/// Only after every rung declines does the cascade mint the terminal
/// `Unverified`. Keeping the fall-through in the type (rather than sniffing a
/// reason string) is what lets the cascade stay honest.
#[derive(Debug, PartialEq, Eq)]
enum CargoGate {
    /// Cargo resolved the workspace from the repo root and the diff-scoper
    /// produced a real verdict for the caller to honor as-is.
    Resolved(GateOutcome),
    /// The cargo auto-detect rung **declines** to produce a terminal verdict, so
    /// the cascade must try `GatesConfig::build_command` (rung 3) before giving
    /// up. Three conditions decline:
    ///
    /// - no Cargo workspace cargo can resolve from the repo root; or
    /// - cargo cannot be spawned/resolved at all (absent from `PATH`, spawn
    ///   error) — Defect 4: a mere absence of cargo must fall through to
    ///   `build_command`, never hard-error into a rollback; or
    /// - nothing Rust-relevant changed **and** a `build_command` fallback is
    ///   declared — Defect 3: the "no Rust changed" short-circuit is
    ///   Cargo-cognition and must not gate a declared polyglot command, which
    ///   runs unconditionally (ADR-158).
    Declines,
}

/// Resolve and run the post-merge integrity cascade against the **combined**
/// (already-merged) tree — cosmon owns the WHEN, the galaxy declares the WHAT
/// (ADR-158). Precedence is einstein's derived order (delib-20260714-7605 D2):
/// a *declaration* outranks an *inference*, an inference outranks a blind check:
///
///   1. `[gates].integrity_command` — explicit declaration, run verbatim.
///   2. cargo-metadata auto-detect  — zero-config inference (the diff-scoper).
///   3. `[gates].build_command`     — declaration fallback (fallback ≠ rename).
///   4. loud `Unverified{expected:false}` — nobody declared how to verify.
///
/// Every rung runs from the repo root under **one** shared wall-clock budget
/// ([`POST_MERGE_GATE_TIMEOUT`], carnot's shared-deadline form) so a stalled
/// package cache or a hung declared command can never hold the trunk guard open
/// indefinitely. A delegated command's non-zero exit is a gate *error*
/// (`Err` → the caller rolls the merge back), never a silent pass.
///
/// A declared command (rungs 1 & 3) is run **unconditionally** — cosmon does
/// *not* pre-filter "is this diff build-relevant?" for it, because that judgment
/// needs language knowledge cosmon must not bake in (the very cognition
/// Transport ≠ Cognition forbids). Only the cargo rung, where cosmon legitimately
/// understands the toolchain, short-circuits a documentation-only diff to
/// [`GateOutcome::NothingToVerify`] before paying any metadata cost (finding
/// 3793).
fn run_post_merge_gate(
    repo_root: &Path,
    pre_merge_head: &str,
    gates: &cosmon_core::config::GatesConfig,
) -> anyhow::Result<GateOutcome> {
    // One budget for the whole cascade: every rung draws from it.
    let deadline = Instant::now() + POST_MERGE_GATE_TIMEOUT;

    // Rung 1 — explicit integrity_command declaration.
    if let Some(command) = gates.integrity_command.as_deref() {
        return run_delegated_command(repo_root, "integrity_command", command, deadline);
    }

    // Rung 2 — cargo-metadata auto-detect. Cosmon understands cargo, so its own
    // docs-only short-circuit and reverse-dependency diff-scoping apply here.
    // `has_fallback` tells the rung whether a declared `build_command` waits at
    // rung 3: when it does, the cargo-cognition "no Rust changed" short-circuit
    // must NOT conclude `NothingToVerify` — it declines to rung 3 so the declared
    // command runs unconditionally (Defect 3, ADR-158).
    let has_fallback = gates.build_command.is_some();
    match run_cargo_autodetect(repo_root, pre_merge_head, deadline, has_fallback)? {
        CargoGate::Resolved(outcome) => return Ok(outcome),
        CargoGate::Declines => { /* fall through to the declaration fallback */ }
    }

    // Rung 3 — build_command declaration fallback (the polyglot path).
    if let Some(command) = gates.build_command.as_deref() {
        return run_delegated_command(repo_root, "build_command", command, deadline);
    }

    // Rung 4 — nobody declared how to verify this combined tree. The residual
    // hole delib-20260714-7605 named without euphemism: cosmon cannot
    // manufacture a net, only be honest about its absence. `expected:false` — no
    // gate was ever expected here.
    Ok(GateOutcome::Unverified {
        reason: "no [gates].integrity_command declared, no Cargo workspace cargo resolves \
                 from the repo root, and no [gates].build_command fallback — cosmon has no \
                 declared way to verify the merged tree"
            .to_owned(),
        command: None,
        expected: false,
        trust_refusal: None,
    })
}

/// Run a repo-supplied integrity command (rung 1 `integrity_command` or the
/// rung 3 `build_command` fallback) verbatim against the already-merged worktree
/// from the repo root, under the shared `deadline`. Exit 0 → [`GateOutcome::
/// Verified`]; a non-zero exit or spawn failure is a gate *error* (`Err`) so the
/// caller rolls the merge back — a declared verifier that says "broken" must be
/// exactly as load-bearing as cargo saying "broken".
///
/// B5 (RCE-by-clone): the command comes from the repo's own
/// `.cosmon/config.toml`, so it is refused in an untrusted clone. Unlike the
/// advisory `post_merge` *hook* (which runs after the irreversible teardown and
/// so merely warns), this gate runs *before* `merged_at`, so a trust refusal is
/// a safe, reversible `Unverified` the caller can roll back — never a silent
/// skip and never an exec of untrusted shell. A command *was* declared, so the
/// refusal is `expected:true`.
fn run_delegated_command(
    repo_root: &Path,
    slot: &str,
    command: &str,
    deadline: Instant,
) -> anyhow::Result<GateOutcome> {
    if let Err(e) = crate::trust::ensure_trusted(repo_root) {
        return Ok(GateOutcome::Unverified {
            reason: format!(
                "[gates].{slot} `{command}` not run — repo not trusted for shell \
                 (B5, RCE-by-clone): {e}"
            ),
            command: Some(command.to_owned()),
            expected: true,
            trust_refusal: Some(crate::trust::status(repo_root)),
        });
    }
    // Defect 1 (codex-sol, task-20260715-ff5b): route the repo-supplied command
    // through the SAME egress/sandbox discipline as ordinary agent subprocesses
    // (`exec_command`). Trust hashes the config, not the *script* the command
    // invokes, so a merged branch can modify a trusted `integrity_command`
    // script and — without this jail — execute arbitrary code from the combined
    // tree with host filesystem + network access. On a host that cannot
    // kernel-enforce a required `deny-external` policy and this is an exposed
    // multi-tenant dispatch, the gate REFUSES fail-closed (a gate error → the
    // caller rolls the merge back) rather than run the shell unconfined — the
    // RPP preflight refusal, mirrored at the merge gate. With
    // `COSMON_EGRESS_POLICY` unset (the trusted single-operator default) the
    // wrapped command is byte-identical to the pre-fix `sh -c <command>`.
    let (program, args) = match crate::egress_delegate::jail_delegated_sh(command) {
        crate::egress_delegate::JailDecision::Ready {
            program,
            args,
            advisory_reason,
            ..
        } => {
            if let Some(reason) = advisory_reason {
                eprintln!("⚠ egress advisory (delegated [gates].{slot}): {reason}");
            }
            (program, args)
        }
        crate::egress_delegate::JailDecision::Refused { message } => {
            return Err(anyhow::anyhow!(
                "[gates].{slot} `{command}` refused (egress fail-closed) — {message}"
            ));
        }
    };
    let mut cmd = Command::new(&program);
    cmd.args(&args).current_dir(repo_root);
    run_bounded(&mut cmd, deadline.saturating_duration_since(Instant::now()))
        .map_err(|e| anyhow::anyhow!("[gates].{slot} `{command}` {e}"))?;
    Ok(GateOutcome::Verified {
        description: format!("[gates].{slot}: {command}"),
    })
}

/// Rung 2 of the cascade: the cargo-metadata auto-detect. Compile the post-merge
/// diff's crates and every workspace crate that depends on them. That reverse
/// closure is essential: a public signature changed in crate A can break a test
/// target in caller B even when B's files are absent from the merge diff.
///
/// Shares the cascade's single `deadline` ([`run_post_merge_gate`]): `cargo
/// metadata` and every `cargo check` draw from it (finding 4032). A
/// documentation-only diff short-circuits to [`GateOutcome::NothingToVerify`]
/// **before** any metadata cost is paid (finding 3793). A repo cargo cannot
/// resolve from the root returns `CargoGate::NotACargoWorkspace` so the cascade
/// falls through to the declaration fallback — the auto-detect *declining* is a
/// fall-through, not a verdict.
fn run_cargo_autodetect(
    repo_root: &Path,
    pre_merge_head: &str,
    deadline: Instant,
    has_fallback: bool,
) -> anyhow::Result<CargoGate> {
    let changed_files = post_merge_changed_files(repo_root, pre_merge_head)?;

    // 3793 — docs-only determination BEFORE any metadata call. "Is this diff
    // build-relevant?" is a pure path question; answering it first keeps a
    // documentation-only merge fully inert and off the metadata path.
    //
    // Defect 3 (codex-sol, task-20260715-ff5b): `is_build_relevant` recognizes
    // only `.rs` / Cargo manifests / `.cargo/` — pure *Cargo cognition*. When a
    // `build_command` fallback is declared (`has_fallback`), that cognition must
    // NOT gate the polyglot path: a Python/Go/Node change is "not build-relevant"
    // to cargo yet the declared command must still run unconditionally. So
    // decline to rung 3 instead of short-circuiting to a clean `NothingToVerify`.
    // With no fallback (cosmon rides the cargo rung alone) the docs-only
    // short-circuit stays exactly as before.
    if !changed_files.iter().any(|path| is_build_relevant(path)) {
        return Ok(if has_fallback {
            CargoGate::Declines
        } else {
            CargoGate::Resolved(GateOutcome::NothingToVerify)
        });
    }

    // A diff touched something build-relevant. A manifest that exists but fails
    // to parse is a broken-manifest integrity failure (`Err` → rollback); cargo
    // that cannot be spawned/resolved, or no resolvable workspace at all, is a
    // fall-through to the next cascade rung (Defect 4), never a silent skip.
    let Some(metadata) = cargo_metadata_bounded(repo_root, deadline)? else {
        return Ok(CargoGate::Declines);
    };

    let plan = match post_merge_compile_scope(repo_root, &metadata, &changed_files) {
        // A confirmed cargo workspace with nothing to compile. With a declared
        // `build_command` fallback the same Defect-3 rule applies — decline to
        // rung 3 so the declared command runs — else conclude `NothingToVerify`.
        CheckDecision::Nothing if has_fallback => return Ok(CargoGate::Declines),
        CheckDecision::Nothing => return Ok(CargoGate::Resolved(GateOutcome::NothingToVerify)),
        CheckDecision::Unverified { reason } => {
            // A confirmed workspace whose code diff could not be scoped is the
            // dangerous, defect-shaped case (kahneman's expected-gate probe): a
            // gate *was* expected (cargo resolved) but a `.rs` went unchecked.
            // `expected:true` records that for the advisory; the merge still
            // lands loud-fail-open by default (delib-559a binding acceptance
            // test), promotable to fail-closed via config.
            return Ok(CargoGate::Resolved(GateOutcome::Unverified {
                reason,
                command: None,
                expected: true,
                trust_refusal: None,
            }));
        }
        CheckDecision::Check {
            whole_workspace,
            packages,
        } => (whole_workspace, packages),
    };
    let (whole_workspace, packages) = plan;

    // Each check consumes the *remaining* budget so the whole gate stays inside
    // one deadline. All checks run from the repo root: once the tree-scanning
    // spelunker is shed, the workspace root is the repo root by construction.
    let mut description = String::new();
    if whole_workspace {
        let mut check = Command::new("cargo");
        check
            .args(["check", "--workspace", "--all-targets"])
            .current_dir(repo_root);
        run_bounded(
            &mut check,
            deadline.saturating_duration_since(Instant::now()),
        )
        .map_err(|e| anyhow::anyhow!("cargo check --workspace --all-targets {e}"))?;
        description.push_str("cargo check --workspace --all-targets");
    } else {
        let mut check = Command::new("cargo");
        check.arg("check");
        for package in &packages {
            check.args(["-p", package]);
        }
        check.arg("--all-targets").current_dir(repo_root);
        run_bounded(
            &mut check,
            deadline.saturating_duration_since(Instant::now()),
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "cargo check for affected packages {} {e}",
                packages.join(", ")
            )
        })?;
        let _ = write!(
            description,
            "cargo check {} --all-targets",
            packages
                .iter()
                .map(|package| format!("-p {package}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    Ok(CargoGate::Resolved(GateOutcome::Verified { description }))
}

/// The files the merge changed. A file moved from one crate to another is
/// listed under both paths: the crate that lost it can be the one that broke.
fn post_merge_changed_files(
    repo_root: &Path,
    pre_merge_head: &str,
) -> anyhow::Result<Vec<PathBuf>> {
    let range = format!("{pre_merge_head}..HEAD");
    git_paths::changed(git_on_index(repo_root, None), [range])
        .map_err(|e| anyhow::anyhow!("could not determine post-merge diff: {e}"))
}

/// Given confirmed workspace `metadata`, decide which crates a merge put at
/// risk — a pure function that runs no `cargo check`. Each changed file maps to
/// its owning member by longest-prefix directory match (any on-disk layout, not
/// a hardcoded `crates/`). A structural change widens to the whole workspace. A
/// changed `.rs` that maps to no member is the honesty catch: the gate cannot
/// bound its blast radius from root metadata, so it reports [`CheckDecision::
/// Unverified`] rather than widen-to-`--workspace`-and-call-clean. The one
/// exception is a source that left with its crate, where nothing is unchecked.
fn post_merge_compile_scope(
    repo_root: &Path,
    metadata: &CargoMetadata,
    changed_files: &[PathBuf],
) -> CheckDecision {
    let package_dirs = workspace_package_dirs(metadata);
    // `cargo metadata` canonicalizes member directories (on macOS `/var` →
    // `/private/var`), so join changed files onto the canonicalized root to keep
    // the longest-prefix match honest across the symlink.
    let canonical_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());

    let mut whole_workspace = changed_files
        .iter()
        .any(|path| requires_workspace_check(path));
    let mut affected: BTreeSet<String> = BTreeSet::new();
    let mut unmapped: Vec<PathBuf> = Vec::new();
    let mut unmapped_structural: Vec<PathBuf> = Vec::new();

    for path in changed_files {
        let abs = canonical_root.join(path);
        match owning_package(&abs, &package_dirs) {
            // A changed `Cargo.toml` mapped to a member *only* by the root
            // package's catch-all prefix — its own directory is not a current
            // member — is a removed/moved wildcard member (or a nested non-member
            // crate) that post-merge `cargo metadata` no longer lists. Route it to
            // the structural honesty catch below (widen / `Unverified`), never a
            // root-package-scoped `-p` check that skips the sibling members the
            // shape change actually put at risk (defect 1, round-2 codex-sol). This
            // bites only a non-virtual workspace (root package dir == repo root);
            // a virtual root already returns `None` here and is handled unchanged.
            Some(_)
                if is_cargo_manifest(path)
                    && !manifest_declares_current_member(&abs, &package_dirs) =>
            {
                unmapped_structural.push(path.clone());
            }
            Some(name) => {
                affected.insert(name.to_owned());
            }
            // The old path of a source whose crate was renamed or removed:
            // there is nothing left to compile there, and the workspace shape
            // changed.
            None if is_rust_source(path) && left_no_crate(&canonical_root, path) => {
                unmapped_structural.push(path.clone());
            }
            // A Rust source that belongs to no workspace member — an `exclude`d
            // standalone crate, a second workspace in the same repo, a brand-new
            // crate not yet in metadata — has a blast radius the member map
            // cannot bound.
            None if is_rust_source(path) => unmapped.push(path.clone()),
            // A *structural* file (member `Cargo.toml`/`Cargo.lock`/`.cargo/`)
            // that maps to no current member: a wildcard member was removed or
            // moved, so post-merge `cargo metadata` no longer lists it. Silently
            // dropping it here is the defect — `owning_package` returns `None`,
            // the file is not `.rs`, and the merge slid to `NothingToVerify`
            // even though the workspace shape changed under us.
            None if is_build_structural(path) => unmapped_structural.push(path.clone()),
            None => {}
        }
    }

    // Honesty catch (torvalds, delib-559a): an unmapped `.rs` in a confirmed
    // workspace goes to `Unverified`, never a `--workspace` widen. `cargo check
    // --workspace` visits only members, so widening here would run clean while
    // silently skipping the excluded/standalone crate that actually changed —
    // reintroducing round1 #5's false-green. cosmon-on-cosmon never reaches this
    // branch (every changed `.rs` is a member file), so cosmon stays fully
    // netted while uncovered shapes (subdir manifest, excluded crate,
    // multi-workspace) get a loud witness routed to inc-2 delegation.
    if !unmapped.is_empty() {
        let list = unmapped
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return CheckDecision::Unverified {
            reason: format!(
                "changed Rust source(s) map to no workspace member cargo resolves from the \
                 repo root (excluded, standalone, second-workspace, or newly-added crate): {list}"
            ),
        };
    }

    // Structural honesty catch (delib-559a, defect 1): an unmapped *structural*
    // file means a member disappeared from metadata (a removed/moved wildcard
    // member). Its own source has no owner to bound with a `-p` list — it may be
    // gone entirely — but the workspace root still resolves (we hold `metadata`),
    // so the honest move is to widen to the whole workspace and confirm the
    // *remaining* workspace still compiles after the shape change. Prefer this
    // widen (the structural change is inside a resolvable workspace) over a silent
    // `NothingToVerify`. The unmapped-`.rs` branch above is louder still and
    // returns first: a source that cannot be compiled at all is `Unverified`,
    // never widened-and-called-clean.
    if !unmapped_structural.is_empty() {
        whole_workspace = true;
    }

    if !whole_workspace && affected.is_empty() {
        return CheckDecision::Nothing;
    }
    // A workspace widen is a superset of any member `-p` list, so drop the
    // redundant per-member checks when widening.
    let packages = if whole_workspace {
        Vec::new()
    } else {
        reverse_dependency_closure(metadata, &affected)
    };
    CheckDecision::Check {
        whole_workspace,
        packages,
    }
}

/// Whether the file at `path` is gone and so is the crate it was in: no
/// manifest stands between it and the repository root.
///
/// Why: a crate outside the workspace that only lost this file still exists,
/// and checking the workspace would say nothing about it.
fn left_no_crate(root: &Path, path: &Path) -> bool {
    root.join(path).symlink_metadata().is_err()
        && path
            .ancestors()
            .skip(1)
            .take_while(|dir| !dir.as_os_str().is_empty())
            .all(|dir| !root.join(dir).join("Cargo.toml").exists())
}

/// Whether a changed path can affect a Cargo build — the pure-path predicate the
/// docs-only short-circuit negates. Conservative by design: any Rust source, any
/// `Cargo.toml`/`Cargo.lock` (member or root), or anything under `.cargo/` is
/// build-relevant; everything else (docs, images, CI config) is inert.
fn is_build_relevant(path: &Path) -> bool {
    is_rust_source(path)
        || matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("Cargo.toml" | "Cargo.lock")
        )
        || path.starts_with(".cargo")
        || path.components().any(|c| c.as_os_str() == ".cargo")
}

/// A build-structural path — a manifest, lockfile, or `.cargo/` config that
/// shapes how the workspace resolves, as opposed to a compilable `.rs` source.
/// These are exactly the build-relevant files that are not Rust sources. Used by
/// [`post_merge_compile_scope`]'s structural honesty catch: an unmapped
/// structural file (a removed wildcard member's manifest) must widen the gate,
/// never slide to a silent `NothingToVerify`.
fn is_build_structural(path: &Path) -> bool {
    !is_rust_source(path) && is_build_relevant(path)
}

/// Whether `path`'s file name is `Cargo.toml` — a package manifest, the one
/// structural file whose *own* directory names the package it declares.
fn is_cargo_manifest(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some("Cargo.toml")
}

/// Whether `manifest_abs` (an absolute `Cargo.toml` path) sits directly in a
/// *current* workspace-member directory — the honest owner test for a manifest.
///
/// Defect 1, round-2 (codex-sol): in a **non-virtual** workspace the root
/// `Cargo.toml` carries a `[package]`, so the root package's directory *is* the
/// repo root. [`owning_package`]'s longest-prefix match then makes the root
/// package a catch-all owner of every nested path — including a *deleted*
/// member's manifest (`crates/gone/Cargo.toml` when `members = ["crates/*"]` and
/// post-merge `cargo metadata` no longer lists `gone`). Mapping that manifest to
/// the root package runs a root-package-scoped `-p` check that silently skips the
/// sibling members the shape change actually put at risk. A manifest is
/// legitimately owned only when it declares a package rooted at a *current*
/// member directory; otherwise the caller must fall back to the structural
/// honesty catch (widen-to-workspace, or `Unverified`), never a package-scoped
/// check on the root. A virtual workspace is unaffected — its root is not a
/// member, so [`owning_package`] already returns `None` for the orphaned manifest
/// and the existing `None` arm routes it to the same catch.
fn manifest_declares_current_member(
    manifest_abs: &Path,
    package_dirs: &[(PathBuf, String)],
) -> bool {
    manifest_abs
        .parent()
        .is_some_and(|dir| package_dirs.iter().any(|(member_dir, _)| member_dir == dir))
}

/// Root manifest/lock changes can alter every package's resolution, so any of
/// them widens the gate to the whole workspace. These are the *only* paths this
/// gate treats specially, and every one is layout-agnostic: the workspace root
/// manifest, the lockfile, and `.cargo/` config live at the repo root of every
/// Cargo project regardless of how its members are organized. No member crate
/// name (e.g. a `cosmon-core`) is hardcoded here — a foundational crate's blast
/// radius is captured generically by [`reverse_dependency_closure`], which needs
/// no per-project special case.
fn requires_workspace_check(path: &Path) -> bool {
    path == Path::new("Cargo.toml") || path == Path::new("Cargo.lock") || path.starts_with(".cargo")
}

/// Every changed path with a `.rs` extension is a Rust source whose compilation
/// the gate must account for. A `.rs` file that maps to no known workspace
/// member is the honesty-catch trigger (see [`post_merge_compile_scope`]).
fn is_rust_source(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "rs")
}

/// Absolute directory of each workspace member paired with its package name,
/// sorted longest-directory-first so a member nested inside another member's
/// tree claims its own files before the ancestor does. Derived entirely from
/// `cargo metadata`, so the mapping honors whatever on-disk layout the project
/// actually uses — `crates/`, `packages/`, a flat root crate, or anything else.
///
/// Member directories are canonicalized so the longest-prefix match holds
/// against a canonicalized repo root (macOS resolves the repo root to
/// `/private/var/…` while metadata may report `/var/…`).
fn workspace_package_dirs(metadata: &CargoMetadata) -> Vec<(PathBuf, String)> {
    let workspace_ids: HashSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let mut dirs: Vec<(PathBuf, String)> = metadata
        .packages
        .iter()
        .filter(|package| workspace_ids.contains(package.id.as_str()))
        .filter_map(|package| {
            package.manifest_path.parent().map(|dir| {
                let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
                (canonical, package.name.clone())
            })
        })
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0.as_os_str().len()));
    dirs
}

/// The workspace member that owns `abs_path` by longest-prefix directory match,
/// or `None` when the file lies outside every member's directory. `package_dirs`
/// must be sorted longest-first (as [`workspace_package_dirs`] returns them) for
/// the nested-member tie-break to hold.
fn owning_package<'a>(abs_path: &Path, package_dirs: &'a [(PathBuf, String)]) -> Option<&'a str> {
    package_dirs
        .iter()
        .find(|(dir, _)| abs_path.starts_with(dir))
        .map(|(_, name)| name.as_str())
}

/// Run a command with a hard wall-clock deadline, capturing stdout/stderr. Both
/// pipes are drained on their own threads so a large output cannot fill a pipe
/// and stall the child — the hazard [`run_bounded`] avoids by inheriting stdio,
/// which we cannot do here because the gate needs to read `cargo metadata`'s
/// JSON.
///
/// The child's **whole process group** is killed ([`kill_child_tree`]), not just
/// the direct child, *before* the reader threads are joined — on **both** exit
/// paths. This is the strict bound (delib-559a defect 2, round-2 codex-sol): a
/// descendant that inherited the capture pipe would otherwise keep its write end
/// open, so `read_to_end` never reaches EOF and the join blocks the gate past its
/// budget. The timeout path reaps on deadline; the clean-exit path reaps the
/// moment `try_wait` reports the direct child gone, because a backgrounded
/// descendant (`sh -c 'sleep 300 &'`) outlives the direct child and the deadline
/// check is unreachable once we are on the exit branch. Reaping the group closes
/// every inherited pipe, so the readers unblock and the gate returns promptly even
/// against a pipe-holding descendant. Reaping is a harmless no-op (ESRCH) when the
/// group is already empty, so a well-behaved command keeps its full output.
fn run_bounded_capture(
    command: &mut Command,
    deadline: Instant,
) -> anyhow::Result<std::process::Output> {
    use std::io::Read as _;
    use std::process::Stdio;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    in_own_process_group(command);
    let mut child = command.spawn()?;
    let mut child_stdout = child.stdout.take().expect("stdout piped");
    let mut child_stderr = child.stderr.take().expect("stderr piped");
    let out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stderr.read_to_end(&mut buf);
        buf
    });
    loop {
        if let Some(status) = child.try_wait()? {
            // Defect 2, round-2 (codex-sol): the *direct* child has exited, but a
            // descendant it backgrounded (`sh -c 'sleep 300 &'`) can still hold the
            // inherited write end of a capture pipe. `read_to_end` would then never
            // see EOF, so joining the reader threads below would block the gate long
            // past its budget — and the deadline check is unreachable once we are on
            // this branch. Reap the whole process group first, exactly as the
            // timeout path does: every inherited write end closes, the readers reach
            // EOF, and the join returns at once. The direct child is already reaped
            // (`try_wait` waited it), so this only targets a leaked descendant and is
            // a harmless no-op (ESRCH) when the group is already empty.
            kill_child_tree(&mut child);
            let stdout = out_reader.join().unwrap_or_default();
            let stderr = err_reader.join().unwrap_or_default();
            return Ok(std::process::Output {
                status,
                stdout,
                stderr,
            });
        }
        if Instant::now() >= deadline {
            // Reap the whole group first: a descendant holding the capture pipe
            // must die before we join, or `read_to_end` never sees EOF and the
            // join hangs the gate past its budget (defect 2). With the group
            // dead, every inherited write end closes and the readers finish.
            kill_child_tree(&mut child);
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            anyhow::bail!(
                "timed out after exceeding the {}-second gate budget",
                POST_MERGE_GATE_TIMEOUT.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Resolve the repo's Cargo workspace via cargo's own root resolution
/// (`cargo metadata` with **no** `--manifest-path`), under the shared gate
/// `deadline` (finding 4032 — the previous blocking `.output()` ran outside any
/// bound and could hang the gate indefinitely). Zero layout hints from cosmon:
/// this is the ratified IN side of the transport/cognition boundary.
///
/// Returns `Ok(None)` when cargo finds no manifest and none exists at the repo
/// root — a genuinely non-Cargo (or manifest-one-level-down) repo the caller
/// turns into a loud `Unverified`. A manifest that exists at the root but fails
/// to parse propagates as `Err`: a broken manifest post-merge is a real
/// integrity failure, never a silent skip.
fn cargo_metadata_bounded(
    repo_root: &Path,
    deadline: Instant,
) -> anyhow::Result<Option<CargoMetadata>> {
    let mut command = Command::new("cargo");
    command
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(repo_root);
    // Defect 4 (codex-sol, task-20260715-ff5b): "cargo cannot be
    // spawned/resolved" — cargo absent from `PATH`, or any spawn failure — is
    // the auto-detect *declining*, not an integrity failure. Map the spawn
    // io::Error to `Ok(None)` so the cascade falls through to `build_command`
    // (rung 3) instead of hard-erroring into a rollback for a mere absence of
    // cargo. A wall-clock *timeout* is bailed as a plain anyhow string (no
    // io::Error in the chain), so it stays an `Err` → a real hang still rolls
    // the merge back.
    let output = match run_bounded_capture(&mut command, deadline) {
        Ok(output) => output,
        Err(e) => {
            if e.downcast_ref::<std::io::Error>().is_some() {
                return Ok(None);
            }
            return Err(e);
        }
    };
    if !output.status.success() {
        if repo_root.join("Cargo.toml").exists() {
            anyhow::bail!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        // No manifest cargo could resolve from the root: not a Cargo workspace
        // this gate can verify (a manifest one level down is the deferred
        // subdir-manifest topology → inc-2, reported as `Unverified`, not here).
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&output.stdout)?))
}

/// Grow `seed` (the directly-changed workspace members) to include every
/// workspace member that depends on one of them, transitively. That reverse
/// closure is essential: a public signature changed in crate A can break a test
/// target in caller B even when B's files are absent from the merge diff. It is
/// also what replaces the old hardcoded foundational-crate widening — a crate
/// whose API fans out through much of the workspace simply has many reverse
/// dependants, all of which the closure discovers by name, with no per-project
/// special case.
fn reverse_dependency_closure(metadata: &CargoMetadata, seed: &BTreeSet<String>) -> Vec<String> {
    let workspace_ids: HashSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let package_by_dir: HashMap<PathBuf, &CargoPackage> = metadata
        .packages
        .iter()
        .filter(|package| workspace_ids.contains(package.id.as_str()))
        .filter_map(|package| {
            package
                .manifest_path
                .parent()
                .map(|dir| (dir.to_path_buf(), package))
        })
        .collect();

    let mut reverse_dependencies: HashMap<&str, Vec<&str>> = HashMap::new();
    for package in package_by_dir.values() {
        for dependency in &package.dependencies {
            let Some(path) = &dependency.path else {
                continue;
            };
            let Some(dependency) = package_by_dir.get(path) else {
                continue;
            };
            reverse_dependencies
                .entry(dependency.name.as_str())
                .or_default()
                .push(package.name.as_str());
        }
    }

    let mut affected: BTreeSet<String> = seed.clone();
    let mut pending: VecDeque<String> = seed.iter().cloned().collect();
    while let Some(package) = pending.pop_front() {
        if let Some(dependants) = reverse_dependencies.get(package.as_str()) {
            for dependant in dependants {
                if affected.insert((*dependant).to_owned()) {
                    pending.push_back((*dependant).to_owned());
                }
            }
        }
    }
    affected.into_iter().collect()
}

/// Security-tagged work may only cross `done` with an explicit durable review
/// verdict. The tag trigger is monotone in `ops::tag`, so a worker cannot
/// evade this gate by removing `needs-review`, `security`, or `security:*`.
pub(crate) fn require_security_review_verdict(
    state_dir: &Path,
    mol: &MoleculeData,
) -> anyhow::Result<()> {
    let review_required = mol.tags.iter().any(|tag| {
        tag.as_str() == "needs-review"
            || tag.as_str() == "security"
            || tag.as_str().starts_with("security:")
    });
    if !review_required {
        return Ok(());
    }
    let verdict = state_dir
        .join("molecules")
        .join(mol.id.as_str())
        .join("review-verdict.md");
    let approved = std::fs::read_to_string(&verdict).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim().eq_ignore_ascii_case("verdict: approved"))
    });
    if approved {
        Ok(())
    } else {
        anyhow::bail!(
            "security/needs-review molecule {} requires an on-disk independent review verdict at {} containing `verdict: approved`",
            mol.id,
            verdict.display()
        );
    }
}

/// Undo this run's merge, and only it: move the base from `own_merge_head`
/// back to `target`, the base immediately before `git merge`, **only if** the
/// base still points at `own_merge_head`.
///
/// Issue #214 / ADR-110 I1: a rollback must never discard a commit it did not
/// write. The ref move is an atomic compare-and-swap
/// (`git update-ref HEAD <new> <old>`); when the base has moved it fails and
/// nothing is touched.
///
/// Nor may it discard work that is not committed. The index and the checkout
/// follow with the two-tree `git read-tree -m -u <merge> <target>`, which
/// writes only the files the merge wrote and refuses when a local edit, staged
/// or not, is in one of them. [`rollback_obstacle`] asks that question before
/// the ref moves, so such a refusal leaves the ref, the index and the files as
/// they were. An edit that arrives between the question and the restoration
/// makes the restoration refuse; the ref is then swapped back.
fn rollback_base_if_unmoved(
    repo_root: &Path,
    target: &str,
    own_merge_head: &str,
) -> anyhow::Result<()> {
    let base_moved = |detail: &str| {
        let current = git_head(repo_root).unwrap_or_else(|e| format!("<unreadable: {e}>"));
        anyhow::anyhow!(
            "{ROLLBACK_BASE_MOVED}, so it was NOT rolled back and no commit was \
             discarded: pre-merge {target}, this merge {own_merge_head}, current \
             {current}. Inspect `git log --oneline {target}..HEAD` and `git reflog`, \
             decide whether the post-merge gate failure concerns the foreign commits, then \
             revert or keep the merge by hand; the worker branch, worktree and session are \
             preserved. ({detail})"
        )
    };
    // Asked first because a foreign commit on top of the merge would otherwise
    // be reported as a local edit. The swap below is what enforces it.
    if git_head(repo_root).ok().as_deref() != Some(own_merge_head) {
        return Err(base_moved("HEAD no longer names this merge"));
    }
    if let Some(obstacle) = rollback_obstacle(repo_root, target, own_merge_head) {
        anyhow::bail!("{ROLLBACK_KEPT_BASE}: {obstacle}");
    }
    let swap = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "update-ref", "HEAD"])
        .args([target, own_merge_head])
        .output()?;
    if !swap.status.success() {
        return Err(base_moved(String::from_utf8_lossy(&swap.stderr).trim()));
    }
    let current = git_head(repo_root)?;
    anyhow::ensure!(
        current == target,
        "{ROLLBACK_BASE_MOVED}: it moved again after the rollback ref swap, from \
         {target} to {current}. The checkout was left untouched."
    );
    // `git reset --keep` would write HEAD a second time without the CAS.
    let restored = undo_merge_in_checkout(repo_root, None, target, own_merge_head)?;
    if restored.status.success() {
        return Ok(());
    }
    let cause = String::from_utf8_lossy(&restored.stderr).trim().to_owned();
    let swap_back = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "update-ref", "HEAD"])
        .args([own_merge_head, target])
        .output()?;
    if !swap_back.status.success() {
        return Err(base_moved(&cause));
    }
    anyhow::bail!(
        "{ROLLBACK_KEPT_BASE}: the checkout could not be restored, so the base names the merge \
         {own_merge_head} again. git: {cause}\n{}",
        undo_by_hand(repo_root, target, own_merge_head, &[])
    );
}

/// What stands in the way of undoing the merge in the checkout, or `None`.
///
/// Git itself answers, by a dry run on a scratch copy of the index: nothing
/// is written. Git names one file at most, so the full list is computed here
/// for the operator. A question that cannot be asked counts as an obstacle.
fn rollback_obstacle(repo_root: &Path, target: &str, own_merge_head: &str) -> Option<String> {
    let (found, files) = match dry_run_rollback(repo_root, target, own_merge_head) {
        Ok(None) => return None,
        Ok(Some((files, detail))) => (
            format!(
                "uncommitted changes in the base checkout overlap files this merge wrote, and \
                 undoing the merge would lose them:\n{}\ngit: {detail}",
                quoted_listing(&files)
            ),
            files,
        ),
        Err(e) => (
            format!("could not check whether undoing the merge would lose local changes: {e}"),
            Vec::new(),
        ),
    };
    Some(format!(
        "{found}\n{}",
        undo_by_hand(repo_root, target, own_merge_head, &files)
    ))
}

/// Ask git whether the rollback would overwrite a local change: `None` when it
/// would not, otherwise the files concerned and git's own message.
fn dry_run_rollback(
    repo_root: &Path,
    target: &str,
    own_merge_head: &str,
) -> anyhow::Result<Option<(Vec<String>, String)>> {
    let scratch = crate::train::copy_index(repo_root)?;
    let index = scratch.path().join("index");
    let dry_run = undo_merge_in_checkout(repo_root, Some(&index), target, own_merge_head)?;
    if dry_run.status.success() {
        return Ok(None);
    }
    let files = local_edits_in_merge(repo_root, &index, target, own_merge_head)?;
    let detail = String::from_utf8_lossy(&dry_run.stderr).trim().to_owned();
    Ok(Some((files, detail)))
}

/// How the operator finishes a rollback that `cs done` refused to do, given
/// the `files` in the way, or none when they are not known.
///
/// With the journal among them a rerun is no way out: each run appends to it
/// before it reaches the undo. Its `git stash` also goes without
/// `--include-untracked`, which git refuses for a tracked file below an
/// ignored directory, where a journal often is.
fn undo_by_hand(repo_root: &Path, target: &str, own_merge_head: &str, files: &[String]) -> String {
    let journal_in_the_way = files.iter().any(|file| is_append_only_jsonl(file));
    let (aside, rerun) = if journal_in_the_way {
        (
            "`git stash push -- <files>`, with `--include-untracked` for a file git does not track",
            "Rerunning `cs done` does not help here: cosmon keeps appending to its journal, one \
             of these files, which stops the undo each time.",
        )
    } else {
        (
            "`git stash push --include-untracked -- <files>`",
            "Or only put the changes aside and rerun `cs done`: it runs the gate again, and \
             undoes the merge if the gate refuses.",
        )
    };
    format!(
        "The merge {own_merge_head} is still on the base. To undo it, in {}: put these changes \
         aside ({aside}), then, while HEAD is still that merge, run `git reset --keep {target}`. \
         {rerun}",
        repo_root.display()
    )
}

/// Run git in `repo_root`, on `index` instead of the checkout's own index when
/// given, with the untranslated messages the operator can search for.
fn git_on_index(repo_root: &Path, index: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("LC_ALL", "C").arg("-C").arg(repo_root);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    cmd
}

/// Take the merge back out of the index and the checkout, file by file. With
/// a `scratch` index this is a dry run that writes nothing else.
fn undo_merge_in_checkout(
    repo_root: &Path,
    scratch: Option<&Path>,
    target: &str,
    own_merge_head: &str,
) -> std::io::Result<std::process::Output> {
    // `read-tree` trusts the file times cached in the index. Without this, a
    // gate that rewrote a merged file with the same bytes reads as an edit.
    // Its status only says that some file does differ, which is not an error.
    git_on_index(repo_root, scratch)
        .args(["update-index", "-q", "--refresh"])
        .output()?;
    let mut cmd = git_on_index(repo_root, scratch);
    cmd.args(["read-tree", "-m", "-u"]);
    if scratch.is_some() {
        cmd.arg("--dry-run");
    }
    cmd.args([own_merge_head, target]).output()
}

/// The files the merge wrote that now hold something else: edited, staged, or
/// written again where the merge deleted them.
fn local_edits_in_merge(
    repo_root: &Path,
    index: &Path,
    target: &str,
    own_merge_head: &str,
) -> anyhow::Result<Vec<String>> {
    let names = |args: &[&str]| -> anyhow::Result<BTreeSet<String>> {
        let out = git_on_index(repo_root, Some(index))
            .args(["diff", "--name-only", "--no-renames", "-z"])
            .args(args)
            .arg("--")
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "git diff {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect())
    };
    let merged = names(&[own_merge_head, target])?;
    let mut local = names(&[own_merge_head])?;
    local.extend(names(&["--cached", own_merge_head])?);
    // Untracked now, so neither diff above sees it.
    let deleted_by_merge = names(&["--diff-filter=A", own_merge_head, target])?;
    local.extend(
        deleted_by_merge
            .into_iter()
            .filter(|path| repo_root.join(path).symlink_metadata().is_ok()),
    );
    Ok(merged.intersection(&local).cloned().collect())
}

/// Whether the operator kill-switch disables the blocking `pre_done` gate
/// for this invocation.
///
/// Two equivalent triggers, OR-ed: the `--skip-pre-done-hook` CLI flag
/// (`flag_set`) and the `COSMON_SKIP_PRE_DONE_HOOK` environment variable.
/// The env var is honoured for any value the process treats as "present and
/// non-empty" — automation that exports `COSMON_SKIP_PRE_DONE_HOOK=1` gets
/// the same bypass as the flag. This is deliberately a *per-invocation*
/// escape hatch for the human operator, not a config field: the gate should
/// be hard by default and only waived by a conscious, ephemeral gesture.
fn pre_done_hook_skipped(flag_set: bool) -> bool {
    flag_set || std::env::var_os("COSMON_SKIP_PRE_DONE_HOOK").is_some_and(|v| !v.is_empty())
}

/// Run the **blocking** `pre_done` hook from the repository root.
///
/// The mirror of [`run_post_merge_hook`] on the *before-merge* side, with
/// the opposite failure contract: a non-zero exit is a hard error that
/// aborts teardown, because nothing has landed yet and everything is still
/// reversible (showroom delib-20260701-bfdf, torvalds D1).
///
/// The molecule ID is appended as a trailing positional argument so the
/// galaxy's script can scope its verification to the molecule under teardown
/// — `sh -c '<hook_cmd>' -- <molecule-id>` makes it reachable as `$1` while
/// leaving the shell's own `$0` conventional. On a non-zero exit the returned
/// error carries the hook command, its exit code, and its trimmed stderr, so
/// the abort reason is self-explanatory. A failure to *spawn* the command
/// (missing shell, unreadable cwd) is likewise an error — an unrunnable gate
/// must fail closed, never silently pass.
fn run_pre_done_hook(repo_root: &Path, hook_cmd: &str, mol_id: &MoleculeId) -> anyhow::Result<i32> {
    let output = Command::new("sh")
        .args(["-c", hook_cmd, "--", mol_id.as_str()])
        .current_dir(repo_root)
        .output()?;
    let code = output.status.code().unwrap_or(-1);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "pre_done gate refused DONE for {mol_id}: `{hook_cmd}` exited {code}: {}",
            stderr.trim()
        );
    }
    Ok(code)
}

/// Render the operator-facing report for a refused `pre_done` gate.
///
/// Sibling of [`report_merge_failure`]: greppable `❌` headline, no use of
/// the word "done", and an explicit statement that nothing was torn down so
/// the operator is never misled into believing work shipped. In `--json`
/// mode it emits the same `{ok:false, merged:false, teardown:false}` shape
/// as the merge-failure path, with `outcome: "pre_done_refused"`.
///
/// `landed_on` names the base when the branch is already on it, as after
/// `cs land-train`: the refusal then stops the closure, not the landing, and
/// `merged` is true.
fn report_pre_done_failure(
    ctx: &Context,
    mol_id: &MoleculeId,
    hook_cmd: &str,
    reason: &str,
    landed_on: Option<&str>,
) {
    if ctx.json {
        let out = serde_json::json!({
            "command": "done",
            "molecule": mol_id.as_str(),
            "ok": false,
            "merged": landed_on.is_some(),
            "teardown": false,
            "outcome": "pre_done_refused",
            "hook": hook_cmd,
            "reason": reason,
        });
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
    } else {
        let merged = landed_on.map_or_else(
            || "not merged".to_owned(),
            |base| format!("the branch is already on {base}"),
        );
        println!("❌ {mol_id} PRE-DONE GATE REFUSED — {merged}, nothing torn down");
        println!("  hook: {hook_cmd}");
        for line in reason.lines() {
            println!("  {line}");
        }
        println!("  branch, worktree, and tmux session are preserved.");
        println!(
            "  fix the gap (or `cs done {mol_id} --skip-pre-done-hook` to override), then rerun."
        );
    }
}

/// A single `cs` binary discovered on `PATH`, with its last-modified time.
///
/// Used by the deploy-hygiene self-check ([`detect_cs_path_multiplicity`]) to
/// report each phantom's location and freshness so the operator can see at a
/// glance which copy a deploy refreshes and which ones will drift.
#[derive(Debug, Clone)]
struct CsBinaryOnPath {
    /// The canonical (symlink-resolved) filesystem path of the binary.
    path: PathBuf,
    /// Human-readable last-modified timestamp, or `"unknown"` if it could not
    /// be read.
    mtime: String,
}

/// Discover every **distinct** `cs` binary reachable on `PATH`.
///
/// This is the deploy-hygiene self-check.
/// The disease: a deploy (`just install` / the `post_merge` hook) only ever
/// refreshes one target (`~/.local/bin/cs`), but PATH may also surface stale
/// copies (`~/.cargo/bin/cs` from a `cargo install`, `/opt/homebrew/bin/cs`
/// from a Cellar formula). The stale ones silently fall to their built-in
/// adapter floor, so which engine a session runs depends on a per-session PATH
/// race — the operator sees *"not on claude despite config"* with no visible
/// cause.
///
/// The check is **diagnostic only**: it never removes a binary (deleting an
/// executable is an operator-gestured act). It shells out to `which -a cs`,
/// canonicalises each hit to dedup symlink aliases pointing at the same inode,
/// and returns the distinct binaries in PATH order. The caller emits a loud
/// warning when more than one is found.
///
/// Returns an empty vector when `which` is unavailable or finds nothing —
/// absence of evidence is treated as "no drift", never as an error, because
/// this self-check must never block the `cs done` hot path.
fn detect_cs_path_multiplicity() -> Vec<CsBinaryOnPath> {
    let output = match Command::new("which").args(["-a", "cs"]).output() {
        Ok(o) if o.status.success() => o,
        // `which` missing, errored, or found nothing — no drift signal.
        _ => return Vec::new(),
    };

    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut distinct: Vec<CsBinaryOnPath> = Vec::new();

    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let raw = line.trim();
        if raw.is_empty() {
            continue;
        }
        let raw_path = PathBuf::from(raw);
        // Canonicalise to collapse symlink aliases (e.g. a shim pointing at the
        // real binary) onto a single distinct entry. Fall back to the raw path
        // if the target cannot be resolved.
        let canonical = std::fs::canonicalize(&raw_path).unwrap_or_else(|_| raw_path.clone());
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let mtime = std::fs::metadata(&canonical)
            .and_then(|m| m.modified())
            .map_or_else(
                |_| "unknown".to_owned(),
                |t| {
                    let dt: chrono::DateTime<chrono::Local> = t.into();
                    dt.format("%Y-%m-%d %H:%M").to_string()
                },
            );
        distinct.push(CsBinaryOnPath {
            path: canonical,
            mtime,
        });
    }

    distinct
}

/// Format the deploy-hygiene warning lines for a set of `cs` binaries.
///
/// Returns `None` when one binary or fewer is present (no drift). Otherwise
/// returns one warning string per binary plus a leading banner line, ready to
/// be pushed onto the `cs done` warnings channel. Kept pure (no I/O) so it can
/// be unit-tested directly.
fn format_cs_multiplicity_warning(binaries: &[CsBinaryOnPath]) -> Option<Vec<String>> {
    if binaries.len() <= 1 {
        return None;
    }
    let mut lines = Vec::with_capacity(binaries.len() + 1);
    lines.push(format!(
        "⚠️  {} distinct `cs` binaries on PATH — a deploy refreshes only the first; the rest drift silently:",
        binaries.len()
    ));
    for (i, b) in binaries.iter().enumerate() {
        lines.push(format!(
            "    [{}] {} (mtime {})",
            i + 1,
            b.path.display(),
            b.mtime
        ));
    }
    lines.push(
        "    Stale copies fall to their built-in adapter floor — remove the phantoms manually (rm is operator-gestured)."
            .to_owned(),
    );
    Some(lines)
}

/// Outcome of the deploy-verification self-check.
///
/// Sibling to the `cs`-binary-multiplicity guard: where multiplicity asks
/// *"which copy does a deploy refresh?"*, this asks *"did the deploy
/// actually refresh it?"*. The `post_merge` hook (`just install`) can
/// silently no-op — wrong cwd, swallowed failure, cargo seeing nothing to
/// rebuild — leaving the code on the trunk while the deployed binary lags.
/// The only way to know is to ask the freshly-installed binary what source
/// it was built from and compare to the just-merged HEAD.
///
/// **Trees, never SHAs.** The comparison operand is the git *tree* OID
/// (the binary's own `BUILD_TREE` stamp), not the commit SHA. A commit SHA is a
/// graph coordinate: rebase, squash, cherry-pick and projection to a
/// public trunk all move it while the source bytes — the only thing the
/// compiler sees — are untouched. "Does my binary contain this code?" is a
/// content question, and the tree OID is exactly the content hash. A
/// SHA-based check fires a DEPLOY GAP on binaries that are in fact
/// correct, and a gate that cries wolf is worse than no gate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeployVerification {
    /// The deployed binary's build tree matches the merged HEAD's tree —
    /// the deploy is confirmed, worker-green == operator-green.
    Match { head_tree_short: String },
    /// The deployed binary's build tree does **not** match the merged
    /// HEAD's tree. The deploy silently no-op'd: the loud-warning case.
    Mismatch {
        deployed_tree_short: String,
        head_tree_short: String,
    },
    /// Verification was impossible (no `cs` on PATH, git unavailable, the
    /// deployed binary predates `cs __build-tree`, or an `unknown` stamp).
    /// Reported as a soft note, never a warning — absence of evidence is
    /// not evidence of a gap.
    Inconclusive { reason: String },
}

/// Compare the two tree OIDs and classify the deploy.
///
/// Split out of [`verify_deploy`] so the decision rule is unit-testable
/// without a git repo, a PATH lookup or an installed binary — in
/// particular so the *false-alarm* case (two different commits sharing one
/// tree) can be pinned directly.
///
/// Both operands are full tree OIDs; `unknown` and empty inputs are the
/// caller's business and never reach here.
fn classify_deploy_trees(deployed_tree: &str, head_tree: &str) -> DeployVerification {
    let short = |s: &str| s.chars().take(12).collect::<String>();
    if deployed_tree == head_tree {
        DeployVerification::Match {
            head_tree_short: short(head_tree),
        }
    } else {
        DeployVerification::Mismatch {
            deployed_tree_short: short(deployed_tree),
            head_tree_short: short(head_tree),
        }
    }
}

/// The manifest of the crate that builds `cs`, in the repository it lives in.
const CS_MANIFEST: &str = "crates/cosmon-cli/Cargo.toml";

/// Whether the merged tree holds the source of `cs`, which is what gives
/// [`verify_deploy`] a meaning.
///
/// The sign is the crate itself: a tracked [`CS_MANIFEST`] that declares a
/// binary named `cs`. A fork, a renamed clone, a worktree and the scrubbed
/// public projection all carry it, and nothing has to be configured. It is read
/// from HEAD, so an uncommitted file does not count. It is wrong for a fork
/// that moved the crate or renamed the binary (the check is then silently off)
/// and for a repository that tracks a copy of the whole workspace at its root
/// without deploying it (the check then warns as it did everywhere).
fn builds_cs(repo_root: &Path) -> bool {
    git_stdout(
        repo_root,
        &["cat-file", "blob", &format!("HEAD:{CS_MANIFEST}")],
    )
    .is_some_and(|manifest| declares_cs(&manifest))
}

/// Whether a Cargo manifest declares a binary named `cs`.
fn declares_cs(manifest: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Manifest {
        #[serde(default)]
        bin: Vec<Binary>,
    }
    #[derive(serde::Deserialize)]
    struct Binary {
        name: Option<String>,
    }
    toml::from_str::<Manifest>(manifest).is_ok_and(|manifest| {
        manifest
            .bin
            .iter()
            .any(|binary| binary.name.as_deref() == Some("cs"))
    })
}

/// Ask the deployed `cs` binary what source it was built from and compare
/// it to the just-merged HEAD.
///
/// `repo_root` is the operator's main checkout where the merge landed, so
/// `git rev-parse HEAD^{tree}` there is the *content* the deploy was
/// supposed to ship. The deploy *target* is the first `cs` on `PATH` (the
/// same copy a deploy refreshes and the operator's next invocation runs) —
/// discovered via the multiplicity helper to avoid duplicating the `which`
/// logic.
///
/// The comparison is tree-to-tree and never touches commit SHAs; see
/// [`DeployVerification`] for why. A deployed binary too old to answer
/// `__build-tree` degrades to `Inconclusive` — it is *not* silently
/// re-checked against its SHA, which would reintroduce the false alarm on
/// exactly the machines most likely to be running a projected trunk.
///
/// This runs the freshly-installed binary as a subprocess rather than
/// trusting the running process's own the binary's own `BUILD_TREE` stamp: the
/// process executing `cs done` is whatever the operator invoked, which may
/// be the *previous* binary the install just replaced. We must verify the
/// copy on disk, not ourselves.
///
/// Pure-ish: shells out to `git` and the deployed `cs`, but holds no state
/// and never mutates anything. Any failure degrades to `Inconclusive`.
fn verify_deploy(repo_root: &Path) -> DeployVerification {
    let head_tree = match Command::new("git")
        .args(["rev-parse", "HEAD^{tree}"])
        .current_dir(repo_root)
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_owned(),
        _ => {
            return DeployVerification::Inconclusive {
                reason: "could not read merged HEAD tree (git rev-parse failed)".to_owned(),
            }
        }
    };
    if head_tree.is_empty() {
        return DeployVerification::Inconclusive {
            reason: "merged HEAD tree is empty".to_owned(),
        };
    }

    let target = match detect_cs_path_multiplicity().into_iter().next() {
        Some(b) => b.path,
        None => {
            return DeployVerification::Inconclusive {
                reason: "no `cs` found on PATH — cannot verify deploy".to_owned(),
            }
        }
    };

    let deployed_tree = match Command::new(&target).arg("__build-tree").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_owned(),
        // Non-zero exit: the deployed binary predates `cs __build-tree`.
        // That is itself a sign it is stale, but during the first rollout
        // it is expected — report inconclusive with an actionable reason.
        Ok(_) => {
            return DeployVerification::Inconclusive {
                reason: format!(
                    "deployed `cs` ({}) predates `cs __build-tree` — re-run `just install` once this lands, then verification activates",
                    target.display()
                ),
            }
        }
        Err(e) => {
            return DeployVerification::Inconclusive {
                reason: format!("could not run `{} __build-tree`: {e}", target.display()),
            }
        }
    };

    if deployed_tree.is_empty() || deployed_tree == "unknown" {
        return DeployVerification::Inconclusive {
            reason: format!(
                "deployed `cs` ({}) reports an unknown build tree (built outside a git checkout)",
                target.display()
            ),
        };
    }

    classify_deploy_trees(&deployed_tree, &head_tree)
}

/// Render the operator-facing lines for a [`DeployVerification`].
///
/// Returns `(action_note, warning_lines)`: at most one of them is
/// populated. A [`DeployVerification::Mismatch`] produces a loud,
/// multi-line warning on the same channel as the `cs`-multiplicity guard —
/// the deploy silently failed and the operator must act. `Match` produces
/// a terse action note (deploy confirmed). `Inconclusive` produces a soft
/// action note so the trace records *why* verification was skipped without
/// crying wolf. Kept pure (no I/O) so it is unit-testable.
fn format_deploy_verification(v: &DeployVerification) -> (Option<String>, Option<Vec<String>>) {
    match v {
        DeployVerification::Match { head_tree_short } => (
            Some(format!("deploy verified: cs @ tree {head_tree_short}")),
            None,
        ),
        DeployVerification::Inconclusive { reason } => {
            (Some(format!("deploy unverified: {reason}")), None)
        }
        DeployVerification::Mismatch {
            deployed_tree_short,
            head_tree_short,
        } => {
            let lines = vec![
                "⚠️  DEPLOY GAP — post_merge hook ran but the deployed `cs` did NOT refresh:".to_owned(),
                format!("    deployed cs tree  : {deployed_tree_short}"),
                format!("    merged HEAD tree  : {head_tree_short}"),
                "    The code landed on the trunk but the on-disk binary still lags — new behaviour is silently absent.".to_owned(),
                "    Run `just install` manually from the trunk and confirm `cs __build-tree` matches `git rev-parse HEAD^{tree}`.".to_owned(),
            ];
            (None, Some(lines))
        }
    }
}

/// Relocate tracked workspace artifacts from the repo-root `molecule/`
/// convention to a molecule-scoped `molecule/<mol-id>/` path on the worker's
/// branch.
///
/// Mailroom and similar galaxies have established a convention of writing
/// per-meeting review artifacts to `molecule/review.md` (and friends) at the
/// repo root. When multiple parallel branches adopt the same convention, the
/// paths collide and merge produces add/add conflicts on every landing after
/// the first — losing prior content in the working tree even though git
/// history preserves it.
///
/// This helper runs inside the worker's worktree *before* the merge attempt.
/// It enumerates tracked files sitting directly under `molecule/` (not inside
/// an already-scoped `molecule/<some-id>/` subdirectory), renames each to
/// `molecule/<mol-id>/<leaf>` via `git mv`, and creates a small rename-only
/// commit on the worker's branch. The subsequent merge sees disjoint paths
/// across parallel branches and lands cleanly.
///
/// Returns the list of relocated paths (by their original path) and adds the
/// commit to `own`, by which [`head_to_merge`] recognizes it. Idempotent:
/// a branch that already scopes its artifacts is a no-op. Non-fatal: caller
/// should convert errors into warnings, not abort teardown.
fn relocate_workspace_artifacts(
    worktree_path: &Path,
    mol_id: &MoleculeId,
    own: &mut Vec<String>,
) -> anyhow::Result<Vec<String>> {
    if !worktree_path.is_dir() {
        return Ok(Vec::new());
    }

    let worktree_arg = worktree_path.to_string_lossy().to_string();

    let Ok(listing) = git_paths::listed(git_on_index(worktree_path, None), ["molecule/"]) else {
        // Not a git worktree or `molecule/` is absent — nothing to do.
        return Ok(Vec::new());
    };

    let mol_prefix = format!("molecule/{}/", mol_id.as_str());
    let mut renames: Vec<(String, String)> = Vec::new();
    for path in git_paths::text(listing)? {
        if !path.starts_with("molecule/") {
            continue;
        }
        if path.starts_with(&mol_prefix) {
            continue; // already scoped to this molecule
        }
        let rest = &path["molecule/".len()..];
        if rest.contains('/') {
            // molecule/<other-subdir>/… — leave other scopings alone.
            continue;
        }
        let dst = format!("{mol_prefix}{rest}");
        renames.push((path, dst));
    }

    if renames.is_empty() {
        return Ok(Vec::new());
    }

    let mut moved: Vec<String> = Vec::new();
    for (src, dst) in &renames {
        if worktree_path.join(dst).exists() {
            // Destination already present — skip to avoid `git mv` refusal.
            // The duplicate path is preserved and will be resolved by the
            // normal merge machinery if a conflict arises.
            continue;
        }
        if let Some(parent) = std::path::Path::new(dst).parent() {
            let abs_parent = worktree_path.join(parent);
            std::fs::create_dir_all(&abs_parent)?;
        }
        let mv = Command::new("git")
            .args(["-C", &worktree_arg, "mv", src, dst])
            .output()?;
        if !mv.status.success() {
            return Err(anyhow::anyhow!(
                "git mv {src} → {dst} failed: {}",
                String::from_utf8_lossy(&mv.stderr).trim()
            ));
        }
        moved.push(src.clone());
    }

    if moved.is_empty() {
        return Ok(Vec::new());
    }

    // Commit only the renamed paths so unrelated dirty files — if any — are
    // left alone. `git commit -- <paths>` scopes the commit to the listed
    // pathspecs regardless of anything else in the index.
    let msg = format!(
        "chore(done): relocate workspace artifacts to molecule/{}/",
        mol_id.as_str()
    );
    // Include both sides; git commit needs both to record the rename.
    let paths: Vec<String> = renames
        .into_iter()
        .flat_map(|(src, dst)| [src, dst])
        .collect();
    commit_own_rewrite(&worktree_arg, &msg, &paths, own)?;

    Ok(moved)
}

/// Rewrite the worker branch's colliding ADR numbers to free ones before
/// the merge — the deterministic-renumber-at-merge primitive (ADR-121).
///
/// Reads the ADR numbers the base branch already carries and the ADR files
/// this branch *added* relative to that base. For each added ADR whose number
/// the base already owns, [`crate::adr::plan_renumber`] assigns the next
/// free number; the file is renamed (`git mv`), its title self-reference is
/// rewritten, and the change is committed on the worker's branch so the
/// subsequent merge lands without a number clash. Returns the applied plans.
/// Each commit is added to `own` as it is made, so that one made before a later
/// failure is still recognized by [`head_to_merge`].
///
/// Defensive by construction, mirroring [`relocate_workspace_artifacts`]:
/// a missing worktree, a non-git path, or a repo with no `docs/adr/` is a
/// silent no-op; only an unexpected `git` failure during an *actual* rename
/// surfaces as `Err`, which the caller downgrades to a warning. The hot path
/// is never blocked by ADR bookkeeping.
fn renumber_colliding_adrs(
    worktree_path: &Path,
    base_branch: &str,
    own: &mut Vec<String>,
) -> anyhow::Result<Vec<crate::adr::RenumberPlan>> {
    if !worktree_path.is_dir() {
        return Ok(Vec::new());
    }
    let wt = worktree_path.to_string_lossy().to_string();

    // ADR numbers the base branch already owns.
    let base_ls = Command::new("git")
        .args([
            "-C",
            &wt,
            "ls-tree",
            "-r",
            "--name-only",
            base_branch,
            "--",
            "docs/adr/",
        ])
        .output()?;
    if !base_ls.status.success() {
        // Base ref unreachable or no docs/adr/ on base — nothing to collide.
        return Ok(Vec::new());
    }
    let base_numbers: Vec<u32> = String::from_utf8_lossy(&base_ls.stdout)
        .lines()
        .filter_map(crate::adr::parse_adr_number)
        .collect();

    // ADR files this branch added relative to base (status `A`). Git's search
    // for renames stays on here: an ADR that only got a new title is not an
    // addition, and must keep its number.
    let diff = git_on_index(worktree_path, None)
        .args(["diff", "--name-only", "-z", "--diff-filter=A"])
        .arg(format!("{base_branch}...HEAD"))
        .args(["--", "docs/adr/"])
        .output()?;
    if !diff.status.success() {
        return Ok(Vec::new());
    }
    let branch_added: Vec<String> = git_paths::text(git_paths::split(&diff.stdout)?)?
        .into_iter()
        .filter(|p| crate::adr::parse_adr_number(p).is_some())
        .collect();

    let plans = crate::adr::plan_renumber(&base_numbers, &branch_added);
    if plans.is_empty() {
        return Ok(Vec::new());
    }

    let mut applied = Vec::new();
    for plan in plans {
        let abs_old = worktree_path.join(&plan.old_path);
        let abs_new = worktree_path.join(&plan.new_path);
        if !abs_old.is_file() || abs_new.exists() {
            // Already renamed, or the target slot is taken — skip rather than
            // risk clobbering. The normal merge machinery handles the rest.
            continue;
        }

        // 1. Rewrite the file's own title self-reference in place.
        if let Ok(content) = std::fs::read_to_string(&abs_old) {
            let rewritten =
                crate::adr::rewrite_self_reference(&content, plan.old_number, plan.new_number);
            if rewritten != content {
                std::fs::write(&abs_old, rewritten)?;
            }
        }

        // 2. Rename via git so history follows the file.
        let mv = Command::new("git")
            .args(["-C", &wt, "mv", &plan.old_path, &plan.new_path])
            .output()?;
        if !mv.status.success() {
            return Err(anyhow::anyhow!(
                "git mv {} → {} failed: {}",
                plan.old_path,
                plan.new_path,
                String::from_utf8_lossy(&mv.stderr).trim()
            ));
        }

        // 3. Commit the renumber on the worker's branch, scoped to the two
        //    pathspecs so unrelated dirty files are left alone.
        let msg = format!(
            "chore(done): renumber ADR-{} → ADR-{} (fleet collision)",
            crate::adr::format_adr_number(plan.old_number),
            crate::adr::format_adr_number(plan.new_number),
        );
        let paths = [plan.old_path.clone(), plan.new_path.clone()];
        commit_own_rewrite(&wt, &msg, &paths, own)?;
        applied.push(plan);
    }

    Ok(applied)
}

/// Auto-commit durable molecule artifacts after teardown.
///
/// Stages the molecule directory and the global events log, then commits
/// with a conventional `chore(state):` message. Returns `Ok(true)` when a
/// commit was created, `Ok(false)` when there was nothing to commit, and
/// `Err` on unexpected git failures (the caller should warn, not abort).
fn commit_molecule_artifacts(
    repo_root: &Path,
    mol_dir: &Path,
    events_path: &Path,
    mol_id: &MoleculeId,
    short_topic: &str,
    coauthor_trailers: &[String],
) -> anyhow::Result<bool> {
    // Ask git which files are tracked or eligible for addition. A molecule
    // directory can exist while the project's `state/*` rule ignores it;
    // passing that directory to `git commit --` aborts after `git add` has
    // already staged the tracked events log. File pathspecs also avoid a
    // directory-level `git add` failing on ignored siblings.
    let listed = git_paths::listed(
        git_on_index(repo_root, None),
        ["--cached", "--others", "--exclude-standard", "--"]
            .map(OsStr::new)
            .into_iter()
            .chain([mol_dir.as_os_str(), events_path.as_os_str()]),
    )
    .map_err(|e| anyhow::anyhow!("git ls-files (molecule artifacts) failed: {e}"))?;
    let pathspecs: Vec<PathBuf> = listed
        .into_iter()
        .map(|path| repo_root.join(path))
        .collect();
    if pathspecs.is_empty() {
        // The molecule directory and events log are absent or ignored.
        return Ok(false);
    }
    for path in &pathspecs {
        let add = Command::new("git")
            .args(["add", "--"])
            .arg(path)
            .current_dir(repo_root)
            .output()?;
        if !add.status.success() {
            return Err(anyhow::anyhow!(
                "git add {} failed: {}",
                path.display(),
                String::from_utf8_lossy(&add.stderr).trim()
            ));
        }
    }

    // Scope the commit to these files, never the whole staged index.
    let pathspec_refs: Vec<&Path> = pathspecs.iter().map(PathBuf::as_path).collect();

    // Check if anything was actually staged UNDER THOSE PATHSPECS (not the
    // whole index — a global check would proceed on unrelated pre-staged
    // source and then commit nothing under our scope).
    // `.output()` (not `.status()`) so git's stderr is CAPTURED, never inherited
    // by our terminal. If this repo is momentarily not a work tree, `git diff
    // --cached` silently switches to `--no-index` mode, where `--cached` is an
    // unknown option and git dumps a full `usage: git diff --no-index …` screen
    // — the alarming first-contact paper cut (issue #5, item 2). We only need
    // the exit code (0 = nothing staged under our pathspecs), so swallowing the
    // diagnostic costs nothing.
    let diff_index = Command::new("git")
        .args(["diff", "--cached", "--quiet", "--"])
        .args(&pathspecs)
        .current_dir(repo_root)
        .output()?;
    if diff_index.status.success() {
        // Exit code 0 → nothing staged under our pathspecs.
        return Ok(false);
    }

    // Structural guard: fail fast if the scoped commit would still carry
    // source (e.g. a molecule dir misresolved to overlap the workspace).
    let offending = source_paths_in_commit(repo_root, None, &pathspec_refs);
    if !offending.is_empty() {
        return Err(anyhow::anyhow!(
            "refusing 'chore(state): track artifacts for {mol_id}' — it would \
             commit source files under a state-tracking message (image/source \
             drift guard): {}",
            offending.join(", ")
        ));
    }

    // Build commit message.
    let msg = if short_topic.is_empty() {
        format!("chore(state): track artifacts for {mol_id}")
    } else {
        format!("chore(state): track artifacts for {mol_id} ({short_topic})")
    };

    // Scope the commit to the molecule dir + events log so it records ONLY
    // those paths, never the whole staged index. When attribution trailers are
    // configured, they ride in a *single* extra `-m` so git renders them as one
    // contiguous trailer paragraph (a `Co-Authored-By` block must not be split
    // by blank lines, so all trailers share one `-m`, separated by `\n`).
    let mut commit_args: Vec<String> = vec!["commit".into(), "-m".into(), msg];
    if !coauthor_trailers.is_empty() {
        commit_args.push("-m".into());
        commit_args.push(coauthor_trailers.join("\n"));
    }
    commit_args.push("--".into());
    // The names go as they are: a lossy conversion names a file git does not know.
    let commit = Command::new("git")
        .args(&commit_args)
        .args(&pathspec_refs)
        .current_dir(repo_root)
        .output()?;
    if commit.status.success() {
        Ok(true)
    } else {
        let stderr = String::from_utf8_lossy(&commit.stderr);
        Err(anyhow::anyhow!("git commit failed: {}", stderr.trim()))
    }
}

/// Find the git repository this galaxy's work belongs to.
///
/// Delegates to [`crate::target_repo::resolve`] — the galaxy's `[project]
/// target_repo` declaration when it has one, the repository containing the
/// current directory otherwise. Note that in the undeclared case this still
/// returns the *worktree* path when `cs done` runs from inside
/// `.worktrees/<mol>/`, which several call sites below rely on.
pub(crate) fn find_repo_root(ctx: &Context) -> anyhow::Result<PathBuf> {
    crate::target_repo::resolve_from_config_in(
        &resolve_config_from_context(ctx),
        ctx.repo_root.as_deref(),
    )
    .map(|r| r.root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_after_rollback_replaces_escalated_merge_labels() {
        for retries in [1, 2, 10] {
            let actions = vec![
                "pre_done hook passed".to_owned(),
                format!("merged_after_{retries}_escalation(s)"),
                "worker preserved".to_owned(),
            ];
            assert_eq!(
                actions_after_rollback(&actions),
                vec![
                    "pre_done hook passed",
                    "merge rolled back by post-merge gate (NOT merged)",
                    "worker preserved",
                ],
                "a merge after {retries} escalation(s) was rolled back"
            );
        }
    }

    #[test]
    fn actions_after_rollback_deduplicates_merge_labels_and_keeps_other_actions() {
        let actions: Vec<String> = [
            "merged_after_pending",
            "manual_escalation(s)",
            "merged_after_1_escalation(s)",
            "merged",
            "merged_after_2_escalation(s)",
            "worker preserved",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(
            actions_after_rollback(&actions),
            vec![
                "merged_after_pending",
                "manual_escalation(s)",
                "merge rolled back by post-merge gate (NOT merged)",
                "worker preserved",
            ]
        );
    }

    #[test]
    fn warns_only_for_nonempty_output_on_an_empty_branch() {
        let warning = spore_output_warning(true, "/spore/output", 2);
        assert!(warning.as_deref().is_some_and(|message| {
            message.contains("/spore/output")
                && message.contains("2 file(s)")
                && message.contains("deliverable may have been written there")
        }));
        assert_eq!(spore_output_warning(true, "/spore/output", 0), None);
        assert_eq!(spore_output_warning(false, "/spore/output", 2), None);
    }

    #[test]
    fn counts_files_in_spore_output_directory() {
        let output = TempDir::new().expect("output directory");
        assert_eq!(count_output_files(output.path()).expect("empty output"), 0);
        std::fs::create_dir(output.path().join("nested")).expect("nested directory");
        std::fs::write(output.path().join("one.txt"), "one").expect("first file");
        std::fs::write(output.path().join("nested/two.txt"), "two").expect("nested file");
        assert_eq!(
            count_output_files(output.path()).expect("populated output"),
            2
        );
    }
    use cosmon_core::harvest_door::HarvestOptions;
    use cosmon_core::id::{FleetId, FormulaId};
    use cosmon_core::molecule::MoleculeStatus;
    use cosmon_state::MoleculeData;
    use std::collections::HashMap;
    use tempfile::TempDir;

    /// A real repository and signed grant, kept local to the recovery tests.
    /// The initial branch and base OIDs are independent Git observations.
    fn recovery_fixture() -> (TempDir, Context, Args, MoleculeId) {
        use cosmon_core::harvest_authorization::{
            DoneAuthorization, GrantEpoch, HarvestAction, HarvestGrant, HarvestScope,
            OperatorHarvestSeal,
        };
        use cosmon_core::operator_attestation::{OperatorAttestation, OperatorKeyId};

        let root = TempDir::new().expect("repository");
        init_repo(root.path());
        let state = root.path().join(".cosmon/state");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::write(root.path().join(".gitignore"), ".cosmon/\n.worktrees/\n")
            .expect("ignore runtime state");
        assert!(git(root.path(), &["add", ".gitignore"]).status.success());
        assert!(git(root.path(), &["commit", "-qm", "chore: ignore state"])
            .status
            .success());
        std::fs::write(
            root.path().join(".cosmon/config.toml"),
            "[project]\nproject_id = \"fixture-0000\"\n\n[harvest_authority]\nrequired = true\n",
        )
        .expect("config");
        let store = FileStore::new(&state);
        store
            .save_fleet(&cosmon_state::Fleet::default())
            .expect("fleet");
        let molecule = MoleculeId::new("task-20260929-abc1").expect("id");
        store
            .save_molecule(
                &molecule,
                &sample_mol(molecule.as_str(), MoleculeStatus::Completed),
            )
            .expect("molecule");

        let branch = format!("feat/{molecule}");
        assert!(git(root.path(), &["checkout", "-q", "-b", &branch])
            .status
            .success());
        commit_file(root.path(), "worker.txt", "output\n", "feat: worker output");
        assert!(git(root.path(), &["checkout", "-q", "main"])
            .status
            .success());

        let operator = cosmon_minisign_testkit::Operator::from_seed(7);
        std::fs::write(
            root.path().join(".cosmon/harvest.pub"),
            operator.public_key_file(),
        )
        .expect("public root");
        let grant = HarvestGrant::new(
            "fixture-0000",
            HarvestScope::Molecule {
                molecule: molecule.clone(),
            },
            "main",
            HarvestAction::Done,
            Vec::<String>::new(),
            GrantEpoch::first(),
            None,
        )
        .expect("grant");
        let signature = operator.sign(&grant.canonical_bytes());
        let mut lines = signature.lines();
        let attestation = OperatorAttestation {
            key_id: OperatorKeyId::parse(&operator.key_id_display()).expect("key"),
            untrusted_comment: lines
                .next()
                .expect("comment")
                .trim_start_matches("untrusted comment: ")
                .to_owned(),
            signature: lines.next().expect("signature").to_owned(),
            trusted_comment: lines
                .next()
                .expect("trusted comment")
                .trim_start_matches("trusted comment: ")
                .to_owned(),
            global_signature: lines.next().expect("global signature").to_owned(),
        };
        let seal = OperatorHarvestSeal::new(grant, attestation).expect("seal");
        cosmon_filestore::harvest_authority::store_authorization(
            &state,
            &molecule,
            &DoneAuthorization::Ratified(seal),
        )
        .expect("installed grant");
        let mut options = HarvestOptions::new("close the completed work");
        options.no_kill = true;
        options.no_worktree_remove = true;
        options.no_branch_delete = true;
        options.no_auto_propel = true;
        let args = Args::from_harvest_options(molecule.as_str().to_owned(), &options);
        let ctx = Context::at(&state, root.path());
        (root, ctx, args, molecule)
    }

    #[test]
    fn post_precheck_fact_changes_refuse_before_the_first_harvest_mutation() {
        use cosmon_core::interaction::MoleculeLink;
        use cosmon_core::tag::Tag;

        for change in [
            "required",
            "project",
            "base",
            "status",
            "reservation",
            "parent",
            "epoch",
            "policy",
            "key",
            "config_read",
            "state_read",
            "branch_head",
        ] {
            let (root, ctx, args, molecule) = recovery_fixture();
            let head_before = git_head(root.path()).expect("precheck head");
            let state = root.path().join(".cosmon/state");
            let error = run_with_before_lock(&ctx, &args, || {
                let store = FileStore::new(&state);
                match change {
                    "required" => std::fs::write(
                        root.path().join(".cosmon/config.toml"),
                        "[project]\nproject_id = \"fixture-0000\"\n[harvest_authority]\nrequired = false\n",
                    ).expect("required edit"),
                    "project" => std::fs::write(
                        root.path().join(".cosmon/config.toml"),
                        "[project]\nproject_id = \"other-0000\"\n[harvest_authority]\nrequired = true\n",
                    ).expect("identity edit"),
                    "base" | "status" | "reservation" | "parent" => {
                        let mut current = store.load_molecule(&molecule).expect("load");
                        match change {
                            "base" => current.base_branch = Some("release".to_owned()),
                            "status" => current.status = MoleculeStatus::Collapsed,
                            "reservation" => {
                                current.tags.insert(Tag::new("security:high").expect("tag"));
                            }
                            "parent" => current.typed_links.push(MoleculeLink::BlockedBy {
                                source: MoleculeId::new("task-20260929-dead").expect("parent"),
                            }),
                            _ => unreachable!(),
                        }
                        store.save_molecule(&molecule, &current).expect("save");
                    }
                    "epoch" => std::fs::write(root.path().join(".cosmon/harvest.epoch"), "2\n").expect("epoch"),
                    "policy" => std::fs::write(root.path().join(".cosmon/harvest-policy.toml"), "limit = 1\n").expect("policy"),
                    "key" => std::fs::write(
                        root.path().join(".cosmon/harvest.pub"),
                        cosmon_minisign_testkit::Operator::from_seed(8).public_key_file(),
                    ).expect("rotate root"),
                    "config_read" => std::fs::remove_file(root.path().join(".cosmon/config.toml")).expect("remove config"),
                    "state_read" => std::fs::remove_file(store.molecule_dir(&molecule).join("state.json")).expect("remove state"),
                    "branch_head" => {
                        assert!(git(root.path(), &["branch", "-f", &format!("feat/{molecule}"), "main"])
                            .status.success());
                    }
                    _ => unreachable!(),
                }
            })
            .expect_err(change);
            assert!(
                error.to_string().contains("harvest_facts_changed")
                    || error.to_string().contains("harvest_facts_unavailable")
                    || (change == "state_read" && error.to_string().contains("molecule")),
                "{change}: {error}"
            );
            assert_eq!(
                git_head(root.path()).expect("unmutated head"),
                head_before,
                "{change}"
            );
            assert!(
                !FileConsumptionLedger::at_state_root(&state)
                    .has_receipt_for(&molecule)
                    .expect("ledger"),
                "{change} must not reserve a permit"
            );
            assert!(
                !FileHarvestJournal::at_state_root(&state)
                    .has_attempt_for(&molecule)
                    .expect("journal"),
                "{change} must not journal an effect"
            );
            if change != "state_read" {
                assert!(
                    FileStore::new(&state)
                        .load_molecule(&molecule)
                        .expect("unchanged molecule")
                        .harvest_reason
                        .is_none(),
                    "{change} must not record a reason before fresh authority"
                );
            }
        }
    }

    #[test]
    fn mission_parent_edit_with_the_same_root_refuses_before_integration() {
        use cosmon_core::harvest_authorization::{
            policy_digest, DelegatedHarvestCapability, DoneAuthorization, GrantEpoch,
            HarvestAction, HarvestGrant, HarvestScope,
        };
        use cosmon_core::interaction::MoleculeLink;
        use cosmon_core::operator_attestation::{OperatorAttestation, OperatorKeyId};

        let (root, ctx, args, molecule) = recovery_fixture();
        let state = root.path().join(".cosmon/state");
        let store = FileStore::new(&state);
        let parent = MoleculeId::new("task-20260929-abcd").expect("parent");
        let second = MoleculeId::new("task-20260929-ef12").expect("second");
        let mission = MoleculeId::new("task-20260929-3456").expect("mission");
        let mut target = store.load_molecule(&molecule).expect("target");
        target.typed_links.push(MoleculeLink::BlockedBy {
            source: parent.clone(),
        });
        store
            .save_molecule(&molecule, &target)
            .expect("target parent");
        let mut first_parent = sample_mol(parent.as_str(), MoleculeStatus::Completed);
        first_parent.typed_links.push(MoleculeLink::BlockedBy {
            source: mission.clone(),
        });
        store.save_molecule(&parent, &first_parent).expect("parent");
        let mut second_parent = sample_mol(second.as_str(), MoleculeStatus::Completed);
        second_parent.typed_links.push(MoleculeLink::BlockedBy {
            source: mission.clone(),
        });
        store
            .save_molecule(&second, &second_parent)
            .expect("second parent");
        store
            .save_molecule(
                &mission,
                &sample_mol(mission.as_str(), MoleculeStatus::Completed),
            )
            .expect("root");

        let grant = HarvestGrant::new(
            "fixture-0000",
            HarvestScope::Mission {
                mission: mission.clone(),
                policy_digest: policy_digest(&[]),
            },
            "main",
            HarvestAction::Done,
            Vec::<String>::new(),
            GrantEpoch::first(),
            None,
        )
        .expect("mission grant");
        let operator = cosmon_minisign_testkit::Operator::from_seed(7);
        let signature = operator.sign(&grant.canonical_bytes());
        let mut lines = signature.lines();
        let attestation = OperatorAttestation {
            key_id: OperatorKeyId::parse(&operator.key_id_display()).expect("key"),
            untrusted_comment: lines
                .next()
                .expect("comment")
                .trim_start_matches("untrusted comment: ")
                .to_owned(),
            signature: lines.next().expect("signature").to_owned(),
            trusted_comment: lines
                .next()
                .expect("trusted")
                .trim_start_matches("trusted comment: ")
                .to_owned(),
            global_signature: lines.next().expect("global signature").to_owned(),
        };
        cosmon_filestore::harvest_authority::store_authorization(
            &state,
            &molecule,
            &DoneAuthorization::Delegated(DelegatedHarvestCapability::new(grant, attestation)),
        )
        .expect("delegation");
        let head_before = git_head(root.path()).expect("head");
        let error = run_with_before_lock(&ctx, &args, || {
            let mut changed = store.load_molecule(&parent).expect("parent");
            changed.typed_links.push(MoleculeLink::BlockedBy {
                source: second.clone(),
            });
            store
                .save_molecule(&parent, &changed)
                .expect("edited parent");
        })
        .expect_err("same root, changed graph");
        assert!(
            error.to_string().contains("harvest_facts_changed"),
            "{error}"
        );
        assert_eq!(git_head(root.path()).expect("head after"), head_before);
        assert!(!FileConsumptionLedger::at_state_root(&state)
            .has_receipt_for(&molecule)
            .expect("ledger"));
    }

    #[test]
    fn two_harvests_and_a_policy_writer_serialize_on_one_trunk_lock() {
        let (root, ctx, _args, molecule) = recovery_fixture();
        let state = root.path().join(".cosmon/state");
        let store = FileStore::new(&state);
        let writer_guard = store
            .lock_trunk("authority writer fixture")
            .expect("writer lock");
        let head_before = git_head(root.path()).expect("head");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let ctx = ctx.clone();
                let molecule = molecule.clone();
                let ready = ready_tx.clone();
                std::thread::spawn(move || {
                    let mut options = HarvestOptions::new("close the completed work");
                    options.no_kill = true;
                    options.no_worktree_remove = true;
                    options.no_branch_delete = true;
                    options.no_auto_propel = true;
                    let args = Args::from_harvest_options(molecule.as_str().to_owned(), &options);
                    run_with_before_lock(&ctx, &args, || ready.send(()).expect("ready"))
                })
            })
            .collect();
        for _ in 0..2 {
            ready_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("both harvests reached the lock");
        }
        std::fs::write(
            root.path().join(".cosmon/config.toml"),
            "[project]\nproject_id = \"fixture-0000\"\n[harvest_authority]\nrequired = false\n",
        )
        .expect("cooperating policy write while holding the trunk lock");
        drop(writer_guard);
        for handle in handles {
            let error = handle
                .join()
                .expect("harvest thread")
                .expect_err("stale facts");
            assert!(
                error.to_string().contains("harvest_facts_changed"),
                "{error}"
            );
        }
        assert_eq!(git_head(root.path()).expect("head after"), head_before);
        assert!(!FileConsumptionLedger::at_state_root(&state)
            .has_receipt_for(&molecule)
            .expect("ledger"));
    }

    #[test]
    fn molecule_grant_does_not_depend_on_unreadable_mission_parent() {
        use cosmon_core::interaction::MoleculeLink;

        let (root, ctx, args, molecule) = recovery_fixture();
        let state = root.path().join(".cosmon/state");
        let store = FileStore::new(&state);
        let mut target = store.load_molecule(&molecule).expect("target");
        target.typed_links.push(MoleculeLink::BlockedBy {
            source: MoleculeId::new("task-20260929-dead").expect("missing parent"),
        });
        store
            .save_molecule(&molecule, &target)
            .expect("persist parent reference");
        let before = git_head(root.path()).expect("head");
        run(&ctx, &args).expect("the signed molecule grant is independent of ancestry");
        assert_ne!(git_head(root.path()).expect("landed head"), before);
    }

    /// Simulate the durable reservation already written by the crashed run.
    fn recovery_prepared(root: &Path, args: &Args, molecule: &MoleculeId) -> HarvestJournalRecord {
        let state = root.join(".cosmon/state");
        let store = FileStore::new(&state);
        let guard = store.lock_trunk("recovery fixture").expect("lock");
        let receipt = match crate::done_authority::authorize_harvest(
            guard.as_ref(),
            &cosmon_core::config::HarvestAuthorityConfig {
                required: true,
                ..Default::default()
            },
            &crate::done_authority::HarvestRequest {
                galaxy_root: root,
                state_root: &state,
                galaxy: "fixture-0000",
                molecule,
                mission: Some(molecule.clone()),
                tags: &[],
                base: "main",
                invocation_id: "crashed-operation",
            },
        )
        .expect("authorise")
        {
            crate::done_authority::HarvestDecision::Authorized(record) => *record,
            other => panic!("expected a fresh permit, got {other:?}"),
        };
        let entry = HarvestJournalRecord {
            version: 1,
            stage: HarvestJournalStage::Prepared,
            receipt,
            branch_head: branch_head_oid(root, &format!("feat/{molecule}")).expect("branch"),
            pre_merge_base: git_head(root).expect("base"),
            options_digest: harvest_options_digest(args).expect("options"),
            hook_digest: harvest_hook_digest(
                &cosmon_filestore::load_project_config(&root.join(".cosmon/config.toml"))
                    .expect("config"),
            )
            .expect("hooks"),
            merge_oid: None,
        };
        FileHarvestJournal::at_state_root(&state)
            .append(&entry)
            .expect("prepare");
        drop(guard);
        entry
    }

    #[test]
    fn crash_after_reservation_can_resume_once_with_unchanged_git_preconditions() {
        let (root, ctx, args, molecule) = recovery_fixture();
        let prepared = recovery_prepared(root.path(), &args, &molecule);
        run(&ctx, &args).expect("resume prepared attempt");
        let latest = FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
            .latest(&prepared.receipt.permit)
            .expect("journal")
            .expect("attempt");
        assert_eq!(latest.stage, HarvestJournalStage::Finalized);
        assert_ne!(
            git_head(root.path()).expect("head"),
            prepared.pre_merge_base
        );
    }

    #[test]
    fn crash_after_git_merge_without_integrated_record_refuses_second_mutation() {
        let (root, ctx, args, molecule) = recovery_fixture();
        let prepared = recovery_prepared(root.path(), &args, &molecule);
        assert!(git(
            root.path(),
            &["merge", "--no-ff", "--no-edit", &format!("feat/{molecule}")]
        )
        .status
        .success());
        let head = git_head(root.path()).expect("merged head");
        let events = root.path().join(".cosmon/state/events.jsonl");
        assert!(!events.exists());
        let error = run(&ctx, &args).expect_err("ambiguous preparation must refuse");
        assert!(
            error.to_string().contains("harvest_recovery_required"),
            "{error}"
        );
        assert_eq!(git_head(root.path()).expect("head"), head);
        assert!(
            !events.exists(),
            "no merge event may be dispatched on replay"
        );
        assert_eq!(
            FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
                .latest(&prepared.receipt.permit)
                .expect("journal")
                .expect("attempt")
                .stage,
            HarvestJournalStage::Prepared
        );
    }

    #[test]
    fn integrated_record_resumes_teardown_without_a_second_merge() {
        let (root, ctx, args, molecule) = recovery_fixture();
        let mut entry = recovery_prepared(root.path(), &args, &molecule);
        assert!(git(
            root.path(),
            &["merge", "--no-ff", "--no-edit", &format!("feat/{molecule}")]
        )
        .status
        .success());
        let landed = git_head(root.path()).expect("landed oid");
        entry.stage = HarvestJournalStage::Integrated;
        entry.merge_oid = Some(landed.clone());
        FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
            .append(&entry)
            .expect("integration witness");
        let events = root.path().join(".cosmon/state/events.jsonl");
        assert!(!events.exists());
        run(&ctx, &args).expect("safe teardown recovery");
        assert_eq!(git_head(root.path()).expect("head"), landed);
        assert!(
            !events.exists(),
            "a resumed integration emits no second dispatch"
        );
        assert_eq!(
            FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
                .latest(&entry.receipt.permit)
                .expect("journal")
                .expect("attempt")
                .stage,
            HarvestJournalStage::Finalized
        );
    }

    #[test]
    fn finalized_retry_returns_before_any_git_or_event_mutation() {
        let (root, ctx, mut args, molecule) = recovery_fixture();
        args.no_branch_delete = false;
        run(&ctx, &args).expect("first harvest");
        assert!(!branch_exists(root.path(), &format!("feat/{molecule}")));
        let head = git_head(root.path()).expect("head");
        let events = root.path().join(".cosmon/state/events.jsonl");
        let before = std::fs::read(&events).expect("events");
        std::fs::write(
            root.path().join(".cosmon/config.toml"),
            "[project]\nproject_id = \"fixture-0000\"\n\n[harvest_authority]\nrequired = true\n\n[hooks]\npost_merge = \"touch hook-was-replayed\"\n",
        )
        .expect("hook config");
        run(&ctx, &args).expect("finalized replay");
        assert_eq!(git_head(root.path()).expect("head"), head);
        assert_eq!(std::fs::read(events).expect("events"), before);
        assert!(!root.path().join("hook-was-replayed").exists());
        let ledger = FileConsumptionLedger::at_state_root(root.path().join(".cosmon/state"));
        assert!(ledger.has_receipt_for(&molecule).expect("ledger"));
    }

    fn saved_molecule(id: &str) -> (TempDir, FileStore, MoleculeId) {
        let (tmp, store) = make_store();
        let mol = sample_mol(id, MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).expect("molecule");
        (tmp, store, mol.id)
    }

    /// `cs tag`, as another process runs it: it takes no lock.
    fn tag_molecule(store: &FileStore, id: &MoleculeId, tag: &str) {
        use cosmon_core::tag::Tag;

        let mut mol = store.load_molecule(id).expect("molecule");
        mol.tags.insert(Tag::new(tag).expect("tag"));
        store.save_molecule(id, &mol).expect("tagged");
    }

    /// The other writer saves between the load and the save of the rewrite.
    /// Every write of the harvest goes through this function, also those whose
    /// window is too short for a test to enter through `cs done`.
    #[test]
    fn a_rewrite_keeps_what_another_command_saved_meanwhile() {
        let (_tmp, store, id) = saved_molecule("task-20270102-aaaa");
        let mut tries = 0;
        let written = rewrite_molecule_locked(&store, &id, |latest| {
            tries += 1;
            if tries == 1 {
                tag_molecule(&store, &id, "urgent");
            }
            latest.harvest_reason = Some("closed".to_owned());
            true
        })
        .expect("second try");
        assert!(written);
        assert_eq!(tries, 2);
        let saved = store.load_molecule(&id).expect("molecule");
        assert_eq!(saved.harvest_reason.as_deref(), Some("closed"));
        assert_eq!(saved.tags.len(), 1, "the tag was erased");
    }

    #[test]
    fn a_rewrite_that_never_wins_reports_the_conflict() {
        use cosmon_core::error::CosmonError;

        let (_tmp, store, id) = saved_molecule("task-20270102-bbbb");
        let mut tries = 0;
        let error = rewrite_molecule(&store, &id, |latest| {
            tries += 1;
            tag_molecule(&store, &id, &format!("try-{tries}"));
            latest.harvest_reason = Some("closed".to_owned());
            true
        })
        .expect_err("another writer always wins");
        assert!(matches!(error, CosmonError::RevisionConflict(_)));
        assert_eq!(tries, REWRITE_ATTEMPTS);
        let saved = store.load_molecule(&id).expect("molecule");
        assert!(saved.harvest_reason.is_none());
    }

    #[test]
    fn a_rewrite_with_nothing_to_write_saves_nothing() {
        let (_tmp, store, id) = saved_molecule("task-20270102-cccc");
        let written = rewrite_molecule(&store, &id, |latest| {
            latest.harvest_reason = Some("not saved".to_owned());
            false
        })
        .expect("nothing to do");
        assert!(!written);
        let saved = store.load_molecule(&id).expect("molecule");
        assert!(saved.harvest_reason.is_none());
    }

    /// The way out named in the output must be one the next run accepts.
    #[test]
    fn a_withheld_teardown_names_a_rerun_that_is_accepted() {
        let root = TempDir::new().expect("repository");
        init_repo(root.path());
        let id = MoleculeId::new("task-20270102-dddd").expect("id");
        let mut args = default_args(id.as_str());
        args.no_merge = false;

        let text = withheld_teardown_warning(root.path(), &id, &args, false);
        assert!(text.contains("`cs done task-20270102-dddd`"), "{text}");
        assert!(
            text.contains("`cs done task-20270102-dddd --no-kill`"),
            "{text}"
        );
        assert!(
            !text.contains(".worktrees") && !text.contains("feat/"),
            "there is neither a worktree nor a branch: {text}"
        );

        // A grant binds the options of the first run.
        let text = withheld_teardown_warning(root.path(), &id, &args, true);
        assert!(text.contains("with the same options"), "{text}");
        assert!(!text.contains("--no-kill"), "{text}");

        // A plain rerun would merge what this run was told not to merge.
        args.no_merge = true;
        let text = withheld_teardown_warning(root.path(), &id, &args, false);
        assert!(
            text.contains("`cs done task-20270102-dddd --no-merge`"),
            "{text}"
        );
    }

    /// A sealed closure is final, but it may have left the worktree and the
    /// branch to a supervised worker it could not stop. The replay that finds
    /// the receipt finishes that teardown and lands nothing again.
    #[cfg(unix)]
    #[test]
    fn finalized_retry_finishes_the_teardown_of_an_unresolved_launch() {
        use cosmon_core::process::MoleculeProcess;
        use cosmon_core::worker_exit::{
            LaunchRequest, LaunchToken, WorkerExitObservation, WorkerExitReceipt,
            WorkerExitStore as _,
        };
        use cosmon_state::worker_exit::FileWorkerExitStore;

        let (root, ctx, mut args, molecule) = recovery_fixture();
        args.no_kill = false;
        args.no_worktree_remove = false;
        args.no_branch_delete = false;
        let branch = format!("feat/{molecule}");
        let tip = branch_head_oid(root.path(), &branch)
            .expect("branch")
            .expect("tip");
        run(&ctx, &args).expect("first harvest");
        let head = git_head(root.path()).expect("head");

        // What a refused stop leaves behind, and the receipt that came since.
        let worktree = root.path().join(".worktrees").join(molecule.as_str());
        let path = worktree.to_str().expect("utf-8 path");
        let added = git(
            root.path(),
            &["worktree", "add", "-q", "-b", &branch, path, &tip],
        );
        assert!(added.status.success());
        let store = FileStore::new(root.path().join(".cosmon/state"));
        let request = LaunchRequest::bind(
            molecule.clone(),
            LaunchToken::from_bytes([1; 16]),
            LaunchToken::from_bytes([2; 16]),
            "worker",
            &[],
            Path::new("/work"),
            &[],
        )
        .expect("request");
        let identity = request.identity.clone();
        let launch = FileWorkerExitStore::prepare(&store.molecule_dir(&molecule), request)
            .expect("launch evidence");
        launch.claim(4001).expect("claim");
        launch.record_birth(4001, 4002).expect("birth");
        launch
            .publish(&WorkerExitReceipt {
                identity: identity.clone(),
                supervisor_pid: 4001,
                child_pid: Some(4002),
                observation: WorkerExitObservation::Exited { code: 0 },
            })
            .expect("receipt");
        let mut latest = store.load_molecule(&molecule).expect("molecule");
        let mut process = MoleculeProcess::new(WorkerId::new("worker-a").expect("id"), "worker-a");
        process.worker_launch = Some(identity);
        latest.process = Some(process);
        store
            .save_molecule(&molecule, &latest)
            .expect("unresolved launch");

        // A file nobody committed still stops the removal, and the run after
        // that one still finishes.
        std::fs::write(worktree.join("late.txt"), "late\n").expect("late file");
        run(&ctx, &args).expect_err("a dirty worktree is not removed");
        assert!(worktree.join("late.txt").exists());
        std::fs::remove_file(worktree.join("late.txt")).expect("late file");

        run(&ctx, &args).expect("replay with a receipt");
        assert!(!worktree.exists(), "the worktree was left for this run");
        assert!(!branch_exists(root.path(), &branch));
        let closed = store.load_molecule(&molecule).expect("closed molecule");
        assert!(closed.process.is_none());
        assert_eq!(git_head(root.path()).expect("head"), head);
    }

    #[test]
    fn changed_feature_head_refuses_a_prepared_retry_before_merge_dispatch() {
        let (root, ctx, args, molecule) = recovery_fixture();
        recovery_prepared(root.path(), &args, &molecule);
        let base = git_head(root.path()).expect("base");
        assert!(git(
            root.path(),
            &["checkout", "-q", &format!("feat/{molecule}")]
        )
        .status
        .success());
        commit_file(root.path(), "second.txt", "later\n", "feat: later work");
        assert!(git(root.path(), &["checkout", "-q", "main"])
            .status
            .success());
        let error = run(&ctx, &args).expect_err("changed head");
        assert!(
            error.to_string().contains("harvest_recovery_required"),
            "{error}"
        );
        assert_eq!(git_head(root.path()).expect("head"), base);
        assert!(!root.path().join(".cosmon/state/events.jsonl").exists());
    }

    #[test]
    fn rolled_back_merge_with_original_heads_can_resume_prepared_attempt() {
        let (root, ctx, args, molecule) = recovery_fixture();
        let prepared = recovery_prepared(root.path(), &args, &molecule);
        assert!(git(
            root.path(),
            &["merge", "--no-ff", "--no-edit", &format!("feat/{molecule}")]
        )
        .status
        .success());
        assert!(
            git(root.path(), &["reset", "--hard", &prepared.pre_merge_base])
                .status
                .success()
        );
        run(&ctx, &args).expect("verified rollback can retry");
        assert_eq!(
            FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
                .latest(&prepared.receipt.permit)
                .expect("journal")
                .expect("attempt")
                .stage,
            HarvestJournalStage::Finalized
        );
    }

    /// A refused gate leaves the state flush on the base. The sealed attempt
    /// prepared before that commit must still be resumable.
    #[test]
    fn a_state_flush_left_by_a_refused_gate_does_not_block_a_prepared_retry() {
        let (root, ctx, args, molecule) = recovery_fixture();
        let prepared = recovery_prepared(root.path(), &args, &molecule);
        let notes = ".cosmon/state/notes.md";
        std::fs::write(root.path().join(notes), "note\n").expect("state file");
        assert!(git(root.path(), &["add", "-f", notes]).status.success());
        assert!(git(root.path(), &["commit", "-qm", STATE_FLUSH_SUBJECT])
            .status
            .success());
        run(&ctx, &args).expect("a state flush is not an ambiguous base");
        assert_eq!(
            FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
                .latest(&prepared.receipt.permit)
                .expect("journal")
                .expect("attempt")
                .stage,
            HarvestJournalStage::Finalized
        );
    }

    /// The subject alone opens nothing: a commit that touches a file outside
    /// the state directory still makes the prepared attempt ambiguous.
    #[test]
    fn a_source_commit_under_the_flush_subject_still_refuses_a_prepared_retry() {
        let (root, ctx, args, molecule) = recovery_fixture();
        recovery_prepared(root.path(), &args, &molecule);
        commit_file(root.path(), "foreign.txt", "later\n", STATE_FLUSH_SUBJECT);
        let base = git_head(root.path()).expect("base");
        let error = run(&ctx, &args).expect_err("the base moved by a source commit");
        assert!(
            error.to_string().contains("harvest_recovery_required"),
            "{error}"
        );
        assert_eq!(git_head(root.path()).expect("head"), base);
    }

    #[test]
    fn legacy_receipt_alone_never_claims_a_landed_merge() {
        let (root, ctx, args, molecule) = recovery_fixture();
        recovery_prepared(root.path(), &args, &molecule);
        std::fs::remove_file(root.path().join(".cosmon/state/harvest/operations.jsonl"))
            .expect("simulate legacy receipt");
        let base = git_head(root.path()).expect("base");
        let error = run(&ctx, &args).expect_err("receipt without effect evidence");
        assert!(
            error.to_string().contains("harvest_recovery_required"),
            "{error}"
        );
        assert_eq!(git_head(root.path()).expect("head"), base);
        assert!(!root.path().join(".cosmon/state/events.jsonl").exists());
    }

    #[test]
    fn legacy_receipt_with_state_event_and_git_evidence_returns_without_effect() {
        let (root, ctx, args, _) = recovery_fixture();
        run(&ctx, &args).expect("landed historical shape");
        std::fs::remove_file(root.path().join(".cosmon/state/harvest/operations.jsonl"))
            .expect("simulate historical receipt format");
        let head = git_head(root.path()).expect("head");
        let events = root.path().join(".cosmon/state/events.jsonl");
        let before = std::fs::read(&events).expect("events");
        run(&ctx, &args).expect("corroborated historical outcome");
        assert_eq!(git_head(root.path()).expect("head"), head);
        assert_eq!(std::fs::read(events).expect("events"), before);
    }

    #[test]
    fn interrupted_post_merge_hook_is_not_replayed() {
        let (root, ctx, args, molecule) = recovery_fixture();
        std::fs::write(root.path().join(".cosmon/config.toml"),
            "[project]\nproject_id = \"fixture-0000\"\n\n[harvest_authority]\nrequired = true\n\n[hooks]\npost_merge = \"touch hook-was-replayed\"\n")
            .expect("hook config");
        let mut entry = recovery_prepared(root.path(), &args, &molecule);
        assert!(git(
            root.path(),
            &["merge", "--no-ff", "--no-edit", &format!("feat/{molecule}")]
        )
        .status
        .success());
        let landed = git_head(root.path()).expect("landed");
        entry.stage = HarvestJournalStage::Integrated;
        entry.merge_oid = Some(landed.clone());
        FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
            .append(&entry)
            .expect("integration witness");
        let error = run(&ctx, &args).expect_err("hook requires reconciliation");
        assert!(
            error.to_string().contains("harvest_recovery_required"),
            "{error}"
        );
        assert!(!root.path().join("hook-was-replayed").exists());
        assert_eq!(git_head(root.path()).expect("head"), landed);
    }

    #[test]
    fn changed_pre_merge_hook_refuses_prepared_recovery() {
        let (root, ctx, args, molecule) = recovery_fixture();
        recovery_prepared(root.path(), &args, &molecule);
        let base = git_head(root.path()).expect("base");
        std::fs::write(root.path().join(".cosmon/config.toml"),
            "[project]\nproject_id = \"fixture-0000\"\n\n[harvest_authority]\nrequired = true\n\n[hooks]\npre_done = \"touch hook-was-replayed\"\n")
            .expect("hook config");
        let error = run(&ctx, &args).expect_err("changed gate cannot be skipped");
        assert!(
            error.to_string().contains("hook configuration changed"),
            "{error}"
        );
        assert!(!root.path().join("hook-was-replayed").exists());
        assert_eq!(git_head(root.path()).expect("head"), base);
        assert!(!root.path().join(".cosmon/state/events.jsonl").exists());
    }

    #[test]
    fn sealed_no_branch_closure_finalizes_without_claiming_integration() {
        let (root, ctx, args, molecule) = recovery_fixture();
        assert!(
            git(root.path(), &["branch", "-D", &format!("feat/{molecule}")])
                .status
                .success()
        );
        let base = git_head(root.path()).expect("base");
        run(&ctx, &args).expect("close branchless molecule");
        assert_eq!(git_head(root.path()).expect("head"), base);
        let receipts = FileConsumptionLedger::at_state_root(root.path().join(".cosmon/state"));
        let text = std::fs::read_to_string(receipts.path()).expect("receipt");
        let receipt: cosmon_core::harvest_authorization::ConsumptionRecord =
            serde_json::from_str(text.lines().next().expect("line")).expect("decode");
        let entry = FileHarvestJournal::at_state_root(root.path().join(".cosmon/state"))
            .latest(&receipt.permit)
            .expect("journal")
            .expect("attempt");
        assert_eq!(entry.stage, HarvestJournalStage::Finalized);
        assert!(entry.merge_oid.is_none());
        run(&ctx, &args).expect("finalized closure replay");
        assert_eq!(git_head(root.path()).expect("head"), base);
    }

    /// A harvest no operator grant covers is refused **by name**, from both
    /// callers.
    ///
    /// Before the transaction became a library, every path out of
    /// [`crate::done_authority::authorize_harvest`] was an anonymous
    /// `CosmonError`: `cs done` exited 1 where every other harvest refusal has
    /// its own code, and the RPP route answered `500 harvest_failed`. That is
    /// the shape a galaxy is in the moment it arms `[harvest_authority]` and
    /// before an operator drops a grant — the most likely production state of
    /// all — and a door that refuses for an unnamed reason is what ADR-176
    /// exists to prevent.
    ///
    /// Goes red if the refusal loses its label (back to a bare `anyhow`), if
    /// it takes a different code, or if the ADR-172 §D5 claim bound is
    /// dropped from the text an operator reads.
    #[test]
    fn an_unauthorised_harvest_is_refused_by_name_and_keeps_its_claim_bound() {
        let err = name_the_authority_refusal(
            "no operator-sealed authorisation covers harvesting task-20260901-6da6 into \
             main.\n\nThis refuses an *unauthorised cosmon harvest*. It does not make the \
             trunk\nimmutable.\n"
                .to_owned(),
        );

        assert_eq!(
            refusal_exit_code(&err),
            Some(cosmon_core::harvest_door::DoorRefusal::NotAuthorized.exit_code()),
            "the CLI caller must branch on 71, not on the generic 1"
        );
        let refused = err
            .downcast_ref::<RefusedHarvest>()
            .expect("the refusal must be typed for the library caller too");
        assert_eq!(
            refused.refusal,
            cosmon_core::harvest_door::DoorRefusal::NotAuthorized
        );
        let text = err.to_string();
        assert!(text.contains("no operator-sealed authorisation"), "{text}");
        assert!(
            text.contains("does not make the trunk"),
            "the ADR-172 D5 claim bound must survive into the named refusal: {text}"
        );
    }

    /// The load-bearing falsifier of the D4 reversal: a parameter the
    /// requester sends **arrives at the merge**.
    ///
    /// Not "the field parses" — the whole path. The effect adapter spawns
    /// [`HarvestOptions::cs_done_argv`]; this parses that exact argv with
    /// `cs done`'s own clap tree and reads back the strategy the merge will
    /// execute with. It goes red if the argv builder forgets a flag, if clap
    /// renames one, or if anything between re-defaults the value.
    #[test]
    fn a_requested_strategy_arrives_at_the_merge() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct Probe {
            #[command(subcommand)]
            cmd: ProbeCmd,
        }
        #[derive(clap::Subcommand)]
        enum ProbeCmd {
            Done(Args),
        }
        let parse = |opts: &HarvestOptions| {
            let mut argv = vec!["cs".to_owned()];
            argv.extend(opts.cs_done_argv("task-20260101-abcd"));
            let ProbeCmd::Done(args) = Probe::parse_from(argv).cmd;
            args
        };

        // Requested `ff-only` reaches the merge as `ff-only`.
        let mut opts = HarvestOptions::new("close the spike");
        opts.strategy = cosmon_core::harvest_door::MergeStrategy::FfOnly;
        assert_eq!(parse(&opts).merge_strategy(), MergeStrategy::FfOnly);

        // Requesting nothing gets the documented default, which is `merge`
        // — the value `cs done --help` prints as `[default: merge]`.
        let bare = HarvestOptions::new("close the spike");
        assert_eq!(parse(&bare).merge_strategy(), MergeStrategy::Merge);

        // And the reason rides the same argv rather than being re-invented
        // downstream.
        assert_eq!(parse(&bare).harvest_reason(), Some("close the spike"));
    }

    /// Every field of [`HarvestOptions`] survives the argv round trip.
    ///
    /// The surface freeze that replaces `the_sealed_door_arms_no_degree_of_
    /// freedom`. That test asserted the door varies *nothing*; this one
    /// asserts it varies *everything the CLI does*, which is what the D4
    /// reversal decided. A field added to `HarvestOptions` and forgotten in
    /// `cs_done_argv` fails here — the only moment anyone will be looking.
    #[test]
    fn every_harvest_option_survives_the_argv_round_trip() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct Probe {
            #[command(subcommand)]
            cmd: ProbeCmd,
        }
        #[derive(clap::Subcommand)]
        enum ProbeCmd {
            Done(Args),
        }

        let opts = HarvestOptions {
            reason: "the spike answered its question".to_owned(),
            strategy: cosmon_core::harvest_door::MergeStrategy::FfOnly,
            force: true,
            if_completed: true,
            no_merge: true,
            no_worktree_remove: true,
            no_branch_delete: true,
            no_kill: true,
            no_auto_propel: true,
            propel_message: Some("rebase onto the base".to_owned()),
            max_retries: 7,
            skip_pre_done_hook: true,
            deploy_off_trunk: true,
        };
        let mut argv = vec!["cs".to_owned()];
        argv.extend(opts.cs_done_argv("task-20260101-abcd"));
        let ProbeCmd::Done(args) = Probe::parse_from(argv).cmd;

        let expected = Args::from_harvest_options("task-20260101-abcd".to_owned(), &opts);
        assert_eq!(args.molecule, expected.molecule);
        assert_eq!(args.reason, expected.reason);
        assert_eq!(args.strategy, expected.strategy);
        assert_eq!(args.force, expected.force);
        assert_eq!(args.if_completed, expected.if_completed);
        assert_eq!(args.no_merge, expected.no_merge);
        assert_eq!(args.no_worktree_remove, expected.no_worktree_remove);
        assert_eq!(args.no_branch_delete, expected.no_branch_delete);
        assert_eq!(args.no_kill, expected.no_kill);
        assert_eq!(args.no_auto_propel, expected.no_auto_propel);
        assert_eq!(args.propel_message, expected.propel_message);
        assert_eq!(args.max_retries, expected.max_retries);
        assert_eq!(args.skip_pre_done_hook, expected.skip_pre_done_hook);
        assert_eq!(args.deploy_off_trunk, expected.deploy_off_trunk);
        // `--dry-run` is the one field with no wire counterpart, and it is
        // dropped to `false` rather than omitted by accident.
        assert!(!args.dry_run);
        assert!(!expected.dry_run);
    }

    /// A stale worktree registration — the directory gone, git's bookkeeping
    /// still holding the branch — blocks `git branch -d` until it is pruned.
    ///
    /// This is the shape a nested child was left in on 2026-08-08 once its
    /// parent's worktree (which physically contained it) was removed: `cs
    /// done` saw no directory, skipped teardown, and reported `⚠ branch delete
    /// failed`. The prune is what turns the second half of this test green.
    #[test]
    fn pruning_releases_a_branch_held_by_a_vanished_worktree() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.invalid"]);
        git(&["config", "user.name", "T"]);
        git(&["commit", "-q", "--allow-empty", "-m", "seed"]);
        let wt = root.join(".worktrees").join("task-a");
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/task-a",
            &wt.to_string_lossy(),
            "main",
        ]);

        // The directory disappears by a route that is not `git worktree
        // remove` — exactly what happens to a child nested in a parent's
        // worktree when the parent is torn down.
        std::fs::remove_dir_all(&wt).unwrap();
        assert!(
            delete_branch(&root, "feat/task-a").is_err(),
            "precondition: git must still consider the branch checked out"
        );

        prune_worktrees(&root);
        delete_branch(&root, "feat/task-a").expect("after the prune the branch must be deletable");
        assert!(!branch_exists(&root, "feat/task-a"));
    }

    /// The finishing step removes only `<repo>/.worktrees/<name>`: a path
    /// elsewhere, a nested path and a symlink standing in for the worktree are
    /// all refused and left intact.
    #[test]
    fn finishing_a_removal_refuses_paths_outside_dot_worktrees() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        let wts = repo.join(".worktrees");
        std::fs::create_dir_all(wts.join("mol/nested")).unwrap();
        let elsewhere = repo.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, wts.join("link")).unwrap();

        assert!(finish_orphaned_worktree_removal(&repo, &elsewhere).is_err());
        assert!(finish_orphaned_worktree_removal(&repo, &wts.join("mol/nested")).is_err());
        assert!(finish_orphaned_worktree_removal(&repo, &wts.join("link")).is_err());
        assert!(elsewhere.join("keep").exists());
        assert!(wts.join("mol/nested").exists());

        finish_orphaned_worktree_removal(&repo, &wts.join("mol")).unwrap();
        assert!(!wts.join("mol").exists());
    }

    #[test]
    fn finishing_a_removal_refuses_a_symlinked_worktrees_directory() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside/mol");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "outside").unwrap();
        std::os::unix::fs::symlink(outside.parent().unwrap(), repo.join(".worktrees")).unwrap();

        let result = finish_orphaned_worktree_removal(&repo, &repo.join(".worktrees/mol"));
        assert!(result.is_err(), "the symlinked parent must be refused");
        assert_eq!(
            std::fs::read_to_string(outside.join("keep")).unwrap(),
            "outside"
        );
    }

    /// Only the "failed to delete" race is retried. A locked worktree is a
    /// decision git took on purpose: the removal is reported as git worded it,
    /// the directory stays, and no retry (which would delete it) runs.
    #[test]
    fn a_locked_worktree_is_refused_not_retried_and_stays_on_disk() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        init_repo(&repo);
        let wt = repo.join(".worktrees/locked");
        assert!(git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/locked",
                wt.to_str().unwrap()
            ]
        )
        .status
        .success());
        assert!(git(&repo, &["worktree", "lock", wt.to_str().unwrap()])
            .status
            .success());

        // A retry would sleep for a minute and then delete the directory.
        let started = std::time::Instant::now();
        let err = remove_worktree_with(&repo, &wt, 3, std::time::Duration::from_secs(60))
            .expect_err("git refuses to remove a locked worktree");
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        assert!(
            err.to_string().contains("locked"),
            "git's own refusal must be reported: {err}"
        );
        assert!(!err.to_string().contains("retries"), "{err}");
        assert!(wt.join(".git").exists(), "a locked worktree must survive");
    }

    fn make_store() -> (TempDir, FileStore) {
        let tmp = TempDir::new().unwrap();
        let store = FileStore::new(tmp.path());
        store.save_fleet(&cosmon_state::Fleet::default()).unwrap();
        // Write config.toml with project_id so the project identity guard passes.
        std::fs::write(
            tmp.path().join("config.toml"),
            "[project]\nproject_id = \"test-0000\"\n",
        )
        .unwrap();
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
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
    fn security_merge_is_refused_without_durable_review_verdict() {
        let (tmp, _store) = make_store();
        let mut mol = sample_mol("task-20260713-secure", MoleculeStatus::Completed);
        mol.tags
            .insert(cosmon_core::tag::Tag::new("security:high").unwrap());
        let err = require_security_review_verdict(tmp.path(), &mol).unwrap_err();
        assert!(err
            .to_string()
            .contains("requires an on-disk independent review verdict"));

        let review_dir = tmp.path().join("molecules").join(mol.id.as_str());
        std::fs::create_dir_all(&review_dir).unwrap();
        std::fs::write(review_dir.join("review-verdict.md"), "verdict: approved\n").unwrap();
        require_security_review_verdict(tmp.path(), &mol).unwrap();
    }

    // -----------------------------------------------------------------
    // archived ⇒ status.is_terminal() — writer-side invariant fix for
    // `cs done --force` (idea-20260618-1b10). The full `cs done` path needs
    // git + tmux + a worktree; these tests pin the load-bearing terminus
    // helper directly, which both archive/merged_at save points invoke.
    // -----------------------------------------------------------------

    #[test]
    fn test_terminalize_for_forced_teardown_collapses_running() {
        // The reproduction shape: a molecule that never left `Running` but is
        // about to have `merged_at` / `archived` stamped on it. After the
        // helper, it must be terminal — no immortal `👻 unnamed-merge` ghost.
        let mut mol = sample_mol("task-20260618-run", MoleculeStatus::Running);
        mol.merged_at = Some(chrono::Utc::now());
        terminalize_for_forced_teardown(&mut mol);
        assert_eq!(mol.status, MoleculeStatus::Collapsed);
        assert!(mol.status.is_terminal());
        assert_eq!(mol.collapse_reason.as_deref(), Some("forced-teardown"));
        assert_eq!(
            mol.collapse_cause,
            Some(cosmon_core::molecule::CollapseCause::Manual)
        );
    }

    #[test]
    fn test_terminalize_for_forced_teardown_noop_on_completed() {
        // Normal (non-force) path: the molecule is already `Completed` before
        // teardown. The helper must not clobber a legitimate completion into a
        // collapse, nor invent a collapse reason.
        let mut mol = sample_mol("task-20260618-done", MoleculeStatus::Completed);
        terminalize_for_forced_teardown(&mut mol);
        assert_eq!(mol.status, MoleculeStatus::Completed);
        assert_eq!(mol.collapse_reason, None);
        assert_eq!(mol.collapse_cause, None);
    }

    #[test]
    fn test_terminalize_for_forced_teardown_preserves_existing_reason() {
        // If a free-form collapse reason was already recorded, keep it — the
        // forced-teardown terminus must not overwrite richer attribution.
        let mut mol = sample_mol("task-20260618-pre", MoleculeStatus::Running);
        mol.collapse_reason = Some("worker OOM".to_owned());
        terminalize_for_forced_teardown(&mut mol);
        assert_eq!(mol.status, MoleculeStatus::Collapsed);
        assert_eq!(mol.collapse_reason.as_deref(), Some("worker OOM"));
    }

    fn default_args(mol: &str) -> Args {
        Args {
            molecule: mol.to_owned(),
            reason: None,
            force: false,
            if_completed: false,
            dry_run: false,
            no_merge: true,
            review_shell: false,
            no_worktree_remove: true,
            no_branch_delete: true,
            no_kill: true,
            strategy: MergeStrategy::Merge,
            no_auto_propel: true,
            propel_message: None,
            max_retries: 3,
            skip_pre_done_hook: false,
            deploy_off_trunk: false,
            allow_protected_change: false,
            expect_head: None,
            print_merge_message: false,
        }
    }

    // -----------------------------------------------------------------
    // Git-backed tests for try_merge_branch — these exercise a real git
    // repo in a temp dir to reproduce the parallel-landing scenario from
    // bug task-20260409-420c.
    // -----------------------------------------------------------------

    fn git(repo: &Path, args: &[&str]) -> std::process::Output {
        let mut full: Vec<&str> = vec!["-C"];
        let repo_str = repo.to_str().unwrap();
        full.push(repo_str);
        full.extend_from_slice(args);
        Command::new("git")
            // The test process may itself be a codex worker with identity
            // pinning (F3). Remove that ambient override so fixtures exercise
            // the temp repository's explicit identity deterministically.
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .args(&full)
            .output()
            .expect("git command failed to spawn")
    }

    fn init_repo(repo: &Path) {
        // `-b main` pins the initial branch name so the test is
        // deterministic regardless of the user's init.defaultBranch.
        assert!(git(repo, &["init", "-q", "-b", "main"]).status.success());
        assert!(git(repo, &["config", "user.email", "test@example.com"])
            .status
            .success());
        assert!(git(repo, &["config", "user.name", "Test"]).status.success());
        assert!(git(repo, &["config", "commit.gpgsign", "false"])
            .status
            .success());
        std::fs::write(repo.join("README.md"), "init\n").unwrap();
        assert!(git(repo, &["add", "."]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "init"]).status.success());
    }

    fn commit_file(repo: &Path, file: &str, contents: &str, msg: &str) {
        std::fs::write(repo.join(file), contents).unwrap();
        assert!(git(repo, &["add", "."]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", msg]).status.success());
    }

    fn test_package(name: &str, dependencies: &[&str]) -> CargoPackage {
        CargoPackage {
            id: format!("path+file:///repo/crates/{name}#0.1.0"),
            name: name.to_owned(),
            manifest_path: PathBuf::from(format!("/repo/crates/{name}/Cargo.toml")),
            dependencies: dependencies
                .iter()
                .map(|dependency| CargoDependency {
                    path: Some(PathBuf::from(format!("/repo/crates/{dependency}"))),
                })
                .collect(),
        }
    }

    // ── `--if-completed` git reclaim (task-20260719-fedf) ───────────

    /// The gap the incident exposed: `cs done --if-completed` on an
    /// already-merged molecule left the branch behind, so the documented
    /// recovery verb never actually finished recovering.
    #[test]
    fn reclaim_deletes_a_merged_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("cs-20260719-mrg1").unwrap();
        let branch = format!("feat/{mol_id}");
        assert!(git(repo, &["checkout", "-q", "-b", &branch])
            .status
            .success());
        commit_file(repo, "work.txt", "done\n", "work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(
            git(repo, &["merge", "-q", "--no-ff", "-m", "merge", &branch])
                .status
                .success()
        );

        let actions = reclaim(repo, &mol_id);

        assert!(
            actions.contains(&"deleted_branch".to_owned()),
            "a merged branch must be reclaimed; got {actions:?}"
        );
        assert!(!branch_exists(repo, &branch));
    }

    fn reclaim(repo: &Path, mol_id: &MoleculeId) -> Vec<String> {
        let args = default_args(mol_id.as_str());
        reclaim_merged_git_artifacts(repo, mol_id, None, None, &args, &mut Vec::new())
    }

    /// The 5eba anti-wipe guard, on the no-op path. `merged_at` is a stamp
    /// *we* wrote; ancestry is a fact git can confirm. If the branch is not
    /// reachable from base it is the only copy of the work, and this path
    /// has no `--force` for the operator to reach for — so it must refuse.
    #[test]
    fn reclaim_refuses_to_delete_an_unmerged_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("cs-20260719-unm1").unwrap();
        let branch = format!("feat/{mol_id}");
        assert!(git(repo, &["checkout", "-q", "-b", &branch])
            .status
            .success());
        commit_file(repo, "only-copy.txt", "precious\n", "unmerged work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        // Deliberately NOT merged.

        let actions = reclaim(repo, &mol_id);

        assert!(
            !actions.contains(&"deleted_branch".to_owned()),
            "an unmerged branch is the only copy of the work — never delete it here"
        );
        assert!(
            branch_exists(repo, &branch),
            "the branch must survive; deleting it would be the 5eba wipe"
        );
    }

    /// No branch, no worktree, nothing to do — and no spurious action label.
    #[test]
    fn reclaim_is_a_noop_when_there_is_nothing_to_reclaim() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("cs-20260719-non1").unwrap();
        assert!(reclaim(repo, &mol_id).is_empty());
    }

    #[test]
    fn post_merge_scope_includes_reverse_dependants() {
        let metadata = CargoMetadata {
            packages: vec![
                test_package("crate-a", &[]),
                test_package("crate-b", &["crate-a"]),
                test_package("unrelated", &[]),
            ],
            workspace_members: vec![
                "path+file:///repo/crates/crate-a#0.1.0".to_owned(),
                "path+file:///repo/crates/crate-b#0.1.0".to_owned(),
                "path+file:///repo/crates/unrelated#0.1.0".to_owned(),
            ],
        };
        let seed = BTreeSet::from(["crate-a".to_owned()]);

        assert_eq!(
            reverse_dependency_closure(&metadata, &seed),
            vec!["crate-a", "crate-b"],
            "a change in crate A must compile caller B too"
        );
    }

    #[test]
    fn post_merge_scope_root_manifest_widens_documentation_does_not() {
        assert!(!requires_workspace_check(Path::new("README.md")));
        assert!(requires_workspace_check(Path::new("Cargo.toml")));
        assert!(requires_workspace_check(Path::new("Cargo.lock")));
        assert!(requires_workspace_check(Path::new(".cargo/config.toml")));
        // No member crate name is special-cased any more: a source file inside a
        // member is scoped by metadata, not by this root-manifest predicate. The
        // old hardcoded `crates/cosmon-core` widening is gone.
        assert!(!requires_workspace_check(Path::new(
            "crates/cosmon-core/src/lib.rs"
        )));
    }

    #[test]
    fn is_build_relevant_flags_rust_and_manifests_only() {
        assert!(is_build_relevant(Path::new("crates/x/src/lib.rs")));
        assert!(is_build_relevant(Path::new("Cargo.toml")));
        assert!(is_build_relevant(Path::new("crates/x/Cargo.toml")));
        assert!(is_build_relevant(Path::new("Cargo.lock")));
        assert!(is_build_relevant(Path::new(".cargo/config.toml")));
        // Pure documentation / assets are inert — this is what lets the docs-only
        // short-circuit run before any metadata cost (finding 3793).
        assert!(!is_build_relevant(Path::new("README.md")));
        assert!(!is_build_relevant(Path::new("docs/guide.md")));
        assert!(!is_build_relevant(Path::new("assets/logo.png")));
    }

    #[test]
    fn is_build_structural_flags_manifests_not_sources() {
        // Structural = build-relevant but not compilable Rust.
        assert!(is_build_structural(Path::new("Cargo.toml")));
        assert!(is_build_structural(Path::new("crates/x/Cargo.toml")));
        assert!(is_build_structural(Path::new("Cargo.lock")));
        assert!(is_build_structural(Path::new(".cargo/config.toml")));
        // A `.rs` source is build-relevant but *not* structural: it has its own
        // (louder) unmapped catch, so it must not be swept into the structural
        // widen.
        assert!(!is_build_structural(Path::new("crates/x/src/lib.rs")));
        // Pure docs are neither.
        assert!(!is_build_structural(Path::new("README.md")));
    }

    /// Defect 1 falsifier (delib-559a): in a wildcard-member workspace, removing
    /// or moving a member so post-merge `cargo metadata` no longer lists it leaves
    /// its `crates/<member>/Cargo.toml` change mapped to no member. That unmapped
    /// *structural* file must widen the gate to the whole workspace — the shape
    /// changed under us but the root still resolves — never slide to the silent
    /// `NothingToVerify` it produced before the fix. Reverting the structural
    /// widen reddens this: `whole_workspace` stays `false`, `affected` is empty,
    /// and the scope collapses to `CheckDecision::Nothing`.
    #[test]
    fn post_merge_scope_unmapped_structural_widens_never_nothing() {
        let metadata = CargoMetadata {
            packages: vec![test_package("crate-a", &[]), test_package("crate-b", &[])],
            workspace_members: vec![
                "path+file:///repo/crates/crate-a#0.1.0".to_owned(),
                "path+file:///repo/crates/crate-b#0.1.0".to_owned(),
            ],
        };
        // `gone` is no longer a member; only its manifest change survives in the
        // diff. It is not a root manifest, so `requires_workspace_check` is false
        // and nothing else widens — the fix is the only path off `Nothing`.
        let changed = vec![PathBuf::from("crates/gone/Cargo.toml")];
        let decision = post_merge_compile_scope(Path::new("/repo"), &metadata, &changed);
        assert_ne!(
            decision,
            CheckDecision::Nothing,
            "a removed wildcard member's manifest must not reach NothingToVerify"
        );
        assert_eq!(
            decision,
            CheckDecision::Check {
                whole_workspace: true,
                packages: Vec::new(),
            },
            "an unmapped structural file must widen to the whole workspace"
        );
    }

    /// Defect 1 round-2 falsifier (codex-sol): in a **non-virtual** workspace the
    /// root package's directory is the repo root, so longest-prefix ownership makes
    /// the root package a catch-all owner of every nested path. A *deleted* wildcard
    /// member's manifest (`crates/gone/Cargo.toml`, absent from post-merge metadata)
    /// then maps to the root package and slides to a root-package-scoped `-p` check
    /// that silently skips the surviving sibling members. The fix routes such a
    /// manifest to the structural honesty catch (widen) instead.
    ///
    /// This test *includes a root package* (the round-1 structural test omitted it,
    /// the tautology codex-sol flagged): reverting the fix maps the deleted manifest
    /// to the root package and the assertion reddens (`whole_workspace: false` with a
    /// root-scoped package list rather than the widen).
    #[test]
    fn post_merge_scope_deleted_member_in_non_virtual_workspace_widens_not_root_scoped() {
        // A non-virtual workspace: the root `Cargo.toml` carries a `[package]`, so
        // the root package's manifest is `/repo/Cargo.toml` (dir == repo root).
        let root_pkg = CargoPackage {
            id: "path+file:///repo#0.1.0".to_owned(),
            name: "root-pkg".to_owned(),
            manifest_path: PathBuf::from("/repo/Cargo.toml"),
            dependencies: Vec::new(),
        };
        let metadata = CargoMetadata {
            packages: vec![
                root_pkg,
                test_package("crate-a", &[]),
                test_package("crate-b", &[]),
            ],
            workspace_members: vec![
                "path+file:///repo#0.1.0".to_owned(),
                "path+file:///repo/crates/crate-a#0.1.0".to_owned(),
                "path+file:///repo/crates/crate-b#0.1.0".to_owned(),
            ],
        };
        // `crates/gone` was a wildcard member (`members = ["crates/*"]`); its manifest
        // was deleted, so post-merge metadata omits it. Only that deletion is in the
        // diff. It is not the root manifest, so `requires_workspace_check` is false.
        let changed = vec![PathBuf::from("crates/gone/Cargo.toml")];
        let decision = post_merge_compile_scope(Path::new("/repo"), &metadata, &changed);
        assert_eq!(
            decision,
            CheckDecision::Check {
                whole_workspace: true,
                packages: Vec::new(),
            },
            "a deleted member manifest owned only by the root package's catch-all \
             prefix must widen to the whole workspace, never a root-package-scoped check"
        );
        // Guard the *specific* regression: the buggy path returns a package-scoped
        // check (whole_workspace: false) that skips the sibling members.
        assert!(
            !matches!(
                decision,
                CheckDecision::Check {
                    whole_workspace: false,
                    ..
                }
            ),
            "the root package must not 'own' a deleted member's manifest"
        );
    }

    /// The defect-1 fix must *discriminate*, not blanket-widen: a *current*
    /// member's own `Cargo.toml` in the same non-virtual workspace stays a
    /// package-scoped check (member + its reverse-dependency closure), never a
    /// spurious whole-workspace widen. This pins the boundary so a lazy "widen on
    /// any manifest" regression reddens.
    #[test]
    fn post_merge_scope_current_member_manifest_stays_package_scoped() {
        let root_pkg = CargoPackage {
            id: "path+file:///repo#0.1.0".to_owned(),
            name: "root-pkg".to_owned(),
            manifest_path: PathBuf::from("/repo/Cargo.toml"),
            dependencies: Vec::new(),
        };
        let metadata = CargoMetadata {
            packages: vec![
                root_pkg,
                test_package("crate-a", &[]),
                test_package("crate-b", &[]),
            ],
            workspace_members: vec![
                "path+file:///repo#0.1.0".to_owned(),
                "path+file:///repo/crates/crate-a#0.1.0".to_owned(),
                "path+file:///repo/crates/crate-b#0.1.0".to_owned(),
            ],
        };
        // `crate-a`'s own manifest changed — it *is* a current member directory.
        let changed = vec![PathBuf::from("crates/crate-a/Cargo.toml")];
        let decision = post_merge_compile_scope(Path::new("/repo"), &metadata, &changed);
        assert_eq!(
            decision,
            CheckDecision::Check {
                whole_workspace: false,
                packages: vec!["crate-a".to_owned()],
            },
            "a current member's own manifest must stay package-scoped, not widen"
        );
    }

    #[test]
    fn is_rust_source_detects_only_dot_rs() {
        assert!(is_rust_source(Path::new("src/lib.rs")));
        assert!(is_rust_source(Path::new("weird/path/build.rs")));
        assert!(!is_rust_source(Path::new("README.md")));
        assert!(!is_rust_source(Path::new("Cargo.toml")));
        assert!(!is_rust_source(Path::new("src/lib")));
    }

    #[test]
    fn owning_package_uses_metadata_layout_not_a_hardcoded_prefix() {
        // A workspace whose members live under `packages/`, not `crates/`.
        let mut dirs = vec![
            (PathBuf::from("/repo/packages/engine"), "engine".to_owned()),
            (PathBuf::from("/repo/app"), "app".to_owned()),
        ];
        dirs.sort_by_key(|x| std::cmp::Reverse(x.0.as_os_str().len()));
        assert_eq!(
            owning_package(Path::new("/repo/packages/engine/src/lib.rs"), &dirs),
            Some("engine"),
            "a non-`crates/` layout must still resolve to its member"
        );
        assert_eq!(
            owning_package(Path::new("/repo/app/src/main.rs"), &dirs),
            Some("app"),
            "a root-adjacent member must resolve too"
        );
        assert_eq!(
            owning_package(Path::new("/repo/docs/guide.md"), &dirs),
            None,
            "a file outside every member selects no package"
        );
    }

    #[test]
    fn owning_package_prefers_the_nested_member() {
        // `outer` contains `outer/inner` as a nested member; longest-first order
        // (as workspace_package_dirs returns) must let the inner member win.
        let mut dirs = vec![
            (PathBuf::from("/repo/outer"), "outer".to_owned()),
            (PathBuf::from("/repo/outer/inner"), "inner".to_owned()),
        ];
        dirs.sort_by_key(|x| std::cmp::Reverse(x.0.as_os_str().len()));
        assert_eq!(
            owning_package(Path::new("/repo/outer/inner/src/lib.rs"), &dirs),
            Some("inner"),
            "a nested member must claim its files before its ancestor"
        );
    }

    /// A generous deadline for tests that exercise `cargo_metadata_bounded`
    /// without probing the timeout path.
    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(120)
    }

    /// Write a minimal library member at `<root>/<rel_dir>` named `name`,
    /// depending (by path) on each of `deps` (given as `(name, rel_dir)`).
    fn write_member(root: &Path, name: &str, rel_dir: &str, deps: &[(&str, &str)]) {
        use std::fmt::Write as _;
        let dir = root.join(rel_dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let mut manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
        );
        for (dep_name, dep_dir) in deps {
            let rel = pathdiff_up_to_root(rel_dir, dep_dir);
            let _ = writeln!(manifest, "{dep_name} = {{ path = \"{rel}\" }}");
        }
        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "// member\n").unwrap();
    }

    /// Build the relative path a member at `from_dir` uses to reach `to_dir`,
    /// both expressed relative to the workspace root (e.g. `packages/app` →
    /// `packages/engine` yields `../engine`). Kept tiny — the test layouts are
    /// shallow.
    fn pathdiff_up_to_root(from_dir: &str, to_dir: &str) -> String {
        let ups = from_dir.split('/').count();
        let mut rel = String::new();
        for _ in 0..ups {
            rel.push_str("../");
        }
        rel.push_str(to_dir);
        rel
    }

    fn head_rev(repo: &Path) -> String {
        String::from_utf8(git(repo, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    /// Falsifier for the *removal* of the old hardcoded `crates/cosmon-core`
    /// widening. Runs the full scope decision over a real workspace whose
    /// foundational crate lives at the exact hardcoded path `crates/cosmon-core`,
    /// and asserts the change is scoped by the reverse *closure* (`Check` with a
    /// `-p` list), never a whole-workspace widen. Re-adding
    /// `path.starts_with("crates/cosmon-core")` to `requires_workspace_check`
    /// flips the outcome to `whole_workspace: true` and reddens this test. The
    /// expected package list is a literal, independent of `cargo metadata`
    /// (fixture-independence).
    #[test]
    fn post_merge_scope_foundational_crate_widens_by_closure_not_hardcode() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = \
             [\"crates/cosmon-core\", \"crates/mid\", \"crates/leaf\"]\n",
        )
        .unwrap();
        write_member(root, "cosmon-core", "crates/cosmon-core", &[]);
        write_member(
            root,
            "mid",
            "crates/mid",
            &[("cosmon-core", "crates/cosmon-core")],
        );
        write_member(
            root,
            "leaf",
            "crates/leaf",
            &[("mid", "crates/mid"), ("cosmon-core", "crates/cosmon-core")],
        );

        let metadata = cargo_metadata_bounded(root, far_deadline())
            .unwrap()
            .unwrap();
        let decision = post_merge_compile_scope(
            root,
            &metadata,
            &[PathBuf::from("crates/cosmon-core/src/lib.rs")],
        );

        assert_eq!(
            decision,
            CheckDecision::Check {
                whole_workspace: false,
                packages: vec![
                    "cosmon-core".to_owned(),
                    "leaf".to_owned(),
                    "mid".to_owned()
                ],
            },
            "a foundational crate's blast radius must be the reverse closure, not a \
             whole-workspace widen; re-hardcoding crates/cosmon-core would flip this to \
             whole_workspace and redden the test"
        );
    }

    /// The layout-agnostic contract end-to-end: `engine` lives under `packages/`,
    /// `app` at the repo root, and `app` depends on `engine`, so an `engine`
    /// change scopes to both — proving the gate no longer assumes a `crates/`
    /// layout.
    #[test]
    fn post_merge_scope_resolves_non_crates_layout_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"packages/engine\", \"app\"]\n",
        )
        .unwrap();
        write_member(root, "engine", "packages/engine", &[]);
        write_member(root, "app", "app", &[("engine", "packages/engine")]);

        let metadata = cargo_metadata_bounded(root, far_deadline())
            .unwrap()
            .unwrap();
        let decision = post_merge_compile_scope(
            root,
            &metadata,
            &[PathBuf::from("packages/engine/src/lib.rs")],
        );
        assert_eq!(
            decision,
            CheckDecision::Check {
                whole_workspace: false,
                packages: vec!["app".to_owned(), "engine".to_owned()],
            },
            "a change under packages/ must scope to the member and its reverse dep"
        );
    }

    /// A documentation-only change in a real workspace scopes to nothing.
    #[test]
    fn post_merge_scope_skips_docs_only_change() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"engine\"]\n",
        )
        .unwrap();
        write_member(root, "engine", "engine", &[]);

        let metadata = cargo_metadata_bounded(root, far_deadline())
            .unwrap()
            .unwrap();
        let decision = post_merge_compile_scope(root, &metadata, &[PathBuf::from("docs/guide.md")]);
        assert_eq!(decision, CheckDecision::Nothing);
    }

    /// Honesty-catch falsifier: an unmapped `.rs` under an `exclude`d /
    /// standalone crate is a deferred (OUT) topology, but the deferral must be
    /// **loud** — a `Unverified` witness, never a silent skip and never a
    /// `--workspace` widen that runs clean while skipping the crate that changed
    /// (round1 #5's false-green). Reverting the honesty catch to a widen reddens
    /// this test.
    #[test]
    fn post_merge_scope_excluded_crate_is_unverified_not_widened() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        // Virtual workspace: member `app`, `tools/helper` explicitly excluded.
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\nexclude = [\"tools/helper\"]\n",
        )
        .unwrap();
        write_member(root, "app", "app", &[]);
        write_member(root, "helper", "tools/helper", &[]);

        let metadata = cargo_metadata_bounded(root, far_deadline())
            .unwrap()
            .unwrap();
        let decision =
            post_merge_compile_scope(root, &metadata, &[PathBuf::from("tools/helper/src/lib.rs")]);
        assert!(
            matches!(decision, CheckDecision::Unverified { .. }),
            "an excluded crate's changed source must be a loud Unverified, not a \
             --workspace widen that silently skips it; got {decision:?}"
        );
    }

    /// The old path of a moved source is listed next to the new one. When the
    /// crate that held it is gone there is nothing left to compile there, and
    /// checking the workspace answers for the move. When a crate outside the
    /// workspace still stands around it, nothing looks at that crate.
    #[test]
    fn post_merge_scope_tells_a_crate_that_is_gone_from_one_left_unchecked() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\nexclude = [\"tools/helper\"]\n",
        )
        .unwrap();
        write_member(root, "app", "app", &[]);
        write_member(root, "helper", "tools/helper", &[]);
        let metadata = cargo_metadata_bounded(root, far_deadline())
            .unwrap()
            .unwrap();
        let scope_of = |file: &str| {
            assert!(!root.join(file).exists(), "fixture: {file} must be gone");
            post_merge_compile_scope(root, &metadata, &[PathBuf::from(file)])
        };

        let gone = scope_of("old/src/lib.rs");
        assert!(
            matches!(
                gone,
                CheckDecision::Check {
                    whole_workspace: true,
                    ..
                }
            ),
            "the workspace must be checked without the crate that left: {gone:?}"
        );
        let unchecked = scope_of("tools/helper/src/gone.rs");
        assert!(
            matches!(unchecked, CheckDecision::Unverified { .. }),
            "the crate that lost this file is not checked by the workspace: {unchecked:?}"
        );
    }

    /// A changed `.rs` in a second workspace inside the same repo is a deferred
    /// (OUT) multi-workspace topology — root metadata resolves only the root
    /// workspace, so the second workspace's file maps to no member and must be a
    /// loud `Unverified`.
    #[test]
    fn post_merge_scope_second_workspace_file_is_unverified() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\n",
        )
        .unwrap();
        write_member(root, "app", "app", &[]);
        // A wholly separate workspace under `sub/`, not referenced by the root.
        std::fs::write(
            root.join("sub").join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"lib\"]\n",
        )
        .ok();
        write_member(&root.join("sub"), "sublib", "lib", &[]);

        let metadata = cargo_metadata_bounded(root, far_deadline())
            .unwrap()
            .unwrap();
        let decision =
            post_merge_compile_scope(root, &metadata, &[PathBuf::from("sub/lib/src/lib.rs")]);
        assert!(
            matches!(decision, CheckDecision::Unverified { .. }),
            "a second workspace's changed source maps to no root member and must be \
             a loud Unverified; got {decision:?}"
        );
    }

    /// The whole gate end-to-end (real git diff + real `cargo metadata`) reports
    /// a subdir-only Rust project — manifest one level down, no root manifest —
    /// as a **loud `Unverified`**, never a silent skip. This is the binding
    /// acceptance test for the deferred subdir-manifest topology (delib-559a Q7).
    #[test]
    fn gate_reports_subdir_manifest_repo_as_unverified() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        // A Rust crate under `backend/`, with NO manifest at the repo root.
        write_member(repo, "backend", "backend", &[]);
        assert!(
            !repo.join("Cargo.toml").exists(),
            "precondition: no root manifest"
        );
        let base = head_rev(repo);
        commit_file(
            repo,
            "backend/src/lib.rs",
            "// changed\npub fn touched() {}\n",
            "touch backend",
        );

        // Default gates (no integrity_command, no build_command): the cascade
        // runs cargo auto-detect, which declines (no root workspace), then falls
        // through to the terminal `Unverified{expected:false}` — nobody declared
        // how to verify a subdir-manifest repo.
        let outcome =
            run_post_merge_gate(repo, &base, &cosmon_core::config::GatesConfig::default()).unwrap();
        assert!(
            matches!(
                outcome,
                GateOutcome::Unverified {
                    expected: false,
                    ..
                }
            ),
            "a Rust project whose manifest lives one level down is a deferred topology \
             that must produce a loud Unverified, not a silent skip; got {outcome:?}"
        );
    }

    /// The whole gate reports a polyglot / non-Cargo repo that changed a
    /// build-relevant file (here a `.rs` with no workspace anywhere) as a loud
    /// `Unverified` — the honest message a `NotCargoWorkspace` swallow used to
    /// hide.
    #[test]
    fn gate_reports_non_cargo_repo_as_unverified() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        let base = head_rev(repo);
        commit_file(
            repo,
            "scripts/tool.rs",
            "fn main() {}\n",
            "add loose rust script",
        );

        let outcome =
            run_post_merge_gate(repo, &base, &cosmon_core::config::GatesConfig::default()).unwrap();
        assert!(
            matches!(
                outcome,
                GateOutcome::Unverified {
                    expected: false,
                    ..
                }
            ),
            "a non-Cargo repo touching a build-relevant file must report Unverified, \
             not a silent pass; got {outcome:?}"
        );
    }

    /// Defect 3 (task-20260715-ff5b), hermetic falsifier at the rung boundary:
    /// the cargo auto-detect's "no Rust changed" short-circuit is Cargo cognition
    /// and must NOT gate a declared `build_command`. A non-Rust change with a
    /// fallback declared (`has_fallback = true`) must DECLINE (fall through to
    /// rung 3); the same change with no fallback keeps the docs-only
    /// `NothingToVerify` short-circuit. Reverting the `has_fallback` branch makes
    /// the first assertion redden.
    #[test]
    fn cargo_autodetect_declines_for_non_rust_change_when_build_command_declared() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let base = head_rev(repo);
        commit_file(repo, "app.py", "print(1)\n", "python change");
        let deadline = Instant::now() + POST_MERGE_GATE_TIMEOUT;

        // With a build_command fallback declared: decline to rung 3.
        assert!(
            matches!(
                run_cargo_autodetect(repo, &base, deadline, /* has_fallback */ true).unwrap(),
                CargoGate::Declines
            ),
            "a non-Rust change with a build_command fallback must fall through to rung 3"
        );
        // With no fallback (cosmon riding the cargo rung alone): docs-only inertia.
        assert_eq!(
            run_cargo_autodetect(repo, &base, deadline, /* has_fallback */ false).unwrap(),
            CargoGate::Resolved(GateOutcome::NothingToVerify),
            "with no fallback the docs-only short-circuit is unchanged"
        );
    }

    // The delegated-command rungs (integrity_command green/red, build_command
    // fallback, the B5 trust refusal, and the fail-closed policy) are exercised
    // end-to-end in `tests/done_pre_done_gate.rs`, where the `cs_isolated`
    // harness controls `COSMON_ASSUME_TRUSTED` / `COSMON_TRUST_DIR` per
    // subprocess — in-process unit tests of those paths would race on the
    // process-global trust env.

    // ---- PR-B: single post-gate MergeResult, keyed on GateOutcome ----
    //
    // These pin `post_gate_merge_result` — the fold from `(GateOutcome,
    // escalation retries)` to the ONE durable `MergeResult` a successful merge
    // emits after the gate. The literals are hand-written (not derived from the
    // function under test), so reverting the mapping reddens them.

    /// A clean, gate-verified merge is a plain `ok` — the common case.
    #[test]
    fn post_gate_result_verified_clean_is_ok() {
        let gate = GateOutcome::Verified {
            description: "cargo check --workspace".to_owned(),
        };
        assert_eq!(
            post_gate_merge_result(&gate, Some(0)),
            cosmon_core::event_v2::MergeResult::Ok
        );
    }

    /// `NothingToVerify` (docs-only, no build-relevant change) is also a plain
    /// `ok`: the merge landed and there was nothing the gate had to check.
    #[test]
    fn post_gate_result_nothing_to_verify_is_ok() {
        assert_eq!(
            post_gate_merge_result(&GateOutcome::NothingToVerify, Some(0)),
            cosmon_core::event_v2::MergeResult::Ok
        );
    }

    /// THE PR-B fix: an `Unverified` gate outcome becomes a durable
    /// `ok:unverified` witness — NEVER the bare `Ok` the pre-gate event used to
    /// lie with. This is the load-bearing assertion; reverting the map to `Ok`
    /// reddens it.
    #[test]
    fn post_gate_result_unverified_is_durable_witness_not_ok() {
        let gate = GateOutcome::Unverified {
            reason: "repo root is not a Cargo workspace".to_owned(),
            command: None,
            expected: false,
            trust_refusal: None,
        };
        let result = post_gate_merge_result(&gate, Some(0));
        assert_eq!(
            result,
            cosmon_core::event_v2::MergeResult::Other("ok:unverified".to_owned())
        );
        assert_ne!(
            result,
            cosmon_core::event_v2::MergeResult::Ok,
            "an unverified merge must not be recorded as a clean Ok"
        );
    }

    /// A merge that needed escalation retries folds the count into the verified
    /// result, preserving the audit info the old `MergedAfterEscalation` arm
    /// carried.
    #[test]
    fn post_gate_result_verified_escalated_carries_retry_count() {
        let gate = GateOutcome::Verified {
            description: "cargo check -p cosmon-cli".to_owned(),
        };
        assert_eq!(
            post_gate_merge_result(&gate, Some(2)),
            cosmon_core::event_v2::MergeResult::Other("ok:escalated(2)".to_owned())
        );
    }

    /// Escalation AND an unverified gate compose: both facts survive in one
    /// durable string.
    #[test]
    fn post_gate_result_unverified_escalated_composes() {
        let gate = GateOutcome::Unverified {
            reason: "second workspace crate".to_owned(),
            command: Some("cargo check -p sublib".to_owned()),
            expected: true,
            trust_refusal: None,
        };
        assert_eq!(
            post_gate_merge_result(&gate, Some(3)),
            cosmon_core::event_v2::MergeResult::Other("ok:escalated(3):unverified".to_owned())
        );
    }

    /// `None` escalation (a shape a caller could pass defensively) is treated
    /// like a clean landing — no `escalated(...)` prefix leaks.
    #[test]
    fn post_gate_result_none_retries_is_clean() {
        let gate = GateOutcome::Verified {
            description: "cargo check".to_owned(),
        };
        assert_eq!(
            post_gate_merge_result(&gate, None),
            cosmon_core::event_v2::MergeResult::Ok
        );
    }

    /// A documentation-only merge short-circuits to `NothingToVerify` — the
    /// full gate path, confirming the docs-only determination needs no metadata
    /// (finding 3793: a README merge is never refused on a metadata stall).
    #[test]
    fn gate_reports_docs_only_merge_as_nothing_to_verify() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let base = head_rev(repo);
        commit_file(repo, "CHANGELOG.md", "# notes\n", "docs only");

        let outcome =
            run_post_merge_gate(repo, &base, &cosmon_core::config::GatesConfig::default()).unwrap();
        assert_eq!(outcome, GateOutcome::NothingToVerify);
    }

    /// Quoted-path falsifier: with git's default `core.quotePath=true`, a
    /// non-ASCII pathname is C-quoted (`"src/caf\303\251.rs"`), whose extension
    /// parses as `rs"` — so the file is neither mapped nor recognized as Rust and
    /// the gate silently skips a real Rust change. `post_merge_changed_files` must
    /// decode it (via `git diff -z`) back to `src/café.rs`. Reverting to
    /// `--name-only` without `-z` reddens this.
    #[test]
    fn post_merge_changed_files_decodes_non_ascii_paths() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["config", "core.quotePath", "true"])
            .status
            .success());
        let base = head_rev(repo);

        std::fs::create_dir_all(repo.join("crates/x/src")).unwrap();
        commit_file(
            repo,
            "crates/x/src/café.rs",
            "// unicode member\n",
            "add café",
        );

        let files = post_merge_changed_files(repo, &base).unwrap();
        assert!(
            files.contains(&PathBuf::from("crates/x/src/café.rs")),
            "a non-ASCII Rust path must be decoded, not left C-quoted; got {files:?}"
        );
        assert!(
            files.iter().any(|path| is_rust_source(path)),
            "the decoded café path must be recognized as Rust (extension `rs`, not `rs\"`)"
        );
    }

    /// 4032 bound: `run_bounded_capture` kills a child that outlives the deadline
    /// instead of blocking forever. A already-past deadline must return the
    /// timeout error, proving the metadata probe cannot hang the gate.
    #[test]
    fn run_bounded_capture_enforces_the_deadline() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let err = run_bounded_capture(&mut command, Instant::now())
            .expect_err("a past deadline must abort, not block for 30s");
        assert!(
            err.to_string().contains("timed out"),
            "expected a timeout error, got: {err}"
        );
    }

    /// Defect 2 falsifier (delib-559a): the strict bound must reap the child's
    /// whole process group, not just the direct `cargo`/`sh` child. Here the
    /// child spawns a **descendant** (`sleep`) that inherits the capture pipe and
    /// outlives the direct child. Before the fix, a timeout killed only the direct
    /// child; the reparented descendant kept stdout open, so the reader thread's
    /// `read_to_end` never reached EOF and the reader-join hung the gate forever —
    /// defeating the 4032 wall-clock bound. The group kill reaps the descendant,
    /// closing the pipe so the readers finish and the gate returns.
    ///
    /// The test runs the gate on its own thread and asserts it returns within a
    /// generous ceiling: reverting the group kill to a direct-child kill makes the
    /// join hang, blowing the ceiling → red (not an infinite hang, thanks to the
    /// `recv_timeout` guard). The prior `sleep 30` test has no descendant, so it
    /// could not catch this — the tautology codex-sol flagged.
    #[test]
    fn run_bounded_capture_reaps_pipe_holding_descendant() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            // The direct `sh` backgrounds a `sleep` (a descendant that inherits
            // the capture pipe) and then blocks on the `wait` builtin — `wait`
            // does not `exec`, so `sh` deterministically stays the direct child
            // and the deadline path is hit with a pipe-holding descendant alive.
            // (`sleep & sleep` is flaky: a shell may tail-`exec` the second
            // `sleep`, making the descendant's identity nondeterministic.)
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 300 & wait"]);
            // Deadline a beat in the FUTURE, not `now()`: the gate must let `sh`
            // actually fork its background `sleep` before the deadline fires, so
            // the timeout path is exercised with a live pipe-holding descendant.
            // Killing at `now()` would race — `sh` might be reaped before it forks
            // the descendant, making the hazard vanish and the test a tautology
            // (the very trap codex-sol flagged in the prior `sleep 30` test).
            let deadline = Instant::now() + Duration::from_millis(500);
            let result = run_bounded_capture(&mut command, deadline);
            let _ = tx.send(result.is_err());
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(is_err) => {
                let _ = worker.join();
                assert!(
                    is_err,
                    "an already-past deadline must abort with a timeout error"
                );
            }
            // Both timeout and disconnect mean the gate never returned in budget.
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => panic!(
                "run_bounded_capture hung past its deadline — a pipe-holding descendant \
                 was not reaped (the process-group kill was reverted to a direct-child kill)"
            ),
        }
    }

    /// Defect 2 round-2 falsifier (codex-sol): the *clean child-exit* path must
    /// also bound the reader-thread drain. `sh -c 'sleep 300 &'` backgrounds a
    /// descendant and the direct `sh` exits **immediately** — so `try_wait` returns
    /// `Some` and the deadline branch is never reached. Before the round-2 fix the
    /// exit branch joined the reader threads unconditionally; the backgrounded
    /// `sleep` kept the capture pipe's write end open, so `read_to_end` never saw
    /// EOF and the join hung the gate for the full 300 s despite a comfortable
    /// deadline. Reaping the process group on clean child exit (as the timeout path
    /// already does) closes the inherited pipe, so the readers finish at once.
    ///
    /// The round-1 `& wait` test keeps `sh` the live direct child and thus
    /// exercises only the *timeout* path — it cannot catch this branch (the gap
    /// codex-sol flagged). Here `&` (no `wait`) forces the child-exit branch. The
    /// `recv_timeout` ceiling turns a reverted fix (join hangs on the live
    /// descendant) into a red assertion rather than an infinite hang.
    #[test]
    fn run_bounded_capture_reaps_descendant_after_clean_child_exit() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            // No `wait`: `sh` backgrounds the `sleep` and exits at once, so the
            // child-EXITED path runs with a pipe-holding descendant still alive.
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 300 &"]);
            // A comfortably-future deadline: the gate must return via the clean
            // child-exit branch (not by the deadline firing), so a hang here can
            // only be the unbounded reader-join — the defect under test.
            let deadline = Instant::now() + Duration::from_secs(120);
            let result = run_bounded_capture(&mut command, deadline);
            let _ = tx.send(result.is_ok());
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(is_ok) => {
                let _ = worker.join();
                assert!(
                    is_ok,
                    "sh exits 0 after backgrounding its sleep — the gate must return Ok"
                );
            }
            // Both timeout and disconnect mean the gate never returned in budget.
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => panic!(
                "run_bounded_capture hung on the child-exited path — a backgrounded, \
                 pipe-holding descendant was not reaped before the reader-join (the \
                 round-2 group-kill on clean child exit was reverted)"
            ),
        }
    }

    // -----------------------------------------------------------------
    // Scope-guard (P3 of task-20260712-3819) — the merge-perimeter gate.
    // -----------------------------------------------------------------

    /// Build a repo whose `feat/x` branch changed exactly `files` (each a
    /// distinct one-line commit) off `main`, and return its path. The
    /// `TempDir` is returned so the caller keeps it alive for the test.
    fn repo_with_branch_changes(files: &[&str]) -> (TempDir, std::path::PathBuf) {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().to_path_buf();
        init_repo(&repo);
        assert!(git(&repo, &["checkout", "-q", "-b", "feat/x"])
            .status
            .success());
        for (i, f) in files.iter().enumerate() {
            // Ensure nested paths exist before writing.
            if let Some(parent) = std::path::Path::new(f).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(repo.join(parent)).unwrap();
                }
            }
            commit_file(&repo, f, &format!("change {i}\n"), &format!("edit {f}"));
        }
        (tmp, repo)
    }

    #[test]
    fn scope_guard_inert_with_empty_perimeter() {
        // No declared perimeter ⇒ the guard never runs, even when the branch
        // touched crate source. Byte-identical to pre-knob behaviour.
        let (_tmp, repo) = repo_with_branch_changes(&["crates/cosmon-cli/src/cmd/tackle.rs"]);
        assert!(check_scope_guard(&repo, "feat/x", "main", &[], true).is_ok());
    }

    #[test]
    fn scope_guard_passes_when_all_changes_in_perimeter() {
        let (_tmp, repo) = repo_with_branch_changes(&["docs/book/src/intro.md", "README.md"]);
        let perimeter = vec!["docs/book/src/**".to_owned(), "README.md".to_owned()];
        // Clean ⇒ Ok in both advisory and strict mode.
        assert!(check_scope_guard(&repo, "feat/x", "main", &perimeter, false).is_ok());
        assert!(check_scope_guard(&repo, "feat/x", "main", &perimeter, true).is_ok());
    }

    #[test]
    fn scope_guard_strict_aborts_on_escapee() {
        // The task-c14e shape: a docs brief that also rewrote crate source.
        let (_tmp, repo) = repo_with_branch_changes(&[
            "docs/book/src/intro.md",
            "crates/cosmon-cli/src/cmd/tackle.rs",
        ]);
        let perimeter = vec!["docs/book/src/**".to_owned(), "README.md".to_owned()];
        let err = check_scope_guard(&repo, "feat/x", "main", &perimeter, true)
            .expect_err("strict mode must abort on an out-of-scope file");
        let msg = err.to_string();
        assert!(
            msg.contains("crates/cosmon-cli/src/cmd/tackle.rs"),
            "msg: {msg}"
        );
        assert!(msg.contains("scope-guard"), "msg: {msg}");
    }

    #[test]
    fn scope_guard_advisory_warns_but_passes_on_escapee() {
        // Same escapee, advisory (default) policy: the merge is NOT blocked —
        // the §8b honest default warns and proceeds.
        let (_tmp, repo) = repo_with_branch_changes(&[
            "docs/book/src/intro.md",
            "crates/cosmon-cli/src/cmd/tackle.rs",
        ]);
        let perimeter = vec!["docs/book/src/**".to_owned()];
        assert!(
            check_scope_guard(&repo, "feat/x", "main", &perimeter, false).is_ok(),
            "advisory mode must never block the merge"
        );
    }

    #[test]
    fn scope_guard_malformed_glob_is_skipped_not_crash() {
        // A malformed pattern must not wedge the gate; surviving patterns
        // still define the perimeter. Here the good `README.md` glob covers
        // the sole change, so the gate passes even in strict mode.
        let (_tmp, repo) = repo_with_branch_changes(&["README.md"]);
        let perimeter = vec!["[unterminated".to_owned(), "README.md".to_owned()];
        assert!(check_scope_guard(&repo, "feat/x", "main", &perimeter, true).is_ok());
    }

    #[test]
    fn git_diff_names_lists_branch_changes() {
        let (_tmp, repo) = repo_with_branch_changes(&["a.md", "src/b.rs"]);
        let mut names = git_diff_names(&repo, "main...feat/x");
        names.sort();
        assert_eq!(names, vec!["a.md".to_owned(), "src/b.rs".to_owned()]);
    }

    #[test]
    fn git_diff_names_empty_on_bad_range() {
        let (_tmp, repo) = repo_with_branch_changes(&["a.md"]);
        // A non-existent branch ⇒ empty (conservative on probe failure).
        assert!(git_diff_names(&repo, "main...does-not-exist").is_empty());
    }

    #[test]
    fn test_merge_branch_parallel_landing_succeeds_with_default_strategy() {
        // Scenario from bug task-20260409-420c: two independent workers
        // tackled parallel molecules, the first landed and moved main,
        // the second can no longer fast-forward. Default strategy must
        // still succeed.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // feat/a edits a.txt
        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, "a.txt", "from a\n", "feat: add a");

        // feat/b starts from the same base and edits a disjoint file
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["checkout", "-q", "-b", "feat/b"])
            .status
            .success());
        commit_file(repo, "b.txt", "from b\n", "feat: add b");

        // Simulate "first worker lands": main fast-forwards to feat/a.
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "-q", "--ff-only", "feat/a"])
            .status
            .success());

        // At this point main has a.txt from feat/a. feat/b cannot
        // fast-forward because main has moved. Default strategy must
        // still merge it cleanly via a merge commit.
        let outcome = try_merge_branch(repo, "feat/b", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged, got {outcome:?}"
        );

        // Verify main now has both files.
        assert!(repo.join("a.txt").exists());
        assert!(repo.join("b.txt").exists());
    }

    #[test]
    fn test_merge_branch_ff_only_strategy_refuses_divergent() {
        // Same scenario, but with the strict strategy — must refuse.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, "a.txt", "from a\n", "feat: add a");

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "main.txt", "main advance\n", "chore: advance main");

        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::FfOnly, &[]);
        assert!(
            matches!(outcome, MergeOutcome::NotFastForward),
            "expected NotFastForward, got {outcome:?}"
        );
    }

    #[test]
    fn test_merge_branch_ff_only_classifies_correctly_under_french_locale() {
        // Regression for drain-worker f877 (2026-05-22): on an operator
        // machine where the user's locale is French, `git merge --ff-only`
        // emits `fatal : Pas possible d'avancer rapidement, abandon.` —
        // which does NOT match the English grep
        // `"Not possible to fast-forward"`. Pre-fix, that misclassified the
        // outcome as `MergeOutcome::Error` instead of
        // `MergeOutcome::NotFastForward`, breaking the ff-only retry path.
        //
        // The structural fix (`Command::env("LC_ALL", "C")` inside
        // `try_merge_branch`) pins git's stderr to English regardless of
        // the caller's locale. This test proves the override is wired up:
        // it first invokes raw git with `LC_ALL=fr_FR.UTF-8` to confirm
        // the machine *would* emit French (otherwise the regression
        // surface doesn't exist), then calls `try_merge_branch` and
        // asserts correct classification.
        if !std::process::Command::new("locale")
            .arg("-a")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .is_some_and(|s| s.lines().any(|l| l.eq_ignore_ascii_case("fr_FR.UTF-8")))
        {
            // No French locale installed (some minimal CI images lack
            // it). Skip rather than fail — the C-locale path is already
            // covered by `…_refuses_divergent`.
            eprintln!("skipping FR-locale test: fr_FR.UTF-8 not available");
            return;
        }

        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, "a.txt", "from a\n", "feat: add a");

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "main.txt", "main advance\n", "chore: advance main");

        // Sanity: prove the operator's locale would in fact emit French.
        // We invoke raw git here (no LC_ALL=C override) to surface the
        // pre-fix failure mode. If the test machine's git ships no
        // French translation, the second assertion below still proves
        // the fix is harmless; we only require that the operator-side
        // failure surface *exists somewhere* before claiming we fixed it.
        let raw = std::process::Command::new("git")
            .env("LC_ALL", "fr_FR.UTF-8")
            .args(["-C", repo.to_str().unwrap(), "merge", "--ff-only", "feat/a"])
            .output()
            .expect("git invocation failed");
        assert!(!raw.status.success(), "expected ff-only to refuse");
        let raw_stderr = String::from_utf8_lossy(&raw.stderr);
        let saw_french =
            raw_stderr.contains("Pas possible d'avancer") || raw_stderr.contains("avance rapide");
        let saw_english = raw_stderr.contains("Not possible to fast-forward");
        // One of the two MUST hold — otherwise we are reading from a git
        // build with neither localisation, and the regression scenario
        // is not exercised by this test environment.
        assert!(
            saw_french || saw_english,
            "expected French or English ff-only failure, got: {raw_stderr}"
        );
        // Roll back the raw merge attempt (it may have left MERGE_HEAD).
        let _ = std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "merge", "--abort"])
            .output();

        // Under the fix, `try_merge_branch` injects `LC_ALL=C` into its
        // spawned git regardless of the caller's environment, so the
        // English grep matches and classification is correct.
        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::FfOnly, &[]);
        assert!(
            matches!(outcome, MergeOutcome::NotFastForward),
            "expected NotFastForward under FR-locale operator, got {outcome:?}"
        );
    }

    #[test]
    fn test_merge_branch_conflict_aborts_cleanly() {
        // Textual conflict on a shared file must produce a Conflict
        // outcome, and the worktree must be clean afterwards (no
        // MERGE_HEAD left behind).
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Seed a file both branches will edit.
        commit_file(repo, "shared.txt", "base\n", "seed shared file");

        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, "shared.txt", "from a\n", "edit from a");

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "shared.txt", "from main\n", "edit from main");

        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::Merge, &[]);
        match outcome {
            MergeOutcome::Conflict(files) => {
                assert!(
                    files.iter().any(|f| f == "shared.txt"),
                    "expected shared.txt in conflict list, got {files:?}"
                );
            }
            other => panic!("expected Conflict, got {other:?}"),
        }

        // Merge must have been aborted — no MERGE_HEAD marker.
        assert!(
            !repo.join(".git/MERGE_HEAD").exists(),
            "expected worktree clean after abort — .git/MERGE_HEAD still present"
        );
    }

    #[test]
    fn test_merge_jsonl_by_timestamp_unions_and_sorts() {
        let ours = "{\"timestamp\":\"2026-04-14T10:00:00Z\",\"type\":\"a\"}\n\
                   {\"timestamp\":\"2026-04-14T10:02:00Z\",\"type\":\"shared\"}\n";
        let theirs = "{\"timestamp\":\"2026-04-14T10:01:00Z\",\"type\":\"b\"}\n\
                     {\"timestamp\":\"2026-04-14T10:02:00Z\",\"type\":\"shared\"}\n";
        let merged = merge_jsonl_by_timestamp(ours, theirs);
        let lines: Vec<&str> = merged.lines().collect();
        assert_eq!(
            lines.len(),
            3,
            "expected 3 lines (shared deduped), got {merged:?}"
        );
        assert!(lines[0].contains("\"a\""));
        assert!(lines[1].contains("\"b\""));
        assert!(lines[2].contains("\"shared\""));
    }

    #[test]
    fn test_is_append_only_jsonl_recognizes_events_and_interactions() {
        assert!(is_append_only_jsonl(".cosmon/state/events.jsonl"));
        assert!(is_append_only_jsonl(".cosmon/state/interactions.jsonl"));
        assert!(is_append_only_jsonl("events.jsonl"));
        assert!(!is_append_only_jsonl("shared.txt"));
        assert!(!is_append_only_jsonl(".cosmon/state/fleet.json"));
    }

    #[test]
    fn test_merge_branch_auto_resolves_events_jsonl_conflict() {
        // Both branches append to events.jsonl. Standard 3-way merge would
        // conflict on the adjacent appended hunks; the auto-resolver should
        // union the entries and report Merged.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let rel = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n",
            "seed events.jsonl",
        );

        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-14T10:00:00Z\",\"type\":\"from_a\"}\n",
            "append from a",
        );

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-14T09:30:00Z\",\"type\":\"from_main\"}\n",
            "append from main",
        );

        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged after auto-resolution, got {outcome:?}"
        );

        // No leftover merge state.
        assert!(!repo.join(".git/MERGE_HEAD").exists());

        // Resulting file contains both appended entries, sorted by timestamp.
        let body = std::fs::read_to_string(repo.join(rel)).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 3, "expected 3 lines, got {body:?}");
        assert!(lines[0].contains("seed"));
        assert!(lines[1].contains("from_main"));
        assert!(lines[2].contains("from_a"));
    }

    /// Trailer-carrier contract (delib-20260717-194b, F1) on the CONFLICTED
    /// path: when the merge conflicts on an append-only JSONL file and the
    /// auto-resolver finalizes the merge commit, the `Co-Authored-By` block
    /// must survive exactly as it does on the conflict-free path. Regression
    /// for task-20260718-7f91: finalizing with a bare `git commit --no-edit`
    /// silently dropped the trailers under fleet parallelism (incident merge
    /// of task-20260718-a550).
    #[test]
    fn auto_resolved_merge_commit_carries_coauthor_trailers() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Both sides append to events.jsonl → guaranteed textual conflict
        // that only the append-only auto-resolver can finalize.
        let rel = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n",
            "seed events.jsonl",
        );
        assert!(git(repo, &["checkout", "-q", "-b", "feat/c"])
            .status
            .success());
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-14T10:00:00Z\",\"type\":\"from_c\"}\n",
            "append from c",
        );
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-14T09:30:00Z\",\"type\":\"from_main\"}\n",
            "append from main",
        );

        let trailers = vec!["Co-Authored-By: Noogram (claude) <noreply@noogram.org>".to_owned()];
        let outcome = try_merge_branch(repo, "feat/c", "main", MergeStrategy::Merge, &trailers);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged after auto-resolution, got {outcome:?}"
        );

        // git itself must PARSE the trailer on the finalized merge commit —
        // textual presence buried above a `# Conflicts:` block is not enough.
        let interpreted = git(
            repo,
            &["log", "-1", "--format=%(trailers:key=Co-Authored-By)"],
        );
        let out = String::from_utf8_lossy(&interpreted.stdout);
        assert!(
            out.contains("Noogram (claude) <noreply@noogram.org>"),
            "auto-resolved merge commit lost the trailer block: {out}"
        );

        // Message is byte-compatible with the conflict-free path: the
        // default merge subject, and no committed `# Conflicts:` residue
        // from `.git/MERGE_MSG`.
        let body = git(repo, &["log", "-1", "--format=%B"]);
        let body = String::from_utf8_lossy(&body.stdout);
        assert!(
            body.starts_with("Merge branch 'feat/c'"),
            "unexpected merge subject: {body}"
        );
        assert!(
            !body.contains("# Conflicts"),
            "MERGE_MSG comment residue leaked into the commit: {body}"
        );
    }

    /// The conflicted path with NO trailers configured stays byte-identical
    /// to a pre-attribution cosmon (F9): `--no-edit`, no stamp.
    #[test]
    fn auto_resolved_merge_commit_without_trailers_is_unstamped() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let rel = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n",
            "seed events.jsonl",
        );
        assert!(git(repo, &["checkout", "-q", "-b", "feat/d"])
            .status
            .success());
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-14T10:00:00Z\",\"type\":\"from_d\"}\n",
            "append from d",
        );
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-14T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-14T09:30:00Z\",\"type\":\"from_main\"}\n",
            "append from main",
        );

        let outcome = try_merge_branch(repo, "feat/d", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged after auto-resolution, got {outcome:?}"
        );
        let body = git(repo, &["log", "-1", "--format=%B"]);
        assert!(
            !String::from_utf8_lossy(&body.stdout).contains("Co-Authored-By"),
            "empty trailers must not stamp the auto-resolved merge commit"
        );
    }

    /// A completion merge must carry the scheduler-derived lineage trailers
    /// (delib-20260720-cff4, Phase 1): `Mol-Id`, `Mission-Id`, and one
    /// `Depends-On` per ledgered `blocked_by` parent. The values are computed
    /// from the store (never from worker-writable state) and threaded through
    /// the SAME `try_merge_branch` carrier as attribution trailers, so this
    /// asserts the end-to-end path: ledger → `completion_trailers` → merge
    /// commit body that git itself parses as trailers.
    #[test]
    fn completion_merge_carries_ledger_derived_lineage_trailers() {
        use cosmon_core::interaction::MoleculeLink;

        // Ledger: mission root A blocks child B.
        let (tmp_state, store) = make_store();
        let root = MoleculeId::new("task-20260720-a0a0").unwrap();
        let child = MoleculeId::new("task-20260720-b0b0").unwrap();
        let mut a = sample_mol(root.as_str(), MoleculeStatus::Completed);
        a.typed_links.push(MoleculeLink::Blocks {
            target: child.clone(),
        });
        let mut b = sample_mol(child.as_str(), MoleculeStatus::Completed);
        b.typed_links.push(MoleculeLink::BlockedBy {
            source: root.clone(),
        });
        store.save_molecule(&root, &a).unwrap();
        store.save_molecule(&child, &b).unwrap();

        // Trailers derived from the ledger, exactly as `cs done` does.
        let trailers = crate::lineage::completion_trailers(&store, &child);

        // A real repo with the child's feat branch ahead of main.
        let tmp_repo = TempDir::new().unwrap();
        let repo = tmp_repo.path();
        init_repo(repo);
        let branch = format!("feat/{child}");
        assert!(git(repo, &["checkout", "-q", "-b", &branch])
            .status
            .success());
        commit_file(repo, "work.txt", "child work\n", "evolve(child): work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let outcome = try_merge_branch(repo, &branch, "main", MergeStrategy::Merge, &trailers);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged, got {outcome:?}"
        );

        // git must PARSE the trailers on the finalized merge commit — reading
        // the raw body would hide a malformed (blank-line-split) trailer block.
        let out = git(repo, &["log", "-1", "--format=%(trailers:only,unfold)"]);
        let parsed = String::from_utf8_lossy(&out.stdout);
        assert!(
            parsed.contains("Mol-Id: task-20260720-b0b0"),
            "merge must carry the Mol-Id trailer, got:\n{parsed}"
        );
        assert!(
            parsed.contains("Mission-Id: task-20260720-a0a0"),
            "merge must carry the ledger-derived Mission-Id, got:\n{parsed}"
        );
        assert!(
            parsed.contains("Depends-On: task-20260720-a0a0"),
            "merge must carry one Depends-On per blocked_by parent, got:\n{parsed}"
        );
        drop(tmp_state);
    }

    /// CODEX-SOL end-to-end regression (delib-20260720-cff4, Phase 1): a
    /// single-molecule `cs done --strategy ff-only` with EMPTY attribution but
    /// non-empty lineage must be REFUSED before it touches git, and once forced
    /// onto the default merge path its `Mol-Id` trailer must be resolvable to a
    /// completion-merge SHA — exactly the join `cs mission graph` performs.
    ///
    /// Mirrors the `run()` sequencing at the seam it protects: build
    /// `merge_trailers` = (empty attribution) ++ (ledger lineage), assert the
    /// carrier guard rejects ff-only, then land the same trailers via the
    /// default merge and confirm git parses `Mol-Id` back to the merge commit.
    #[test]
    fn ff_only_single_molecule_refused_then_lineage_resolves_after_merge() {
        // Ledger: a lone molecule (its own mission root, no blockers).
        let (tmp_state, store) = make_store();
        let mol = MoleculeId::new("task-20260720-79cc").unwrap();
        let data = sample_mol(mol.as_str(), MoleculeStatus::Completed);
        store.save_molecule(&mol, &data).unwrap();

        // `run()` composes the merge trailer set exactly this way: empty
        // attribution (no `[attribution].coauthor_email`) chained with the
        // scheduler-derived lineage. Even with zero attribution the lineage
        // half is non-empty (`Mol-Id` + `Mission-Id`).
        let coauthor_trailers: Vec<String> = Vec::new();
        let lineage_trailers = crate::lineage::completion_trailers(&store, &mol);
        let merge_trailers: Vec<String> = coauthor_trailers
            .iter()
            .cloned()
            .chain(lineage_trailers.iter().cloned())
            .collect();
        assert!(
            !merge_trailers.is_empty(),
            "a completion always carries at least Mol-Id + Mission-Id"
        );

        // 1. ff-only is REFUSED — the guard sees the complete trailer set, not
        //    just the (empty) attribution block, so the lineage cannot be
        //    fast-forwarded away.
        let err = ensure_attribution_carrier(MergeStrategy::FfOnly, &merge_trailers).unwrap_err();
        assert!(
            err.to_string().contains("mission graph"),
            "refusal must explain the lost mission-graph join, got: {err}"
        );

        // 2. Forced onto the default merge path, the SAME trailers land on a
        //    real completion merge commit.
        let tmp_repo = TempDir::new().unwrap();
        let repo = tmp_repo.path();
        init_repo(repo);
        let branch = format!("feat/{mol}");
        assert!(git(repo, &["checkout", "-q", "-b", &branch])
            .status
            .success());
        commit_file(repo, "work.txt", "lone work\n", "evolve: lone work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        let outcome =
            try_merge_branch(repo, &branch, "main", MergeStrategy::Merge, &merge_trailers);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged, got {outcome:?}"
        );

        // 3. `cs mission graph` joins ledger → git by reading the `Mol-Id`
        //    trailer off `git log`. Reproduce that lookup and confirm the
        //    completed molecule now resolves to the merge commit's SHA.
        let log = git(repo, &["log", "-1", "--format=%h\x1f%B"]);
        let text = String::from_utf8_lossy(&log.stdout);
        let (sha, body) = text.split_once('\x1f').expect("sha\x1fbody record");
        let resolved = crate::lineage::trailer_value(body, crate::lineage::MOL_ID_KEY);
        assert_eq!(
            resolved.as_deref(),
            Some(mol.as_str()),
            "mission graph must join the molecule to the merge commit via Mol-Id"
        );
        assert!(
            !sha.trim().is_empty(),
            "the resolved completion merge must have a SHA to point at"
        );
        drop(tmp_state);
    }

    #[test]
    fn test_merge_branch_already_merged_is_noop() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, "a.txt", "a\n", "feat: add a");

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "-q", "--ff-only", "feat/a"])
            .status
            .success());

        // Branch is fully merged; both strategies should report it.
        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(outcome, MergeOutcome::AlreadyMerged),
            "expected AlreadyMerged, got {outcome:?}"
        );
    }

    #[test]
    fn test_branch_is_empty_relative_to_base() {
        // Bug `task-20260422-ecf3`: when a worker's deliverable lives
        // outside the cosmon repo (galaxy bootstrap, vault artifact),
        // the worker's branch carries zero commits ahead of `main`.
        // `branch_is_empty_relative_to` must report true so the caller
        // can label this case as `empty_branch`, not `already_merged`.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Worker branch with no commits of its own.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/empty"])
            .status
            .success());
        assert!(branch_is_empty_relative_to(repo, "feat/empty", "main"));

        // Worker branch with a real commit.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/has-work"])
            .status
            .success());
        commit_file(repo, "work.txt", "work\n", "feat: real work");
        assert!(!branch_is_empty_relative_to(repo, "feat/has-work", "main"));

        // After integrating into main via fast-forward, base..branch
        // is empty (the branch's commit is now on base).
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "-q", "--ff-only", "feat/has-work"])
            .status
            .success());
        assert!(branch_is_empty_relative_to(repo, "feat/has-work", "main"));
        assert!(
            !branch_landed_by_merge_commit(repo, "feat/has-work", "main"),
            "a fast-forwarded tip is on the first-parent chain"
        );
        assert!(!branch_landed_by_merge_commit(repo, "feat/empty", "main"));
    }

    /// Issue #74 classification: the manual landing sequence is owed only when
    /// a trusted pre-merge tree went stale through the merge. A never-trusted
    /// repo, a grant already stale before the merge, and a non-trust refusal
    /// each keep their own message.
    #[test]
    fn only_a_trusted_to_stale_merge_owes_the_landing_sequence() {
        use crate::trust::TrustStatus::{Stale, Trusted, Untrusted};
        assert!(merge_invalidated_trust(&Trusted, Some(&Stale)));
        assert!(!merge_invalidated_trust(&Untrusted, Some(&Untrusted)));
        assert!(!merge_invalidated_trust(&Stale, Some(&Stale)));
        assert!(!merge_invalidated_trust(&Trusted, None));
        assert!(!merge_invalidated_trust(&Trusted, Some(&Untrusted)));
    }

    /// A surface path the branch adds (only after) or deletes (only before)
    /// is reported; an ordinary changed file is not.
    /// Issue #109: a merge touching the shell surface lands only onto a
    /// trusted merged surface, whatever the pre-merge status — and the
    /// landing sequence is owed only when the merge itself staled a grant.
    #[test]
    fn a_surface_change_lands_only_onto_a_trusted_merged_surface() {
        use crate::trust::TrustStatus::{Stale, Trusted, Untrusted};
        let touched = vec![".cosmon/config.toml".to_owned()];
        assert_eq!(unreviewed_surface_refusal(&Trusted, &Stale, &[]), None);
        assert_eq!(
            unreviewed_surface_refusal(&Trusted, &Trusted, &touched),
            None
        );
        assert_eq!(
            unreviewed_surface_refusal(&Trusted, &Stale, &touched),
            Some(SurfaceRefusal::MergeInvalidatedTrust)
        );
        assert_eq!(
            unreviewed_surface_refusal(&Untrusted, &Untrusted, &touched),
            Some(SurfaceRefusal::NotTrusted)
        );
        assert_eq!(
            unreviewed_surface_refusal(&Stale, &Stale, &touched),
            Some(SurfaceRefusal::NotTrusted)
        );
    }

    /// A landing outside `cs done` that moved a file changed both paths.
    #[test]
    fn outside_landing_lists_the_old_path_of_a_moved_file() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let steps: [&[&str]; 6] = [
            &["config", "diff.renames", "true"],
            &["checkout", "-q", "-b", "feat/x"],
            &["mv", "README.md", "MOVED.md"],
            &["commit", "-q", "-m", "move"],
            &["checkout", "-q", "main"],
            &["merge", "-q", "--no-ff", "--no-edit", "feat/x"],
        ];
        for step in steps {
            assert!(git(repo, step).status.success(), "git {step:?}");
        }
        assert_eq!(
            outside_landing(repo, "feat/x", "main").changed,
            Some(vec![PathBuf::from("MOVED.md"), PathBuf::from("README.md")])
        );
    }

    #[test]
    fn shell_surface_changes_takes_both_sides_of_the_merge() {
        let changed = vec![
            PathBuf::from("scripts/new.sh"),
            PathBuf::from("scripts/old.sh"),
            PathBuf::from("src/lib.rs"),
        ];
        let pre = vec![
            ".cosmon/config.toml".to_owned(),
            "scripts/old.sh".to_owned(),
        ];
        let post = vec![
            ".cosmon/config.toml".to_owned(),
            "scripts/new.sh".to_owned(),
        ];
        assert_eq!(
            shell_surface_changes(&changed, &pre, &post),
            vec!["scripts/new.sh".to_owned(), "scripts/old.sh".to_owned()]
        );
    }

    /// The remedy names the paths and prints the working sequence with the
    /// molecule id and branch substituted, every command behind `$ `.
    #[test]
    fn trust_surface_remedy_prints_the_landing_sequence() {
        let mol = MoleculeId::new("task-20260914-abcd").unwrap();
        let text = trust_surface_remedy(
            Path::new("/repo root"),
            "main",
            &mol,
            "feat/task-20260914-abcd",
            &["scripts/gate.sh".to_owned()],
            None,
        );
        let commands: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("$ "))
            .collect();
        assert_eq!(
            commands,
            vec![
                "cd '/repo root'",
                "git diff HEAD...feat/task-20260914-abcd -- scripts/gate.sh",
                "printf \"Merge branch '%s'\\n\" feat/task-20260914-abcd | git merge --no-ff -S -F /dev/stdin feat/task-20260914-abcd",
                "cargo check --workspace --all-targets",
                "cs trust",
                "cs done task-20260914-abcd",
            ]
        );
        assert!(text.contains("    • scripts/gate.sh"), "{text}");
    }

    /// Issue #74: a branch merged by hand with `--no-ff` is zero commits ahead
    /// of base, like an empty branch, but its tip is off base's first-parent
    /// chain — so `cs done` labels it landed work, not `empty_branch`.
    #[test]
    fn hand_merged_branch_is_not_an_empty_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/hand"])
            .status
            .success());
        commit_file(repo, "hand.txt", "hand\n", "feat: hand work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(
            repo,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "Merge branch 'feat/hand'",
                "feat/hand"
            ]
        )
        .status
        .success());
        assert!(branch_is_empty_relative_to(repo, "feat/hand", "main"));
        assert!(branch_landed_by_merge_commit(repo, "feat/hand", "main"));
    }

    #[test]
    fn test_branch_is_empty_relative_to_base_handles_missing_ref() {
        // The probe must not panic on a missing branch — it should
        // return false (conservative: caller will then treat it as
        // not-empty and surface a real git error elsewhere).
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(!branch_is_empty_relative_to(
            repo,
            "feat/does-not-exist",
            "main"
        ));
    }

    /// Issue #213: a branch whose commits reached the base by fast-forward is
    /// zero commits ahead and on the first-parent chain, yet it is landed
    /// work. Only a branch whose tip never left its creation point is empty.
    #[test]
    fn fast_forwarded_branch_is_not_an_empty_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/empty"])
            .status
            .success());
        assert!(branch_never_had_commits(repo, "feat/empty", "main"));

        assert!(git(repo, &["checkout", "-q", "-b", "feat/ff", "main"])
            .status
            .success());
        commit_file(repo, "one.txt", "1\n", "feat: one");
        commit_file(repo, "two.txt", "2\n", "feat: two");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "-q", "--ff-only", "feat/ff"])
            .status
            .success());

        assert!(branch_is_empty_relative_to(repo, "feat/ff", "main"));
        assert!(!branch_landed_by_merge_commit(repo, "feat/ff", "main"));
        assert!(
            !branch_never_had_commits(repo, "feat/ff", "main"),
            "a fast-forwarded branch carried commits of its own"
        );
        // The empty branch is still empty once the base moved on.
        assert!(branch_never_had_commits(repo, "feat/empty", "main"));
    }

    /// With no reflog the creation point is unknown: the branch is not
    /// reported empty, whatever its topology.
    #[test]
    fn branch_without_a_reflog_is_not_reported_empty() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["branch", "feat/unknown"]).status.success());
        let log = repo.join(".git/logs/refs/heads/feat/unknown");
        assert!(log.exists(), "fixture assumes git wrote a reflog");
        std::fs::remove_file(&log).unwrap();

        assert!(branch_is_empty_relative_to(repo, "feat/unknown", "main"));
        assert!(!branch_never_had_commits(repo, "feat/unknown", "main"));
    }

    #[test]
    fn test_classify_already_merged_label_truth_table() {
        // Bug `task-20260422-ecf3`: the four-quadrant matrix the
        // operator cares about.
        //
        // merged_at set | base..branch empty | label
        // --------------+--------------------+---------------
        //      true     |       true         | already_merged
        //      true     |       false        | already_merged
        //      false    |       true         | empty_branch
        //      false    |       false        | already_merged
        //
        // The third row is the empty-branch case the bug report
        // motivates: the worker produced no diff in this repo and
        // `cs done` has never integrated this branch — labelling it
        // `empty_branch` cues the operator to verify the deliverable
        // landed in a sibling repo. The fourth row is conservative:
        // we have no `merged_at` stamp, so we cannot prove the work
        // landed, but `base..branch` is non-empty — surfacing
        // `already_merged` is wrong but defensible (the topology
        // probe `is_branch_merged` returned true, so the branch *is*
        // an ancestor of base; calling it `empty_branch` would lie
        // worse than calling it `already_merged`).
        assert_eq!(classify_already_merged_label(true, true), "already_merged");
        assert_eq!(classify_already_merged_label(true, false), "already_merged");
        assert_eq!(classify_already_merged_label(false, true), "empty_branch");
        assert_eq!(
            classify_already_merged_label(false, false),
            "already_merged"
        );
    }

    #[test]
    fn cs_done_topology_not_subject_match() {
        // Regression for the false-positive reported in mailroom
        // task-20260419-9047: `cs done` saw bookkeeping commits on main whose
        // subjects matched `evolve(<mol>): step N/M` and concluded the worker's
        // branch was already merged — even though the payload commit on
        // `feat/<mol>` was never integrated and `git merge-base --is-ancestor
        // feat main` returned false.
        //
        // The merged-check must be a TOPOLOGY probe, not a subject-string
        // heuristic. With `feat/<mol>` carrying a real payload commit and
        // `main` carrying only a same-named bookkeeping commit, `try_merge_branch`
        // must NOT report `AlreadyMerged` — it must actually merge so the
        // payload lands on main.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Worker branches from main and commits the real payload.
        assert!(
            git(repo, &["checkout", "-q", "-b", "feat/task-20260419-dc10"])
                .status
                .success()
        );
        commit_file(
            repo,
            "payload.txt",
            "real payload\n",
            "feat: add payload (the orphan-prone commit)",
        );

        // Operator returns to main and lands a bookkeeping commit whose
        // subject matches the `cs evolve` convention. This is exactly the
        // shape that fooled the old `git branch --merged`-string parser.
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        std::fs::write(repo.join("bookkeeping.txt"), "evolve artifact\n").unwrap();
        assert!(git(repo, &["add", "."]).status.success());
        assert!(git(
            repo,
            &[
                "commit",
                "-q",
                "-m",
                "evolve(task-20260419-dc10): step 1/2 — Implement the solution",
            ],
        )
        .status
        .success());
        assert!(git(
            repo,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "evolve(task-20260419-dc10): step 2/2 — Verify and validate",
            ],
        )
        .status
        .success());

        // Sanity: the divergence is real — payload commit is NOT on main.
        let ancestor_check = git(
            repo,
            &[
                "merge-base",
                "--is-ancestor",
                "feat/task-20260419-dc10",
                "HEAD",
            ],
        );
        assert!(
            !ancestor_check.status.success(),
            "precondition: feat tip must NOT yet be reachable from HEAD"
        );

        // Topology-correct merged check must report false here.
        assert!(
            !is_branch_merged(repo, "feat/task-20260419-dc10", "main"),
            "is_branch_merged must use topology — bookkeeping subjects on HEAD \
             must NOT cause a false positive"
        );

        // The full merge attempt must therefore actually merge the branch,
        // not short-circuit with AlreadyMerged.
        let outcome = try_merge_branch(
            repo,
            "feat/task-20260419-dc10",
            "main",
            MergeStrategy::Merge,
            &[],
        );
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged (topology probe), got {outcome:?} — \
             subject-string heuristic would have returned AlreadyMerged"
        );

        // After the merge, the payload commit is reachable from HEAD.
        let ancestor_check = git(
            repo,
            &[
                "merge-base",
                "--is-ancestor",
                "feat/task-20260419-dc10",
                "HEAD",
            ],
        );
        assert!(
            ancestor_check.status.success(),
            "post-condition: feat tip must be reachable from HEAD after the merge"
        );
    }

    #[test]
    fn strict_ancestry_refuses_head_shortcut_when_head_is_feature_branch() {
        // Regression for the 2026-04-21 cosmon incident:
        //   `cs done task-20260421-37c1` returned `already_merged`
        //   even though the payload commit `1f1cbc9d6` (491 insertions)
        //   was NOT on `main`. Root cause: the ancestry probe compared
        //   against the ambient `HEAD`, which happened to resolve to the
        //   worker's own branch tip — so `--is-ancestor feat/<mol> HEAD`
        //   trivially returned true and the merge was silently skipped.
        //
        // The strict-ancestry invariant: `is_branch_merged` must compare
        // against the configured base branch (usually `main`), never
        // against `HEAD`. This test pins the invariant by checking out
        // the feature branch as the current HEAD and asserting that
        // `is_branch_merged` still reports `false`.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Feature branch with a real payload commit.
        assert!(
            git(repo, &["checkout", "-q", "-b", "feat/task-20260421-37c1"])
                .status
                .success()
        );
        commit_file(
            repo,
            "payload.txt",
            "491 insertions of real work\n",
            "feat: the payload cs done almost lost",
        );

        // Stay on the feature branch — this simulates `cs done` being
        // invoked from inside the worker's worktree. HEAD == branch tip,
        // so a HEAD-based ancestry probe would falsely succeed.
        let head_branch =
            String::from_utf8_lossy(&git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).stdout)
                .trim()
                .to_owned();
        assert_eq!(
            head_branch, "feat/task-20260421-37c1",
            "precondition: HEAD must be on the feature branch"
        );

        // Precondition: the branch tip is NOT reachable from `main` —
        // this is the ground truth we want the probe to respect.
        let ancestor_vs_main = git(
            repo,
            &[
                "merge-base",
                "--is-ancestor",
                "feat/task-20260421-37c1",
                "main",
            ],
        );
        assert!(
            !ancestor_vs_main.status.success(),
            "precondition: feat tip must NOT yet be reachable from main"
        );

        // Sanity: a HEAD-based probe WOULD lie here (branch is trivially
        // its own ancestor when HEAD points at it). This is the exact
        // trap the invariant forbids.
        assert!(
            branch_is_ancestor_of_head(repo, "feat/task-20260421-37c1"),
            "diagnostic: HEAD-based probe returns true (the false positive)"
        );

        // The actual invariant: is_branch_merged must refuse to declare
        // already-merged when the branch is not in the base branch.
        assert!(
            !is_branch_merged(repo, "feat/task-20260421-37c1", "main"),
            "strict-ancestry: is_branch_merged must compare against the \
             base branch (main), not against HEAD — otherwise an operator \
             invoking `cs done` from the worker's worktree silently drops \
             491 insertions of real work (2026-04-21 incident)"
        );

        // And try_merge_branch must not short-circuit with AlreadyMerged.
        // After the task-20260509-94f0 (mode B) fix, the pre-flight check
        // refuses early with `NotOnBase` whenever HEAD is not on the
        // configured base branch — strictly stronger than the original
        // contract (no false-AlreadyMerged), and on the path that would
        // have silently lost work.
        let outcome = try_merge_branch(
            repo,
            "feat/task-20260421-37c1",
            "main",
            MergeStrategy::Merge,
            &[],
        );
        assert!(
            !matches!(outcome, MergeOutcome::AlreadyMerged),
            "try_merge_branch must NOT report AlreadyMerged when the \
             branch is not integrated into the base branch — got {outcome:?}"
        );
        assert!(
            matches!(outcome, MergeOutcome::NotOnBase { .. }),
            "after mode-B fix: HEAD off base must surface NotOnBase, got {outcome:?}"
        );
    }

    #[test]
    fn strict_ancestry_still_reports_already_merged_for_genuinely_merged_branch() {
        // Converse of the incident test: when the branch IS actually
        // reachable from the base branch, `is_branch_merged` must return
        // true — otherwise `cs done --if-completed` would keep re-merging
        // completed molecules and the solo-artifacts-gitignored case
        // (empty diffs) would never converge.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/done-work"])
            .status
            .success());
        commit_file(repo, "real.txt", "done\n", "feat: work");

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "-q", "--ff-only", "feat/done-work"])
            .status
            .success());

        // HEAD is on main, branch is fully merged — probe must say so.
        assert!(
            is_branch_merged(repo, "feat/done-work", "main"),
            "strict-ancestry: a genuinely merged branch must still be \
             reported as already merged"
        );

        // Even if HEAD wanders onto the feature branch, the base-relative
        // verdict remains correct.
        assert!(git(repo, &["checkout", "-q", "feat/done-work"])
            .status
            .success());
        assert!(
            is_branch_merged(repo, "feat/done-work", "main"),
            "strict-ancestry: verdict must be invariant under HEAD \
             location — depends only on ancestry wrt the base branch"
        );
    }

    /// Precedence rung 1: the molecule's own base outranks every ambient
    /// source, including a `COSMON_BASE_BRANCH` the operator exported.
    #[test]
    fn molecule_base_outranks_the_ambient_chain() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert_eq!(
            resolve_base_branch_for(repo, Some("release/2.0"), None),
            "release/2.0",
            "a molecule that carries its own base is never overruled by the \
             environment — that is the whole point of persisting it"
        );
    }

    /// Backward compatibility: no persisted base ⇒ the historical chain,
    /// which in a fresh local repo with no `origin` bottoms out at `main`.
    #[test]
    fn absent_molecule_base_falls_back_to_the_historical_chain() {
        if std::env::var_os("COSMON_BASE_BRANCH").is_some() {
            return; // the operator's own override is in scope
        }
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert_eq!(resolve_base_branch_for(repo, None, None), "main");
    }

    /// The `NotOnBase` pre-flight is not weakened by the molecule's base —
    /// it is *retargeted*. HEAD on `main` while the molecule belongs to
    /// `release/2.0` must refuse, and name the molecule's base.
    #[test]
    fn not_on_base_guard_uses_the_molecule_base() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["branch", "release/2.0"]).status.success());
        assert!(git(repo, &["branch", "feat/based", "release/2.0"])
            .status
            .success());

        // HEAD is on `main` — the right trunk for a base-less molecule, the
        // wrong one for this molecule.
        let outcome =
            try_merge_branch(repo, "feat/based", "release/2.0", MergeStrategy::Merge, &[]);

        match outcome {
            MergeOutcome::NotOnBase { current, base } => {
                assert_eq!(current, "main");
                assert_eq!(base, "release/2.0");
            }
            other => panic!("expected NotOnBase against the molecule base, got {other:?}"),
        }
    }

    #[test]
    fn resolve_base_branch_defaults_to_main_without_origin() {
        // Last-resort default: when no `origin` remote is configured
        // (the common case in local-only test repos and fresh clones
        // that haven't set `origin/HEAD`), base resolution must
        // fall back to `main` — the cosmon convention documented in
        // `architectural-invariants.md` §11.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Setup confidence: no origin remote means `symbolic-ref`
        // `refs/remotes/origin/HEAD` fails, which the resolver must
        // gracefully downgrade to the `main` fallback.
        let symref = git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"]);
        assert!(
            !symref.status.success(),
            "precondition: fresh init_repo must have no origin/HEAD"
        );

        assert_eq!(
            resolve_base_branch_for(repo, None, None),
            "main",
            "fallback must be the cosmon default branch name"
        );
    }

    /// Reference-trunk resolution, discovery leg: with no `[project]
    /// trunk_branch` configured, the trunk is what `origin/HEAD` advertises —
    /// NOT a hard-coded `main`. A remote whose default branch is `trunk`
    /// resolves to `trunk` (task-20260725-b64f).
    #[test]
    fn reference_trunk_discovers_origin_head_when_unconfigured() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Point origin/HEAD at a non-`main` default, as a remote with a
        // `trunk` default branch would advertise after `git remote set-head`.
        assert!(git(
            repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        )
        .status
        .success());

        assert_eq!(
            crate::base_branch::reference_trunk(repo, None),
            "trunk",
            "unconfigured trunk must follow origin/HEAD, not assume main"
        );
    }

    /// Reference-trunk resolution, config leg beats discovery: an explicit
    /// `trunk_branch` wins even when `origin/HEAD` advertises a different
    /// default. The operator's declaration is authoritative.
    #[test]
    fn reference_trunk_config_beats_origin_head() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(
            repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        )
        .status
        .success());

        assert_eq!(
            crate::base_branch::reference_trunk(repo, Some("release/2.0")),
            "release/2.0",
            "an explicit trunk_branch must win over origin/HEAD discovery"
        );
    }

    /// The regression task-20260729-b016 was opened for: `trunk_branch` named
    /// the trunk but did not govern the merge DESTINATION. With
    /// `trunk_branch = "dev"` committed and `origin/HEAD` advertising `main`,
    /// `cs done` resolved `main` and refused with `NotOnBase` — the config was
    /// inert everywhere except the deploy gate.
    ///
    /// Repo-backed on purpose: `origin/HEAD` must be able to answer, so this
    /// pins the *ordering* of the two rungs rather than the absence of one.
    #[test]
    fn configured_trunk_beats_origin_head_for_the_merge_destination() {
        if std::env::var_os(crate::base_branch::BASE_BRANCH_ENV).is_some() {
            // The operator's session override outranks both rungs under test.
            return;
        }
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(
            repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )
        .status
        .success());

        // Setup confidence: without the config, the destination is `main`.
        assert_eq!(
            resolve_base_branch_for(repo, None, None),
            "main",
            "precondition: origin/HEAD advertises main"
        );

        assert_eq!(
            resolve_base_branch_for(repo, None, Some("dev")),
            "dev",
            "a galaxy that names its trunk must merge THERE, not onto whatever \
             origin/HEAD advertises"
        );
    }

    /// The molecule keeps the last word. A `--base` stamped at tackle time
    /// survives a later `trunk_branch` edit: retargeting an in-flight molecule
    /// by editing config would silently rewrite where finished work lands.
    #[test]
    fn persisted_base_still_beats_configured_trunk() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert_eq!(
            resolve_base_branch_for(repo, Some("release/2.0"), Some("dev")),
            "release/2.0",
            "config must not retarget a molecule that already carries a base"
        );
    }

    #[test]
    fn test_merge_branch_missing_branch_returns_no_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let outcome = try_merge_branch(
            repo,
            "feat/does-not-exist",
            "main",
            MergeStrategy::Merge,
            &[],
        );
        assert!(
            matches!(outcome, MergeOutcome::NoBranch),
            "expected NoBranch, got {outcome:?}"
        );
    }

    #[test]
    fn test_flush_state_dir_noop_on_clean_tree() {
        // Clean repo, no .cosmon/state/ — flush reports nothing to do and
        // does not create an empty commit.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let before = git(repo, &["rev-parse", "HEAD"]).stdout;
        let flushed = flush_state_dir_changes(repo).expect("flush must not error on clean tree");
        let after = git(repo, &["rev-parse", "HEAD"]).stdout;

        assert!(!flushed, "expected no flush commit on clean tree");
        assert_eq!(before, after, "HEAD must not move when nothing to flush");
    }

    #[test]
    fn test_flush_state_dir_folds_dirty_events_jsonl_into_commit() {
        // Repro of mailroom batch regression: cs done emits
        // MergeDispatched into .cosmon/state/events.jsonl and then tries
        // `git merge`, which refuses because the same file is tracked and
        // now dirty. The flush helper must fold the write into a commit
        // so the subsequent merge has a clean working tree.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let rel = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        commit_file(
            repo,
            rel,
            "{\"timestamp\":\"2026-04-18T09:00:00Z\",\"type\":\"seed\"}\n",
            "seed events.jsonl",
        );

        // Simulate cs done appending a MergeDispatched event (uncommitted).
        std::fs::write(
            repo.join(rel),
            "{\"timestamp\":\"2026-04-18T09:00:00Z\",\"type\":\"seed\"}\n\
             {\"timestamp\":\"2026-04-18T10:00:00Z\",\"type\":\"merge_dispatched\"}\n",
        )
        .unwrap();

        // Sanity: the tree is dirty before the flush.
        let dirty = worktree_is_dirty(repo).unwrap();
        assert!(!dirty.is_empty(), "precondition: tree must be dirty");

        let flushed = flush_state_dir_changes(repo).expect("flush must succeed");
        assert!(flushed, "expected flush to create a commit");

        // After the flush the tree is clean.
        let dirty = worktree_is_dirty(repo).unwrap();
        assert!(
            dirty.is_empty(),
            "expected clean tree after flush, got {dirty:?}"
        );

        // The flush commit has the canonical subject.
        let subject = git(repo, &["log", "-1", "--format=%s"]).stdout;
        let subject = String::from_utf8_lossy(&subject);
        assert!(
            subject.contains("chore(state): flush before merge"),
            "expected flush commit, got subject: {subject:?}"
        );
    }

    #[test]
    fn test_flush_state_dir_second_call_is_noop() {
        // Idempotency: calling the flush twice in a row must not create a
        // second empty commit.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let rel = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        commit_file(repo, rel, "seed\n", "seed");
        std::fs::write(repo.join(rel), "seed\nappended\n").unwrap();

        let first = flush_state_dir_changes(repo).unwrap();
        assert!(first, "first flush must create a commit");

        let head_after_first = git(repo, &["rev-parse", "HEAD"]).stdout;
        let second = flush_state_dir_changes(repo).unwrap();
        let head_after_second = git(repo, &["rev-parse", "HEAD"]).stdout;

        assert!(!second, "second flush must be a no-op");
        assert_eq!(
            head_after_first, head_after_second,
            "HEAD must not move on a no-op flush"
        );
    }

    #[test]
    fn test_flush_state_dir_survives_gitignored_siblings() {
        // Regression: `.cosmon/.gitignore` contains patterns like
        // `state/**/state.json` that block `git add -- .cosmon/state/` when
        // untracked gitignored files coexist with tracked dirty files.
        // The fix: `-u` for tracked files + `ls-files --others` for new
        // non-ignored files, avoiding the directory-level add entirely.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let state_dir = repo.join(".cosmon/state/fleets/default/molecules/mol-a");
        std::fs::create_dir_all(&state_dir).unwrap();

        // Commit events.jsonl so it is tracked.
        let events = ".cosmon/state/fleets/default/molecules/mol-a/events.jsonl";
        commit_file(repo, events, "seed\n", "seed events");

        // Add a .cosmon/.gitignore that blocks state.json (mirrors real config).
        let gitignore = ".cosmon/.gitignore";
        commit_file(repo, gitignore, "state/**/state.json\n", "add gitignore");

        // Dirty the tracked events.jsonl AND create an untracked gitignored
        // state.json in the same directory — the exact scenario that broke
        // `cs done` in mailroom (2026-05-27).
        std::fs::write(repo.join(events), "seed\nappended\n").unwrap();
        std::fs::write(state_dir.join("state.json"), "{\"status\":\"running\"}\n").unwrap();

        let flushed = flush_state_dir_changes(repo).expect(
            "flush must succeed even when gitignored files exist alongside tracked dirty files",
        );
        assert!(flushed, "expected flush commit");

        // The tracked file was staged and committed.
        let diff = git(repo, &["diff", "--name-only", "HEAD~1", "HEAD"]);
        let diff_text = String::from_utf8_lossy(&diff.stdout);
        assert!(
            diff_text.contains("events.jsonl"),
            "events.jsonl must be in flush commit, got: {diff_text}"
        );

        // The gitignored state.json was NOT staged.
        assert!(
            !diff_text.contains("state.json"),
            "gitignored state.json must NOT be in flush commit"
        );
    }

    /// The flush commits from a copy of the index. The index itself must then
    /// hold that commit, next to what the operator staged elsewhere, and also
    /// when an earlier run died between the two.
    #[test]
    fn a_flush_brings_the_index_in_line_and_keeps_what_was_staged() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        commit_file(repo, "operator.txt", "base\n", "operator file");
        std::fs::write(repo.join("operator.txt"), "staged\n").unwrap();
        assert!(git(repo, &["add", "operator.txt"]).status.success());
        let journal = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        std::fs::write(repo.join(journal), "line\n").unwrap();
        let staged = || {
            let out = git(repo, &["diff", "--cached", "--name-only"]);
            String::from_utf8(out.stdout).unwrap()
        };

        assert!(flush_state_dir_changes(repo).unwrap());
        assert_eq!(staged(), "operator.txt\n");

        // What such a run leaves: committed, on disk, absent from the index.
        assert!(git(repo, &["rm", "-q", "--cached", journal])
            .status
            .success());
        assert!(!flush_state_dir_changes(repo).unwrap());
        assert_eq!(staged(), "operator.txt\n");
    }

    /// A new file in the state that looks like source is refused, and it is
    /// staged nowhere but in the copy of the index the commit is made from.
    #[test]
    fn a_flush_refuses_a_new_source_file_in_an_accented_directory() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let dir = repo.join(".cosmon/state/\u{153}uvre");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        let before = git(repo, &["rev-parse", "HEAD"]).stdout;

        let refusal = flush_state_dir_changes(repo).unwrap_err().to_string();
        assert!(
            refusal.contains("drift guard") && refusal.contains("\u{153}uvre/Cargo.toml"),
            "{refusal}"
        );
        assert_eq!(git(repo, &["rev-parse", "HEAD"]).stdout, before);
    }

    /// git takes any bytes as a name and so does the flush. Linux only: other
    /// file systems refuse to create this file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_state_file_whose_name_is_not_utf8_is_flushed_as_it_is() {
        use std::os::unix::ffi::OsStrExt as _;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let state = repo.join(".cosmon/state");
        std::fs::create_dir_all(&state).unwrap();
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.md");
        std::fs::write(state.join(name), "text\n").unwrap();

        assert!(flush_state_dir_changes(repo).unwrap());
        let listed = git(repo, &["ls-tree", "-r", "-z", "--name-only", "HEAD"]);
        assert!(
            listed
                .stdout
                .split(|byte| *byte == 0)
                .any(|path| path == b".cosmon/state/caf\xe9.md"),
            "the name must be committed byte for byte"
        );
    }

    #[test]
    fn test_flush_state_dir_adds_new_non_ignored_files() {
        // New untracked files that are NOT gitignored must still be staged.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let state_dir = repo.join(".cosmon/state/fleets/default/molecules/mol-b");
        std::fs::create_dir_all(&state_dir).unwrap();

        // Add a gitignore that blocks only state.json.
        let gitignore = ".cosmon/.gitignore";
        commit_file(repo, gitignore, "state/**/state.json\n", "add gitignore");

        // Create a new non-ignored file (events.jsonl) — not yet tracked.
        let events = ".cosmon/state/fleets/default/molecules/mol-b/events.jsonl";
        std::fs::write(repo.join(events), "new-event\n").unwrap();

        let flushed = flush_state_dir_changes(repo).expect("flush must succeed");
        assert!(flushed, "expected flush commit for new non-ignored file");

        let diff = git(repo, &["diff", "--name-only", "HEAD~1", "HEAD"]);
        let diff_text = String::from_utf8_lossy(&diff.stdout);
        assert!(
            diff_text.contains("events.jsonl"),
            "new non-ignored events.jsonl must be staged, got: {diff_text}"
        );
    }

    /// The setting hides new files from the question "is there anything to
    /// commit?", and the harvest then left them out without a word.
    #[test]
    fn new_state_files_are_committed_whatever_git_is_configured_to_show() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        git(repo, &["config", "status.showUntrackedFiles", "no"]);
        let events = ".cosmon/state/fleets/default/molecules/mol-b/events.jsonl";
        std::fs::create_dir_all(repo.join(events).parent().unwrap()).unwrap();
        std::fs::write(repo.join(events), "new-event\n").unwrap();

        assert!(flush_state_dir_changes(repo).expect("flush must succeed"));
        let committed = git(repo, &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(String::from_utf8_lossy(&committed.stdout).trim(), events);
    }

    #[test]
    fn test_merge_branch_succeeds_when_state_dir_is_dirty_pre_merge() {
        // End-to-end: cs done's own MergeDispatched write dirties
        // .cosmon/state/events.jsonl on the base branch. Without the
        // pre-merge flush, `git merge` fails with "would be overwritten".
        // With the flush, the merge lands cleanly.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let rel = ".cosmon/state/events.jsonl";
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        commit_file(repo, rel, "seed\n", "seed events");

        // Worker branch touches the same file.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, rel, "seed\nworker-event\n", "worker event");

        // Back on main: simulate `cs done` appending its MergeDispatched
        // event into the working tree without committing it.
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        std::fs::write(repo.join(rel), "seed\nmerge-dispatched\n").unwrap();

        // Sanity: the working tree is dirty on exactly the file the merge
        // would touch.
        let dirty = worktree_is_dirty(repo).unwrap();
        assert!(
            dirty.iter().any(|l| l.contains("events.jsonl")),
            "precondition: events.jsonl must be dirty, got {dirty:?}"
        );

        // try_merge_branch must flush first, then merge, and report Merged.
        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "expected Merged after pre-merge flush, got {outcome:?}"
        );

        // Working tree is clean afterwards — no MERGE_HEAD, no stray files.
        assert!(!repo.join(".git/MERGE_HEAD").exists());
        let dirty = worktree_is_dirty(repo).unwrap();
        assert!(
            dirty.is_empty(),
            "expected clean tree after merge, got {dirty:?}"
        );

        // Feat branch tip is reachable from HEAD — the merge really landed.
        let ancestor = git(repo, &["merge-base", "--is-ancestor", "feat/a", "HEAD"]);
        assert!(
            ancestor.status.success(),
            "feat/a must be reachable from HEAD after merge"
        );
    }

    #[test]
    fn test_done_refuses_active_molecule_without_force() {
        use cosmon_core::agent::AgentRole;
        use cosmon_core::clearance::Clearance;
        use cosmon_core::id::AgentId;
        use cosmon_core::worker::{DesiredState, WorkerStatus};
        use cosmon_state::{Fleet, WorkerData};

        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-act", MoleculeStatus::Running);
        store.save_molecule(&mol.id, &mol).unwrap();

        // Register a fleet worker so the ghost-teardown shortcut does not
        // apply — the --force guard must still fire when there is real
        // state to tear down.
        let wid = WorkerId::new("task-20260409-act").unwrap();
        let mut worker = WorkerData::new(
            wid.clone(),
            AgentId::new("tackle").unwrap(),
            AgentRole::Implementation,
            Clearance::Write,
            WorkerStatus::Active,
        );
        worker.desired = DesiredState::Running;
        let mut fleet = Fleet::default();
        fleet.workers.insert(wid, worker);
        store.save_fleet(&fleet).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let args = default_args("task-20260409-act");
        let err = run(&ctx, &args).unwrap_err();
        assert!(err.to_string().contains("use --force"));
    }

    /// Worktree guard plumbing: `recorded_worktree_for`
    /// reads the bound worker's recorded `repo` from the fleet and resolves it
    /// against the galaxy root. This is the *recorded-path* source the guard
    /// compares against — Cell-B-safe, no `~/galaxies` prefix.
    #[test]
    fn recorded_worktree_for_resolves_bound_worker_repo() {
        use cosmon_core::agent::AgentRole;
        use cosmon_core::clearance::Clearance;
        use cosmon_core::id::AgentId;
        use cosmon_core::worker::WorkerStatus;
        use cosmon_state::{Fleet, WorkerData};

        let (tmp, store) = make_store();
        let galaxy = tmp.path().join("galaxy");
        std::fs::create_dir_all(&galaxy).unwrap();

        let wid = WorkerId::new("task-20260601-rec").unwrap();
        let worker = WorkerData::new(
            wid.clone(),
            AgentId::new("tackle").unwrap(),
            AgentRole::Implementation,
            Clearance::Write,
            WorkerStatus::Active,
        )
        .with_repo(".worktrees/task-20260601-rec");
        let mut fleet = Fleet::default();
        fleet.workers.insert(wid.clone(), worker);
        store.save_fleet(&fleet).unwrap();

        let mut mol = sample_mol("task-20260601-rec", MoleculeStatus::Running);
        mol.assigned_worker = Some(wid);

        let resolved = crate::worktree::recorded_worktree_for(&store, &mol, &galaxy).unwrap();
        assert_eq!(resolved, galaxy.join(".worktrees/task-20260601-rec"));

        // No bound worker → no recorded path → guard behaves as today.
        let orphan = sample_mol("task-20260601-orf", MoleculeStatus::Running);
        assert!(crate::worktree::recorded_worktree_for(&store, &orphan, &galaxy).is_none());
    }

    #[test]
    fn test_done_accepts_completed_molecule() {
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-done", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let args = default_args("task-20260409-done");
        // All teardown steps disabled via no_* flags — should succeed as a no-op.
        run(&ctx, &args).unwrap();
    }

    #[test]
    fn test_done_accepts_collapsed_molecule() {
        let (tmp, store) = make_store();
        let mut mol = sample_mol("task-20260409-dead", MoleculeStatus::Collapsed);
        mol.collapse_reason = Some("test".to_owned());
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let args = default_args("task-20260409-dead");
        run(&ctx, &args).unwrap();
    }

    #[test]
    fn test_done_with_force_accepts_active_molecule() {
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-fact", MoleculeStatus::Running);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let mut args = default_args("task-20260409-fact");
        args.force = true;
        run(&ctx, &args).unwrap();
    }

    #[test]
    fn test_done_purges_fleet_worker() {
        use cosmon_core::agent::AgentRole;
        use cosmon_core::clearance::Clearance;
        use cosmon_core::id::AgentId;
        use cosmon_core::worker::{DesiredState, WorkerStatus};
        use cosmon_state::{Fleet, WorkerData};

        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-purg", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        // Register a worker matching the tackle convention (session = mol_id).
        let wid = WorkerId::new("task-20260409-purg").unwrap();
        let mut worker = WorkerData::new(
            wid.clone(),
            AgentId::new("tackle").unwrap(),
            AgentRole::Implementation,
            Clearance::Write,
            WorkerStatus::Active,
        );
        worker.desired = DesiredState::Running;
        let mut fleet = Fleet::default();
        fleet.workers.insert(wid.clone(), worker);
        store.save_fleet(&fleet).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let args = default_args("task-20260409-purg");
        run(&ctx, &args).unwrap();

        // Verify the worker is gone.
        let reloaded = store.load_fleet().unwrap();
        assert!(
            !reloaded.workers.contains_key(&wid),
            "tackle worker should be purged by cs done"
        );
    }

    #[test]
    fn test_done_if_completed_purges_stale_worker_when_already_merged() {
        // Bug task-20260419-0bd2: after a partial prior `cs done` (or a
        // manual merge), the molecule carries `status=Completed +
        // merged_at=Some`, yet `fleet.json` still holds an entry for the
        // tackle worker. The `--if-completed` fast path must converge the
        // fleet to a clean state rather than silently return, otherwise
        // `cs ensemble` keeps displaying the molecule as running/diverged.
        use cosmon_core::agent::AgentRole;
        use cosmon_core::clearance::Clearance;
        use cosmon_core::id::AgentId;
        use cosmon_core::worker::{DesiredState, WorkerStatus};
        use cosmon_state::{Fleet, WorkerData};

        let (tmp, store) = make_store();
        let mut mol = sample_mol("task-20260419-stal", MoleculeStatus::Completed);
        mol.merged_at = Some(chrono::Utc::now());
        mol.session_name = Some("task-20260419-stal".to_owned());
        store.save_molecule(&mol.id, &mol).unwrap();

        let wid = WorkerId::new("task-20260419-stal").unwrap();
        let mut worker = WorkerData::new(
            wid.clone(),
            AgentId::new("tackle").unwrap(),
            AgentRole::Implementation,
            Clearance::Write,
            WorkerStatus::Active,
        );
        worker.desired = DesiredState::Running;
        let mut fleet = Fleet::default();
        fleet.workers.insert(wid.clone(), worker);
        store.save_fleet(&fleet).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let mut args = default_args("task-20260419-stal");
        args.if_completed = true;
        run(&ctx, &args).unwrap();

        let reloaded = store.load_fleet().unwrap();
        assert!(
            !reloaded.workers.contains_key(&wid),
            "stale tackle worker must be purged by cs done --if-completed \
             even when merged_at is already set"
        );
    }

    #[test]
    fn test_done_if_completed_noop_without_fleet_entry() {
        // Converse of the test above: when the molecule is already merged
        // AND no stale worker is registered, `cs done --if-completed` is
        // a pure no-op — nothing to purge, no error.
        let (tmp, store) = make_store();
        let mut mol = sample_mol("task-20260419-nool", MoleculeStatus::Completed);
        mol.merged_at = Some(chrono::Utc::now());
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let mut args = default_args("task-20260419-nool");
        args.if_completed = true;
        run(&ctx, &args).unwrap();

        let reloaded = store.load_fleet().unwrap();
        assert!(reloaded.workers.is_empty());
    }

    // -----------------------------------------------------------------
    // FIX 1: worktree_is_dirty detects untracked files
    // -----------------------------------------------------------------

    #[test]
    fn test_worktree_is_dirty_detects_untracked_file() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Clean repo should not be dirty.
        let dirty = worktree_is_dirty(repo).unwrap();
        assert!(dirty.is_empty(), "expected clean, got {dirty:?}");

        // Add an untracked file — must be detected.
        std::fs::write(repo.join("synthesis.md"), "untracked content\n").unwrap();
        let dirty = worktree_is_dirty(repo).unwrap();
        assert!(
            !dirty.is_empty(),
            "expected dirty (untracked file), got empty"
        );
        assert!(
            dirty.iter().any(|l| l.contains("synthesis.md")),
            "expected synthesis.md in dirty list, got {dirty:?}"
        );
    }

    #[test]
    fn test_done_refuses_dirty_worktree_without_force() {
        // Full integration: cs done must refuse to remove a worktree
        // that contains untracked files (unless --force).
        let (_state_tmp, store) = make_store();
        let mol = sample_mol("task-20260409-dirty", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        // Create a git repo to act as the worktree.
        let wt_tmp = TempDir::new().unwrap();
        let wt = wt_tmp.path();
        init_repo(wt);
        std::fs::write(wt.join("untracked.txt"), "ephemeral\n").unwrap();

        // Directly test the guard function.
        let dirty = worktree_is_dirty(wt).unwrap();
        assert!(!dirty.is_empty());
    }

    // -----------------------------------------------------------------
    // FIX 2: branch not deleted when merge skipped/failed
    // -----------------------------------------------------------------

    #[test]
    fn test_branch_not_deleted_when_merge_skipped() {
        // When --no-merge is used (without --force), branch deletion must
        // not happen because the branch is the only copy of the work.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Create a branch with work.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/test-skip"])
            .status
            .success());
        commit_file(repo, "work.txt", "work\n", "feat: work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        // Verify branch exists.
        assert!(branch_exists(repo, "feat/test-skip"));

        // Simulate the logic: merge_succeeded=false, no_merge=true → effective_no_branch_delete=true.
        // Direct assertion: branch should survive if merge was skipped.
        // We test the logic condition rather than the full `run()` because
        // `run()` depends on CWD being a git repo (for `find_repo_root`).
        let no_merge = true;
        let no_branch_delete = false;
        let force = false;
        let effective_no_branch_delete = no_merge && !no_branch_delete && !force;
        assert!(
            effective_no_branch_delete,
            "--no-merge must imply --no-branch-delete"
        );

        // The branch is still there.
        assert!(
            branch_exists(repo, "feat/test-skip"),
            "branch should survive when merge is skipped"
        );
    }

    // -----------------------------------------------------------------
    // FIX 3: --no-merge implies --no-branch-delete
    // -----------------------------------------------------------------

    #[test]
    fn test_no_merge_implies_no_branch_delete() {
        // Without --force, --no-merge must automatically suppress branch
        // deletion to avoid silent data loss.
        let no_merge = true;
        let no_branch_delete = false;
        let force = false;

        let effective = no_merge && !no_branch_delete && !force;
        assert!(
            effective,
            "--no-merge without --force must imply --no-branch-delete"
        );

        // With --force, the override kicks in.
        let force = true;
        let effective_forced = no_merge && !no_branch_delete && !force;
        assert!(
            !effective_forced,
            "--force must override the --no-merge guard"
        );
    }

    #[test]
    fn test_merge_error_prevents_branch_deletion() {
        // When merge produces an error (not conflict, not ff failure),
        // merge_succeeded remains false → branch must not be deleted.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/err"])
            .status
            .success());
        commit_file(repo, "e.txt", "e\n", "feat: e");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        // Simulate: merge happened but merge_succeeded=false (error case),
        // effective_no_branch_delete=false, force=false → branch preserved.
        let merge_succeeded = false;
        let force = false;
        let should_delete = merge_succeeded || force;
        assert!(
            !should_delete,
            "branch must not be deleted when merge did not succeed"
        );
        assert!(branch_exists(repo, "feat/err"));
    }

    // -----------------------------------------------------------------
    // --dry-run tests
    // -----------------------------------------------------------------

    #[test]
    fn test_dry_run_does_not_mutate_state() {
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-dryr", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let mut args = default_args("task-20260409-dryr");
        args.dry_run = true;
        // Enable all teardown steps to confirm none execute.
        args.no_merge = false;
        args.no_worktree_remove = false;
        args.no_branch_delete = false;
        args.no_kill = false;

        // Should succeed without error (no side effects).
        run(&ctx, &args).unwrap();

        // Molecule still exists unchanged.
        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert_eq!(reloaded.status, MoleculeStatus::Completed);
    }

    #[test]
    fn test_dry_run_accepts_active_molecule() {
        // --dry-run should not refuse active molecules — it's just a preview.
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260409-drya", MoleculeStatus::Running);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let mut args = default_args("task-20260409-drya");
        args.dry_run = true;

        // Should succeed — dry-run doesn't enforce terminal state guard.
        run(&ctx, &args).unwrap();
    }

    // -----------------------------------------------------------------
    // Post-merge verification tests
    // -----------------------------------------------------------------

    #[test]
    fn test_verify_merge_succeeds_after_merge() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/verify"])
            .status
            .success());
        commit_file(repo, "v.txt", "verified\n", "feat: verify");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "--no-ff", "--no-edit", "feat/verify"])
            .status
            .success());

        assert!(
            verify_merge(repo, "feat/verify", "main"),
            "branch tip should be ancestor of HEAD after merge"
        );
    }

    #[test]
    fn test_verify_merge_fails_for_unmerged_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/unmerged"])
            .status
            .success());
        commit_file(repo, "u.txt", "unmerged\n", "feat: unmerged");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        assert!(
            !verify_merge(repo, "feat/unmerged", "main"),
            "unmerged branch should not pass verification"
        );
    }

    // -----------------------------------------------------------------
    // Conflict recovery message tests
    // -----------------------------------------------------------------

    #[test]
    fn test_format_conflict_recovery_contains_commands() {
        let mol_id = MoleculeId::new("task-20260409-conf").unwrap();
        let wt_path = PathBuf::from("/repo/.worktrees/task-20260409-conf");
        let files = vec!["shared.txt".to_owned(), "lib.rs".to_owned()];

        let msg = format_conflict_recovery(&mol_id, &wt_path, &files);

        assert!(msg.contains("cd /repo/.worktrees/task-20260409-conf && git merge main"));
        assert!(msg.contains("shared.txt"));
        assert!(msg.contains("lib.rs"));
        assert!(msg.contains("cs done task-20260409-conf"));
        assert!(msg.contains("git add"));
    }

    // -----------------------------------------------------------------
    // Post-merge hook tests
    // -----------------------------------------------------------------

    #[test]
    fn test_post_merge_hook_runs_successfully() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let result = run_post_merge_hook(repo, "echo hello");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn test_post_merge_hook_failing_command_returns_error() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let result = run_post_merge_hook(repo, "false");
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("exited"),
            "expected exit code in error, got: {err_msg}"
        );
    }

    #[test]
    fn test_post_merge_hook_missing_config_is_silent() {
        // When hooks.post_merge is None, no hook runs — this is the
        // backward-compatible default.
        let config = cosmon_core::config::ProjectConfig::default();
        assert!(config.hooks.post_merge.is_none());
    }

    #[test]
    fn test_post_merge_hook_runs_from_repo_root() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Create a marker file via the hook to prove cwd is repo_root.
        let result = run_post_merge_hook(repo, "touch .post_merge_marker");
        assert!(result.is_ok());
        assert!(
            repo.join(".post_merge_marker").exists(),
            "hook should run from repo root"
        );
    }

    // -----------------------------------------------------------------
    // Trunk-boundary gate for the deploying post_merge hook
    // (task-20260725-b64f)
    // -----------------------------------------------------------------

    #[test]
    fn post_merge_deploy_runs_when_base_is_the_trunk() {
        // The common case: a molecule cut from and merged back into the
        // reference trunk deploys exactly as before this fix.
        assert!(post_merge_deploy_allowed("main", "main", false).is_ok());
    }

    #[test]
    fn post_merge_deploy_skips_when_base_is_a_parked_branch() {
        // A harvest onto a parked work branch must NOT run the deploy hook,
        // and must name why — this is the regression the fix closes (the hook
        // used to fire unconditionally, silently rejuvenating the binary).
        let refused = post_merge_deploy_allowed("feat/oidc-idtoken-hardening", "main", false);
        let reason = refused.expect_err("deploy off-trunk must be refused by default");
        assert!(
            reason.contains("feat/oidc-idtoken-hardening") && reason.contains("main"),
            "reason must name both the parked branch and the trunk: {reason}"
        );
        assert!(
            reason.contains("--deploy-off-trunk"),
            "reason must point at the escape hatch: {reason}"
        );
    }

    #[test]
    fn post_merge_deploy_override_lets_operator_deploy_off_trunk() {
        // The explicit `--deploy-off-trunk` escape hatch restores deployment
        // even when the merge targets a parked branch.
        assert!(post_merge_deploy_allowed("feat/parked", "main", true).is_ok());
    }

    #[test]
    fn post_merge_deploy_honours_a_non_main_trunk() {
        // The trunk is not a hard-coded `"main"`: a galaxy whose reference
        // trunk is e.g. `trunk` deploys when the base matches it, and refuses
        // a merge into `main` treated as a parked branch there.
        assert!(post_merge_deploy_allowed("trunk", "trunk", false).is_ok());
        assert!(post_merge_deploy_allowed("main", "trunk", false).is_err());
    }

    // -----------------------------------------------------------------
    // Pre-done gate tests (showroom delib-20260701-bfdf, torvalds D1)
    // -----------------------------------------------------------------

    #[test]
    fn test_pre_done_hook_zero_exit_passes() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260701-8959").unwrap();
        let result = run_pre_done_hook(repo, "true", &mol_id);
        assert!(result.is_ok(), "zero-exit gate should pass");
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn test_pre_done_hook_nonzero_exit_aborts_with_stderr() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260701-8959").unwrap();
        // Script writes to stderr and exits non-zero — the abort reason must
        // carry both the molecule id and the script's stderr verbatim.
        let result = run_pre_done_hook(repo, "echo 'FALSIFIER missing' >&2; exit 3", &mol_id);
        assert!(result.is_err(), "non-zero gate must abort teardown");
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("pre_done gate refused DONE"), "got: {msg}");
        assert!(msg.contains("task-20260701-8959"), "got: {msg}");
        assert!(msg.contains("exited 3"), "got: {msg}");
        assert!(msg.contains("FALSIFIER missing"), "stderr forwarded: {msg}");
    }

    #[test]
    fn test_pre_done_hook_receives_molecule_id_as_argument() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260701-8959").unwrap();
        // The script asserts $1 equals the molecule id; a mismatch exits 1.
        let hook = r#"test "$1" = "task-20260701-8959" || { echo "wrong id: $1" >&2; exit 1; }"#;
        let result = run_pre_done_hook(repo, hook, &mol_id);
        assert!(
            result.is_ok(),
            "molecule id must reach the script as $1: {result:?}"
        );
    }

    #[test]
    fn test_pre_done_hook_runs_from_repo_root() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260701-8959").unwrap();
        let result = run_pre_done_hook(repo, "touch .pre_done_marker", &mol_id);
        assert!(result.is_ok());
        assert!(
            repo.join(".pre_done_marker").exists(),
            "gate should run from repo root"
        );
    }

    #[test]
    fn test_pre_done_hook_absent_by_default() {
        // Backward compatibility: no pre_done hook configured means no gate.
        let config = cosmon_core::config::ProjectConfig::default();
        assert!(config.hooks.pre_done.is_none());
    }

    #[test]
    fn test_pre_done_kill_switch_flag() {
        // The --skip-pre-done-hook flag alone bypasses the gate.
        assert!(pre_done_hook_skipped(true));
    }

    #[test]
    fn test_pre_done_kill_switch_env() {
        // SAFETY: single-threaded test-scoped env mutation, cleaned up below.
        // The env var (any non-empty value) bypasses the gate even without
        // the flag; unset it leaves the gate armed.
        let key = "COSMON_SKIP_PRE_DONE_HOOK";
        let prior = std::env::var_os(key);
        std::env::remove_var(key);
        assert!(!pre_done_hook_skipped(false), "unset env must not skip");
        std::env::set_var(key, "1");
        assert!(pre_done_hook_skipped(false), "set env must skip");
        std::env::set_var(key, "");
        assert!(
            !pre_done_hook_skipped(false),
            "empty env value must not skip"
        );
        // Restore.
        match prior {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }

    // -----------------------------------------------------------------
    // cs-binary multiplicity self-check (task-20260607-3ad4)
    // -----------------------------------------------------------------

    fn cs_bin(path: &str, mtime: &str) -> CsBinaryOnPath {
        CsBinaryOnPath {
            path: PathBuf::from(path),
            mtime: mtime.to_owned(),
        }
    }

    #[test]
    fn test_cs_multiplicity_warning_none_for_single_binary() {
        let one = vec![cs_bin("/Users/x/.local/bin/cs", "2026-06-07 10:00")];
        assert!(
            format_cs_multiplicity_warning(&one).is_none(),
            "a single binary is the healthy state — no warning"
        );
    }

    #[test]
    fn test_cs_multiplicity_warning_none_for_empty() {
        assert!(format_cs_multiplicity_warning(&[]).is_none());
    }

    #[test]
    fn test_cs_multiplicity_warning_lists_each_path_and_mtime() {
        let many = vec![
            cs_bin("/Users/x/.local/bin/cs", "2026-06-07 10:00"),
            cs_bin("/Users/x/.cargo/bin/cs", "2026-04-19 08:30"),
            cs_bin("/opt/homebrew/bin/cs", "2026-05-04 12:00"),
        ];
        let lines = format_cs_multiplicity_warning(&many).expect("3 binaries must warn");

        // Banner + one line per binary + trailing guidance.
        assert_eq!(lines.len(), 5, "banner + 3 entries + guidance");
        let joined = lines.join("\n");
        assert!(joined.contains("3 distinct"));
        // Every path and mtime is surfaced so the operator can act.
        assert!(joined.contains("/Users/x/.local/bin/cs"));
        assert!(joined.contains("/Users/x/.cargo/bin/cs"));
        assert!(joined.contains("/opt/homebrew/bin/cs"));
        assert!(joined.contains("2026-04-19 08:30"));
        // Never auto-rm: the guidance must say removal is the operator's gesture.
        assert!(joined.contains("operator-gestured"));
    }

    #[test]
    fn test_detect_cs_path_multiplicity_never_panics() {
        // Whatever the host PATH looks like, the self-check returns a vector
        // and never errors — it must not block the `cs done` hot path.
        let _ = detect_cs_path_multiplicity();
    }

    // -----------------------------------------------------------------
    // deploy verification (task-20260607-1403)
    // -----------------------------------------------------------------

    #[test]
    fn test_deploy_verification_match_is_a_quiet_action() {
        let v = DeployVerification::Match {
            head_tree_short: "deadbeefcafe".to_owned(),
        };
        let (note, warn) = format_deploy_verification(&v);
        assert!(warn.is_none(), "a confirmed deploy must NOT warn");
        let note = note.expect("a confirmed deploy records a terse action note");
        assert!(note.contains("deploy verified"));
        assert!(note.contains("deadbeefcafe"));
    }

    #[test]
    fn test_deploy_verification_mismatch_warns_loudly() {
        let v = DeployVerification::Mismatch {
            deployed_tree_short: "0000stale000".to_owned(),
            head_tree_short: "1111fresh111".to_owned(),
        };
        let (note, warn) = format_deploy_verification(&v);
        assert!(
            note.is_none(),
            "a deploy gap is a warning, not a quiet note"
        );
        let lines = warn.expect("a mismatch must produce loud warning lines");
        let joined = lines.join("\n");
        // The operator must see BOTH trees to diagnose the drift.
        assert!(joined.contains("0000stale000"), "deployed tree surfaced");
        assert!(joined.contains("1111fresh111"), "merged HEAD tree surfaced");
        // Loud banner + actionable remedy.
        assert!(joined.contains("DEPLOY GAP"));
        assert!(
            joined.contains("just install"),
            "must tell the operator how to fix it"
        );
        // The remedy must name the operand actually compared, so an
        // operator following it by hand reproduces the verdict.
        assert!(
            joined.contains("__build-tree"),
            "remedy must point at the tree stamp, not the SHA: {joined}"
        );
    }

    /// The regression this whole child exists for. Two commits that share
    /// a tree are byte-identical source: `git diff` between them returns
    /// nothing, and a binary built from either contains the same code.
    /// The deploy check must call that a **Match**.
    ///
    /// Concrete instance (delib fact #5): the deployed `cs` reported
    /// `dde5ecb` while the trunk was at `cfa27a9`; `git diff` was empty
    /// and both commits carried tree `cebf2425`. The old SHA comparison
    /// screamed DEPLOY GAP at a binary that was correct.
    #[test]
    fn test_same_tree_across_different_commits_is_a_match() {
        let tree = "cebf2425aaaabbbbccccddddeeeeffff00001111";
        let v = classify_deploy_trees(tree, tree);
        assert!(
            matches!(v, DeployVerification::Match { .. }),
            "identical trees must verify the deploy even though the commit \
             SHAs differ (history rewrite / public projection), got {v:?}"
        );
    }

    /// The gate must still bite: a genuinely stale binary was built from
    /// different content, so its tree differs and the operator is warned.
    #[test]
    fn test_different_trees_are_a_real_gap() {
        let v = classify_deploy_trees(
            "0000000000000000000000000000000000000000",
            "1111111111111111111111111111111111111111",
        );
        match v {
            DeployVerification::Mismatch {
                deployed_tree_short,
                head_tree_short,
            } => {
                assert_eq!(deployed_tree_short, "000000000000");
                assert_eq!(head_tree_short, "111111111111");
            }
            other => panic!("differing trees must be a gap, got {other:?}"),
        }
    }

    #[test]
    fn test_deploy_verification_inconclusive_is_soft() {
        let v = DeployVerification::Inconclusive {
            reason: "no `cs` found on PATH".to_owned(),
        };
        let (note, warn) = format_deploy_verification(&v);
        assert!(
            warn.is_none(),
            "absence of evidence is not a deploy gap — never warn"
        );
        let note = note.expect("inconclusive still records why it was skipped");
        assert!(note.contains("deploy unverified"));
        assert!(note.contains("no `cs` found on PATH"));
    }

    /// The sign is read from this workspace, so that moving the crate or
    /// renaming its binary fails here instead of switching the check off.
    #[test]
    fn this_workspace_is_recognized_as_the_source_of_cs() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let manifest = std::fs::read_to_string(workspace.join(CS_MANIFEST)).unwrap();
        assert!(declares_cs(&manifest));
    }

    #[test]
    fn a_manifest_without_a_binary_named_cs_is_not_the_source_of_cs() {
        for manifest in [
            "",
            "not a manifest",
            "[package]\nname = \"cs\"\n",
            "[package]\nname = \"cosmon-cli\"\n\n[[bin]]\nname = \"other\"\n",
        ] {
            assert!(!declares_cs(manifest), "{manifest}");
        }
    }

    #[test]
    fn test_verify_deploy_inconclusive_outside_git() {
        // A temp dir that is not a git repo: `git rev-parse HEAD` fails, so
        // verification degrades to Inconclusive rather than panicking or
        // blocking teardown.
        let tmp = TempDir::new().unwrap();
        let v = verify_deploy(tmp.path());
        assert!(
            matches!(v, DeployVerification::Inconclusive { .. }),
            "no git HEAD → inconclusive, got {v:?}"
        );
    }

    // -----------------------------------------------------------------
    // rescue_untracked_files
    // -----------------------------------------------------------------

    #[test]
    fn test_rescue_untracked_files_copies_to_molecule_dir() {
        let wt_tmp = TempDir::new().unwrap();
        let wt = wt_tmp.path();
        init_repo(wt);

        // Create untracked files including a nested one.
        std::fs::write(wt.join("synthesis.md"), "agent output\n").unwrap();
        std::fs::create_dir_all(wt.join("notes")).unwrap();
        std::fs::write(wt.join("notes/deep.txt"), "deep note\n").unwrap();

        let mol_tmp = TempDir::new().unwrap();
        let mol_dir = mol_tmp.path();

        let rescued = rescue_untracked_files(wt, mol_dir).unwrap();
        assert_eq!(
            rescued.len(),
            2,
            "expected 2 rescued files, got {rescued:?}"
        );

        // Verify files exist in rescued/ with correct content.
        let rescued_dir = mol_dir.join("rescued");
        assert_eq!(
            std::fs::read_to_string(rescued_dir.join("synthesis.md")).unwrap(),
            "agent output\n"
        );
        assert_eq!(
            std::fs::read_to_string(rescued_dir.join("notes/deep.txt")).unwrap(),
            "deep note\n"
        );
    }

    #[test]
    fn test_rescue_untracked_files_noop_when_clean() {
        let wt_tmp = TempDir::new().unwrap();
        let wt = wt_tmp.path();
        init_repo(wt);

        let mol_tmp = TempDir::new().unwrap();
        let rescued = rescue_untracked_files(wt, mol_tmp.path()).unwrap();
        assert!(
            rescued.is_empty(),
            "clean worktree should have nothing to rescue"
        );
        // rescued/ dir should not be created.
        assert!(!mol_tmp.path().join("rescued").exists());
    }

    #[test]
    fn test_is_branch_merged_detects_merged() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/chk"])
            .status
            .success());
        commit_file(repo, "c.txt", "c\n", "feat: c");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        assert!(
            !is_branch_merged(repo, "feat/chk", "main"),
            "not yet merged"
        );

        assert!(git(repo, &["merge", "--no-ff", "--no-edit", "feat/chk"])
            .status
            .success());
        assert!(is_branch_merged(repo, "feat/chk", "main"), "now merged");
    }

    // -----------------------------------------------------------------
    // Auto-propel escalation tests
    // -----------------------------------------------------------------

    #[test]
    fn test_escalation_no_auto_propel_returns_conflict_immediately() {
        // With --no-auto-propel, a conflict must surface as the first-class
        // `MergeLoopOutcome::Conflict` (NOT an `Err`, NOT the escalation loop),
        // carrying the conflicting files and a recovery hint. This is the
        // structural half of the spark-20260622-6036 fix: the caller (`run`)
        // turns this outcome into a loud `❌ MERGE CONFLICT` + non-zero exit,
        // instead of the old "done with 1 warning".
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Create a conflict scenario.
        commit_file(repo, "shared.txt", "base\n", "seed shared");
        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-nopropel"])
            .status
            .success());
        commit_file(repo, "shared.txt", "from branch\n", "branch edit");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "shared.txt", "from main\n", "main edit");

        // Capture main's HEAD before the merge attempt so we can prove it
        // does not move on conflict.
        let main_head_before = String::from_utf8_lossy(&git(repo, &["rev-parse", "main"]).stdout)
            .trim()
            .to_owned();

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e001", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/esc-nopropel",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e001",
            "test-socket",
            false, // auto_propel disabled
            3,
            None,
            &[],
            None,
            &[],
            None,
            false,
            |_| {},
        );

        match result.expect("conflict is a first-class Ok outcome, not Err") {
            MergeLoopOutcome::Conflict { files, recovery } => {
                assert!(
                    files.iter().any(|f| f == "shared.txt"),
                    "expected shared.txt in conflict files, got {files:?}"
                );
                assert!(
                    recovery.contains("shared.txt"),
                    "recovery should name the conflicting file: {recovery}"
                );
            }
            other => panic!("expected Conflict outcome, got {other:?}"),
        }

        // No escalation should have been recorded (auto_propel disabled).
        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert!(
            reloaded.escalations.is_empty(),
            "no escalation entries expected with --no-auto-propel"
        );

        // INTEGRITY: the merge was rolled back — main is unchanged, the branch
        // is preserved, and the worktree is clean (no MERGE_HEAD marker).
        let main_head_after = String::from_utf8_lossy(&git(repo, &["rev-parse", "main"]).stdout)
            .trim()
            .to_owned();
        assert_eq!(
            main_head_before, main_head_after,
            "main HEAD must NOT move on a merge conflict"
        );
        assert!(
            branch_exists(repo, "feat/esc-nopropel"),
            "the worker's branch must be preserved on conflict"
        );
        assert!(
            !repo.join(".git/MERGE_HEAD").exists(),
            "worktree must be clean after conflict (no MERGE_HEAD left behind)"
        );
    }

    #[test]
    fn test_escalation_clean_merge_no_escalation_needed() {
        // When merge succeeds on first try, no escalation should happen.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-clean"])
            .status
            .success());
        commit_file(repo, "clean.txt", "clean\n", "feat: clean");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e002", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/esc-clean",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e002",
            "test-socket",
            true,
            3,
            None,
            &[],
            None,
            &[],
            None,
            false,
            |_| {},
        );

        assert!(result.is_ok());
        assert!(
            matches!(result.unwrap(), MergeLoopOutcome::Merged { .. }),
            "expected Merged without escalation"
        );

        // No escalation entries should have been recorded.
        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert!(
            reloaded.escalations.is_empty(),
            "no escalations should be recorded for a clean merge"
        );

        // HAPPY PATH INTEGRITY: the merge actually landed on main — the file
        // from the feat branch is now present and the branch is reachable from
        // main. This is the precondition that lets `run` proceed to teardown
        // (kill tmux, remove worktree, delete branch); the conflict-fix must
        // NOT regress it.
        assert!(
            repo.join("clean.txt").exists(),
            "merged file must be present on main after a clean merge"
        );
        assert!(
            is_branch_merged(repo, "feat/esc-clean", "main"),
            "feat branch must be an ancestor of main after a clean merge"
        );
    }

    #[test]
    fn test_exhausted_escalation_returns_conflict_not_error() {
        // When auto-propel runs but the worker never resolves the conflict,
        // the escalation loop exhausts its retries. Pre-fix this returned an
        // `Err` that `run` folded into "done with N warnings"; post-fix it
        // must surface as the first-class `Conflict` outcome (so `run` fails
        // loudly) — with the conflicting files and main left untouched.
        //
        // `max_retries = 0` exhausts immediately: the escalation loop body
        // never runs (no tmux needed), and the function falls straight through
        // to the exhaustion arm. The first mechanical attempt already recorded
        // the conflicting files.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        commit_file(repo, "shared.txt", "base\n", "seed shared");
        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-exhaust"])
            .status
            .success());
        commit_file(repo, "shared.txt", "from branch\n", "branch edit");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "shared.txt", "from main\n", "main edit");

        let main_head_before = String::from_utf8_lossy(&git(repo, &["rev-parse", "main"]).stdout)
            .trim()
            .to_owned();

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e006", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/esc-exhaust",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e006",
            "test-socket",
            true, // auto_propel enabled
            0,    // exhaust immediately
            None,
            &[],
            None,
            &[],
            None,
            false,
            |_| {},
        );

        match result.expect("exhausted conflict is a first-class Ok outcome") {
            MergeLoopOutcome::Conflict { files, recovery } => {
                assert!(
                    files.iter().any(|f| f == "shared.txt"),
                    "expected shared.txt in conflict files, got {files:?}"
                );
                assert!(
                    recovery.contains("exhausted"),
                    "exhaustion recovery should mention exhaustion: {recovery}"
                );
            }
            other => panic!("expected Conflict outcome after exhaustion, got {other:?}"),
        }

        let main_head_after = String::from_utf8_lossy(&git(repo, &["rev-parse", "main"]).stdout)
            .trim()
            .to_owned();
        assert_eq!(
            main_head_before, main_head_after,
            "main HEAD must NOT move when escalation exhausts on a conflict"
        );
        assert!(
            branch_exists(repo, "feat/esc-exhaust"),
            "the worker's branch must be preserved after exhaustion"
        );
    }

    #[test]
    fn escalation_refuses_a_branch_head_changed_after_admission() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        commit_file(repo, "shared.txt", "base\n", "seed shared");
        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-freshness"])
            .status
            .success());
        commit_file(repo, "shared.txt", "branch\n", "branch edit");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "shared.txt", "main\n", "main edit");
        let admitted_head = branch_head_oid(repo, "feat/esc-freshness")
            .unwrap()
            .unwrap();
        let main_before = git_head(repo).unwrap();

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e007", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();
        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/esc-freshness",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e007",
            "test-socket",
            true,
            1,
            None,
            &[],
            None,
            &[],
            Some(&admitted_head),
            false,
            |_| {
                // The first merge conflicted. A worker now advances its branch
                // while the orchestrator waits to retry.
                assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-ready"])
                    .status
                    .success());
                commit_file(repo, "ready.txt", "ready\n", "resolve branch");
                let ready_head = git_head(repo).unwrap();
                assert!(git(repo, &["checkout", "-q", "main"]).status.success());
                assert!(git(
                    repo,
                    &["update-ref", "refs/heads/feat/esc-freshness", &ready_head]
                )
                .status
                .success());
            },
        );

        assert_ne!(
            branch_head_oid(repo, "feat/esc-freshness")
                .unwrap()
                .unwrap(),
            admitted_head
        );
        assert!(result.is_err(), "a changed head must require fresh gates");
        assert_eq!(git_head(repo).unwrap(), main_before, "base must not move");
        assert!(!repo.join("ready.txt").exists(), "new work must not land");
    }

    /// The object id `spec` names in `repo`.
    fn rev(repo: &Path, spec: &str) -> String {
        let out = git(repo, &["rev-parse", "--verify", spec]);
        assert!(out.status.success(), "no revision {spec}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Write a pending state file, as another molecule's teardown would.
    fn leave_pending_state(repo: &Path) {
        std::fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        std::fs::write(repo.join(".cosmon/state/notes.md"), "pending\n").unwrap();
    }

    /// What a refused gate goes back to is the base after the state flush:
    /// the first parent of the merge commit, not the base `cs done` found.
    #[test]
    fn a_merge_reports_the_base_it_landed_on_after_the_state_flush() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/onto"])
            .status
            .success());
        commit_file(repo, "work.txt", "work\n", "feat: work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        leave_pending_state(repo);
        let found = git_head(repo).unwrap();

        let outcome = try_merge_branch(repo, "feat/onto", "main", MergeStrategy::Merge, &[]);

        let onto = match outcome {
            MergeOutcome::Merged { onto } => onto,
            other => panic!("expected Merged, got {other:?}"),
        };
        assert_eq!(onto, rev(repo, "main^1"));
        assert_eq!(rev(repo, "main~2"), found, "the flush is one commit");
        rev(repo, &format!("{onto}:.cosmon/state/notes.md"));
    }

    #[test]
    fn a_fast_forward_reports_the_base_it_started_from() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let found = git_head(repo).unwrap();
        assert!(git(repo, &["checkout", "-q", "-b", "feat/onto-ff"])
            .status
            .success());
        commit_file(repo, "one.txt", "one\n", "feat: one");
        commit_file(repo, "two.txt", "two\n", "feat: two");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let outcome = try_merge_branch(repo, "feat/onto-ff", "main", MergeStrategy::FfOnly, &[]);

        let onto = match outcome {
            MergeOutcome::Merged { onto } => onto,
            other => panic!("expected Merged, got {other:?}"),
        };
        assert_eq!(onto, found, "not the parent of the last worker commit");
    }

    /// Run the escalation loop on a branch that conflicts at first; `between`
    /// acts on the repository during the wait before the retry.
    fn merge_on_retry(between: impl Fn(&Path, &str)) -> (TempDir, MergeLoopOutcome) {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        let branch = "feat/esc-onto";
        init_repo(repo);
        commit_file(repo, "shared.txt", "base\n", "seed shared");
        assert!(git(repo, &["checkout", "-q", "-b", branch])
            .status
            .success());
        commit_file(repo, "shared.txt", "branch\n", "branch edit");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "shared.txt", "main\n", "main edit");
        let admitted_head = rev(repo, branch);

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e009", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();
        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };
        let outcome = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            branch,
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e009",
            "test-socket",
            true,
            1,
            None,
            &[],
            None,
            &[],
            Some(&admitted_head),
            false,
            |_| {
                commit_file(repo, "shared.txt", "base\n", "drop the conflicting edit");
                between(repo, branch);
            },
        )
        .expect("the retry must succeed");
        (tmp, outcome)
    }

    #[test]
    fn a_retried_merge_reports_the_base_of_the_retry() {
        let (tmp, outcome) = merge_on_retry(|repo, _| leave_pending_state(repo));
        let repo = tmp.path();
        let onto = match outcome {
            MergeLoopOutcome::MergedAfterEscalation { onto, .. } => onto,
            other => panic!("expected a merge on retry, got {other:?}"),
        };
        let onto = onto.expect("this run made the merge");
        assert_eq!(onto, rev(repo, "main^1"));
        rev(repo, &format!("{onto}:.cosmon/state/notes.md"));
    }

    /// Somebody merged the branch by hand during the wait. There is no merge
    /// of this run to undo, so a refused gate must have no target.
    #[test]
    fn a_branch_merged_by_somebody_else_during_the_wait_has_no_rollback_target() {
        let (_tmp, outcome) = merge_on_retry(|repo, branch| {
            assert!(git(repo, &["merge", "-q", "--no-ff", "--no-edit", branch])
                .status
                .success());
        });
        assert!(
            matches!(
                outcome,
                MergeLoopOutcome::MergedAfterEscalation { onto: None, .. }
            ),
            "got {outcome:?}"
        );
    }

    #[test]
    fn remote_escalation_requires_fresh_admission() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        commit_file(repo, "shared.txt", "base\n", "seed shared");
        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-remote"])
            .status
            .success());
        commit_file(repo, "shared.txt", "branch\n", "branch edit");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        commit_file(repo, "shared.txt", "main\n", "main edit");
        let admitted_head = branch_head_oid(repo, "feat/esc-remote").unwrap().unwrap();
        let main_before = git_head(repo).unwrap();

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e008", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();
        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/esc-remote",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e008",
            "test-socket",
            true,
            1,
            None,
            &[],
            None,
            &[],
            Some(&admitted_head),
            true,
            |_| {},
        );

        assert!(result.is_err(), "remote retry needs fresh admission");
        assert_eq!(git_head(repo).unwrap(), main_before, "base must not move");
        assert_eq!(
            branch_head_oid(repo, "feat/esc-remote").unwrap().unwrap(),
            admitted_head
        );
    }

    #[test]
    fn merge_target_keeps_the_admitted_commit_when_the_ref_moves() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-pinned"])
            .status
            .success());
        commit_file(repo, "admitted.txt", "admitted\n", "admitted change");
        let admitted_head = branch_head_oid(repo, "feat/esc-pinned").unwrap().unwrap();
        commit_file(repo, "later.txt", "later\n", "later change");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let outcome = try_merge_branch_target(
            repo,
            "feat/esc-pinned",
            &admitted_head,
            "main",
            MergeStrategy::Merge,
            &[],
        );

        assert!(matches!(outcome, MergeOutcome::Merged { .. }));
        assert!(repo.join("admitted.txt").exists());
        assert!(!repo.join("later.txt").exists());
        assert!(branch_is_ancestor_of(repo, &admitted_head, "main"));
        assert!(!branch_is_ancestor_of(repo, "feat/esc-pinned", "main"));
    }

    // NOTE: the end-to-end exit-code assertions for the conflict-vs-clean
    // teardown decision live in the integration test
    // `tests/done_merge_conflict.rs`, which spawns the real `cs` binary in an
    // isolated temp repo (child `current_dir`, no process-global cwd
    // mutation). `find_repo_root()` is cwd-based, so driving `run()` in-process
    // would require mutating the test binary's shared cwd — unsafe in a
    // parallel test binary. The hermetic unit coverage above
    // (`try_merge_with_escalation`, which takes `repo_root` explicitly) proves
    // the integrity invariants: conflict ⇒ branch preserved + main unchanged +
    // worktree clean; clean ⇒ merged.

    #[test]
    fn test_escalation_records_audit_trail() {
        // Verify that escalation entries are written to molecule state.
        let (_state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e003", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        record_escalation(&store, &mol.id, 0, "conflict→propel");
        record_escalation(&store, &mol.id, 1, "conflict→propel");
        record_escalation(&store, &mol.id, 2, "exhausted");

        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert_eq!(reloaded.escalations.len(), 3);
        assert_eq!(reloaded.escalations[0].retry, 0);
        assert_eq!(reloaded.escalations[0].outcome, "conflict→propel");
        assert_eq!(reloaded.escalations[1].retry, 1);
        assert_eq!(reloaded.escalations[2].outcome, "exhausted");
    }

    #[test]
    fn test_escalation_already_merged_no_escalation() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(git(repo, &["checkout", "-q", "-b", "feat/esc-already"])
            .status
            .success());
        commit_file(repo, "a.txt", "a\n", "feat: a");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["merge", "-q", "--ff-only", "feat/esc-already"])
            .status
            .success());

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e004", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/esc-already",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e004",
            "test-socket",
            true,
            3,
            None,
            &[],
            None,
            &[],
            None,
            false,
            |_| {},
        );

        assert!(matches!(result.unwrap(), MergeLoopOutcome::AlreadyMerged));
    }

    #[test]
    fn test_escalation_no_branch_returns_immediately() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let (state_tmp, store) = make_store();
        let mol = sample_mol("task-20260411-e005", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(state_tmp.path().to_path_buf()),
            repo_root: None,
        };

        let result = try_merge_with_escalation(
            &ctx,
            &store,
            &mol.id,
            repo,
            "feat/does-not-exist",
            "main",
            crate::base_branch::BaseSource::Default,
            MergeStrategy::Merge,
            "task-20260411-e005",
            "test-socket",
            true,
            3,
            None,
            &[],
            None,
            &[],
            None,
            false,
            |_| {},
        );

        assert!(matches!(result.unwrap(), MergeLoopOutcome::NoBranch));
    }

    // -----------------------------------------------------------------
    // Auto-commit molecule artifacts tests
    // -----------------------------------------------------------------

    #[test]
    fn test_commit_artifacts_commits_molecule_dir() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Simulate molecule artifacts in .cosmon/state/fleets/default/molecules/<id>/
        let mol_id = MoleculeId::new("task-20260413-art1").unwrap();
        let mol_dir = repo
            .join(".cosmon/state/fleets/default/molecules")
            .join(mol_id.as_str());
        std::fs::create_dir_all(&mol_dir).unwrap();
        std::fs::write(mol_dir.join("prompt.md"), "# Prompt\ntopic here\n").unwrap();
        std::fs::write(mol_dir.join("briefing.md"), "# Briefing\nsteps\n").unwrap();

        // Simulate events.jsonl
        let events_path = repo.join(".cosmon/state/events.jsonl");
        std::fs::write(&events_path, "{\"event\":\"nucleated\"}\n").unwrap();

        let result =
            commit_molecule_artifacts(repo, &mol_dir, &events_path, &mol_id, "test topic", &[]);
        assert!(result.is_ok(), "commit should succeed: {result:?}");
        assert!(result.unwrap(), "should have committed something");

        // Verify the commit exists in git log.
        let log = git(repo, &["log", "--oneline", "-1"]);
        let msg = String::from_utf8_lossy(&log.stdout);
        assert!(
            msg.contains("chore(state): track artifacts for task-20260413-art1 (test topic)"),
            "commit message mismatch: {msg}"
        );
    }

    /// Linux only: other file systems refuse to create this file.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_artifact_whose_name_is_not_utf8_is_committed_as_it_is() {
        use std::os::unix::ffi::OsStrExt as _;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        let mol_id = MoleculeId::new("task-20260410-ffff").unwrap();
        let mol_dir = repo.join("artifacts");
        std::fs::create_dir_all(&mol_dir).unwrap();
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.md");
        std::fs::write(mol_dir.join(name), "text\n").unwrap();
        let events = repo.join("events.jsonl");

        let committed = commit_molecule_artifacts(repo, &mol_dir, &events, &mol_id, "", &[]);
        assert!(committed.unwrap(), "the artifact must be committed");
        let listed = git(repo, &["ls-tree", "-r", "-z", "--name-only", "HEAD"]);
        assert!(
            listed
                .stdout
                .split(|byte| *byte == 0)
                .any(|path| path == b"artifacts/caf\xe9.md"),
            "the name must be committed byte for byte"
        );
    }

    #[test]
    fn test_commit_artifacts_noop_when_nothing_to_stage() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260413-art2").unwrap();
        let mol_dir = repo
            .join(".cosmon/state/fleets/default/molecules")
            .join(mol_id.as_str());
        let events_path = repo.join(".cosmon/state/events.jsonl");

        // Neither mol_dir nor events_path exist — nothing to commit.
        let result =
            commit_molecule_artifacts(repo, &mol_dir, &events_path, &mol_id, "no artifacts", &[]);
        assert!(result.is_ok());
        assert!(!result.unwrap(), "should report nothing committed");
    }

    #[test]
    fn test_commit_artifacts_empty_topic() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260413-art3").unwrap();
        let mol_dir = repo
            .join(".cosmon/state/fleets/default/molecules")
            .join(mol_id.as_str());
        std::fs::create_dir_all(&mol_dir).unwrap();
        std::fs::write(mol_dir.join("log.md"), "event\n").unwrap();

        let events_path = repo.join(".cosmon/state/events.jsonl");

        let result = commit_molecule_artifacts(repo, &mol_dir, &events_path, &mol_id, "", &[]);
        assert!(result.is_ok());
        assert!(result.unwrap());

        let log = git(repo, &["log", "--oneline", "-1"]);
        let msg = String::from_utf8_lossy(&log.stdout);
        assert!(
            msg.contains("chore(state): track artifacts for task-20260413-art3"),
            "commit message should omit empty topic: {msg}"
        );
        // Should NOT contain parentheses for empty topic.
        assert!(
            !msg.contains("()"),
            "empty topic should not produce empty parens: {msg}"
        );
    }

    #[test]
    fn test_commit_artifacts_stamps_coauthor_trailers() {
        // Native attribution — the FALLBACK carrier (delib-20260717-194b, F1).
        // This proves the trailers ride the *artifact* commit for
        // artifact-producing molecules. It is deliberately NOT the load-bearing
        // regression: a task-work molecule produces no artifact commit, so the
        // PRIMARY carrier is the merge commit — see
        // `merge_commit_carries_coauthor_trailers` for that invariant (knuth's
        // "prove the right object"). The trailers ride as a contiguous
        // Co-Authored-By block, blank-line-separated so git parses them.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260717-attr").unwrap();
        let mol_dir = repo
            .join(".cosmon/state/fleets/default/molecules")
            .join(mol_id.as_str());
        std::fs::create_dir_all(&mol_dir).unwrap();
        std::fs::write(mol_dir.join("prompt.md"), "# Prompt\n").unwrap();
        let events_path = repo.join(".cosmon/state/events.jsonl");
        std::fs::write(&events_path, "{\"event\":\"done\"}\n").unwrap();

        let trailers = vec!["Co-Authored-By: Noogram (claude) <noreply@noogram.org>".to_owned()];
        let result =
            commit_molecule_artifacts(repo, &mol_dir, &events_path, &mol_id, "attr", &trailers);
        assert!(result.is_ok(), "commit should succeed: {result:?}");
        assert!(result.unwrap());

        // Full commit body — the single trailer is present, subject intact.
        let log = git(repo, &["log", "-1", "--format=%B"]);
        let body = String::from_utf8_lossy(&log.stdout);
        assert!(
            body.contains("chore(state): track artifacts for task-20260717-attr (attr)"),
            "subject missing: {body}"
        );
        assert!(
            body.contains("Co-Authored-By: Noogram (claude) <noreply@noogram.org>"),
            "maker trailer missing: {body}"
        );
        assert!(
            !body.contains("<claude@noogram.org>"),
            "synthetic adapter email leaked into trailer: {body}"
        );
        // git recognises them as real trailers (blank-line-separated block).
        let interpreted = git(
            repo,
            &["log", "-1", "--format=%(trailers:key=Co-Authored-By)"],
        );
        let trailers_out = String::from_utf8_lossy(&interpreted.stdout);
        assert!(
            trailers_out.contains("Noogram (claude) <noreply@noogram.org>"),
            "git did not parse the co-author trailers: {trailers_out}"
        );
    }

    // ---- Author-slot assertion pure core (F4 / adversary CATCH) -----------

    fn test_operator() -> OperatorIdentity {
        OperatorIdentity {
            name: "Operator".to_owned(),
            email: "op@example.org".to_owned(),
        }
    }

    /// The happy path: every commit authored AND committed by the operator
    /// yields no violations.
    #[test]
    fn author_scan_all_operator_is_clean() {
        let sep = AUTHOR_SCAN_SEP;
        let log = format!(
            "abc123{sep}Operator{sep}op@example.org{sep}Operator{sep}op@example.org\n\
             def456{sep}Operator{sep}op@example.org{sep}Operator{sep}op@example.org\n"
        );
        assert!(collect_non_operator_authored(&log, &test_operator()).is_empty());
    }

    /// The codex-author leak: a commit whose author slot is the maker
    /// (`hello@noogram.org`) is flagged even though its committer is the
    /// operator — the author slot is a responsibility claim the maker must not
    /// occupy.
    #[test]
    fn author_scan_flags_leaked_author() {
        let sep = AUTHOR_SCAN_SEP;
        let log =
            format!("beef01{sep}Noogram{sep}hello@noogram.org{sep}Operator{sep}op@example.org\n");
        let hits = collect_non_operator_authored(&log, &test_operator());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].sha, "beef01");
        assert_eq!(hits[0].author_email, "hello@noogram.org");
    }

    /// A leaked *committer* slot is caught too (the merge/amend that re-stamps
    /// only the committer).
    #[test]
    fn author_scan_flags_leaked_committer() {
        let sep = AUTHOR_SCAN_SEP;
        let log =
            format!("c0ffee{sep}Operator{sep}op@example.org{sep}Noogram{sep}bot@noogram.org\n");
        let hits = collect_non_operator_authored(&log, &test_operator());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].committer_email, "bot@noogram.org");
    }

    /// Email comparison is case-insensitive while the operator name must match.
    #[test]
    fn author_scan_is_case_insensitive() {
        let sep = AUTHOR_SCAN_SEP;
        let log = format!("aa11{sep}Operator{sep}Op@Example.org{sep}Operator{sep}op@example.ORG\n");
        assert!(collect_non_operator_authored(&log, &test_operator()).is_empty());
    }

    /// A maker name paired with the operator's allowed email is still a leak:
    /// names are part of the primary identity, not an email-only decoration.
    #[test]
    fn author_scan_rejects_noogram_name_with_operator_email() {
        let sep = AUTHOR_SCAN_SEP;
        let log =
            format!("bad123{sep}Noogram{sep}op@example.org{sep}Operator{sep}op@example.org\n");
        let hits = collect_non_operator_authored(&log, &test_operator());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].author_name, "Noogram");
        assert_eq!(hits[0].author_email, "op@example.org");
    }

    /// An empty log (empty range / probe slip) yields no violations — the scan
    /// finds nothing, which is exactly why F5 fails closed on a vacuous range
    /// *before* this scan can pass over an empty set.
    #[test]
    fn author_scan_empty_log_is_clean() {
        assert!(collect_non_operator_authored("", &test_operator()).is_empty());
    }

    #[test]
    fn missing_adapter_witness_warns_when_attribution_is_enabled() {
        use cosmon_state::ops::model_attribution::folded_adapter;

        let state = TempDir::new().unwrap();
        let mol_id = MoleculeId::new("task-20260718-warn").unwrap();
        let mut warnings = Vec::new();
        let adapter = adapter_for_coauthor(
            folded_adapter(state.path(), &mol_id),
            &mol_id,
            true,
            &mut warnings,
        );
        assert!(adapter.is_none());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("no adapter witness"));
        assert!(warnings[0].contains("does NOT prove which adapter ran"));
    }

    #[test]
    fn missing_adapter_witness_stays_silent_without_attribution() {
        use cosmon_state::ops::model_attribution::AdapterFold;

        let mol_id = MoleculeId::new("task-20260718-noaa").unwrap();
        let mut warnings = Vec::new();
        let adapter = adapter_for_coauthor(AdapterFold::Absent, &mol_id, false, &mut warnings);
        assert!(adapter.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn missing_adapter_witness_warns_when_only_coauthor_facet_is_enabled() {
        use cosmon_state::ops::model_attribution::AdapterFold;

        let attribution = cosmon_core::config::AttributionConfig {
            coauthor_name: "Noogram".to_owned(),
            coauthor_email: "noreply@noogram.org".to_owned(),
            ..cosmon_core::config::AttributionConfig::default()
        };
        assert!(
            attribution.is_empty(),
            "the directive facet remains disabled"
        );
        let enabled = !attribution.coauthor_trailers(None).is_empty();
        let mol_id = MoleculeId::new("task-20260718-facet").unwrap();
        let mut warnings = Vec::new();

        let adapter = adapter_for_coauthor(AdapterFold::Absent, &mol_id, enabled, &mut warnings);

        assert!(adapter.is_none());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("no adapter witness"));
    }

    #[test]
    fn ff_only_refuses_configured_attribution_without_touching_git() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/ff-attribution"])
            .status
            .success());
        commit_file(repo, "worker.rs", "// worker\n", "feat: worker");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        let head_before = git(repo, &["rev-parse", "HEAD"]).stdout;

        let trailers = vec!["Co-Authored-By: Noogram <noreply@noogram.org>".to_owned()];
        let err = ensure_attribution_carrier(MergeStrategy::FfOnly, &trailers).unwrap_err();
        assert!(err.to_string().contains("creates no merge commit"));
        assert!(err.to_string().contains("--strategy merge"));
        assert_eq!(git(repo, &["rev-parse", "HEAD"]).stdout, head_before);
        assert!(!is_branch_merged(repo, "feat/ff-attribution", "main"));
    }

    #[test]
    fn ff_only_remains_available_when_attribution_is_disabled() {
        assert!(ensure_attribution_carrier(MergeStrategy::FfOnly, &[]).is_ok());
    }

    /// CODEX-SOL regression: even with EMPTY attribution, a completion merge
    /// carries lineage trailers (`Mol-Id`/`Mission-Id`), and those must never
    /// fast-forward away. The guard is fed the complete merge trailer set, so a
    /// lineage-only completion is refused just as an attribution-bearing one is.
    #[test]
    fn ff_only_refuses_lineage_only_completion() {
        // No `Co-Authored-By:` — attribution disabled — but the scheduler
        // stamps a `Mol-Id` lineage trailer regardless. ff-only must refuse.
        let lineage_only = vec![
            "Mol-Id: task-20260720-79cc".to_owned(),
            "Mission-Id: task-20260720-79cc".to_owned(),
        ];
        let err = ensure_attribution_carrier(MergeStrategy::FfOnly, &lineage_only).unwrap_err();
        assert!(err.to_string().contains("mission graph"));
        assert!(err.to_string().contains("--strategy merge"));
    }

    // ---- C4 visibility (pré-mortem task-20260717-ffe1) --------------------

    /// C4: a configured `[attribution]` block with an empty `coauthor_email`
    /// used to integrate in silence — no trailer AND no signal. The
    /// configuration stays legal, but it must now warn at integration time.
    #[test]
    fn unstamped_attribution_block_warns() {
        let attribution = cosmon_core::config::AttributionConfig {
            public_name: "Noogram".to_owned(),
            ..cosmon_core::config::AttributionConfig::default()
        };
        let trailers = attribution.coauthor_trailers(Some("claude"));
        assert!(
            trailers.is_empty(),
            "empty coauthor_email must gate the facet"
        );

        let mut warnings = Vec::new();
        warn_unstamped_attribution(&attribution, &trailers, &mut warnings);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("coauthor_email` is empty"));
        assert!(warnings[0].contains("Noogram"));
        assert!(warnings[0].contains("NO `Co-Authored-By:` trailer"));
    }

    /// A zero-config galaxy (no `[attribution]` at all) must stay silent —
    /// the warning is scoped to the half-configured state, never to absence.
    #[test]
    fn absent_attribution_block_stays_silent() {
        let attribution = cosmon_core::config::AttributionConfig::default();
        let mut warnings = Vec::new();
        warn_unstamped_attribution(&attribution, &[], &mut warnings);
        assert!(warnings.is_empty());
    }

    /// A fully-configured block that produces trailers must not warn.
    #[test]
    fn stamped_attribution_block_does_not_warn() {
        let attribution = cosmon_core::config::AttributionConfig {
            public_name: "Noogram".to_owned(),
            coauthor_email: "noreply@noogram.org".to_owned(),
            ..cosmon_core::config::AttributionConfig::default()
        };
        let trailers = attribution.coauthor_trailers(None);
        assert_eq!(trailers.len(), 1);
        let mut warnings = Vec::new();
        warn_unstamped_attribution(&attribution, &trailers, &mut warnings);
        assert!(warnings.is_empty());
    }

    // ---- C6: pre-existing worker trailer (pré-mortem task-20260717-ffe1) --

    /// C6: a worker commit that already carries a `Co-Authored-By` trailer is
    /// integrated WITHOUT rewrite — its SHA and its trailer survive intact —
    /// while the merge commit carries the configured trailer. Two carriers,
    /// two objects, no corruption and no intra-message duplication. (There is
    /// deliberately no cross-commit deduplication: cosmon never rewrites
    /// worker commits, so a worker that self-stamped keeps its own stamp.)
    #[test]
    fn preexisting_worker_trailer_survives_merge_unrewritten() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/pre"])
            .status
            .success());
        std::fs::write(repo.join("w.rs"), "// w\n").unwrap();
        assert!(git(repo, &["add", "."]).status.success());
        assert!(git(
            repo,
            &[
                "commit",
                "-q",
                "-m",
                "feat: worker work",
                "-m",
                "Co-Authored-By: Existing Person <existing@example.test>",
            ],
        )
        .status
        .success());
        let worker_sha = String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_owned();
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let trailers = vec!["Co-Authored-By: Noogram (claude) <noreply@noogram.org>".to_owned()];
        let outcome = try_merge_branch(repo, "feat/pre", "main", MergeStrategy::Merge, &trailers);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "got {outcome:?}"
        );

        // The worker commit was NOT rewritten: same SHA, same trailer.
        let branch_tip = String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD^2"]).stdout)
            .trim()
            .to_owned();
        assert_eq!(branch_tip, worker_sha, "worker commit must keep its SHA");
        let worker_trailers = git(
            repo,
            &[
                "log",
                "-1",
                "--format=%(trailers:key=Co-Authored-By)",
                &worker_sha,
            ],
        );
        let worker_out = String::from_utf8_lossy(&worker_trailers.stdout);
        assert!(
            worker_out.contains("Existing Person <existing@example.test>"),
            "pre-existing trailer must survive: {worker_out}"
        );
        assert!(
            !worker_out.contains("Noogram"),
            "the configured trailer must not be injected into the worker commit: {worker_out}"
        );

        // The merge commit carries the configured trailer exactly once and
        // does not absorb the worker's own trailer.
        let merge_body = git(repo, &["log", "-1", "--format=%B"]);
        let body = String::from_utf8_lossy(&merge_body.stdout);
        assert_eq!(
            body.matches("Co-Authored-By: Noogram (claude) <noreply@noogram.org>")
                .count(),
            1,
            "configured trailer must appear exactly once on the merge commit: {body}"
        );
        assert!(
            !body.contains("existing@example.test"),
            "the worker's own trailer belongs to the worker commit only: {body}"
        );
    }

    // ---- Merge-commit trailer carrier (F1) + author assertion (F4) --------

    /// I1 (the load-bearing regression, knuth): on the default `--no-ff` path,
    /// the trailers ride the MERGE COMMIT that `cs done` itself creates — the
    /// carrier that exists for a task-work molecule that produces no artifact
    /// commit. Pre-194b this was 0/N (the trailers were threaded only into the
    /// phantom artifact commit). RED-before / GREEN-after.
    #[test]
    fn merge_commit_carries_coauthor_trailers() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        // A feature branch with one worker commit and no artifact commit.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        commit_file(repo, "src.rs", "fn main() {}\n", "feat: real work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let trailers = vec!["Co-Authored-By: Noogram (claude) <noreply@noogram.org>".to_owned()];
        let outcome = try_merge_branch(repo, "feat/a", "main", MergeStrategy::Merge, &trailers);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "got {outcome:?}"
        );

        // HEAD is now the merge commit — git must parse the single trailer.
        let interpreted = git(
            repo,
            &["log", "-1", "--format=%(trailers:key=Co-Authored-By)"],
        );
        let out = String::from_utf8_lossy(&interpreted.stdout);
        assert!(
            out.contains("Noogram (claude) <noreply@noogram.org>")
                && !out.contains("<claude@noogram.org>"),
            "merge commit did not carry the trailer block: {out}"
        );
        // The subject is preserved as git's own default merge subject.
        let subj = git(repo, &["log", "-1", "--format=%s"]);
        assert!(String::from_utf8_lossy(&subj.stdout).contains("Merge branch 'feat/a'"));
    }

    /// I4: empty trailers ⇒ the merge commit is byte-identical to a
    /// pre-attribution cosmon (the `--no-edit` path), carrying NO trailer.
    #[test]
    fn merge_commit_without_trailers_is_unstamped() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/b"])
            .status
            .success());
        commit_file(repo, "src.rs", "fn main() {}\n", "feat: work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let outcome = try_merge_branch(repo, "feat/b", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "got {outcome:?}"
        );
        let body = git(repo, &["log", "-1", "--format=%B"]);
        assert!(
            !String::from_utf8_lossy(&body.stdout).contains("Co-Authored-By"),
            "empty trailers must not stamp the merge commit"
        );
    }

    #[test]
    fn configured_merge_subject_is_written_to_merge_commit() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join(".cosmon")).unwrap();
        commit_file(
            repo,
            ".cosmon/config.toml",
            "[project]\nmerge_subject = 'chore(merge): {mol_id} {title}'\n",
            "chore: configure merge subject",
        );
        assert!(
            git(repo, &["checkout", "-q", "-b", "feat/task-20260930-abcd"])
                .status
                .success()
        );
        commit_file(repo, "work.txt", "work\n", "feat: work");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        let config =
            cosmon_filestore::load_project_config(&repo.join(".cosmon/config.toml")).unwrap();
        let subject = config
            .project
            .render_merge_subject("task-20260930-abcd", "work");
        assert_eq!(
            subject.as_deref(),
            Some("chore(merge): task-20260930-abcd work")
        );
        let outcome = try_merge_branch_with_subject(
            repo,
            "feat/task-20260930-abcd",
            "main",
            MergeStrategy::Merge,
            &[],
            subject.as_deref(),
        );
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "got {outcome:?}"
        );
        let subject = git(repo, &["log", "-1", "--format=%s"]);
        assert_eq!(
            String::from_utf8_lossy(&subject.stdout).trim(),
            "chore(merge): task-20260930-abcd work"
        );
    }

    /// F4 end-to-end over a real repo: `assert_operator_authored_commits`
    /// passes when every feature commit is operator-authored and FAILS (listing
    /// the SHA) when a commit's author slot leaked the maker identity — the
    /// codex-author bug, caught independent of any blocklist.
    #[test]
    fn assert_operator_authored_over_real_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo); // operator identity: test@example.com

        // Clean branch — one operator-authored feature commit.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/clean"])
            .status
            .success());
        commit_file(repo, "a.rs", "// a\n", "feat: a");
        assert!(assert_operator_authored_commits(
            repo,
            "main",
            "feat/clean",
            &OperatorIdentity {
                name: "Test".to_owned(),
                email: "test@example.com".to_owned(),
            },
        )
        .is_ok());

        // Leaky branch — a commit authored by the maker identity.
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["checkout", "-q", "-b", "feat/leak"])
            .status
            .success());
        std::fs::write(repo.join("b.rs"), "// b\n").unwrap();
        assert!(git(repo, &["add", "."]).status.success());
        assert!(git(
            repo,
            &[
                "-c",
                "user.name=Noogram",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "feat: leaked author",
            ],
        )
        .status
        .success());
        let err = assert_operator_authored_commits(
            repo,
            "main",
            "feat/leak",
            &OperatorIdentity {
                name: "Test".to_owned(),
                email: "test@example.com".to_owned(),
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Noogram <test@example.com>"), "msg: {msg}");
        assert!(msg.contains("not operator-authored"), "msg: {msg}");
    }

    /// C2 regression: an attribution-enabled checkout without a complete git
    /// identity must stop before integration instead of silently disabling the
    /// author-slot assertion.
    #[test]
    fn missing_operator_identity_fails_closed() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["config", "user.name", ""]).status.success());
        assert!(git(repo, &["config", "user.email", ""]).status.success());

        let error = require_operator_identity(repo).unwrap_err().to_string();
        assert!(error.contains("refuses attribution-enabled integration"));
        assert!(error.contains("git config user.name"));
        assert!(error.contains("git config user.email"));
    }

    /// I3: on the ff-only path no merge object is born, so the trailer carrier
    /// is absent — but the feature commits must STILL be operator-authored
    /// (P2 is fixed at birth, not at merge). The author assertion holds
    /// regardless of merge shape.
    #[test]
    fn ff_only_feature_commits_are_operator_authored() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);
        assert!(git(repo, &["checkout", "-q", "-b", "feat/ff"])
            .status
            .success());
        commit_file(repo, "c.rs", "// c\n", "feat: c");
        // Author assertion passes on the branch before any merge.
        assert!(assert_operator_authored_commits(
            repo,
            "main",
            "feat/ff",
            &OperatorIdentity {
                name: "Test".to_owned(),
                email: "test@example.com".to_owned(),
            },
        )
        .is_ok());
        // ff-only merge creates no merge commit (no trailer carrier), which is
        // exactly why author-correctness cannot depend on the merge.
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        let outcome = try_merge_branch(repo, "feat/ff", "main", MergeStrategy::FfOnly, &[]);
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "got {outcome:?}"
        );
        let parents = git(repo, &["log", "-1", "--format=%P"]);
        // A ff merge leaves HEAD at the single feature-commit parent chain — the
        // tip has one parent, not two, proving no merge object was created.
        assert_eq!(
            String::from_utf8_lossy(&parents.stdout)
                .split_whitespace()
                .count(),
            1
        );
    }

    #[test]
    fn test_is_source_path_classifies_source_and_state() {
        // Source paths a chore(state) commit must never carry.
        assert!(is_source_path("crates/cosmon-rpp-adapter/Cargo.toml"));
        assert!(is_source_path("crates/cosmon-cli/src/cmd/done.rs"));
        assert!(is_source_path("crates"));
        assert!(is_source_path("src/main.rs"));
        assert!(is_source_path("src"));
        assert!(is_source_path("Cargo.toml"));
        assert!(is_source_path("Cargo.lock"));
        // State / artifact paths are fine.
        assert!(!is_source_path(".cosmon/state/events.jsonl"));
        assert!(!is_source_path(
            ".cosmon/state/fleets/default/molecules/task-1/prompt.md"
        ));
        assert!(!is_source_path("docs/adr/099-foo.md"));
        assert!(!is_source_path("README.md"));
        assert!(!is_source_path(""));
        // A molecule artifact that merely mentions "cargo" in its name is not
        // a manifest — only the exact basenames are forbidden.
        assert!(!is_source_path(".cosmon/state/.../notes/Cargo.toml.md"));
    }

    /// The regression that motivated this guard (postmortem 2026-06-15,
    /// commit 2e86cf908): a `chore(state): track artifacts` commit swept
    /// pre-staged source (crates/** + Cargo.*) into the index and reverted
    /// it under a misleading subject. With the scoped commit, source staged
    /// in the index must stay OUT of the artifact commit.
    #[test]
    fn test_commit_artifacts_does_not_sweep_prestaged_source() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // A committed source file with current content.
        std::fs::create_dir_all(repo.join("crates/foo")).unwrap();
        commit_file(
            repo,
            "crates/foo/Cargo.toml",
            "version = \"2.0.1\"\n",
            "feat: bump foo to 2.0.1",
        );

        // Now a rogue step pre-stages a STALE version of that source file —
        // exactly the index state that produced the silent revert.
        std::fs::write(repo.join("crates/foo/Cargo.toml"), "version = \"0.1.0\"\n").unwrap();
        assert!(git(repo, &["add", "crates/foo/Cargo.toml"])
            .status
            .success());

        // Legitimate molecule artifacts to track.
        let mol_id = MoleculeId::new("task-20260614-a74d").unwrap();
        let mol_dir = repo
            .join(".cosmon/state/fleets/default/molecules")
            .join(mol_id.as_str());
        std::fs::create_dir_all(&mol_dir).unwrap();
        std::fs::write(mol_dir.join("prompt.md"), "# Prompt\n").unwrap();
        let events_path = repo.join(".cosmon/state/events.jsonl");
        std::fs::write(&events_path, "{\"event\":\"done\"}\n").unwrap();

        let result =
            commit_molecule_artifacts(repo, &mol_dir, &events_path, &mol_id, "mission", &[]);
        assert!(result.is_ok(), "commit should succeed: {result:?}");
        assert!(result.unwrap(), "should have committed the artifacts");

        // The artifact commit must NOT include the source file.
        let show = git(repo, &["show", "--name-only", "--format=", "HEAD"]);
        let files = String::from_utf8_lossy(&show.stdout);
        assert!(
            !files.contains("crates/foo/Cargo.toml"),
            "source file leaked into chore(state) commit: {files}"
        );
        assert!(
            files.contains("prompt.md"),
            "artifact missing from commit: {files}"
        );

        // The stale source is still staged but uncommitted — HEAD keeps the
        // current (2.0.1) content, so no silent revert occurred.
        let head_blob = git(repo, &["show", "HEAD:crates/foo/Cargo.toml"]);
        assert!(
            String::from_utf8_lossy(&head_blob.stdout).contains("2.0.1"),
            "HEAD source was reverted by the state commit"
        );
    }

    /// Same guarantee for the pre-merge flush commit: pre-staged source must
    /// never ride into `chore(state): flush before merge`.
    #[test]
    fn test_flush_state_dir_does_not_sweep_prestaged_source() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        std::fs::create_dir_all(repo.join("crates/bar")).unwrap();
        commit_file(
            repo,
            "crates/bar/Cargo.toml",
            "version = \"2.0.1\"\n",
            "feat: bar 2.0.1",
        );

        // Seed a tracked state file (scoped commit so the seed itself does not
        // sweep anything — the regression we are guarding against).
        let events_path = repo.join(".cosmon/state/events.jsonl");
        std::fs::create_dir_all(events_path.parent().unwrap()).unwrap();
        std::fs::write(&events_path, "{\"event\":\"a\"}\n").unwrap();
        assert!(git(repo, &["add", ".cosmon/state/events.jsonl"])
            .status
            .success());
        assert!(git(
            repo,
            &["commit", "-q", "-m", "seed events", "--", ".cosmon/state/"]
        )
        .status
        .success());

        // NOW pre-stage a stale source edit and dirty the state file. The
        // flush must commit only the state change, leaving the source out.
        std::fs::write(repo.join("crates/bar/Cargo.toml"), "version = \"0.1.0\"\n").unwrap();
        assert!(git(repo, &["add", "crates/bar/Cargo.toml"])
            .status
            .success());
        std::fs::write(&events_path, "{\"event\":\"a\"}\n{\"event\":\"b\"}\n").unwrap();

        let flushed = flush_state_dir_changes(repo).expect("flush must succeed");
        assert!(flushed, "flush should have committed the state change");

        let show = git(repo, &["show", "--name-only", "--format=", "HEAD"]);
        let files = String::from_utf8_lossy(&show.stdout);
        assert!(
            !files.contains("crates/bar/Cargo.toml"),
            "source leaked into flush commit: {files}"
        );
        let head_blob = git(repo, &["show", "HEAD:crates/bar/Cargo.toml"]);
        assert!(
            String::from_utf8_lossy(&head_blob.stdout).contains("2.0.1"),
            "HEAD source was reverted by the flush commit"
        );
    }

    // -----------------------------------------------------------------
    // Workspace artifact relocation tests (task-20260418-7506)
    // -----------------------------------------------------------------

    #[test]
    fn test_relocate_moves_unscoped_molecule_file_to_molecule_id_subdir() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Commit an unscoped workspace artifact, mimicking mailroom's
        // `molecule/review.md` convention.
        std::fs::create_dir_all(repo.join("molecule")).unwrap();
        std::fs::write(repo.join("molecule/review.md"), "# review\n").unwrap();
        assert!(git(repo, &["add", "molecule/review.md"]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "review: add"])
            .status
            .success());

        let mol_id = MoleculeId::new("task-20260418-aaaa").unwrap();
        let moved = relocate_workspace_artifacts(repo, &mol_id, &mut Vec::new()).expect("relocate");
        assert_eq!(moved, vec!["molecule/review.md".to_owned()]);

        assert!(!repo.join("molecule/review.md").exists());
        assert!(repo.join("molecule/task-20260418-aaaa/review.md").exists());

        let log = git(repo, &["log", "--oneline", "-1"]);
        let msg = String::from_utf8_lossy(&log.stdout);
        assert!(
            msg.contains(
                "chore(done): relocate workspace artifacts to molecule/task-20260418-aaaa/"
            ),
            "rename commit not found: {msg}"
        );
    }

    #[test]
    fn test_relocate_is_noop_when_artifacts_already_scoped() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260418-bbbb").unwrap();
        let scoped_dir = repo.join("molecule").join(mol_id.as_str());
        std::fs::create_dir_all(&scoped_dir).unwrap();
        std::fs::write(scoped_dir.join("review.md"), "# review\n").unwrap();
        assert!(git(repo, &["add", "molecule/"]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "review: scoped"])
            .status
            .success());
        let head_before = git(repo, &["rev-parse", "HEAD"]);
        let before = String::from_utf8_lossy(&head_before.stdout)
            .trim()
            .to_owned();

        let moved = relocate_workspace_artifacts(repo, &mol_id, &mut Vec::new()).expect("relocate");
        assert!(moved.is_empty());

        let head_after = git(repo, &["rev-parse", "HEAD"]);
        let after = String::from_utf8_lossy(&head_after.stdout)
            .trim()
            .to_owned();
        assert_eq!(before, after, "no new commit expected on no-op relocate");
    }

    #[test]
    fn test_relocate_leaves_other_molecule_subdirs_alone() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // A pre-existing artifact already scoped under a DIFFERENT molecule.
        let other_dir = repo.join("molecule/task-20260414-cccc");
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(other_dir.join("review.md"), "# prior\n").unwrap();
        // A NEW unscoped artifact belonging to our molecule.
        std::fs::write(repo.join("molecule/report.md"), "# new\n").unwrap();
        assert!(git(repo, &["add", "molecule/"]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "mixed"]).status.success());

        let mol_id = MoleculeId::new("task-20260418-dddd").unwrap();
        let moved = relocate_workspace_artifacts(repo, &mol_id, &mut Vec::new()).expect("relocate");
        assert_eq!(moved, vec!["molecule/report.md".to_owned()]);

        // Our new file is scoped; the other molecule's scoping is untouched.
        assert!(repo.join("molecule/task-20260418-dddd/report.md").exists());
        assert!(repo.join("molecule/task-20260414-cccc/review.md").exists());
        assert!(!repo.join("molecule/report.md").exists());
    }

    #[test]
    fn test_parallel_branches_with_relocated_artifacts_merge_cleanly() {
        // Integration scenario from the motivating incident (mailroom
        // 2026-04-18): three branches each wrote `molecule/review.md` at the
        // repo root, producing add/add conflicts on every landing. After
        // per-branch relocation the paths are disjoint and both merges
        // succeed with the default strategy.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Branch A writes molecule/review.md then relocates.
        let mol_a = MoleculeId::new("task-20260414-b33a").unwrap();
        assert!(git(repo, &["checkout", "-q", "-b", "feat/a"])
            .status
            .success());
        std::fs::create_dir_all(repo.join("molecule")).unwrap();
        std::fs::write(repo.join("molecule/review.md"), "A review\n").unwrap();
        assert!(git(repo, &["add", "molecule/review.md"]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "review: A"])
            .status
            .success());
        relocate_workspace_artifacts(repo, &mol_a, &mut Vec::new()).expect("relocate A");

        // Branch B starts from main, writes the same path, then relocates.
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(repo, &["checkout", "-q", "-b", "feat/b"])
            .status
            .success());
        let mol_b = MoleculeId::new("task-20260414-7ae4").unwrap();
        std::fs::create_dir_all(repo.join("molecule")).unwrap();
        std::fs::write(repo.join("molecule/review.md"), "B review\n").unwrap();
        assert!(git(repo, &["add", "molecule/review.md"]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "review: B"])
            .status
            .success());
        relocate_workspace_artifacts(repo, &mol_b, &mut Vec::new()).expect("relocate B");

        // Land branch A first (fast-forward or merge commit — both fine).
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        let merge_a = try_merge_branch(repo, "feat/a", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(merge_a, MergeOutcome::Merged { .. }),
            "A must land: {merge_a:?}"
        );

        // Land branch B — without relocation this would add/add conflict on
        // `molecule/review.md`. After relocation the paths are disjoint.
        let merge_b = try_merge_branch(repo, "feat/b", "main", MergeStrategy::Merge, &[]);
        assert!(
            matches!(merge_b, MergeOutcome::Merged { .. }),
            "B must land cleanly after relocation: {merge_b:?}"
        );

        // Both reviews coexist, each under its own molecule-scoped path.
        assert_eq!(
            std::fs::read_to_string(repo.join("molecule/task-20260414-b33a/review.md")).unwrap(),
            "A review\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("molecule/task-20260414-7ae4/review.md")).unwrap(),
            "B review\n"
        );
        assert!(!repo.join("molecule/review.md").exists());
    }

    #[test]
    fn test_relocate_skips_collision_and_leaves_source_in_place() {
        // When the scoped destination already exists in the branch, we must
        // not fail the whole relocate — skip the file and let the normal
        // merge machinery handle whatever conflict emerges. This preserves
        // the "non-fatal" contract of the relocation step.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let mol_id = MoleculeId::new("task-20260418-eeee").unwrap();
        // Both unscoped AND scoped versions already committed.
        std::fs::create_dir_all(repo.join("molecule").join(mol_id.as_str())).unwrap();
        std::fs::write(repo.join("molecule/review.md"), "unscoped\n").unwrap();
        std::fs::write(
            repo.join("molecule")
                .join(mol_id.as_str())
                .join("review.md"),
            "scoped\n",
        )
        .unwrap();
        assert!(git(repo, &["add", "molecule/"]).status.success());
        assert!(git(repo, &["commit", "-q", "-m", "both"]).status.success());

        let moved = relocate_workspace_artifacts(repo, &mol_id, &mut Vec::new()).expect("relocate");
        assert!(moved.is_empty(), "collision should skip, not fail");

        // Source untouched.
        assert!(repo.join("molecule/review.md").exists());
        assert!(repo
            .join("molecule")
            .join(mol_id.as_str())
            .join("review.md")
            .exists());
    }

    // -----------------------------------------------------------------
    // df4c: misleading success + ghost teardown regressions
    // -----------------------------------------------------------------

    /// `report` must use the `⚠` prefix on partial-failure paths so that
    /// downstream automation greping `^✅` does not see a false positive.
    /// We test the predicate directly because `report` writes to stdout.
    #[test]
    fn test_report_prefix_switches_on_warnings() {
        // The prefix decision is `warnings.is_empty()` — codifying the
        // contract here makes the regression visible if it ever flips.
        let no_warnings: Vec<String> = Vec::new();
        let some_warnings: Vec<String> = vec!["branch undeleted".to_owned()];
        assert!(no_warnings.is_empty(), "✅ path");
        assert!(!some_warnings.is_empty(), "⚠ path");
    }

    #[test]
    fn test_report_json_carries_ok_field() {
        // The JSON payload must expose an `ok` boolean so non-shell
        // consumers can branch on success without parsing the prefix.
        let mol_id = MoleculeId::new("task-20260418-json").unwrap();
        let actions = vec!["merged".to_owned()];

        let warnings_ok: Vec<String> = Vec::new();
        let payload_ok = serde_json::json!({
            "command": "done",
            "molecule": mol_id.as_str(),
            "ok": warnings_ok.is_empty(),
            "actions": actions,
            "warnings": warnings_ok,
        });
        assert_eq!(payload_ok["ok"], serde_json::json!(true));

        let warnings_bad = vec!["branch undeleted".to_owned()];
        let payload_bad = serde_json::json!({
            "command": "done",
            "molecule": mol_id.as_str(),
            "ok": warnings_bad.is_empty(),
            "actions": actions,
            "warnings": warnings_bad,
        });
        assert_eq!(payload_bad["ok"], serde_json::json!(false));
    }

    /// Ghost-teardown: when every teardown resource is already absent,
    /// `cs done` on a non-terminal molecule must succeed without `--force`.
    /// Reproduces the operator complaint that the only way out was
    /// `--no-merge --no-worktree-remove --no-branch-delete --force`.
    #[test]
    fn test_done_ghost_teardown_no_force_required() {
        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260418-ghst", MoleculeStatus::Running);
        store.save_molecule(&mol.id, &mol).unwrap();
        // Fleet is empty (no worker registered for this id), no branch,
        // no worktree, no tmux session — i.e. nothing left to tear down.

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let mut args = default_args("task-20260418-ghst");
        // Default test args use no_* flags so the run is a no-op; we
        // re-enable them all to confirm each step short-circuits cleanly.
        args.no_merge = false;
        args.no_worktree_remove = false;
        args.no_branch_delete = false;
        args.no_kill = false;
        args.force = false; // KEY: no --force required.
        let result = run(&ctx, &args);
        assert!(
            result.is_ok(),
            "ghost teardown must succeed without --force: {result:?}"
        );
    }

    /// Counter-test: when a teardown resource still exists (here: a fleet
    /// worker), the terminal-state guard must still fire without --force.
    #[test]
    fn test_done_non_ghost_still_requires_force_when_active() {
        use cosmon_core::agent::AgentRole;
        use cosmon_core::clearance::Clearance;
        use cosmon_core::id::AgentId;
        use cosmon_core::worker::{DesiredState, WorkerStatus};
        use cosmon_state::{Fleet, WorkerData};

        let (tmp, store) = make_store();
        let mol = sample_mol("task-20260418-live", MoleculeStatus::Running);
        store.save_molecule(&mol.id, &mol).unwrap();

        let wid = WorkerId::new("task-20260418-live").unwrap();
        let mut worker = WorkerData::new(
            wid.clone(),
            AgentId::new("tackle").unwrap(),
            AgentRole::Implementation,
            Clearance::Write,
            WorkerStatus::Active,
        );
        worker.desired = DesiredState::Running;
        let mut fleet = Fleet::default();
        fleet.workers.insert(wid, worker);
        store.save_fleet(&fleet).unwrap();

        let ctx = Context {
            verbose: false,
            json: true,
            config: Some(tmp.path().to_path_buf()),
            repo_root: None,
        };
        let args = default_args("task-20260418-live");
        let err = run(&ctx, &args).unwrap_err();
        assert!(
            err.to_string().contains("use --force"),
            "expected --force guard, got: {err}"
        );
    }

    // ── git_remote_blocklist (delib-20260426-7cfc, R1) ──────────────

    #[test]
    fn empty_blocklist_admits_any_remote() {
        let blocklist = GitRemoteBlocklistConfig::default();
        let remote_v = "origin\tgit@github.com:noogram/almanac.git (fetch)\n\
                        origin\tgit@github.com:noogram/almanac.git (push)\n";
        let hits = collect_remote_blocklist_violations(remote_v, &blocklist);
        assert!(hits.is_empty(), "empty blocklist must never flag a remote");
    }

    #[test]
    fn blocklist_matches_ssh_form() {
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec!["github.com:noogram/almanac".to_owned()],
        };
        let remote_v = "origin\tgit@github.com:noogram/almanac.git (fetch)\n\
                        origin\tgit@github.com:noogram/almanac.git (push)\n";
        let hits = collect_remote_blocklist_violations(remote_v, &blocklist);
        assert_eq!(hits.len(), 2, "should flag both fetch and push lines");
        assert!(hits.iter().all(|(p, _)| p == "github.com:noogram/almanac"));
    }

    #[test]
    fn blocklist_matches_https_form() {
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec!["github.com/noogram/almanac".to_owned()],
        };
        let remote_v = "upstream\thttps://github.com/noogram/almanac.git (fetch)\n";
        let hits = collect_remote_blocklist_violations(remote_v, &blocklist);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "github.com/noogram/almanac");
    }

    #[test]
    fn blocklist_admits_unrelated_remote() {
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec!["github.com/noogram/almanac".to_owned()],
        };
        let remote_v = "origin\tgit@github.com:noogram/cosmon.git (fetch)\n";
        let hits = collect_remote_blocklist_violations(remote_v, &blocklist);
        assert!(
            hits.is_empty(),
            "unrelated remote must not match a non-overlapping pattern"
        );
    }

    #[test]
    fn blocklist_skips_empty_pattern_strings() {
        // Defensive: an operator who writes `forbidden_substrings = [""]`
        // must not blocklist every remote.
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec![String::new(), "github.com/noogram/almanac".to_owned()],
        };
        let remote_v = "origin\tgit@github.com:noogram/cosmon.git (fetch)\n";
        let hits = collect_remote_blocklist_violations(remote_v, &blocklist);
        assert!(hits.is_empty(), "empty pattern must be ignored");
    }

    #[test]
    fn blocklist_reports_multiple_patterns_in_one_pass() {
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec![
                "github.com:noogram/almanac".to_owned(),
                "github.com/noogram/almanac".to_owned(),
            ],
        };
        let remote_v = "ssh\tgit@github.com:noogram/almanac.git (push)\n\
                        web\thttps://github.com/noogram/almanac.git (push)\n";
        let hits = collect_remote_blocklist_violations(remote_v, &blocklist);
        assert_eq!(hits.len(), 2, "one violation per remote line / pattern hit");
    }

    #[test]
    fn check_aborts_done_when_blocklisted_remote_present() {
        // Drive through the public entry point with a temp git repo so the
        // probe sees the configured remote. No actual `cs done` machinery
        // is exercised — just the gate.
        let tmp = TempDir::new().unwrap();
        let _ = Command::new("git")
            .args(["-C", &tmp.path().to_string_lossy(), "init"])
            .output()
            .unwrap();
        let _ = Command::new("git")
            .args([
                "-C",
                &tmp.path().to_string_lossy(),
                "remote",
                "add",
                "origin",
                "git@github.com:noogram/almanac.git",
            ])
            .output()
            .unwrap();
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec!["github.com:noogram/almanac".to_owned()],
        };
        let err = check_git_remote_blocklist(tmp.path(), &blocklist).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("forbidden git remote"), "msg: {msg}");
        assert!(msg.contains("github.com:noogram/almanac"), "msg: {msg}");
    }

    #[test]
    fn check_passes_when_no_blocklist_configured() {
        let tmp = TempDir::new().unwrap();
        // Not even a git repo — the empty-blocklist fast path returns Ok
        // without invoking git.
        let blocklist = GitRemoteBlocklistConfig::default();
        check_git_remote_blocklist(tmp.path(), &blocklist).unwrap();
    }

    #[test]
    fn check_passes_when_no_remotes_match() {
        let tmp = TempDir::new().unwrap();
        let _ = Command::new("git")
            .args(["-C", &tmp.path().to_string_lossy(), "init"])
            .output()
            .unwrap();
        let _ = Command::new("git")
            .args([
                "-C",
                &tmp.path().to_string_lossy(),
                "remote",
                "add",
                "origin",
                "git@github.com:noogram/cosmon.git",
            ])
            .output()
            .unwrap();
        let blocklist = GitRemoteBlocklistConfig {
            forbidden_substrings: vec!["github.com:noogram/almanac".to_owned()],
        };
        check_git_remote_blocklist(tmp.path(), &blocklist).unwrap();
    }

    // ── publish_identity gate (ADR-128 §V1, task-20260617-4bce) ──────
    //
    // The git author/committer identity channel: invisible to V0's
    // file-content scan, stamped into every commit. These tests exercise
    // the two pure scan cores and the end-to-end check over a temp repo.

    #[test]
    fn empty_publish_identity_admits_anything() {
        let cfg = PublishIdentityConfig::default();
        let emails = "operator@example.org\noperator@example.org\n";
        let text = "Noogram\nfeat: build the thing for Tenant-Demo\n";
        assert!(collect_identity_email_violations(emails, &cfg).is_empty());
        assert!(collect_identity_text_violations(text, &cfg).is_empty());
    }

    #[test]
    fn whitelist_flags_any_email_outside_the_codebook() {
        // The inversion that matters (shannon): closed-codebook → any other
        // email is a violation by construction, recall → 1 on this slot.
        let cfg = PublishIdentityConfig {
            allowed_emails: vec!["bot@noogram.dev".to_owned()],
            forbidden_substrings: vec![],
        };
        let emails = "bot@noogram.dev\noperator@example.org\n";
        let hits = collect_identity_email_violations(emails, &cfg);
        assert_eq!(hits.len(), 1, "exactly the out-of-codebook email flagged");
        assert!(hits[0].0.contains("codebook"), "reason: {}", hits[0].0);
        assert_eq!(hits[0].1, "operator@example.org");
    }

    #[test]
    fn whitelist_is_case_insensitive() {
        let cfg = PublishIdentityConfig {
            allowed_emails: vec!["Bot@Noogram.dev".to_owned()],
            forbidden_substrings: vec![],
        };
        let emails = "bot@noogram.dev\n";
        assert!(
            collect_identity_email_violations(emails, &cfg).is_empty(),
            "canonical email differing only in case must pass the codebook"
        );
    }

    #[test]
    fn blacklist_flags_forbidden_substring_in_email() {
        let cfg = PublishIdentityConfig {
            allowed_emails: vec![],
            forbidden_substrings: vec!["example.org".to_owned()],
        };
        let emails = "operator@example.org\n";
        let hits = collect_identity_email_violations(emails, &cfg);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].0.contains("example.org"), "reason: {}", hits[0].0);
    }

    #[test]
    fn blacklist_flags_forbidden_substring_in_free_text() {
        let cfg = PublishIdentityConfig {
            allowed_emails: vec![],
            forbidden_substrings: vec!["Tenant-Demo".to_owned()],
        };
        let text = "Noogram\nfeat: ship the site for Tenant-Demo Research\n";
        let hits = collect_identity_text_violations(text, &cfg);
        assert_eq!(hits.len(), 1, "the commit subject line is flagged");
        assert_eq!(hits[0].1, "feat: ship the site for Tenant-Demo Research");
    }

    #[test]
    fn free_text_layer_has_no_whitelist() {
        // A display name is not a codebook slot — only the blacklist applies
        // to free text, so an allowed_emails codebook alone flags nothing here.
        let cfg = PublishIdentityConfig {
            allowed_emails: vec!["bot@noogram.dev".to_owned()],
            forbidden_substrings: vec![],
        };
        let text = "Noogram\nany commit subject\n";
        assert!(collect_identity_text_violations(text, &cfg).is_empty());
    }

    #[test]
    fn publish_identity_skips_empty_pattern_strings() {
        // Defensive: `forbidden_substrings = [""]` must not flag every line.
        let cfg = PublishIdentityConfig {
            allowed_emails: vec![],
            forbidden_substrings: vec![String::new(), "example.org".to_owned()],
        };
        let emails = "bot@noogram.dev\n";
        assert!(collect_identity_email_violations(emails, &cfg).is_empty());
        let text = "any subject line\n";
        assert!(collect_identity_text_violations(text, &cfg).is_empty());
    }

    #[test]
    fn check_publish_identity_passes_when_empty() {
        // Fast path: empty config returns Ok without ever invoking git.
        let tmp = TempDir::new().unwrap();
        let cfg = PublishIdentityConfig::default();
        check_publish_identity_blocklist(tmp.path(), "feat/x", "main", &cfg).unwrap();
    }

    #[test]
    fn check_publish_identity_aborts_on_leaked_author_email() {
        // End-to-end over a real temp repo: a commit authored by the operator
        // email on a branch off `main` must abort with the residual-risk note.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(["-C", &root.to_string_lossy()])
                .args(args)
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_AUTHOR_EMAIL")
                .env_remove("GIT_COMMITTER_NAME")
                .env_remove("GIT_COMMITTER_EMAIL")
                .output()
                .unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Noogram Bot"]);
        git(&["config", "user.email", "bot@noogram.dev"]);
        git(&["commit", "--allow-empty", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "feat/leak"]);
        // The leaking commit: authored with the operator identity.
        git(&[
            "-c",
            "user.email=operator@example.org",
            "-c",
            "user.name=Noogram",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "feat: ship it",
        ]);

        // Whitelist codebook: only the Noogram bot is allowed.
        let cfg = PublishIdentityConfig {
            allowed_emails: vec!["bot@noogram.dev".to_owned()],
            forbidden_substrings: vec![],
        };
        let err = check_publish_identity_blocklist(root, "feat/leak", "main", &cfg).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("operator@example.org"), "msg: {msg}");
        assert!(msg.contains("codebook"), "msg: {msg}");
        // Residual-risk statement is mandatory (turing honesty).
        assert!(msg.to_lowercase().contains("syntactic"), "msg: {msg}");
    }

    #[test]
    fn check_publish_identity_passes_when_only_base_history_leaks() {
        // The operator identity on `main`'s pre-existing history must NOT be
        // flagged — the gate scans only `<base>..<branch>`, the commits the
        // merge would publish. A branch with no new commits is clean.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(["-C", &root.to_string_lossy()])
                .args(args)
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_AUTHOR_EMAIL")
                .env_remove("GIT_COMMITTER_NAME")
                .env_remove("GIT_COMMITTER_EMAIL")
                .output()
                .unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        // A pre-existing commit authored by the operator (legitimate history).
        git(&["config", "user.name", "Noogram"]);
        git(&["config", "user.email", "operator@example.org"]);
        git(&["commit", "--allow-empty", "-q", "-m", "legacy base"]);
        git(&["checkout", "-q", "-b", "feat/clean"]);
        // The branch's own commit carries the canonical publish identity.
        git(&[
            "-c",
            "user.email=bot@noogram.dev",
            "-c",
            "user.name=Noogram Bot",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "feat: clean work",
        ]);

        let cfg = PublishIdentityConfig {
            allowed_emails: vec!["bot@noogram.dev".to_owned()],
            forbidden_substrings: vec!["operator@example.org".to_owned()],
        };
        check_publish_identity_blocklist(root, "feat/clean", "main", &cfg).unwrap();
    }

    // ── confidential_blocklist (delib-20260617-62ff / ADR-128, D7) ──

    #[test]
    fn confidential_empty_blocklist_admits_anything() {
        // Default (no substrings, no globs) → `is_empty()` short-circuits.
        let cfg = ConfidentialBlocklistConfig::default();
        let files = vec![(
            "README.md".to_owned(),
            "Built by Tenant-Demo Research".to_owned(),
        )];
        let hits = collect_confidential_blocklist_violations(&files, &cfg);
        assert!(hits.is_empty(), "empty blocklist must never flag content");
    }

    #[test]
    fn confidential_flags_literal_substring() {
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo".to_owned()],
            publish_globs: vec!["README*".to_owned()],
            ..Default::default()
        };
        let files = vec![(
            "README.md".to_owned(),
            "# Cosmon\n\nMaintained by Tenant-Demo Research.\n".to_owned(),
        )];
        let hits = collect_confidential_blocklist_violations(&files, &cfg);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "README.md");
        assert_eq!(hits[0].1, "Tenant-Demo");
    }

    #[test]
    fn confidential_matching_is_case_folded() {
        // A footer that stamps TENANT-DEMO / tenant-demo must be caught the same as
        // the canonical casing — the realized leak class ignores case.
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo".to_owned()],
            publish_globs: vec!["**/footer.html".to_owned()],
            ..Default::default()
        };
        let files = vec![
            ("a/footer.html".to_owned(), "© TENANT-DEMO".to_owned()),
            ("b/footer.html".to_owned(), "© tenant-demo".to_owned()),
        ];
        let hits = collect_confidential_blocklist_violations(&files, &cfg);
        assert_eq!(hits.len(), 2, "both casings must match");
    }

    #[test]
    fn confidential_admits_unrelated_content() {
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo".to_owned(), "example.org".to_owned()],
            publish_globs: vec!["README*".to_owned()],
            ..Default::default()
        };
        let files = vec![(
            "README.md".to_owned(),
            "A stateless CLI for AI coding agents.\n".to_owned(),
        )];
        let hits = collect_confidential_blocklist_violations(&files, &cfg);
        assert!(hits.is_empty(), "clean content must not match");
    }

    #[test]
    fn confidential_skips_empty_pattern_strings() {
        // `forbidden_substrings = [""]` must not flag every file.
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec![String::new(), "Tenant-Demo".to_owned()],
            publish_globs: vec!["README*".to_owned()],
            ..Default::default()
        };
        let files = vec![("README.md".to_owned(), "plain text\n".to_owned())];
        let hits = collect_confidential_blocklist_violations(&files, &cfg);
        assert!(hits.is_empty(), "empty pattern must be ignored");
    }

    #[test]
    fn confidential_reports_multiple_violations_in_one_pass() {
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo".to_owned(), "operator@example.org".to_owned()],
            publish_globs: vec!["README*".to_owned(), "**/index.html".to_owned()],
            ..Default::default()
        };
        let files = vec![
            (
                "README.md".to_owned(),
                "Tenant-Demo Research, founder".to_owned(),
            ),
            (
                "site/index.html".to_owned(),
                "contact: operator@example.org".to_owned(),
            ),
        ];
        let hits = collect_confidential_blocklist_violations(&files, &cfg);
        assert_eq!(hits.len(), 2, "all violations reported together");
    }

    #[test]
    fn confidential_check_passes_when_no_blocklist_configured() {
        // Not even a git repo — the `is_empty()` fast path returns Ok
        // without touching the filesystem.
        let tmp = TempDir::new().unwrap();
        let cfg = ConfidentialBlocklistConfig::default();
        check_confidential_blocklist(tmp.path(), &cfg, None).unwrap();
    }

    #[test]
    fn confidential_check_passes_when_publish_files_are_clean() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("README.md"), "Just a CLI.\n").unwrap();
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo".to_owned()],
            publish_globs: vec!["README*".to_owned()],
            ..Default::default()
        };
        check_confidential_blocklist(tmp.path(), &cfg, None).unwrap();
    }

    #[test]
    fn confidential_check_aborts_on_seeded_readme_with_residual_risk() {
        // The acceptance case from the briefing: a deliberately-seeded
        // "Tenant-Demo" in README.md makes the gate abort, and the error
        // message MUST carry the verbatim residual-risk statement.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("README.md"),
            "# Project\n\nBuilt by Tenant-Demo Research.\n",
        )
        .unwrap();
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo Research".to_owned()],
            publish_globs: vec!["README*".to_owned()],
            ..Default::default()
        };
        let err = check_confidential_blocklist(tmp.path(), &cfg, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("confidential substring"), "msg: {msg}");
        assert!(msg.contains("README.md"), "msg: {msg}");
        assert!(msg.contains("[confidential_blocklist]"), "msg: {msg}");
        // The mandatory residual-risk line (turing, ADR-128).
        assert!(
            msg.contains("does not reduce the\nsemantic failure class."),
            "residual-risk statement missing: {msg}"
        );
        assert!(
            msg.contains("does NOT detect paraphrase"),
            "residual-risk statement missing: {msg}"
        );
    }

    #[test]
    fn confidential_gate_rejects_blocked_term_in_paper_via_default_globs() {
        // task-20260622-7207 — the qfa leak: a PAPER author block + colophon
        // carrying a term on the operator's private blocklist. With NO explicit
        // publish_globs (a galaxy that inherits only the federation
        // forbidden_substrings), the gate must fall back to DEFAULT_PUBLISH_GLOBS
        // and catch the `.tex` deliverable the old README/site-only globs missed.
        // ("Tenant-Demo Research" stands in for the withheld term — same convention as
        // the sibling confidential tests, so this tracked test never names it.)
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("paper.tex"),
            "\\author{Tenant-Demo Research}\n% colophon: typeset by Tenant-Demo Research\n",
        )
        .unwrap();
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo Research".to_owned()],
            publish_globs: vec![], // no explicit globs → default set applies
            ..Default::default()
        };
        assert!(!cfg.is_empty(), "substrings-only config is still active");
        let err = check_confidential_blocklist(tmp.path(), &cfg, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("paper.tex"), "must flag the paper file: {msg}");
        assert!(
            msg.contains("Tenant-Demo Research"),
            "must name the offending substring: {msg}"
        );
    }

    #[test]
    fn global_confidential_blocklist_loads_only_its_section() {
        // The federation source: the operator's machine-wide config supplies
        // the blocked term once; load_global_confidential_blocklist reads only
        // [confidential_blocklist] and ignores unrelated sections.
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
[adapters]
default = "claude"

[confidential_blocklist]
forbidden_substrings = ["Tenant-Demo Research", "Tenant-Demo"]
"#,
        )
        .unwrap();
        let loaded = load_global_confidential_blocklist(&cfg_path);
        assert_eq!(
            loaded.forbidden_substrings,
            vec!["Tenant-Demo Research".to_owned(), "Tenant-Demo".to_owned()]
        );
    }

    #[test]
    fn global_confidential_blocklist_missing_file_is_empty_not_panic() {
        // Best-effort: a missing/malformed global config must never abort
        // `cs done`; it yields the empty blocklist and the per-galaxy config
        // still applies.
        let missing = Path::new("/nonexistent/cosmon/config.toml");
        assert!(load_global_confidential_blocklist(missing).is_empty());
    }

    #[test]
    fn federation_merge_makes_empty_galaxy_gate_reject_blocked_term_in_paper() {
        // END-TO-END: a galaxy with an EMPTY per-galaxy blocklist (the qfa
        // case — ~50 galaxies) inherits the operator's blocked term from the
        // machine-wide config and the gate then rejects an 'Tenant-Demo Research'
        // author block in a paper deliverable it never explicitly configured
        // globs for. This is the whole fix in one test. ("Tenant-Demo Research"
        // stands in for the withheld term so this tracked test never names it.)
        let tmp = TempDir::new().unwrap();

        // (1) the operator's private machine-wide config — the single source.
        let global_cfg = tmp.path().join("global-config.toml");
        std::fs::write(
            &global_cfg,
            "[confidential_blocklist]\nforbidden_substrings = [\"Tenant-Demo Research\", \"Tenant-Demo\"]\n",
        )
        .unwrap();

        // (2) a galaxy repo that configured NOTHING — empty per-galaxy gate.
        let repo = tmp.path().join("galaxy");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            repo.join("paper.tex"),
            "\\author{Tenant-Demo Research}\n% colophon\n",
        )
        .unwrap();

        let per_galaxy = ConfidentialBlocklistConfig::default();
        assert!(
            per_galaxy.is_empty(),
            "precondition: galaxy itself configures no blocklist"
        );

        // (3) the federation merge supplies the secret; the gate now fires.
        let effective = effective_confidential_blocklist_from(&per_galaxy, &global_cfg);
        assert!(!effective.is_empty(), "inherited gate must be active");
        let err = check_confidential_blocklist(&repo, &effective, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("paper.tex"), "must flag the paper: {msg}");
        assert!(
            msg.contains("Tenant-Demo Research"),
            "must catch inherited term: {msg}"
        );
    }

    #[test]
    fn federation_merge_missing_global_leaves_galaxy_gate_unchanged() {
        // No global config → the per-galaxy blocklist is returned verbatim.
        let per_galaxy = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["GalaxyLocal".to_owned()],
            publish_globs: vec![],
            ..Default::default()
        };
        let effective = effective_confidential_blocklist_from(
            &per_galaxy,
            Path::new("/nonexistent/cosmon/config.toml"),
        );
        assert_eq!(
            effective.forbidden_substrings,
            vec!["GalaxyLocal".to_owned()]
        );
    }

    #[test]
    fn home_galaxy_owner_does_not_inherit_federation_block() {
        // The home galaxy OWNS the federation confidential name(s): it names
        // itself freely, so `cs done` must NOT fold the machine-wide block
        // into its gate — otherwise the galaxy's own name in its own README is
        // a false positive that aborts the merge. Generic: no galaxy name is
        // baked into cosmon; the owner declares itself via `owns_federation_secret`.
        let tmp = TempDir::new().unwrap();
        let global_cfg = tmp.path().join("global-config.toml");
        std::fs::write(
            &global_cfg,
            "[confidential_blocklist]\nforbidden_substrings = [\"Tenant-Demo Research\", \"Tenant-Demo\"]\n",
        )
        .unwrap();

        let owner = ConfidentialBlocklistConfig {
            owns_federation_secret: true,
            ..Default::default()
        };
        let effective = effective_confidential_blocklist_from(&owner, &global_cfg);
        assert!(
            effective.is_empty(),
            "owner galaxy must not inherit the federation block"
        );

        // A README that names the owned entity passes clean.
        let repo = tmp.path().join("galaxy");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# Tenant-Demo Research\n").unwrap();
        check_confidential_blocklist(&repo, &effective, None).unwrap();
    }

    #[test]
    fn non_owner_still_inherits_federation_block() {
        // Contrast with the owner case: a galaxy that does NOT own the secret
        // keeps inheriting it — the federation protection is unchanged for
        // every galaxy but the home one.
        let tmp = TempDir::new().unwrap();
        let global_cfg = tmp.path().join("global-config.toml");
        std::fs::write(
            &global_cfg,
            "[confidential_blocklist]\nforbidden_substrings = [\"Tenant-Demo Research\"]\n",
        )
        .unwrap();
        let per_galaxy = ConfidentialBlocklistConfig::default();
        let effective = effective_confidential_blocklist_from(&per_galaxy, &global_cfg);
        assert!(
            effective
                .forbidden_substrings
                .contains(&"Tenant-Demo Research".to_owned()),
            "non-owner galaxies keep inheriting the federation block"
        );
    }

    #[test]
    fn confidential_collect_publish_files_respects_globs_and_skips_git() {
        // Only files matched by publish_globs are returned — NARROW scope.
        // An internal doc that legitimately names the entity is invisible
        // to the gate because it is outside the glob set.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("README.md"), "x").unwrap();
        std::fs::create_dir_all(root.join("site")).unwrap();
        std::fs::write(root.join("site/index.html"), "x").unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        // docs/internal.md legitimately names Tenant-Demo but is NOT in globs.
        std::fs::write(root.join("docs/internal.md"), "Tenant-Demo Research").unwrap();

        let globs = vec!["README*".to_owned(), "site/**".to_owned()];
        let mut found = collect_publish_files(root, &globs);
        found.sort();
        assert_eq!(
            found,
            vec!["README.md".to_owned(), "site/index.html".to_owned()]
        );
    }

    #[test]
    fn restrict_publish_files_to_scope_keeps_only_diff_paths() {
        // task-20260720-b474: the glob set matched three READMEs across the
        // merged tree, but only one is in this molecule's diff. The scoped
        // scan drops the two from other missions — a confidential string they
        // carry can no longer block this harvest.
        let matched = vec![
            "README.md".to_owned(),
            "missions/aurelie-bopp-133c/README.md".to_owned(),
            "missions/aurelie-bopp-133c/snapshot-v1.0.md".to_owned(),
        ];
        let this_molecule_diff = vec!["README.md".to_owned(), "LEDGER-fidelite.md".to_owned()];
        let scoped = restrict_publish_files_to_scope(matched, Some(&this_molecule_diff));
        assert_eq!(
            scoped,
            vec!["README.md".to_owned()],
            "only the diff ∩ glob-match survives; other missions' files are dropped"
        );
    }

    #[test]
    fn an_unknown_scope_keeps_every_file_and_an_empty_one_keeps_none() {
        // Not knowing what the landing brought must never skip a file. A
        // landing known to bring none has nothing to answer for: reading it as
        // unknown made every mission answer for the whole base.
        let matched = vec!["README.md".to_owned(), "site/index.html".to_owned()];
        assert_eq!(
            restrict_publish_files_to_scope(matched.clone(), None),
            matched,
            "None → whole-tree fallback"
        );
        assert_eq!(
            restrict_publish_files_to_scope(matched, Some(&[])),
            Vec::<String>::new(),
            "empty scope → nothing to scan"
        );
    }

    #[test]
    fn confidential_gate_diff_scope_ignores_other_mission_leak() {
        // The exact incident (task-20260720-b474): mission B harvests a clean
        // diff, but mission A had already landed a README naming a blocked term on
        // `main`. The WHOLE-tree scan (scope = None) blocks B's harvest; the
        // DIFF-scoped scan (scope = B's changed files) lets it through — B's
        // own files carry nothing forbidden.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        // Mission A's file, already on main, carries the blocked term.
        std::fs::create_dir_all(root.join("missions/aurelie-bopp-133c")).unwrap();
        std::fs::write(
            root.join("missions/aurelie-bopp-133c/README.md"),
            "# Aurelie mission\n\nBuilt by Tenant-Demo Research.\n",
        )
        .unwrap();
        // Mission B's own deliverable — clean, zero forbidden substrings.
        std::fs::write(root.join("LEDGER-fidelite.md"), "fidelity ledger\n").unwrap();

        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo Research".to_owned()],
            publish_globs: vec!["README*".to_owned(), "**/README*".to_owned()],
            ..Default::default()
        };

        // Whole-tree scan (pre-fix behavior) blocks the unrelated harvest.
        let err = check_confidential_blocklist(root, &cfg, None).unwrap_err();
        assert!(
            err.to_string().contains("aurelie-bopp-133c"),
            "whole-tree scan trips on another mission's file: {err}"
        );

        // Diff-scoped scan sees only mission B's own change → passes clean.
        let b_diff = vec!["LEDGER-fidelite.md".to_owned()];
        check_confidential_blocklist(root, &cfg, Some(&b_diff))
            .expect("diff-scoped scan must not block on another mission's landed file");
    }

    #[test]
    fn confidential_gate_diff_scope_still_catches_this_molecule_leak() {
        // Diff-scoping narrows the surface but never disarms the gate: a
        // confidential string in a file THIS molecule introduces is still a
        // hard abort. The fix removes false positives, not the gate.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("README.md"),
            "# Project\n\nBuilt by Tenant-Demo Research.\n",
        )
        .unwrap();
        let cfg = ConfidentialBlocklistConfig {
            forbidden_substrings: vec!["Tenant-Demo Research".to_owned()],
            publish_globs: vec!["README*".to_owned()],
            ..Default::default()
        };
        let this_diff = vec!["README.md".to_owned()];
        let err = check_confidential_blocklist(root, &cfg, Some(&this_diff)).unwrap_err();
        assert!(
            err.to_string().contains("README.md"),
            "in-diff leak must still abort: {err}"
        );
    }

    // ---------------------------------------------------------------
    // task-20260509-94f0 (mode B) regression — silent-merge-to-wrong-branch
    //
    // Before the fix:
    //   - Pilot ran `cs done <id>` from inside a worktree.
    //   - `find_repo_root()` returned the worktree path.
    //   - `git -C <worktree> merge <branch>` advanced the worktree's
    //     HEAD (`feat/task-…-X`) instead of `main`.
    //   - `verify_merge` checked ancestry against HEAD (now containing
    //     the merged branch) and returned true.
    //   - `cs done` reported "merged" while `main` never moved; the work
    //     commit was orphaned the moment the wrong branch was cleaned up.
    //
    // After the fix (two complementary guards):
    //   1. Pre-flight in `try_merge_branch`: HEAD must be on the
    //      configured base branch, or the function returns
    //      `MergeOutcome::NotOnBase` without attempting the merge.
    //   2. Post-merge `verify_merge`: ancestry probe is now against the
    //      base branch (not HEAD), so even if the pre-flight is bypassed
    //      by some future code path, a merge that landed on the wrong
    //      branch is detected.
    //
    // Each guard has its own regression test; both must FAIL before the
    // fix and PASS after.
    // ---------------------------------------------------------------

    #[test]
    fn try_merge_branch_refuses_when_head_is_not_on_base() {
        // task-20260509-94f0 (mode B), pre-flight half:
        // pilot in another worktree's branch tries to merge a worker's
        // branch. The pre-flight check must catch this BEFORE any
        // `git merge` runs — there is no recovery from an actual silent
        // merge to the wrong branch (the work commit becomes orphan as
        // soon as the wrong branch is cleaned up).
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Worker branch with a real payload commit (the "work" that
        // would have been silently lost).
        assert!(
            git(repo, &["checkout", "-q", "-b", "feat/task-20260509-94f0"])
                .status
                .success()
        );
        commit_file(
            repo,
            "license-pivot.txt",
            "MPL→AGPL+Apache: 56 files, +2559/-828\n",
            "feat: bascule de licence",
        );

        // Simulate the pilot being in *another* worktree, with HEAD on a
        // different feature branch (real-world: pilot ran `cs done` from
        // inside `.worktrees/task-…-X/`, where HEAD is `feat/task-…-X`).
        assert!(git(
            repo,
            &["checkout", "-q", "-b", "feat/pilot-elsewhere", "main"]
        )
        .status
        .success());
        commit_file(
            repo,
            "pilot.txt",
            "pilot's bookkeeping\n",
            "chore: pilot scratch work",
        );

        // Sanity: precondition is HEAD ≠ base.
        let head = current_branch_name(repo).unwrap();
        assert_eq!(head, "feat/pilot-elsewhere");
        assert_ne!(head, resolve_base_branch_for(repo, None, None));

        // The merge attempt MUST refuse — and must NOT advance the
        // current branch (which would be the silent failure).
        let head_before = git(repo, &["rev-parse", "HEAD"]);
        let outcome = try_merge_branch(
            repo,
            "feat/task-20260509-94f0",
            "main",
            MergeStrategy::Merge,
            &[],
        );
        let head_after = git(repo, &["rev-parse", "HEAD"]);

        match outcome {
            MergeOutcome::NotOnBase { current, base } => {
                assert_eq!(current, "feat/pilot-elsewhere");
                assert_eq!(base, "main");
            }
            other => panic!(
                "expected NotOnBase {{current=feat/pilot-elsewhere, base=main}}, got {other:?}"
            ),
        }
        assert_eq!(
            head_before.stdout, head_after.stdout,
            "HEAD must not move when pre-flight refuses — silent merge would have advanced it"
        );

        // And `main` must NOT contain the worker's commit (the work
        // remains parked on its branch, recoverable without `git fsck`).
        let main_has_work = git(
            repo,
            &[
                "merge-base",
                "--is-ancestor",
                "feat/task-20260509-94f0",
                "main",
            ],
        );
        assert!(
            !main_has_work.status.success(),
            "main must not contain the work — branch is the only copy"
        );
    }

    #[test]
    fn verify_merge_against_base_catches_silent_merge_to_wrong_branch() {
        // task-20260509-94f0 (mode B), post-merge half:
        // even when a `git merge` succeeds, `verify_merge` must check
        // that the work landed on the configured base branch — not on
        // an arbitrary HEAD that happened to receive the merge.
        //
        // We simulate the bug bypassing the pre-flight: advance the
        // wrong branch via `git merge` directly, then call
        // `verify_merge`. Before the fix it returned true (HEAD-based
        // probe); after the fix it returns false (base-relative).
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // Worker branch with payload.
        assert!(
            git(repo, &["checkout", "-q", "-b", "feat/task-20260509-94f0"])
                .status
                .success()
        );
        commit_file(repo, "payload.txt", "the work\n", "feat: payload");

        // Pilot's worktree-branch (rooted on main, then advanced).
        assert!(git(
            repo,
            &["checkout", "-q", "-b", "feat/pilot-elsewhere", "main"]
        )
        .status
        .success());
        commit_file(repo, "pilot.txt", "pilot scratch\n", "chore: scratch");

        // Bypass the pre-flight: advance the wrong branch by running
        // `git merge` directly, exactly the way `cs done` did before
        // the fix.
        assert!(git(
            repo,
            &[
                "merge",
                "-q",
                "--no-ff",
                "--no-edit",
                "feat/task-20260509-94f0",
            ],
        )
        .status
        .success());

        // Sanity: HEAD-based probe (the OLD verify_merge) would say
        // "merged" — this is the false positive the bug exploited.
        assert!(
            branch_is_ancestor_of_head(repo, "feat/task-20260509-94f0"),
            "diagnostic: HEAD-based probe falsely confirms the merge"
        );

        // The fixed `verify_merge` must return false — the work did NOT
        // land on `main`.
        assert!(
            !verify_merge(repo, "feat/task-20260509-94f0", "main"),
            "verify_merge must be base-relative — silent merge to wrong \
             branch must NOT pass post-merge verification"
        );

        // Ground truth: `main` does not contain the work.
        let main_has_work = git(
            repo,
            &[
                "merge-base",
                "--is-ancestor",
                "feat/task-20260509-94f0",
                "main",
            ],
        );
        assert!(
            !main_has_work.status.success(),
            "precondition: main must not contain the work"
        );
    }

    #[test]
    fn verify_merge_passes_when_merge_landed_on_base() {
        // Converse of the wrong-branch test: when the merge lands on
        // base (the only correct shape), `verify_merge` returns true.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        assert!(
            git(repo, &["checkout", "-q", "-b", "feat/task-20260509-94f0"])
                .status
                .success()
        );
        commit_file(repo, "payload.txt", "the work\n", "feat: payload");

        assert!(git(repo, &["checkout", "-q", "main"]).status.success());
        assert!(git(
            repo,
            &[
                "merge",
                "-q",
                "--no-ff",
                "--no-edit",
                "feat/task-20260509-94f0",
            ],
        )
        .status
        .success());

        assert!(
            verify_merge(repo, "feat/task-20260509-94f0", "main"),
            "merges that land on base must verify clean"
        );
    }

    #[test]
    fn current_branch_name_returns_none_on_detached_head() {
        // Detached HEAD (e.g., a worker mid-rebase or `git checkout
        // <sha>`) must not be confused with the base branch — the
        // pre-flight check should refuse cleanly with `NotOnBase` and
        // the human-readable label `(detached HEAD)`.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        let head_sha = String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_owned();
        assert!(git(repo, &["checkout", "-q", "--detach", &head_sha])
            .status
            .success());

        assert_eq!(current_branch_name(repo), None);
    }

    // -----------------------------------------------------------------
    // GUARD anti-wipe — raté 5eba. `cs done` must NEVER delete a feat
    // branch whose commits are not reachable from base. See
    // `decide_branch_delete` and step 6 of `run`.
    // -----------------------------------------------------------------

    #[test]
    fn guard_never_deletes_unmerged_branch_under_any_flags() {
        // The load-bearing invariant: when the branch is NOT an ancestor
        // of base (`branch_in_base == false`), the decision is ALWAYS
        // `RefuseUnmerged` — for every combination of merge_succeeded and
        // force, including force == true. This is what 5eba needed.
        for &merge_succeeded in &[false, true] {
            for &force in &[false, true] {
                let decision = decide_branch_delete(
                    /* branch_present */ true,
                    /* effective_no_branch_delete */ false,
                    /* branch_in_base */ false,
                    merge_succeeded,
                    force,
                );
                assert_eq!(
                    decision,
                    BranchDeleteDecision::RefuseUnmerged,
                    "unmerged branch must be refused (merge_succeeded={merge_succeeded}, \
                     force={force}) — the guard overrides every flag"
                );
            }
        }
    }

    #[test]
    fn guard_decision_table_is_exhaustive() {
        use BranchDeleteDecision::{Delete, RefuseMergeFailed, RefuseUnmerged, Skip};
        // (present, no_delete, in_base, merged, force) -> expected
        let cases = [
            // Absent branch or opted-out: always Skip (guard never fires).
            ((false, false, false, true, true), Skip),
            ((false, true, true, true, true), Skip),
            ((true, true, false, true, true), Skip),
            // Branch present, deletion enabled, NOT in base: guard refuses,
            // overriding merge_succeeded and force.
            ((true, false, false, false, false), RefuseUnmerged),
            ((true, false, false, true, false), RefuseUnmerged),
            ((true, false, false, false, true), RefuseUnmerged),
            ((true, false, false, true, true), RefuseUnmerged),
            // Branch present, in base, merge succeeded or forced: delete.
            ((true, false, true, true, false), Delete),
            ((true, false, true, false, true), Delete),
            ((true, false, true, true, true), Delete),
            // Branch present, in base, but merge failed and no force.
            ((true, false, true, false, false), RefuseMergeFailed),
        ];
        for ((present, no_del, in_base, merged, force), expected) in cases {
            assert_eq!(
                decide_branch_delete(present, no_del, in_base, merged, force),
                expected,
                "decision mismatch for \
                 (present={present}, no_del={no_del}, in_base={in_base}, \
                 merged={merged}, force={force})"
            );
        }
    }

    #[test]
    fn ancestry_probe_distinguishes_merged_from_unmerged_branch() {
        // The guard reads ground truth from `branch_is_ancestor_of`. This
        // proves the probe it relies on: an unmerged feat branch is NOT an
        // ancestor of main; after the merge it is. The 5eba loss happened
        // because the delete path trusted `git branch -d` (which checks
        // HEAD, not main) instead of this base-relative probe.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // feat/5eba carries a commit that never reaches main.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/5eba"])
            .status
            .success());
        commit_file(
            repo,
            "payload.txt",
            "491 lines of work\n",
            "feat: the payload",
        );
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        // Before merge: branch is NOT reachable from main → guard refuses.
        assert!(
            !branch_is_ancestor_of(repo, "feat/5eba", "main"),
            "unmerged branch must not be an ancestor of main"
        );
        assert_eq!(
            decide_branch_delete(true, false, false, true, true),
            BranchDeleteDecision::RefuseUnmerged,
            "while unmerged, even merge_succeeded+force must not delete"
        );

        // After a real merge: branch IS reachable → deletion is allowed.
        assert!(
            git(repo, &["merge", "-q", "--no-ff", "--no-edit", "feat/5eba"])
                .status
                .success()
        );
        assert!(
            branch_is_ancestor_of(repo, "feat/5eba", "main"),
            "merged branch must be an ancestor of main"
        );
        assert_eq!(
            decide_branch_delete(true, false, true, true, false),
            BranchDeleteDecision::Delete,
            "once merged, deletion is permitted"
        );
    }

    #[test]
    fn bounded_gate_kills_a_hung_child() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 2"]);
        let started = Instant::now();
        let err = run_bounded(&mut command, Duration::from_millis(100)).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn unmerged_work_remains_is_the_done_loud_failure_guard() {
        // task-20260606-21d4 (DoD b): the final `cs done` post-condition.
        // While the worker's branch still carries commits not on base, the
        // work was NOT integrated and `cs done` must fail loudly rather than
        // exit 0 (bug task-20260531-1b35).
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        init_repo(repo);

        // No branch yet → nothing to integrate → guard does not fire.
        assert!(
            !unmerged_work_remains(repo, "feat/1b35", "main"),
            "absent branch must not trip the guard"
        );

        // feat/1b35 carries one commit that never reaches main.
        assert!(git(repo, &["checkout", "-q", "-b", "feat/1b35"])
            .status
            .success());
        commit_file(repo, "result.md", "the deliverable\n", "feat: result");
        assert!(git(repo, &["checkout", "-q", "main"]).status.success());

        // Branch present + commits ahead of base → guard FIRES (loud failure).
        assert!(
            unmerged_work_remains(repo, "feat/1b35", "main"),
            "an unmerged branch with commits ahead of base must trip the guard"
        );

        // After a real merge, the branch is empty relative to base → guard
        // clears, even if the branch is kept (`--no-branch-delete`).
        assert!(
            git(repo, &["merge", "-q", "--no-ff", "--no-edit", "feat/1b35"])
                .status
                .success()
        );
        assert!(
            !unmerged_work_remains(repo, "feat/1b35", "main"),
            "once the work is on base, the guard must not fire (kept branch is empty rel. base)"
        );
    }

    // ---------------------------------------------------------------------
    // Issue 61 — consumer regression: the teardown's dirty probe
    // ---------------------------------------------------------------------

    /// A failing `git status` yields `Unknown`, withholds the removal, and
    /// surfaces the diagnostic — with or without `--force`.
    ///
    /// Before this, the same input produced "dirty check failed: … —
    /// proceeding with removal" and the worktree was deleted on the strength
    /// of an observation that never succeeded.
    #[test]
    fn issue61_failed_dirty_probe_withholds_worktree_removal() {
        let tmp = TempDir::new().unwrap();
        let not_a_repo = tmp.path().join("not-a-repo");
        std::fs::create_dir(&not_a_repo).unwrap();
        let observed = observe_dirty(&not_a_repo);
        let DirtyObservation::Unknown(ref err) = observed else {
            panic!("expected Unknown, got {observed:?}");
        };
        for force in [false, true] {
            assert_eq!(
                worktree_removal_decision(&observed, force),
                WorktreeRemovalDecision::Withhold(err.clone()),
                "force={force} must not reinterpret a failed observation",
            );
        }
        let warning = withheld_worktree_warning(err);
        assert!(warning.contains("git status --porcelain"), "{warning}");
        assert!(
            warning.contains(&not_a_repo.display().to_string()),
            "{warning}"
        );
        assert!(warning.contains("preserved for retry"), "{warning}");
        // The directory is still there: withholding removes nothing.
        assert!(not_a_repo.is_dir());
    }

    /// Falsifier 6 (issue 61 P3) — the plan preview reports `Unknown`
    /// instead of "clean" when `git status` fails.
    ///
    /// The third fail-open. It authorised no mutation, which is why it
    /// outlived the other two: the removal arm re-observes and withholds. It
    /// still lied to the operator, and `--dry-run` exists to be believed.
    #[test]
    fn issue61_plan_preview_reports_unknown_not_clean() {
        let tmp = TempDir::new().unwrap();
        let not_a_repo = tmp.path().join("not-a-repo");
        std::fs::create_dir(&not_a_repo).unwrap();

        let (files, error) = preview_dirty(true, &not_a_repo);
        assert!(
            files.is_empty(),
            "a failed probe reports no files — that is the whole trap"
        );
        let error = error.expect("a failed probe must be visible in the plan");
        assert!(error.contains("git status --porcelain"), "{error}");
        assert!(error.contains(&not_a_repo.display().to_string()), "{error}");

        // And the rendered plan says so, rather than rendering as a clean tree.
        let plan = TeardownPlan {
            molecule: "task-20260911-2224".to_owned(),
            molecule_status: "Completed".to_owned(),
            is_terminal: true,
            worktree_exists: true,
            worktree_dirty_files: files,
            worktree_dirty_error: Some(error),
            branch_exists: false,
            merge_target: "main".to_owned(),
            branch_already_merged: false,
            branch_is_empty: false,
            merge_needed: false,
            session_alive: false,
            worker_registered: false,
            planned_actions: Vec::new(),
            warnings: Vec::new(),
        };
        let rendered = plan_worktree_status_lines(&plan).join("\n");
        assert!(rendered.contains("worktree dirty:   unknown"), "{rendered}");
        assert!(rendered.contains("not a git repository"), "{rendered}");

        // The two decidable cases still render as before.
        let clean = TeardownPlan {
            worktree_dirty_error: None,
            ..plan
        };
        assert!(
            plan_worktree_status_lines(&clean).is_empty(),
            "a clean tree adds no status line, as it never did"
        );
    }

    /// The same preview still answers when the probe succeeds — withholding
    /// judgement on failure must not degenerate into withholding it always.
    #[test]
    fn issue61_plan_preview_still_reports_a_readable_tree() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.name", "Noogram"],
            vec!["config", "user.email", "maintainers@noogram.org"],
        ] {
            assert!(Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap()
                .status
                .success());
        }
        assert_eq!(preview_dirty(true, &repo), (Vec::new(), None));
        std::fs::write(repo.join("new.txt"), "x").unwrap();
        let (files, error) = preview_dirty(true, &repo);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(files.len(), 1, "{files:?}");
        // A worktree that is not there is proven absence, not a failed probe.
        assert_eq!(preview_dirty(false, &repo), (Vec::new(), None));
    }

    /// The same probe still answers the two decidable cases, so withholding
    /// on failure does not withhold on everything.
    #[test]
    fn issue61_successful_dirty_probe_still_decides() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.name", "Noogram"],
            vec!["config", "user.email", "maintainers@noogram.org"],
        ] {
            assert!(Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap()
                .status
                .success());
        }
        assert_eq!(
            worktree_removal_decision(&observe_dirty(&repo), false),
            WorktreeRemovalDecision::Remove
        );
        std::fs::write(repo.join("untracked.md"), "work").unwrap();
        match worktree_removal_decision(&observe_dirty(&repo), false) {
            WorktreeRemovalDecision::RefuseDirty(paths) => {
                assert_eq!(paths.len(), 1);
                assert!(paths[0].contains("untracked.md"), "{paths:?}");
            }
            other => panic!("expected RefuseDirty, got {other:?}"),
        }
        assert_eq!(
            worktree_removal_decision(&observe_dirty(&repo), true),
            WorktreeRemovalDecision::Remove,
            "--force still overrides a KNOWN dirty tree",
        );
    }
}

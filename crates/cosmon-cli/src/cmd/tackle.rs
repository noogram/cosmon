// SPDX-License-Identifier: AGPL-3.0-only

//! `cs tackle` — one-liner to attack a molecule with an agent.
//!
//! Automates the full launch sequence: resolve molecule, create git worktree
//! for isolation, spawn a tmux session, build a bootstrap prompt from molecule
//! state + formula + briefing, inject it into Claude Code, and mark the
//! molecule as running.
//!
//! ```text
//! cs tackle <mol-id>                     # solo worker
//! cs tackle <mol-id> --fleet research    # with fleet context
//! ```

use std::fs;
use std::future::Future;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};

use chrono::Utc;
use cosmon_core::clearance::Clearance;
use cosmon_core::config::{AdapterEntry, AdaptersConfig, BUILTIN_FLOOR_ADAPTER};
// Only the test-only wrappers around `cosmon_core::tackle_plan` (and the
// prompt regression tests) still name these types directly.
#[cfg(test)]
use cosmon_core::agent::AgentRole;
#[cfg(test)]
use cosmon_core::config::{OnComplete, ProjectConfig};
#[cfg(test)]
use cosmon_core::event_v2::AdapterSelectionSource;
use cosmon_core::event_v2::{CeilingAction, ModelSelectionSource};
use cosmon_core::fleet::FleetSpec;
use cosmon_core::formula::Formula;
use cosmon_core::id::{MoleculeId, WorkerId};
use cosmon_core::molecule::MoleculeStatus;
#[cfg(test)]
use cosmon_core::spawn_seam::validate_adapter_name;
#[cfg(test)]
use cosmon_core::spawn_seam::LoopOwnership;
use cosmon_core::spawn_seam::ValidatedAdapterName;
use cosmon_core::transport::TransportBackend;
#[cfg(test)]
use cosmon_core::worker::DesiredState;
use cosmon_core::worker::WorkerStatus;
use cosmon_filestore::FileStore;
use cosmon_process_witness::process_start_time;
use cosmon_state::events::worker_spawn::{
    emit_adapter_selected, emit_harness_settings_selected, emit_model_ceiling_hit,
    emit_model_selected, emit_sandbox_posture_selected, emit_worker_spawn_rolled_back,
};
use cosmon_state::{MoleculeData, MoleculeFilter, StateStore};
use cosmon_transport::TmuxBackend;

use super::dispatch_ledger;
use super::Context;

/// Tackle a molecule — launch an agent session with full context.
#[derive(clap::Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// Molecule ID, prefix, or fuzzy name (e.g. "ADR-15", "idea-2026").
    pub molecule: String,

    /// Fleet to use (default: molecule's fleet).
    #[arg(long)]
    pub fleet: Option<String>,

    /// Working directory override (default: .worktrees/{mol-id}).
    #[arg(long)]
    pub workdir: Option<String>,

    /// Integration base branch for this molecule (default: the ambient HEAD
    /// of the main checkout).
    ///
    /// The worker's `feat/{mol-id}` branch is cut from this ref instead of
    /// whatever the main checkout has checked out, and the branch name is
    /// **persisted on the molecule** so `cs done` merges back into it without
    /// any `COSMON_BASE_BRANCH` in the environment. Makes the base a property
    /// of the molecule rather than of the session that launched it.
    #[arg(long, value_name = "BRANCH")]
    pub base: Option<String>,

    /// Skip git worktree creation (use current directory).
    #[arg(long)]
    pub no_worktree: bool,

    /// Skip tmux session — print the prompt to stdout instead.
    #[arg(long)]
    pub dry_run: bool,

    /// Permission mode for Claude (default: based on molecule kind).
    #[arg(long)]
    pub permission_mode: Option<String>,

    /// Boolean flag: reclaim the molecule's live tmux session and respawn
    /// the worker. Also thaws a frozen molecule, returning it to `running`.
    /// Required to re-dispatch a non-collapsed molecule after its recorded
    /// worker dies or is purged: the dispatch claim outlives the worker.
    #[arg(long)]
    pub force: bool,

    /// Succeed without spawning when the molecule already has a live worker
    /// whose recorded adapter and model match the ones passed here: print
    /// `already dispatched to <session> (adapter <a>, model <m>)` and exit 0,
    /// changing nothing. Only `--adapter` / `--model` given explicitly are
    /// compared. A different adapter or model, or a dead worker, fails as
    /// without this flag (a dead worker is reclaimed with `--force`).
    /// Conflicts with `--force`.
    #[arg(long, conflicts_with = "force")]
    pub if_needed: bool,

    /// Continue the molecule's interrupted in-process (`openai` / `anthropic`)
    /// attempt from its last complete tool-result checkpoint instead of
    /// starting a fresh log. Use with `--force` to thaw a frozen molecule.
    ///
    /// Continuation reads the durable turn evidence on disk and nothing else.
    /// It is refused, with the reason, when the evidence does not prove it
    /// safe: a tool with no receipt (its effect is unknown and is never
    /// repeated), a request with no outcome (it may have been billed), a shell
    /// session whose state no record captures, no complete checkpoint, a
    /// changed formula, model, tool registry, briefing, worktree or loop
    /// ceiling, a spent wall-clock budget, or damaged evidence. Tool calls and
    /// turns already spent stay spent. Without this flag a dispatch starts a
    /// fresh attempt, as before.
    #[arg(long)]
    pub resume: bool,

    /// Override the tmux session name. ASCII alphanumerics and hyphens
    /// are kept; everything else is replaced with `-`. Max 50 chars.
    /// Default: `{slug}-{shortid}` derived from the molecule topic + id.
    #[arg(long)]
    pub name: Option<String>,

    /// **Deprecated** — silent no-op kept for backward compatibility.
    ///
    /// `cs tackle` is now *always* a leaf-worker dispatch: it never
    /// auto-detects a DAG root and never spawns a resident runtime.
    /// Walking a DAG (1 or N nodes) is exclusively `cs run`'s job.
    /// `--leaf` therefore has no effect; the flag is accepted silently
    /// during a one-month grace window so muscle-memory invocations
    /// keep working. After the grace window, the flag will be removed.
    #[arg(long, hide = true)]
    pub leaf: bool,

    /// **Deprecated** — emits a warning, otherwise no-op.
    ///
    /// Previously bypassed the ADR-048 backlog-sanity guard when
    /// `cs tackle` would auto-route to runtime mode. Since `cs tackle`
    /// is now always leaf, this guard never fires here and the flag is
    /// meaningless. To override the backlog-sanity guard at runtime
    /// bootstrap, pass `--force-runtime` to `cs run` instead. The flag
    /// is accepted with a warning during a one-month grace window.
    #[arg(long, hide = true)]
    pub force_runtime: bool,

    /// Override the ADR-085 stress-test seal at dispatch (Layer 1).
    ///
    /// Without this flag, `cs tackle` of a `--class stress-test` molecule
    /// refuses dispatch unless `prior.md` + `prior.b3` exist on disk and a
    /// matching `cs witness attest` event has been emitted. With it, the
    /// runtime writes a typed [`BypassReceipt`](cosmon_core::molecule_class::BypassReceipt)
    /// to `<molecule_dir>/bypass-receipt.json` and emits
    /// [`EventV2::SealBypassed`](cosmon_core::event_v2::EventV2::SealBypassed),
    /// then proceeds with dispatch. **Requires `--bypass-reason "<…>"`** —
    /// silent overrides are forbidden by ADR-085 §3.5.
    #[arg(long, requires = "bypass_reason")]
    pub bypass_seal: bool,

    /// One-line reason recorded in the [`BypassReceipt`](cosmon_core::molecule_class::BypassReceipt)
    /// when `--bypass-seal` is used.
    ///
    /// Free-text but non-empty; the runtime refuses a blank reason because
    /// the entire point of the receipt is to surface accountability for
    /// the override (ADR-085 §3.5).
    #[arg(long, value_name = "TEXT")]
    pub bypass_reason: Option<String>,

    /// Worker-Spawn Port Adapter to dispatch (ADR-097 / C6; ADR-108 Q5a
    /// chain).
    ///
    /// Resolution order (highest priority first): this flag → durable molecule
    /// pin stamped by `cs nucleate --adapter` → formula-step
    /// `adapter = "<name>"` pin → `$COSMON_DEFAULT_ADAPTER` env var →
    /// per-galaxy `.cosmon/config.toml::[adapters] default = "…"` → global
    /// `~/.config/cosmon/config.toml::[adapters] default = "…"` → built-in
    /// `"local"` (the Ollama-backed in-process loop).
    /// Values are looked up against the registered Adapter table (`claude`,
    /// `aider`, `openai`, `anthropic`, `llama-cpp`, `local`, …). An unknown
    /// name aborts the dispatch with a typed `AdapterNotFound` carrying the
    /// list of available names — no silent fallback. To restore the legacy
    /// Claude-Code default pass `--adapter claude`, `export
    /// COSMON_DEFAULT_ADAPTER=claude`, or set `[adapters]` then
    /// `default = "claude"` in either config file.
    ///
    /// # Capability gate (noogram/cosmon #4)
    ///
    /// A formula may declare what its steps need of a worker
    /// (`requires_capabilities = ["shell", "vcs"]`). A *local* adapter
    /// (`local` / `ollama` / `llama-cpp` / `llama`) is an in-process chat
    /// loop with no shell, no VCS and no `cs` command, so such a pairing is
    /// refused with exit code 17 — before any worktree, pane or model
    /// preflight, and under `--dry-run` too. The molecule stays pending and
    /// re-tacklable. Re-run with a coding-agent adapter, or set
    /// `COSMON_SKIP_CAPABILITY_GATE=1` to dispatch anyway. Formulas that
    /// declare nothing are unaffected on every adapter.
    ///
    /// Every invocation (with or without the flag) emits an
    /// [`EventV2::AdapterSelected`](cosmon_core::event_v2::EventV2::AdapterSelected)
    /// envelope so the cat-test (`jq -c 'select(.type == "adapter_selected")'`)
    /// can answer "which Adapter ran for this molecule?" without parsing
    /// shell history.
    ///
    /// # Composition with `cs run --resident` (issue-#21, reconciled)
    ///
    /// The resident loop (`cs run --resident`) is **not a second resolver**; it
    /// is a composer that delegates to this one chain. Its scheduler owns only
    /// the two dispatch intents — a per-molecule pin and the opt-in
    /// `cs run --adapter <name>` run directive — and stamps them onto the shelled
    /// `cs tackle`. When neither is present it stamps **no** `--adapter` flag, so
    /// the remaining six-level chain runs unchanged in the child: formula step →
    /// `$COSMON_DEFAULT_ADAPTER` → per-galaxy config → global config → the
    /// `local` floor. The floor is therefore reached under `--resident` iff it is
    /// reached under a bare `cs tackle`, and the operator's env and committed
    /// config are honoured identically on both paths — the #21 fix removed the
    /// resident-only `--adapter local` stamp that used to mask them. See
    /// `cs run --help` (`--adapter`) and `cosmon_runtime::resident`.
    #[arg(long, value_name = "NAME")]
    pub adapter: Option<String>,

    /// Per-molecule model pin — the model sibling of `--adapter`
    /// (see ADR-097).
    ///
    /// Resolution order (highest priority first): this flag → molecule
    /// `cosmon_model` variable set at nucleation → formula-step
    /// `model = "<id>"` pin → `$COSMON_DEFAULT_MODEL` (else the legacy
    /// `$ANTHROPIC_MODEL`) env var → per-galaxy
    /// `.cosmon/config.toml::[adapters.<name>].default_model` → global
    /// `~/.config/cosmon/config.toml::[adapters.<name>].default_model` →
    /// **floor `None`** (cosmon pins no model; the adapter's own default
    /// applies — byte-identical to today's no-pin behaviour).
    ///
    /// **Strong is never inherited.** Every dispatch resolves the model
    /// fresh; a strong (frontier) model is reachable only from this flag,
    /// a child pin, or a formula-step pin — a positive per-molecule act — never from a
    /// config/env *default* that could silently make an entire fleet
    /// expensive (the `/model`-hack leak this axis exists to close).
    ///
    /// The id is carried **opaquely**: cosmon keeps no model allowlist. When
    /// both the resolved adapter and model identify different named provider
    /// families, however, the pair is refused before spawn because the stock
    /// adapter cannot run it. Self-hosted endpoints and unrecognised model ids
    /// remain opaque and pass through. Config `default_model` rows are scoped
    /// per adapter because a model id only has meaning inside its adapter.
    ///
    /// For the Claude adapter, the availability probe waits up to 60 seconds
    /// by default. Set `COSMON_MODEL_PROBE_TIMEOUT_SECS` to a positive number
    /// of seconds when host load makes Claude Code start more slowly. The
    /// bound remains mandatory: a model that does not answer before the
    /// selected budget is refused rather than dispatched.
    #[arg(long, value_name = "MODEL_ID")]
    pub model: Option<String>,

    /// Forensic-only role-of-origin hint propagated through to
    /// [`EventV2::AdapterSelected`](cosmon_core::event_v2::EventV2::AdapterSelected)
    /// (ADR-097 / C6).
    ///
    /// Cosmon does not interpret this value — it is the academy-shim's
    /// channel for preserving the driver's vocabulary (a `--role
    /// researcher` invocation on the driver side becomes
    /// `role_hint: "researcher"` on the cosmon event), so the role of
    /// origin survives the seam between driver (roles) and cosmon
    /// (adapters). Optional; absent for direct operator invocations.
    #[arg(long, value_name = "ROLE")]
    pub role_hint: Option<String>,

    /// Reclaim derived build output from other worktrees before spawning
    /// (issue 61, ADR-178).
    ///
    /// The pre-spawn pressure check. A dispatch is the one moment cosmon is
    /// guaranteed to be running *and* the moment disk demand grows — a new
    /// worktree and a new build directory — so it is where the actor that
    /// creates the leak pays for it. Nothing runs it on a timer: there is no
    /// daemon, no LRU and no background sweep, because nothing destructive
    /// may run unobserved.
    ///
    /// It governs **tier 1 only**: rebuildable payload under the
    /// `[worktree_reclaim].evict` roots of worktrees whose molecule is
    /// terminal (or absent) and whose build lock it could acquire. It cannot
    /// reach durable content — `cs tackle` never consults durable
    /// eligibility, and no path in this workspace removes a worktree.
    #[arg(long)]
    pub reclaim_derived: bool,

    /// Loud opt-in fallback from the local default to a remote oracle after
    /// a *decidable* local hard-failure (Q5b).
    ///
    /// Pass a [`LocalFailureCause`](cosmon_core::egress::LocalFailureCause)
    /// token — `crash`, `oom`, `timeout`, `connection-refused`, or any
    /// bespoke string (recorded verbatim as `Other`). This flag is the ONLY
    /// path from a local hard-failure to a remote oracle: there is no
    /// automatic in-loop fallback. It is meaningful only alongside a remote
    /// `--adapter` (claude / openai / anthropic / aider) — combining it with
    /// a local adapter is a contradiction and aborts the dispatch.
    ///
    /// When set, `cs tackle` mints an
    /// [`EventV2::LocalFallback`](cosmon_core::event_v2::EventV2::LocalFallback)
    /// line in the *same atom* as the `RemoteEgressOptIn` egress grant, so a
    /// remote call carrying a fallback cause can never reach the wire without
    /// a matching loud audit record — silent fallback is impossible by
    /// construction. Soft "the output looked bad"
    /// judgement is NOT a valid cause: that is undecidable (Rice) and belongs
    /// to acceptance tests, not this routing flag.
    #[arg(long, value_name = "CAUSE")]
    pub fallback_from_local: Option<String>,

    /// Actor class recording **who** dispatched this molecule — the
    /// anti-preemption lease.
    ///
    /// Accepts `human` (the default when the flag is absent — a direct
    /// operator invocation) or `runtime:<pid>` (the resident runtime
    /// `cs run` passes its own process id). The value is stamped onto the
    /// molecule's [`tackled_by`](cosmon_state::MoleculeData::tackled_by)
    /// field when the molecule flips to `Running`, so the walker can
    /// preserve a prior human claim: a human-claimed molecule is never
    /// raffled by the runtime, even if it briefly returns to `Pending` on a
    /// revision. This is `cs tackle`'s only role in the lease — recording
    /// the claim; honouring it is the walker's job.
    #[arg(long = "by", value_name = "ACTOR", default_value = "human")]
    pub by: String,

    /// Per-dispatch **harness setting** — `key=value`, repeatable
    /// (ADR-177 / issue #65).
    ///
    /// `--model` pins *which model* runs; this pins *how it runs*, by handing
    /// the pair to the adapter's own override channel:
    ///
    /// - `codex` → one `-c key=value` per entry, e.g.
    ///   `--harness model_reasoning_effort=high`. To pin the service tier for
    ///   this dispatch, use `--harness service_tier=default` for Standard
    ///   processing (**Fast off**), or `--harness service_tier=priority` for
    ///   Fast processing. `fast` is also accepted as the Fast spelling;
    ///   Fast availability depends on the selected model and account;
    /// - `claude` → `--<key> <value>` per entry, e.g. `--harness effort=xhigh`;
    /// - `agy` → `--<key> <value>` per entry, e.g. `--harness effort=high`.
    ///   agy refuses at launch an `--effort` that contradicts the effort
    ///   suffix of the pinned model id (`--model gemini-3.8-flash-high` with
    ///   `effort=low`); it applies neither;
    /// - any other adapter → the dispatch **fails at launch, naming the
    ///   adapter**. A setting is never silently dropped.
    ///
    /// # cosmon recognises no keys
    ///
    /// The pair is carried **verbatim** to the harness and logged verbatim as
    /// sent. cosmon never normalises a key, rewrites a value, or keeps an
    /// allowlist — an unknown key fails in the harness's own parser, at launch,
    /// loudly, which is where knowledge about that harness's keys lives and
    /// stays current. A key cosmon *recognised* would become public API carried
    /// in files on other people's disks, with no mechanism by which its removal
    /// could be announced.
    ///
    /// # Precedence, merged per key
    ///
    /// This flag → the executing step's `[steps.harness]` table → the harness's
    /// own config. Merged **key by key**, never wholesale: overriding one key
    /// leaves every other key the step pinned exactly where it was. Rank 3 is
    /// not a cosmon surface — cosmon passing no key is the only way the
    /// harness's own default can apply.
    ///
    /// # What the audit trail claims, and what it does not
    ///
    /// Each resolved key lands on `events.jsonl` as a
    /// `harness_setting_selected` line carrying its source, the realized argv
    /// fragment, the channel, the harness version and the launch status. That
    /// receipt is **ex-ante**: it records what cosmon *dispatched*, minted
    /// before the process exists. Paired with the harness's own echo, the
    /// strongest true sentence is *"cosmon requested E through channel C; the
    /// harness's own log reported E"* — a two-party agreement, not a proof of
    /// behaviour. Nothing here supports "the step **ran** at E".
    #[arg(long = "harness", value_name = "KEY=VALUE")]
    pub harness: Vec<String>,
}

/// Private payload for the detached local-worker transport.
///
/// The parent `cs tackle` serializes the fully resolved launch inputs before
/// it returns. This keeps adapter/model selection in the dispatch process and
/// gives the detached process exactly one job: run the already-authorized
/// local loop and publish its terminal transition.
#[derive(clap::Args)]
pub struct LocalWorkerArgs {
    #[arg(long, hide = true)]
    job: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LocalWorkerJob {
    adapter_name: String,
    worker_id: String,
    session_name: String,
    worktree_path: PathBuf,
    prompt: String,
    molecule_id: String,
    molecule_dir: PathBuf,
    state_dir: PathBuf,
    adapter_entry: Option<AdapterEntry>,
    preferred_model: Option<String>,
}

/// Maximum tmux session name length accepted by `--name`.
const MAX_SESSION_NAME_LEN: usize = 50;

/// Reconcile a snapshot taken before the dispatch claim with the winner.
fn refresh_after_dispatch_claim(
    store: &FileStore,
    prior: &MoleculeData,
    force: bool,
    tackled_by: &cosmon_core::tackle::TackledBy,
) -> anyhow::Result<MoleculeData> {
    let current = store.load_molecule(&prior.id)?;
    if !tackled_by.is_human()
        && (current.is_human_claimed()
            || current.tags.iter().any(|tag| tag.as_str() == "hold:pilot"))
    {
        return Err(anyhow::anyhow!(
            "cs tackle: runtime dispatch of {} refused: pilot holds the molecule",
            prior.id
        ));
    }
    if let Some(process) = current.process.as_ref() {
        if !force || current.process != prior.process {
            let adapter = process.adapter_name.as_deref().unwrap_or("unknown");
            let model = process
                .model
                .as_deref()
                .unwrap_or("adapter default (unrecorded)");
            return Err(anyhow::anyhow!(
                "cs tackle: dispatch claim lost for {}: winning worker {}, adapter {}, model {}",
                prior.id,
                process.worker_id,
                adapter,
                model
            ));
        }
    }
    if !current.status.is_alive() {
        return Err(anyhow::anyhow!(
            "molecule {} is {} — cannot tackle a terminal molecule",
            current.id,
            current.status
        ));
    }
    if current.status == MoleculeStatus::Running && current.process.is_none() && !force {
        return Err(anyhow::anyhow!(
            "cs tackle: molecule {} is already running without a worker process",
            current.id
        ));
    }
    Ok(current)
}

/// Outcome of `--if-needed` against a molecule that already has a dispatch.
#[derive(Debug, PartialEq, Eq)]
enum IfNeededVerdict {
    /// Live worker, and every explicitly passed adapter/model matches.
    AlreadyDispatched,
    /// The recorded worker is gone: the remedy is `--force`.
    DeadWorker,
    /// The caller asked for a different adapter or model: today's failure.
    Mismatch,
}

/// Decide `--if-needed` from the recorded dispatch, the caller's explicit
/// `--adapter` / `--model` (a value not passed is not compared) and whether the
/// recorded worker is alive. A mismatch outranks a dead worker, so a caller who
/// asked for something else always gets the unchanged claim-lost failure.
fn if_needed_verdict(
    process: &cosmon_core::process::MoleculeProcess,
    adapter: Option<&str>,
    model: Option<&str>,
    alive: bool,
) -> IfNeededVerdict {
    let adapter_ok = adapter.is_none_or(|a| process.adapter_name.as_deref() == Some(a));
    let model_ok = model.is_none_or(|m| process.model.as_deref() == Some(m));
    if !(adapter_ok && model_ok) {
        IfNeededVerdict::Mismatch
    } else if alive {
        IfNeededVerdict::AlreadyDispatched
    } else {
        IfNeededVerdict::DeadWorker
    }
}

/// Sanitize and validate a user-supplied session name.
///
/// Replaces disallowed characters with hyphens, collapses runs, trims
/// leading/trailing hyphens, lowercases, and caps at
/// [`MAX_SESSION_NAME_LEN`]. Errors when nothing meaningful remains.
fn sanitize_session_name(raw: &str) -> anyhow::Result<String> {
    let mut buf = String::with_capacity(raw.len());
    let mut last_dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            buf.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            buf.push('-');
            last_dash = true;
        }
    }
    let trimmed = buf.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!(
            "--name \"{raw}\" sanitises to an empty string"
        ));
    }
    if trimmed.len() > MAX_SESSION_NAME_LEN {
        return Err(anyhow::anyhow!(
            "--name must be at most {MAX_SESSION_NAME_LEN} chars (got {})",
            trimmed.len()
        ));
    }
    Ok(trimmed)
}

/// Execute the `tackle` command.
#[allow(clippy::too_many_lines)]
pub fn run(ctx: &Context, args: &Args) -> anyhow::Result<()> {
    run_with_transport(ctx, args, None)
}

// The injection is used by the real dispatch pipeline, including rollback and hooks.
#[allow(clippy::too_many_lines)]
fn run_with_transport(
    ctx: &Context,
    args: &Args,
    injected: Option<&dyn TransportBackend>,
) -> anyhow::Result<()> {
    // NOTE — no consent hook here, deliberately (ADR-163, invariant §8w).
    // `cs tackle` carried the first-run `opt-in-share` prompt until
    // 2026-07-27. Dispatch is precisely the path an orchestrator wraps in
    // `OUT="$(cs tackle …)"`, so a question asked here prints into a
    // captured variable while stdin is still the inherited terminal: no
    // keystroke can arrive and no output can warn. A tester's container run
    // hung the full 240s on it and spawned nothing. The question now lives
    // on `cs init` and on `cs opt-in-share` invoked alone — both explicitly
    // interactive moments. Nothing on this path may block on a human.

    // Command-scope leg of the dispatch profile (COSMON #26-C). The spawn's own
    // clock starts inside `spawn_claude_and_prompt` and therefore cannot see
    // what `cs tackle` spends before and after it — which is where the residual
    // seconds of a dispatch turned out to live.
    let cmd_t0 = std::time::Instant::now();
    tracing::info!(
        target: "cosmon::dispatch", phase = "tackle.enter", elapsed_ms = 0_u64,
        "dispatch stage"
    );

    let transport_selection = super::worker_transport::resolve(ctx)?;
    if let Some(backend) = injected {
        anyhow::ensure!(
            backend.supports_command_sessions(),
            "transport command-session capability unavailable"
        );
    }

    // Guard: require project identity before touching transport.
    super::require_project_identity(ctx)?;

    let state_dir = ctx.config.clone().unwrap_or_else(super::default_state_dir);
    let store = FileStore::new(&state_dir);

    // Anti-preemption lease (task-20260531-a12f): parse the actor class
    // *before* any side effect so a malformed `--by` aborts fail-fast. The
    // default is `human` (a direct operator invocation); the resident
    // runtime passes `--by runtime:<pid>`. This value is the only thing
    // `cs tackle` contributes to the lease — it records the claim; the
    // walker (`cs run`) honours it.
    let tackled_by: cosmon_core::tackle::TackledBy = args
        .by
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid --by value: {e}"))?;

    // 1. Resolve molecule (exact, prefix, or fuzzy).
    let mut mol = resolve_molecule(&store, &args.molecule)?;
    let mol_id = mol.id.clone();

    let pinned_molecules = cosmon_state::transport_pin::pinned_molecules(&state_dir)?;
    anyhow::ensure!(!pinned_molecules.contains(&mol.id),
        "recorded Codex Exec dispatch has no qualified continuation; missing process identity cannot authorize a replacement launch");

    anyhow::ensure!(mol.process.as_ref().is_none_or(|process| process.transport.is_none()),
        "Codex Exec already has a durable launch binding; observe/control that incarnation with cs terminal or cs purge --force, then explicitly resolve the existing dispatch before a new launch; --force cannot adopt or replace it");

    // Guard: only tackle alive molecules.
    if !mol.status.is_alive() {
        return Err(anyhow::anyhow!(
            "molecule {} is {} — cannot tackle a terminal molecule",
            mol_id,
            mol.status
        ));
    }

    // The operator and resident runtime share this admission boundary. A
    // terminal failure is still an unsatisfied prerequisite; branch selection
    // below must never turn a collapsed or frozen blocker into permission to
    // dispatch its dependent.
    for blocker_id in mol.blocked_by() {
        match store.load_molecule(blocker_id) {
            Ok(blocker) if !blocker.status.satisfies_blocked_by() => {
                return Err(anyhow::anyhow!(
                    "molecule {} is blocked by {} ({}) — complete the blocker, or collapse and re-nucleate the dependent with a new --blocked-by edge",
                    mol_id,
                    blocker_id,
                    blocker.status
                ));
            }
            Ok(_) => {}
            Err(cosmon_core::error::CosmonError::MoleculeNotFound(_)) => {
                return Err(anyhow::anyhow!(
                    "molecule {mol_id} is blocked by {blocker_id} (record missing) — restore the blocker or re-nucleate the dependent with a valid --blocked-by edge"
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }

    // Root-spawn refusal, hoisted to the entry (COSMON-DEV #20, reported
    // against v0.4.0 by @jdthaler).
    //
    // The refusal itself was correct and its ordering guarantees were real —
    // it preceded the worker session and it preceded the cognitive probe. What
    // it did not precede was **provisioning**, because it lived inside
    // `spawn_claude_and_prompt`, seven thousand lines down. So one stray
    // `sudo cs tackle` on the galaxy the container guide describes exited 1,
    // spawned nothing, and still left root-owned: the Claude config home's
    // `.claude.json` and `settings.json`, the galaxy's `.worktrees/`, the
    // repository's `config` and `packed-refs`, and `fleet.json` /
    // `fleet.runtime.json`. The single deterministic consequence, isolated by
    // the reporter one variable at a time, is that the DOCUMENTED non-root
    // dispatch then dies with `mkdir: Permission denied` on `.worktrees/` and
    // the molecule times out `pending`. A refusal that exists to stop root from
    // creating resources a worker must own was doing precisely that.
    //
    // Hoisting it here makes the existing guarantee STRICTLY stronger rather
    // than moving it sideways: everything the deep gate preceded, this
    // precedes too, plus every write. Only two pure reads run above it — the
    // config-identity load and the molecule load — and the test
    // `a_refused_root_dispatch_adds_no_path_and_changes_no_ownership_or_mode`
    // is what pins that they stay pure.
    //
    // The deep gate in `spawn_claude_and_prompt` is deliberately NOT removed.
    // It is the one the transport spawn path (`cs thaw`, the patrol respawn
    // backstop) reaches, and it is where the demote-provisioning funnel lives;
    // deleting it to avoid a duplicate would reopen the CLI-vs-transport
    // asymmetry that produced defects A1 and A3. Under `cs tackle` it is now
    // unreachable on the refuse arm, which is the point.
    let env_lookup = |k: &str| std::env::var(k).ok();
    if let cosmon_core::root_spawn_policy::RootSpawnDecision::Refuse { reason } =
        cosmon_core::root_spawn_policy::decide_root_spawn(
            cosmon_core::root_spawn_policy::effective_dispatch_uid(
                nix::unistd::Uid::effective().as_raw(),
                env_lookup,
            ),
            cosmon_core::root_spawn_policy::resolve_demote_target(env_lookup),
        )
    {
        record_root_spawn_refusal(&mol_id, None, &reason);
        return Err(root_spawn_refusal_error(&mol_id, &reason));
    }

    // Gödel self-reference guards: refuse dispatch when the calling
    // session is a broker or when spawn depth exceeds the configured
    // maximum. These are structural halting conditions — no override flag.
    super::guard::refuse_broker_spawn(&env_lookup)?;
    let sr_config = {
        let cfg_path = cosmon_filestore::resolve_config_path(None);
        cosmon_filestore::load_project_config(&cfg_path)
            .unwrap_or_default()
            .self_reference_guard
    };
    super::guard::refuse_excessive_depth(&env_lookup, sr_config.max_depth)?;

    // ADR-168 §D6 — authority guard. On a mission under co-pilotage, only the
    // lease holder may dispatch it. Silent on every mission without a lease,
    // which is every molecule until an operator grants one.
    super::guard::refuse_unleased_pilot_gesture(
        &ctx.state_dir(),
        &mol_id,
        "cs tackle",
        &env_lookup,
    )?;

    // Convoy-cascade prophylaxis (warn-level): if the target is pending,
    // stale (>2h), and carries no `temp:*` tag, emit a stderr nag. Does
    // not refuse dispatch — the operator may legitimately resurrect a
    // forgotten pending, but they must see what they are doing.
    super::guard::warn_if_stale_untagged(&mol);

    // ADR-085 §M4 — stress-test seal gate (Layer 1).
    //
    // Refuse dispatch on a `--class stress-test` molecule that is missing
    // any of: `prior.md`, `prior.b3`, or a matching `SealAttested` event.
    // `--bypass-seal --bypass-reason "<…>"` overrides the refusal but
    // mints a typed `BypassReceipt` + `SealBypassed` event so the override
    // is durably auditable.
    enforce_stress_test_seal(
        &store,
        &state_dir,
        &mol,
        args.bypass_seal,
        args.bypass_reason.as_deref(),
    )?;

    // Unified dispatch (delib-20260426-1bcd #2 / task-20260426-c33f):
    // `cs tackle` is *always* a leaf dispatch. It never inspects the
    // molecule's outgoing `Blocks` edges, never auto-spawns a resident
    // runtime, never prints a fan-out banner. Walking a DAG of N≥1
    // nodes is exclusively `cs run`'s perimeter. The two paths
    // (auto-detect + `--leaf` escape hatch) collapsed into a single
    // verb because `--leaf` had become a reflex — when the "edge case"
    // flag is the operator's default, the auto-detection is inverted.
    //
    // `--leaf` is still accepted (silent no-op) and `--force-runtime`
    // is accepted with a deprecation warning during a one-month grace
    // window so existing scripts and muscle memory keep working.
    if args.force_runtime {
        eprintln!(
            "warning: `cs tackle --force-runtime` is deprecated and now a no-op. \
             `cs tackle` no longer routes to runtime mode; pass --force-runtime \
             to `cs run` instead to override the backlog-sanity guard."
        );
    }

    // Admission (ADR-190 D2) applies to spawns before any worktree, branch or
    // session is created. Ordinary tackle keeps its pre-claim admission check.
    // A caller using --if-needed may already have the worker it requested.
    let enforce_admission = || -> anyhow::Result<()> {
        let admission_config =
            cosmon_filestore::load_project_config(&super::resolve_config_from_context(ctx))
                .unwrap_or_default()
                .admission;
        if admission_config.is_enabled() {
            let fallback;
            let liveness: &dyn TransportBackend = if let Some(backend) = injected {
                backend
            } else {
                fallback = TmuxBackend::new(super::tmux_socket_name(ctx));
                &fallback
            };
            let worktrees_root = find_repo_root()?.join(".worktrees");
            super::spawn_admission::enforce(
                &admission_config,
                &store,
                liveness,
                &super::spawn_admission::DfProbe,
                &mol_id,
                &worktrees_root,
                &mut |msg| eprintln!("{msg}"),
            )?;
        }
        Ok(())
    };
    if !args.dry_run && !args.if_needed {
        enforce_admission()?;
    }

    // Claim the molecule before resolving its adapter or model. The resident
    // runtime shells out to this same command, so the lock serializes both
    // contenders through the recorded spawn verdict. A dry run has no spawn
    // to claim. Re-read after waiting: the snapshot above may be stale.
    let dispatch_claim = if args.dry_run {
        None
    } else {
        Some(store.acquire_dispatch_lock(&mol_id)?)
    };
    if dispatch_claim.is_some() && args.if_needed {
        let current = store.load_molecule(&mol_id)?;
        let pilot_held = !tackled_by.is_human()
            && (current.is_human_claimed()
                || current.tags.iter().any(|tag| tag.as_str() == "hold:pilot"));
        if let (Some(process), false) = (current.process.as_ref(), pilot_held) {
            // The same liveness check `--force` relies on below.
            let fallback;
            let liveness: &dyn TransportBackend = if let Some(backend) = injected {
                backend
            } else {
                fallback = TmuxBackend::new(super::tmux_socket_name(ctx));
                &fallback
            };
            let alive = liveness.is_alive(&process.worker_id).unwrap_or(false);
            let adapter = process.adapter_name.as_deref().unwrap_or("unknown");
            let model = process
                .model
                .as_deref()
                .unwrap_or("adapter default (unrecorded)");
            match if_needed_verdict(
                process,
                args.adapter.as_deref(),
                args.model.as_deref(),
                alive,
            ) {
                IfNeededVerdict::AlreadyDispatched => {
                    if ctx.json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "command": "tackle",
                                "molecule_id": mol_id.as_str(),
                                "already_dispatched": true,
                                "session": process.worker_id.to_string(),
                                "adapter": adapter,
                                "model": model,
                            })
                        );
                    } else {
                        println!(
                            "already dispatched to {} (adapter {adapter}, model {model})",
                            process.worker_id
                        );
                    }
                    return Ok(());
                }
                IfNeededVerdict::DeadWorker => {
                    return Err(anyhow::anyhow!(
                        "cs tackle: dispatch claim lost for {}: winning worker {}, adapter {}, \
                         model {} — that worker is not alive; rerun with --force to reclaim it",
                        mol_id,
                        process.worker_id,
                        adapter,
                        model
                    ));
                }
                IfNeededVerdict::Mismatch => {}
            }
        }
    }
    if dispatch_claim.is_some() {
        mol = refresh_after_dispatch_claim(&store, &mol, args.force, &tackled_by)?;
        if args.if_needed {
            enforce_admission()?;
        }
    }
    // Read the foreign record at the dispatch boundary as well as in the
    // resident frontier. A mount or state record can disappear between them.
    if let Some(blocker) = mol
        .typed_links
        .iter()
        .filter_map(cosmon_core::interaction::MoleculeLink::cross_galaxy_blocked_by_source)
        .find(|source| !super::cross_galaxy::blocker_has_landed(source))
    {
        anyhow::bail!(
            "molecule {mol_id} is blocked by {blocker} — no completed and landed blocker was verified; inspect the edge with cs deps {mol_id}"
        );
    }

    // 2. Load formula for context.
    //
    //    An id that does not resolve is *not* the same as a formula that pins
    //    nothing (task-20260725-eb3b). The molecule stores its formula by id
    //    and this resolves it against the mission project's
    //    `.cosmon/formulas/` — so a spore whose own formulas were never
    //    installed there loses every per-step adapter/model pin it declares.
    //    That used to be silent: `Option::None`, then a `Default` fallback
    //    whose reason read "no formula-step model pin", which is a sentence
    //    about a formula that was never found. Keep the reason, say it once on
    //    stderr, and carry it into the recorded selection sources below.
    let formula_resolution = resolve_formula_for_molecule(&mol);
    let formula_absence = formula_resolution.absence_reason(mol.formula_id.as_str());
    if let Some(reason) = formula_absence.as_deref() {
        eprintln!("warning: {reason}");
    }
    let formula = formula_resolution.into_formula();

    // Briefless-molecule guard (task-20260711-919a). Refuse to dispatch a
    // molecule whose formula declares required, default-free variables that
    // are now missing or blank — a worker would spawn with an empty Mission.
    // This is the dispatch chokepoint shared by manual `cs tackle` and the
    // runtime's `cs run` (which calls `cs tackle`), so one refusal covers
    // both. Load-bearing for the observed pathology: empty-topic `task-work`
    // molecules dispatched after a `cs reconcile` cleared their variables.
    // Corollary of the frontier stuck-frozen fix (9b86) — ready ≠ dispatchable.
    super::guard::refuse_briefless_dispatch(&mol, formula.as_ref())?;

    // Gate routing: if the current step has a `command` field, execute the
    // shell command directly instead of launching a Claude worker. If it has
    // a `native` field, call the registered Rust function. If it has a
    // `[steps.query]` block, evaluate the typed query. If it has `[steps.llm]`,
    // run the checkpointed LLM step. Each path bypasses TransportBackend
    // entirely — no tmux, no worktree session.
    if let Some(ref formula) = formula {
        if let Some(step) = formula.steps.get(mol.current_step) {
            if step.is_gate() {
                return execute_gate(ctx, &store, mol, formula, step);
            }
            if step.is_query() {
                return execute_query(ctx, &store, mol, formula, step);
            }
            if step.is_llm() {
                return execute_llm(ctx, &store, mol, formula, step);
            }
            if step.is_native() {
                // Cascade: native steps are cheap in-process calls, so drain
                // every consecutive native step in one invocation rather than
                // requiring one `cs tackle` per step. Stops at the first
                // non-native step, at molecule completion, or on failure.
                execute_native(ctx, &store, mol, formula, step)?;
                loop {
                    let current = store.load_molecule(&mol_id)?;
                    if !current.status.is_alive() || current.status != MoleculeStatus::Running {
                        return Ok(());
                    }
                    let Some(next_step) = formula.steps.get(current.current_step) else {
                        return Ok(());
                    };
                    if !next_step.is_native() {
                        return Ok(());
                    }
                    execute_native(ctx, &store, current, formula, next_step)?;
                }
            }
        }
    }

    // 2b. Base branch — validated FIRST, ahead of every adapter probe
    //     (task-20260726-da99). `--base` names the trunk this molecule's work
    //     belongs to; asking git whether `refs/heads/<branch>` exists is
    //     deterministic, instantaneous and free of side effects, whereas the
    //     adapter preflight below dials a live backend over the network. When
    //     a cheap certain refusal sits behind an expensive uncertain one, the
    //     refusal the operator actually gets depends on which services happen
    //     to be up on the machine — which is how `cs tackle --base <typo>`
    //     came to answer "ollama is unreachable" on a CI runner and "no such
    //     branch" on a developer laptop, for the same command.
    //
    //     Same discipline the model-budget gate already applies just below:
    //     the strong-dispatch decision is taken ex ante from local state,
    //     *before* the availability probe, precisely so that a refusal never
    //     depends on a reachable service.
    //
    //     The resolved base is only *persisted* on the molecule later (step
    //     7a), once the dispatch has cleared every gate — validating early
    //     and writing late keeps a refused tackle side-effect-free.
    //
    //     `find_repo_root()` is called here **only when `--base` was given**.
    //     A bare `cs tackle --dry-run` renders a prompt and dispatches nothing,
    //     and is deliberately runnable outside a git repo (`local_model_selection`
    //     pins that); hoisting the repo probe unconditionally would have made
    //     the dry run demand a repository it never uses. With no `--base`, the
    //     molecule simply keeps whatever base a previous tackle persisted —
    //     the same value `resolve_tackle_base` returns for `requested = None`.
    let base_branch = match args.base.as_deref() {
        Some(requested) => {
            let repo_root = find_repo_root()?;
            resolve_tackle_base(&repo_root, Some(requested), mol.base_branch.clone())?
        }
        None => mol.base_branch.clone(),
    };

    // 2c. Reviewed-tree pin — the seat's worktree must carry the artefact the
    //     contract convened it to review, or it must not launch.
    //
    //     Placed HERE, beside the base-branch validation and ahead of every
    //     adapter probe, for the reason 2b gives: a dispatch that cannot be
    //     satisfied should cost no worktree, no pane and no paid probe. It runs
    //     under `--dry-run` too — a dry run is exactly where an operator wants
    //     to learn the pin cannot be met.
    //
    //     Measured 2026-07-28 (converge-20260728-7161): the committee wrote a
    //     pinned reviewed head/tree into each seat's contract and this command
    //     built the seat's worktree from the HEAD of whatever worktree the
    //     operator tackled FROM. Same command, same pin, two dispatch cwds, two
    //     different reviewed artefacts — one seat collapsed on the mismatch and
    //     a second declared a tree it did not have, in the file the release gate
    //     reads. The pin never entered the decision.
    let reviewed_start_point = resolve_reviewed_tree_pin(&mol)?;

    // 3. Load project config (.cosmon/config.toml).
    let config_path = super::resolve_config_from_context(ctx);
    let project_config = cosmon_filestore::load_project_config(&config_path)?;

    // 3a. Resolve the Worker-Spawn Port Adapter (ADR-097 / C6).
    //
    //     Resolution order (Q5a, task-20260530-c089): --adapter flag →
    //     formula step `adapter = "<name>"` → [adapters.default] in config →
    //     built-in "local" floor. An unknown name aborts with a typed
    //     AdapterNotFound *before* any worktree / tmux side effect lands —
    //     fail-fast on a bad flag.
    //
    //     The formula-step source lets a workflow step pin a specific
    //     adapter (e.g. a deep-think panel needs frontier reasoning) above
    //     the galaxy default but below the operator's explicit flag. We only
    //     reach this block for a worker-spawn step: gate / native / query /
    //     llm steps returned earlier (those execution kinds bypass the
    //     Adapter seam), so the step we read here is always a spawn step.
    //
    //     `AdapterSelected` is emitted here, before the dry-run
    //     short-circuit, so the trace is non-empty on every
    //     Adapter-bound `cs tackle` invocation (including dry-runs
    //     used by integration tests).
    // Q5a extension (task-20260531-c99e): two operator-preference tiers
    // layered into the chain — a session-scoped env hammer
    // ($COSMON_DEFAULT_ADAPTER) above both config files, and a global
    // ~/.config/cosmon/config.toml [adapters.default] below the per-galaxy
    // config but above the built-in floor. Both are best-effort reads; a
    // missing or garbled file falls through, it never aborts dispatch.
    //
    // The env/config *reads* stay here (they are effects); the resolution
    // itself — both resolution chains, registry validation, the ADR-103
    // ownership axis — is the pure decision half extracted to
    // `cosmon_core::tackle_plan` (issue #54 / U4). The per-step
    // adapter/model pins are read from the formula inside the resolver.
    let env_default = std::env::var("COSMON_DEFAULT_ADAPTER").ok();
    let env_model = env_default_model();
    let global_cfg_path = global_adapter_config_path();
    let global_adapters = load_global_adapters(&global_cfg_path);
    // Compose the full dispatch registry: built-in Adapter names ∪ TOML
    // `[adapters]` extras. ADR-099 / TS-0 — `validate_adapter_name`
    // returns a [`ValidatedAdapterName`] whose only consumer is the
    // spawn seam, so any future addition to the tackle chain that
    // bypasses this gate stops compiling.
    // ADR-100 R2 wave 2: `openai` is a built-in adapter alongside claude/aider.
    // `anthropic` is the wave-3 stub — registered so validate_adapter_name names
    // it in the diagnostic on `--adapter anthropic`, but spawn_and_prompt
    // refuses with the typed "not yet implemented" diagnostic the stub carries.
    // C3 (`task-20260519-a226`, `delib-20260519-a20b`): `llama-cpp` is the
    // canonical name for the in-process llama.cpp adapter; `llama` is the
    // legacy alias preserved for operator vocabulary. The dispatch registry
    // must list the adapter name independently of the `llama` cargo
    // feature — `validate_adapter_name` is feature-flag oblivious, and a
    // missing `LlamaProvider` surfaces downstream as a typed
    // `FeatureNotCompiled` rather than as `UnknownAdapter` (ADR-100 R2,
    // tolnay rule #6).
    //
    // The built-in half is **read from** `spawn_seam::built_in_adapter_names`,
    // never re-typed here. It used to be a literal `vec![…]` of the same ten
    // names, and a second inventory is a first inventory that will one day
    // disagree: `cs adapters list` projects the canonical list, and
    // `RosterSpec::resolved` refuses a committee seat whose adapter is in
    // neither the canonical list nor TOML. A name added to the literal and not
    // to the canonical list would dispatch and be unrosterable; a name added
    // to the canonical list and not to the literal would be rosterable and
    // undispatchable. Neither can happen while there is one list.
    //
    // The per-adapter history that lived in the literal's comments (codex —
    // Gap#5 `task-20260615-df30`; opencode — `task-20260615-556a` / ADR-125;
    // `local` — `task-20260530-821f`; `ollama` — `task-20260707-7d27` hole #1)
    // is on the rows of `BUILT_IN_AXES`, beside the names it explains.
    // Parse `--harness k=v` before the chain runs, so a malformed pair aborts
    // fail-fast with the grammar rather than being carried to a harness that
    // would reject it far less legibly (ADR-177 / #65).
    let harness_flag = cosmon_core::harness_settings::parse_harness_flags(&args.harness)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let selection = match cosmon_core::tackle_plan::resolve_selection(
        &cosmon_core::tackle_plan::SelectionRequest {
            adapter_flag: args.adapter.as_deref(),
            molecule_adapter: mol.adapter.as_deref(),
            model_flag: args.model.as_deref(),
            molecule_model: mol.model_recommendation(),
            formula: formula.as_ref(),
            current_step: mol.current_step,
            env_default_adapter: env_default.as_deref(),
            env_default_model: env_model.as_ref().map(|(v, k)| (v.as_str(), *k)),
            project_adapters: project_config.adapters.as_ref(),
            config_path: &config_path,
            global_adapters: global_adapters.as_ref(),
            global_config_path: &global_cfg_path,
            formula_absence: formula_absence.as_deref(),
            harness_flag: &harness_flag,
        },
    ) {
        Ok(selection) => selection,
        Err(e) => return Err(anyhow::anyhow!("{e}")),
    };
    let cosmon_core::tackle_plan::TackleSelection {
        adapter,
        adapter_source,
        supervision,
        loop_ownership,
        ownership_warning,
        mut preferred_model,
        mut model_source,
        harness,
    } = selection;
    let socket = super::tmux_socket_name(ctx);
    let backend = TmuxBackend::new(&socket);
    let pin_transport = adapter.as_str() == "codex"
        && project_config
            .adapters
            .as_ref()
            .and_then(|cfg| cfg.entry("codex"))
            .and_then(|entry| entry.mode.as_deref())
            .is_some_and(|mode| mode.eq_ignore_ascii_case("exec"));
    if transport_selection.backend == cosmon_core::transport_selection::TransportKind::Herdr {
        let receipts = project_config
            .adapters
            .as_ref()
            .and_then(|cfg| cfg.entry("codex"))
            .and_then(|entry| entry.worker_exit_receipts)
            == Some(true);
        anyhow::ensure!(pin_transport && receipts, "Herdr requires Codex Exec with worker_exit_receipts = true; Interactive and other adapters are unsupported");
    }
    let composed = super::worker_transport::compose(transport_selection.backend, &socket)?;
    let selected_backend: &dyn TransportBackend = injected.unwrap_or(&composed);
    if pin_transport && !args.dry_run {
        let addressed_root = config_path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| anyhow::anyhow!("Codex Exec requires a project-local config"))?
            .canonicalize()?;
        anyhow::ensure!(find_repo_root()?.canonicalize()? == addressed_root,
            "Codex Exec dispatch must run from the galaxy addressed by --config; refusing cross-project Git effects");
    }
    anyhow::ensure!(
        !pin_transport || selected_backend.supports_command_sessions(),
        "transport lacks the command-session/creation-identity capability required by Codex Exec"
    );
    super::worker_supervise::check_configuration(
        adapter.as_str(),
        project_config
            .adapters
            .as_ref()
            .and_then(|cfg| cfg.entry(adapter.as_str())),
        &store.molecule_dir(&mol_id),
    )?;
    // Capability-aware formula gate (noogram/cosmon #4 clause 2). The
    // formula declares what its steps need of a worker
    // (`requires_capabilities = ["shell", "vcs"]`); refuse here when the
    // just-resolved adapter cannot provide it.
    //
    // Placed at the first point where both halves of the question are
    // known — the formula was loaded above, the adapter is resolved on the
    // line before — and deliberately *ahead* of the model chain, the
    // strong-dispatch ceiling and the Ollama preflight. Same discipline as
    // the base-branch check at 2b: a cheap, certain, purely-local refusal
    // must not sit behind an expensive uncertain one, or which refusal the
    // operator gets depends on which services happen to be up. And no
    // worktree, pane or paid probe is spent on a dispatch that cannot work,
    // so the molecule stays pending and re-tacklable with zero cleanup.
    //
    // It fires under `--dry-run` too: a dry run is precisely where an
    // operator wants to learn that this pairing is refused.
    super::guard::refuse_incapable_adapter_dispatch(&mol, formula.as_ref(), adapter.as_str())?;

    // ADR-103: the ownership axis was resolved with the selection; an
    // unrecognised `[adapters.<name>].ownership` value is carried out of
    // the pure resolver as data and surfaced here — after the capability
    // refusal, exactly where the inline warning used to print.
    if let Some(warning) = ownership_warning.as_deref() {
        eprintln!("{warning}");
    }
    // Best-effort: a write failure on `events.jsonl` must not block
    // dispatch (same discipline as the four WS-1..WS-5 helpers).
    emit_adapter_selected(
        &state_dir,
        &mol_id,
        adapter.as_str(),
        adapter_source.clone(),
        args.role_hint.as_deref(),
        loop_ownership,
    );

    // 3a''. Resolve the per-molecule model pin (delib-20260704-b476 C1).
    //
    //     The model axis is the structural sibling of the adapter axis:
    //     `resolve_model_selection` walks the same six-level chain, scoped
    //     to the just-resolved `adapter` (a model id only has meaning inside
    //     its adapter, so the config tiers read
    //     `[adapters.<name>].default_model`). The result is an
    //     `Option<String>` — `None` when nothing pinned a model, in which
    //     case cosmon injects no `ANTHROPIC_MODEL` and the adapter's own
    //     default applies (von-neumann's floor, byte-identical to the
    //     pre-C1 no-pin path). The env tier honours `$COSMON_DEFAULT_MODEL`
    //     first and the legacy `$ANTHROPIC_MODEL` (the rpp-adapter carrier)
    //     second, so the existing rpp dispatch path keeps its model pin.
    //
    //     Strong is never inherited: a strong model is reachable only from
    //     `--model` or a formula-step pin (the safe-default guard that
    //     rejects a *strong* config/env default lands in C4). The
    //     `ModelSelectionSource` is carried forward for the typed
    //     `ModelSelected` event (C2), emitted just below. The chain itself
    //     ran inside `resolve_selection` above; `preferred_model` /
    //     `model_source` are its (still ungated) outputs.

    // 3a''-C4. Fail-closed strong-dispatch ceiling + safe-default guard
    //     (delib-20260704-b476 C4, carnot's safety property + kahneman's
    //     Ghost A/B). Runs *before* the C2 attribution event so the event
    //     records the *effective* (possibly downgraded) model, and *before*
    //     any worktree / tmux side effect so an abort is fail-fast.
    //
    //     Two guards, folded into `strong_gate`:
    //     - **Safe-default (Ghost A/B):** a *strong* model reached from a
    //       config/env *default* (not `--model` / formula-pin) is dropped to
    //       the safe floor — strong is only reachable from a positive
    //       per-molecule act. No `ModelCeilingHit` is minted (this is the
    //       structural guard, not a budget hit); the downgrade is loud on
    //       stderr and the C2 event now carries `source = default`.
    //     - **Ceiling (carnot):** the (K+1)th strong dispatch inside the
    //       rolling window fails closed — downgrade to the floor or abort,
    //       per `[model_budget] on_overflow`. The running count is a fold over
    //       `events.jsonl` (`load_strong_dispatch_records`), never a counter
    //       file. Absent `[model_budget]` (cap `None`) → no ceiling, honour
    //       the pin (opt-in per galaxy, byte-identical to today).
    //
    //     Non-strong pins (the common path) skip every branch: no log read,
    //     no counting, no guard.
    let current_strong_set = adapter_strong_set(
        project_config.adapters.as_ref(),
        global_adapters.as_ref(),
        adapter.as_str(),
    );
    let current_is_strong = preferred_model
        .as_deref()
        .is_some_and(|m| cosmon_core::model_budget::is_strong_model(&current_strong_set, m));
    if current_is_strong {
        let budget = &project_config.model_budget;
        let now = chrono::Utc::now();
        let window = chrono::Duration::hours(i64::from(budget.window_hours));
        // Fold the local log for the in-window strong count, but keep the
        // `unreadable → Unavailable` distinction so the ceiling fails CLOSED on
        // an unreadable log rather than treating it as a zero count.
        let history = match load_strong_dispatch_records(&state_dir) {
            Ok(records) => {
                let strong_count = cosmon_core::model_budget::count_strong_in_window(
                    &records,
                    now,
                    window,
                    |adapter_name, model| {
                        let set = adapter_strong_set(
                            project_config.adapters.as_ref(),
                            global_adapters.as_ref(),
                            adapter_name,
                        );
                        cosmon_core::model_budget::is_strong_model(&set, model)
                    },
                );
                cosmon_core::model_budget::LocalHistory::Counted(strong_count)
            }
            Err(()) => cosmon_core::model_budget::LocalHistory::Unavailable,
        };
        match cosmon_core::model_budget::strong_gate_with_history(
            true,
            &model_source,
            history,
            budget.strong_dispatch_cap,
            budget.on_overflow,
        ) {
            // Not reachable (`current_is_strong` is true), but total-match by
            // design so a future gate variant is a compile error, not a silent
            // fall-through.
            cosmon_core::model_budget::StrongGate::NotStrong
            | cosmon_core::model_budget::StrongGate::AllowStrong => {}
            cosmon_core::model_budget::StrongGate::Downgrade { reason } => {
                let refused = preferred_model.take().unwrap_or_default();
                let fallback_reason = match reason {
                    cosmon_core::model_budget::DowngradeReason::NonPositiveSource => {
                        eprintln!(
                            "cs tackle: safe-default guard — '{refused}' is a strong \
                             model but was reached from a config/env default, not \
                             --model / a formula-pin; dropping to the adapter's own \
                             default (strong is reachable only from a positive \
                             per-molecule act)."
                        );
                        format!(
                            "safe-default guard: strong model '{refused}' reached from \
                             a non-positive source (config/env default); strong is \
                             reachable only from --model or a formula-step pin"
                        )
                    }
                    cosmon_core::model_budget::DowngradeReason::CeilingReached {
                        strong_count,
                        cap,
                    } => {
                        emit_model_ceiling_hit(
                            &state_dir,
                            &mol_id,
                            adapter.as_str(),
                            &refused,
                            strong_count,
                            cap,
                            budget.window_hours,
                            CeilingAction::Downgraded,
                        );
                        eprintln!(
                            "cs tackle: model budget ceiling — {strong_count} strong \
                             dispatch(es) in the last {}h ≥ cap {cap}; downgrading \
                             '{refused}' to the adapter's own default (on_overflow = \
                             downgrade).",
                            budget.window_hours
                        );
                        format!(
                            "model budget ceiling: {strong_count} strong dispatch(es) \
                             in the last {}h ≥ cap {cap}; strong pin '{refused}' \
                             downgraded to the floor",
                            budget.window_hours
                        )
                    }
                    cosmon_core::model_budget::DowngradeReason::HistoryUnavailable { cap } => {
                        eprintln!(
                            "cs tackle: model budget ceiling — local strong-dispatch \
                             history is unreadable, so the in-window count is unknown; \
                             failing closed and downgrading '{refused}' to the adapter's \
                             own default (cap {cap}, on_overflow = downgrade). Fix the \
                             events.jsonl permissions/corruption to route strong again."
                        );
                        format!(
                            "model budget ceiling: local strong-dispatch history \
                             unreadable (unknown count); strong pin '{refused}' \
                             downgraded to the floor (fail-closed, cap {cap})"
                        )
                    }
                };
                model_source = ModelSelectionSource::Default { fallback_reason };
            }
            cosmon_core::model_budget::StrongGate::AbortHistoryUnavailable { cap } => {
                let refused = preferred_model.as_deref().unwrap_or_default().to_owned();
                return Err(anyhow::anyhow!(
                    "model budget ceiling: local strong-dispatch history is unreadable, \
                     so the in-window count is unknown; refusing to spawn strong model \
                     '{refused}' (cap {cap}, on_overflow = abort). Failing closed rather \
                     than route on an unknown count — fix events.jsonl \
                     permissions/corruption, or lower the pin.",
                ));
            }
            cosmon_core::model_budget::StrongGate::Abort { strong_count, cap } => {
                let refused = preferred_model.as_deref().unwrap_or_default().to_owned();
                emit_model_ceiling_hit(
                    &state_dir,
                    &mol_id,
                    adapter.as_str(),
                    &refused,
                    strong_count,
                    cap,
                    budget.window_hours,
                    CeilingAction::Aborted,
                );
                return Err(anyhow::anyhow!(
                    "model budget ceiling reached: {strong_count} strong dispatch(es) \
                     in the last {}h ≥ cap {cap}; refusing to spawn strong model \
                     '{refused}' (on_overflow = abort). Downgrade the pin, widen \
                     [model_budget].strong_dispatch_cap, or wait for the window to roll.",
                    budget.window_hours
                ));
            }
        }
    }

    // 3a''-C5a. Fail-closed (adapter, model) composition gate.
    //
    //     Everything above resolves each axis. Nothing above asks whether the
    //     resolved pair can run. Issue #89 reproduced the consequence on a
    //     force re-tackle: the formula's `claude-*` pin beat model defaults,
    //     the project's Codex adapter default won the other axis, Codex
    //     rejected the pair after launch, and the worker sat idle.
    //
    //     The refusal is DERIVED, never tabulated: the adapter's family comes
    //     from its `base_url` (else its name lineage) and the model's from its
    //     id prefix, through the same resolution the ADR-147 diversity floor
    //     already uses. So a new `gpt-…` or `claude-…` needs no edit here, and
    //     anything not resolvable to a named vendor — a local endpoint, an
    //     undeclared adapter, an unrecognised id — returns `NotChecked` and is
    //     passed through. Refusing unknowns would break self-hosted endpoints;
    //     refusing a decidable mismatch prevents the known idle-worker state.
    //
    //     Placed before the C2 attribution event and every worktree/tmux side
    //     effect, so a bad pair leaves the molecule re-tacklable and spends no
    //     worker slot.
    if let Some(model) = preferred_model.as_deref() {
        let composition = cosmon_core::provider_diversity::classify_model_composition(
            project_config.adapters.as_ref(),
            adapter.as_str(),
            model,
        );
        if let cosmon_core::provider_diversity::ModelComposition::Incoherent {
            adapter_family,
            model_family,
        } = &composition
        {
            return Err(anyhow::anyhow!(
                "cs tackle: refusing to dispatch molecule {} — adapter '{}' \
                 cannot run pinned model '{model}': the adapter resolves to the \
                 '{adapter_family}' family and the model to '{model_family}'. \
                 Dispatching would let the adapter reject the model after spawn \
                 and leave an idle worker. The pin came from {}. Select a \
                 {adapter_family} model or a {model_family} adapter. Self-hosted \
                 endpoints remain opaque; declare their base_url under \
                 [adapters.{}] so provider-family resolution uses the endpoint.",
                mol_id.as_str(),
                adapter.as_str(),
                cosmon_core::tackle_plan::describe_model_source(&model_source),
                adapter.as_str(),
            ));
        }
    }

    // 3a'''. Attribute the model choice as a typed event (delib-20260704-b476
    //     C2), the model sibling of `AdapterSelected`. Co-minted with the
    //     spawn and *before* the availability probe, so the attribution is
    //     ex-ante and deterministic: the source is the resolution-chain origin
    //     (flag / formula-pin / env / config / floor), and `model` is the
    //     pinned id (`None` at the floor). This promotes the old
    //     `model-selection.json` sidecar onto the wire so the ceiling guard
    //     (C4) can fold strong-dispatch counts over `events.jsonl` and
    //     `cs ensemble` / `cs observe` can surface model + source. Best-effort:
    //     a write failure on `events.jsonl` must not block dispatch (same
    //     trace-not-lock discipline as `emit_adapter_selected`).
    emit_model_selected(
        &state_dir,
        &mol_id,
        adapter.as_str(),
        preferred_model.as_deref(),
        // Cloned: the effective (post-gate) source is also stamped into the
        // `TacklePlan` assembled at step 5.
        model_source.clone(),
    );

    // 3a''. Adapter preflight (task-20260719-f45b). Prove the resolved
    //       adapter can actually *serve* the resolved model before the
    //       molecule is committed to it.
    //
    //       Evidence this exists: on 2026-07-19 two molecules
    //       (task-20260719-059b, task-20260719-e02c) were dispatched to
    //       `--adapter local` against an Ollama that was running but had
    //       nothing pulled. Each worker died ~30 s after `worker_spawned`
    //       and the patrol auto-collapsed the molecule. Collapse is
    //       terminal, so the work was lost and had to be re-nucleated by
    //       hand under a new id.
    //
    //       Note what is deliberately NOT guarded here: `preferred_model
    //       == None`. The model chain's floor is documented and tested to
    //       be `None` meaning "let the adapter use its own default"
    //       (`model_chain_floor_is_none_not_a_strong_constant`,
    //       `model_floor_none_is_honest`). Refusing on `None` would
    //       reject every healthy bare `--adapter local` dispatch while
    //       still missing the real fault — an explicit `--model` naming
    //       something unpulled dies identically. The serveable-model
    //       check catches both; the None-check catches neither.
    //
    //       Placed here on purpose: before the worktree lands (step 4) and
    //       before the status flips to Running, so a refusal leaves the
    //       molecule pending and re-tacklable with zero cleanup.
    //       Gated on exactly the adapter names the `local` spawn arm
    //       handles (`BUILTIN_FLOOR_ADAPTER | "ollama"`) — deliberately
    //       *not* `egress::adapter_is_local`, which also matches
    //       `llama-cpp` / `llama`. Those take a different spawn arm with
    //       their own resolution, so preflighting them with the Ollama
    //       resolvers would check an endpoint they never dial.
    //       Skipped on `--dry-run`: a dry run only renders the prompt and never
    //       dispatches, so requiring a live backend to be reachable would make
    //       `cs tackle --dry-run` fail on a machine without the local model
    //       server up (e.g. CI) - a spurious coupling. The preflight guards a
    //       real dispatch, which dry-run is not.
    if matches!(adapter.as_str(), BUILTIN_FLOOR_ADAPTER | "ollama") {
        let adapter_entry = project_config
            .adapters
            .as_ref()
            .and_then(|cfg| cfg.entry(adapter.as_str()));
        let base_url = resolve_local_base_url(adapter_entry);
        let api_key = local_api_key(adapter_entry);
        let (effective_model, origin) =
            resolve_local_model_with_origin(preferred_model.as_deref(), adapter_entry);

        // Announce the resolved model *before* the preflight, and on
        // `--dry-run` too (COSMON #23). The dry run is precisely where a
        // newcomer inspects what a dispatch would do; staying silent there
        // is what made the local model look hardcoded.
        eprintln!(
            "{}",
            local_model_notice(&effective_model, origin, &base_url)
        );

        if !args.dry_run && std::env::var(SKIP_PREFLIGHT_ENV).ok().as_deref() != Some("1") {
            if let Err(e) = preflight_local_adapter_model(
                &base_url,
                &effective_model,
                &api_key,
                std::time::Duration::from_secs(PREFLIGHT_TIMEOUT_SECS),
            ) {
                return Err(anyhow::anyhow!(
                    "{e}\n\n(bypass with {SKIP_PREFLIGHT_ENV}=1 if you intend to \
                     dispatch anyway)"
                ));
            }
        }
    }

    // 3a'. Q5b fail-policy gate (task-20260530-c089). Parse and validate the
    //      `--fallback-from-local <cause>` opt-in *before* any worktree / tmux
    //      side effect lands. Two refusals, both fail-fast:
    //
    //      - a blank cause (`--fallback-from-local ""`) is rejected — the
    //        whole point of the loud line is a named, decidable cause.
    //      - a fallback onto a *local* adapter is a contradiction: you cannot
    //        "fall back to a remote oracle" while still pointing at the local
    //        default. The operator must name the remote adapter they are
    //        escalating to (`--adapter claude --fallback-from-local timeout`).
    //
    //      The parsed cause is carried to the egress-grant atom below; the
    //      `LocalFallback` line is minted there, in the same block as
    //      `RemoteEgressOptIn`, so a fallback can never be silent.
    let fallback_cause: Option<cosmon_core::egress::LocalFailureCause> =
        match args.fallback_from_local.as_deref() {
            None => None,
            Some(raw) => {
                let cause =
                    cosmon_core::egress::LocalFailureCause::parse_token(raw).ok_or_else(|| {
                        anyhow::anyhow!(
                            "--fallback-from-local requires a non-empty cause \
                             (crash / oom / timeout / connection-refused / …)"
                        )
                    })?;
                if cosmon_core::egress::adapter_is_local(adapter.as_str()) {
                    return Err(anyhow::anyhow!(
                        "--fallback-from-local names an escalation to a REMOTE oracle, \
                         but the resolved adapter '{}' is local — pass a remote \
                         --adapter (e.g. --adapter claude --fallback-from-local {})",
                        adapter.as_str(),
                        cause.token()
                    ));
                }
                Some(cause)
            }
        };

    // 3b. Load FleetSpec — from fleet.toml if present, else default singleton.
    //     This ensures the dispatch path always has a FleetSpec in hand (ADR-040).
    let _fleet_spec = load_fleet_spec(&state_dir);

    // 4. Read briefing.md if it exists; auto-inject from fleet template if absent.
    let mol_dir = store.molecule_dir(&mol_id);
    let briefing_path = mol_dir.join("briefing.md");

    // Resolve the briefing first: the file a parent planner wrote, else the
    // fleet template. Delivery must not run before this. It creates
    // `briefing.md` when the file is absent (appending to an empty read), so a
    // seat whose briefing was meant to come from `fleet.toml` would find a
    // one-line pointer already on disk and never reach the injector — the seat
    // would carry its adversarial contract and none of its role.
    let resolved = match fs::read_to_string(&briefing_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            try_inject_fleet_briefing(&state_dir, &mol, &briefing_path)
        }
        Err(e) => return Err(anyhow::anyhow!("failed to read briefing.md: {e}")),
    };

    // Committee-posture delivery, on the briefing this dispatch is about to
    // hand the worker. `cs evolve` delivers this pointer on every step advance,
    // which proved the contract survives regeneration — and left the first
    // step, the one nothing had regenerated yet, with no pointer at all. A
    // seat's witness (2) therefore failed with `BriefingNotInjected` on step 1
    // for every seat, measured 2026-07-28. The call no-ops for non-seats and is
    // idempotent, so it costs an ordinary dispatch a `stat`.
    super::evolve::deliver_committee_posture_reference(&mol_dir, &briefing_path)?;

    // Re-read so the worker receives the delivered pointer rather than the
    // pre-delivery text: `resolved` was captured before the append. Falls back
    // to `resolved` if the file cannot be read, which is the non-seat case
    // where nothing was written and there may be no file at all.
    let briefing = fs::read_to_string(&briefing_path).ok().or(resolved);

    // 5. Build bootstrap prompt.
    //
    // The worker's writable root is predicted here rather than read back
    // after step 7, because `--dry-run` returns before any worktree exists
    // and must still print the prompt the real dispatch would use. The
    // prediction is the same expression step 7 evaluates, so the two cannot
    // disagree: `--workdir` if given, else `<repo>/.worktrees/<id>`, else the
    // repo root under `--no-worktree`. `None` (no git repository) degrades to
    // a relative-paths-only wording rather than a wrong absolute path.
    let plan = cosmon_core::tackle_plan::TacklePlan::from_parts(
        cosmon_core::tackle_plan::TackleSelection {
            adapter,
            adapter_source,
            supervision,
            loop_ownership,
            // Already surfaced on stderr at step 3a; not re-carried.
            ownership_warning: None,
            preferred_model,
            model_source,
            harness,
        },
        &cosmon_core::tackle_plan::PromptRequest {
            molecule: molecule_brief(&mol),
            formula: formula.as_ref(),
            briefing: briefing.as_deref(),
            config: &project_config,
            molecule_dir: &mol_dir,
            workdir: args.workdir.as_deref(),
            no_worktree: args.no_worktree,
            repo_root: find_repo_root().ok().as_deref(),
        },
        base_branch,
        reviewed_start_point,
    );
    // Phases 6–10 below are the effect half; they consume the plan's fields
    // under their historical names.
    let cosmon_core::tackle_plan::TacklePlan {
        branch_name,
        base_branch,
        reviewed_start_point,
        adapter,
        loop_ownership,
        preferred_model,
        prompt,
        harness,
        ..
    } = plan;

    // 5'. Render the resolved harness settings onto THIS adapter's own override
    //     channel (ADR-177 / issue #65), and refuse here if it has none.
    //
    //     Placed before the worktree (step 7) and before the dry run, on
    //     purpose. The refusal is the "fail closed at launch, naming the
    //     adapter" posture of Decision 5 — the same shape as the illegal
    //     adapter/model pair — and taking it here means a refused dispatch
    //     leaves the molecule pending, re-tacklable, with nothing to clean up.
    //     Running it under `--dry-run` too is the point of a dry run: the
    //     operator inspecting what a dispatch *would* do learns that this pair
    //     cannot work before spending a real one to find out.
    //
    //     An empty map (the overwhelmingly common case) renders to an empty
    //     slice on every adapter, so this is a no-op for any dispatch that pins
    //     no harness setting.
    let harness_args =
        cosmon_core::harness_settings::render_harness_args(adapter.as_str(), &harness)
            .map_err(|e| anyhow::anyhow!("cs tackle: {e}"))?;

    // 6. Dry-run: just print the prompt.
    if args.dry_run {
        if ctx.json {
            let out = serde_json::json!({
                "command": "tackle",
                "molecule_id": mol_id.as_str(),
                "prompt": prompt,
                "dry_run": true,
            });
            println!("{out}");
        } else {
            println!("{prompt}");
        }
        return Ok(());
    }

    // 6b. Preflight runtime prerequisites (W3 / delib-20260610-d108).
    //     Before the first side effect (worktree → tmux → fleet write),
    //     verify the tools this dispatch needs are on PATH: git for the
    //     worktree, and tmux + the adapter CLI for tmux-backed adapters.
    //     On a stranger's machine missing any of them, `cs tackle` used to
    //     die in an opaque `SpawnFailed("tmux new-session failed: …")` or a
    //     dead `[exited]` carcass pane. The preflight turns that into one
    //     actionable line per missing tool — what is missing and how to get
    //     it — and aborts cleanly before anything is created. `--dry-run`
    //     returned above, so prompt inspection never trips this gate.
    let needs_git = !args.no_worktree;
    super::preflight::check(&adapter, needs_git)?;
    super::preflight::check_configured_toolchain(&project_config.gates)?;

    // 7. Create git worktree for isolation.
    //    DAG-aligned branching: if this molecule has a BlockedBy dependency
    //    whose branch exists, branch from it instead of HEAD. This way the
    //    worktree sees the predecessor's output without a merge into main.
    //    The git DAG mirrors the cosmon DAG.
    //
    //    Write-discipline guard (ADR-110 Phase 1 Commit 1, invariant
    //    I2 ISOLATION + I1 WRITER-UNIQUE):
    //
    //    `--no-worktree` parks the worker on the *main checkout* — directly
    //    contradicting the rule that every worker writes inside a disjoint
    //    `.worktrees/<mol>/`. Drain v1.4 and v1.5 cassures (2026-05-22/23)
    //    were both rooted in workers mutating the shared main checkout while
    //    a concurrent `cs done` was mid-merge. The structural fix is to
    //    refuse `--no-worktree` by default and require an explicit operator
    //    gesture (env var) for the legitimate exceptions (existing tests,
    //    one-off operator scripts that genuinely need to act on main).
    //
    //    Escape hatch: `COSMON_ALLOW_NO_WORKTREE=1`. Out-of-band on purpose
    //    — discoverable from the error message, not a documented flag, so
    //    workers cannot opportunistically opt out. The `--dry-run` path above
    //    returns before this guard, so dry-run fixtures keep working.
    if args.no_worktree && std::env::var("COSMON_ALLOW_NO_WORKTREE").as_deref() != Ok("1") {
        return Err(anyhow::anyhow!(
            "`--no-worktree` would tackle {mol_id} on the main checkout, \
             violating the worker isolation discipline (ADR-110 / I2). \
             Re-run without `--no-worktree` so a dedicated worktree under \
             `.worktrees/{mol_id}/` is created, or set \
             COSMON_ALLOW_NO_WORKTREE=1 in the environment if you really \
             intend to write on main (tests + one-off operator scripts only)."
        ));
    }
    // C1-F3 egress preflight (task-20260712-8d2d). Resolve the egress posture
    // *before* creating any worktree so a `deny-external` dispatch that cannot
    // be kernel-enforced on this host is decided cleanly, with no orphaned
    // worktree to unwind. On a hardened Linux kernel (unprivileged user
    // namespaces disabled) or any non-Linux host the netns jail cannot be
    // built; without this preflight the strict-local worker used to ship broken
    // — every `exec_command` died opaquely with "shell died during init". The
    // operator owns the policy: default is degrade-to-advisory (identical to a
    // macOS dev host, caught by the same cutover gate); COSMON_EGRESS_REQUIRE_NETNS=1
    // refuses instead. `Refused` is handled here (pre-worktree, clean);
    // `DegradedAdvisory` is stamped as a loud audit line just before spawn.
    //
    // RÉSIDUEL SÉCU B (task-20260713-d436). An **exposed / multi-tenant**
    // launch — a worker spawned through the RPP API rather than by a local
    // operator, marked by `COSMON_API_REQUEST=1` — MUST fail closed. A
    // strict-local (`deny-external`) policy that cannot be kernel-enforced on
    // this host has to be *refused*, never silently degraded to an unconfined
    // passthrough shell: on a hosted, multi-tenant box an unjailed local model
    // could reach the network and exfiltrate a neighbour's state. The gap the
    // re-review (task-20260713-c5ad §FIX B) named was exactly this — `cs
    // tackle` set `COSMON_EGRESS_POLICY` but never the enforcement marker, so
    // on macOS / any non-Linux host the exposed strict worker took
    // `DegradedAdvisory` (advisory, unjailed). We close it by *projecting* the
    // exposed posture onto the enforcement requirement here, which turns the
    // preflight's `DegradedAdvisory` into a `Refused` for the multi-tenant
    // case, without touching the trusted single-operator default (a remote
    // `AllowAll` worker still preflights `Ready` — `preflight` short-circuits
    // before the requirement is consulted).
    let launch_exposed = egress_launch_is_exposed(|k| std::env::var(k).ok());
    let egress_require_netns =
        cosmon_agent_harness::egress_probe::require_netns_from_env() || launch_exposed;
    // Propagate the marker into this process's environment so an in-process
    // `exec_command` (direct-API adapters run the agent loop in-process) reads
    // the same fail-closed posture the tackle-side preflight enforces — the two
    // gates must never disagree. Mirrors the `COSMON_EGRESS_POLICY` set_var a
    // few lines below; for a tmux-backed worker the frozen server env drops it
    // (harmless — those are remote opt-ins, not strict-local workers).
    if launch_exposed {
        std::env::set_var(cosmon_core::egress::REQUIRE_NETNS_ENV, "1");
    }
    // The TYPED probe, not a bool: the refusal / degradation messages below
    // quote the measured blocker instead of naming a plausible sysctl
    // (task-20260726-eabf).
    let egress_netns = cosmon_agent_harness::egress_probe::netns_probe();
    // Exposed multi-tenant axis (task-20260713-8acc): a hosted RPP dispatch on
    // a host that cannot kernel-enforce `deny-external` is refused fail-closed,
    // regardless of the operator's require-netns knob. On a macOS host this is
    // the honest interim guard until native seatbelt / Network-Extension
    // enforcement lands (ADR-155); a tenant's strict-local worker must never
    // run advisory-only egress on an exposed endpoint (§8u).
    let egress_exposed = cosmon_agent_harness::egress_probe::exposed_multitenant_from_env();
    {
        let preflight_base_url = project_config
            .adapters
            .as_ref()
            .and_then(|cfg| cfg.entry(adapter.as_str()))
            .and_then(|entry| entry.base_url.as_deref());
        let preflight_policy = cosmon_core::egress::AutonomyPosture::for_adapter_with_base_url(
            adapter.as_str(),
            preflight_base_url,
        )
        .policy();
        if let cosmon_core::egress::EgressPreflight::Refused { message } =
            cosmon_core::egress::EgressJail::preflight(
                preflight_policy,
                &egress_netns,
                egress_require_netns,
                egress_exposed,
            )
        {
            return Err(anyhow::anyhow!("{message}"));
        }
    }

    let repo_root = find_repo_root()?;
    // `branch_name` (`feat/<mol-id>`) comes from the plan destructured at
    // step 5 — the one place the shape is spelled.

    // 7a. Base branch — a property of the molecule, not of the session
    //     (task-20260725-61fa). `--base` names the trunk this molecule's work
    //     belongs to; it was validated at step 2b, and here — once every gate
    //     has cleared — we persist it on the molecule and cut the worker's
    //     branch from it below. `cs done` then reads it back from state, so a
    //     harvest triggered from a tmux hook — whose environment froze when
    //     the tmux server started and therefore never sees a later
    //     `export COSMON_BASE_BRANCH` — still merges onto the right trunk.
    //     Without `--base` the molecule keeps whatever base a previous tackle
    //     persisted, and a never-based molecule keeps the pre-existing ambient
    //     behaviour exactly.
    if let Some(base) = base_branch.as_deref() {
        if mol.base_branch.as_deref() != Some(base) {
            mol.base_branch = Some(base.to_owned());
            mol.updated_at = Utc::now();
            store.save_molecule(&mol_id, &mol)?;
        }
    }

    // The reviewed-tree pin WINS over the blocker heuristic and the base
    // branch. Both of those answer "where should this work start from?", a
    // question about convenience; the pin answers "which bytes is this seat
    // reviewing?", which is the contract. Step 2c already refused the dispatch
    // if no base carried it, so a `Some` here is a base known to carry the
    // pinned tree.
    let start_point = reviewed_start_point
        .clone()
        .or_else(|| resolve_branch_start_point(&repo_root, &mol))
        .or_else(|| base_branch.clone());
    let mut owns_worktree = false;
    let worktree_path = if args.no_worktree {
        args.workdir
            .as_deref()
            .map_or_else(|| repo_root.clone(), PathBuf::from)
    } else {
        let wt_dir = args.workdir.as_deref().map_or_else(
            || repo_root.join(".worktrees").join(mol_id.as_str()),
            PathBuf::from,
        );
        owns_worktree = !wt_dir.exists()
            && !ProcessCommand::new("git")
                .arg("-C")
                .arg(&repo_root)
                .args([
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch_name}"),
                ])
                .status()?
                .success();
        anyhow::ensure!(!pin_transport || owns_worktree,
            "Codex Exec requires a fresh worktree and branch; existing resources require explicit audit/resolution");
        // The pressure check fires *before* the new worktree exists, so the
        // bytes it frees are available to the build that is about to start.
        if args.reclaim_derived {
            run_pressure_check(ctx, &store, &repo_root);
        }
        create_worktree(&repo_root, &wt_dir, &branch_name, start_point.as_deref())?;
        // Issue #94: protected reference inputs are read-only on disk, so an
        // accidental write fails at once. `cs done` is the enforcement.
        for failure in
            cosmon_runtime::tackle_exec::mark_protected_read_only(&wt_dir, &mol.protected_paths)
        {
            eprintln!("warning: protected path left writable: {failure}");
        }
        wt_dir
    };
    tracing::info!(
        target: "cosmon::dispatch", phase = "worktree.ready",
        elapsed_ms = u64::try_from(cmd_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        "dispatch stage"
    );

    // 7b. Install SessionStart hook in worktree for propulsion re-injection.
    // install_session_hook(&worktree_path, mol_id.as_str());

    // 8. Spawn tmux session with Claude Code.
    //    Session name is the functional slug ({slug}-{shortid}) so
    //    `tmux ls` is visually scannable. Falls back to the raw
    //    molecule ID when no topic is available, and `--name` lets the
    //    caller override the whole thing. The branch and worktree paths
    //    still use `mol_id` — those are stable git/fs refs and any
    //    in-flight worker would break if they were renamed.
    let session_name = if let Some(ref raw) = args.name {
        sanitize_session_name(raw)?
    } else {
        cosmon_core::slugify::session_name_for(mol.display_topic(), mol_id.as_str())
    };
    let wid = cosmon_core::id::WorkerId::new(&session_name)?;

    // Idempotency: if a session already exists, handle it.
    //
    // Two different questions, and COSMON #35 §3 is what happens when only the
    // first is asked. `is_alive` filters out a session whose pane has died,
    // which is right for "is a worker running here?" and wrong for "is this
    // name free?" — tmux keeps the nameplate, and `new-session` then refuses
    // the respawn with `duplicate session`. The reporter's recovery deadlocked
    // exactly there: patrol froze the molecule, `cs tackle --force` skipped
    // the teardown because the dead session read as not-alive, and the spawn
    // collided with the carcass patrol had left standing. Only an undocumented
    // `tmux -L <socket> kill-session` — whose socket name the operator had to
    // dig out of the process table — unblocked it.
    let session_present = selected_backend
        .session_exists(&session_name)
        .unwrap_or(false);
    let already_running = session_present && selected_backend.is_alive(&wid).unwrap_or(false);
    if already_running && !args.force {
        report_existing_session(
            ctx,
            &mol,
            &session_name,
            &socket,
            &worktree_path,
            &branch_name,
        );
        return Ok(());
    }
    // Reclaim the seat, if one is present. See [`reclaim_session_if_present`]
    // for why the live case (COSMON #90) needs a lease and the carcass case
    // does not — that whole decision lives in one place, and is exercised
    // directly (not re-derived) by
    // `tests::forced_reclaim_holds_the_lease_across_the_teardown`.
    let _retackle_lease = reclaim_session_if_present(
        selected_backend,
        session_present,
        already_running,
        &session_name,
        &socket,
        &mol_id,
        &store.molecule_dir(&mol_id),
        || {},
    )?;

    // Compute molecule state directory so the worker can access it without
    // calling `cs observe`. Injected as COSMON_MOL_DIR env var.
    let mol_state_dir = store.molecule_dir(&mol_id);

    // Autonomy guard (task-20260530-d8bc / delib-20260530-0877). Resolve the
    // egress posture from the selected adapter and act *before* spawning:
    //
    // - A **local** adapter (llama-cpp / ollama) runs strict: we set
    //   `COSMON_EGRESS_POLICY=deny-external` in this process's environment so
    //   the in-process `exec_command` tool spawns its shell inside an
    //   egress-denied network namespace (on a capable kernel). A weak local
    //   model that emits `exec_command { "claude -p '…'" }` then hits a
    //   *refused syscall*, not a *detected anomaly* — the routing hole turing
    //   named is closed by construction, not by a string scan.
    //
    // - A **remote** adapter (claude / openai / anthropic / aider) is a
    //   conscious operator opt-in. We stamp the `RemoteEgressOptIn` atom into
    //   `events.jsonl` *here, before spawn*, so the egress grant and the audit
    //   record are minted together and can never diverge. There is no window
    //   in which a worker reaches the network without a matching line on the
    //   wire — and the cutover audit can trust that every worker WITHOUT such
    //   a line ran strict-local.
    //
    // The env var is set for every posture (it is a no-op `allow-all` for the
    // remote case) so the in-process enforcement path is uniform. For the
    // tmux-backed claude worker the var does not propagate (the tmux server
    // froze its env at startup — see CLAUDE.md §multi-account), which is
    // harmless: claude is a remote opt-in, not a strict-local worker.
    // The endpoint stamped on the `RemoteEgressOptIn` atom must follow the
    // adapter's *configured* `base_url`, not just its name. The `openai`
    // adapter is OpenAI-compatible and routinely repointed via
    // `[adapters.openai].base_url` — to xAI, Moonshot, and now Mistral
    // (`api.mistral.ai`, the EU-sovereign warm standby of
    // delib-20260614-61f9). Reading the config base_url here keeps the audit
    // honest about where egress was actually opened (buterin's named gap).
    let adapter_base_url = project_config
        .adapters
        .as_ref()
        .and_then(|cfg| cfg.entry(adapter.as_str()))
        .and_then(|entry| entry.base_url.as_deref());
    let posture = cosmon_core::egress::AutonomyPosture::for_adapter_with_base_url(
        adapter.as_str(),
        adapter_base_url,
    );
    let egress_policy = posture.policy();
    std::env::set_var(
        cosmon_core::egress::EgressPolicy::ENV_VAR,
        egress_policy.token(),
    );
    // C1-F3 (task-20260712-8d2d): if `deny-external` cannot be kernel-enforced
    // on this host, the worker degrades to advisory mode. Make the degradation
    // loud — a warning on stderr and a durable `EgressUnenforceable` audit line
    // minted before spawn — so the cutover gate refuses to flip the
    // hosted-tenant default while any spawn carries it. (`Refused` was already
    // handled and returned before the worktree was created; `Ready` is silent.)
    if let cosmon_core::egress::EgressPreflight::DegradedAdvisory { reason } =
        cosmon_core::egress::EgressJail::preflight(
            egress_policy,
            &egress_netns,
            egress_require_netns,
            egress_exposed,
        )
    {
        eprintln!("cs tackle: egress degraded to advisory — {reason}");
        cosmon_state::events::autonomy::emit_egress_unenforceable(
            &state_dir,
            &mol_id,
            adapter.as_str(),
            &reason,
        );
    }
    if let cosmon_core::egress::AutonomyPosture::RemoteOptIn { ref endpoint } = posture {
        cosmon_state::events::autonomy::emit_remote_egress_opt_in(
            &state_dir,
            &mol_id,
            adapter.as_str(),
            endpoint.as_ref(),
        );
        // Q5b atom (task-20260530-c089): when this remote opt-in is a
        // conscious fallback from a local hard-failure, the `LocalFallback`
        // line is minted *here*, in the same block as the egress grant.
        // There is no other code path that emits it — so a remote call
        // carrying a fallback cause can never reach the wire without this
        // matching loud audit record. Silent fallback is impossible by
        // construction (turing's Q5b verdict). The `from_adapter` is the
        // local default that did not hold; we record the floor's canonical
        // name [`BUILTIN_FLOOR_ADAPTER`] as the `from_adapter` (the operator
        // escalated *away* from it, regardless of which concrete local
        // adapter was configured).
        if let Some(ref cause) = fallback_cause {
            cosmon_state::events::autonomy::emit_local_fallback(
                &state_dir,
                &mol_id,
                BUILTIN_FLOOR_ADAPTER,
                adapter.as_str(),
                cause,
            );
        }
    }

    // 8b. Record the dispatch BEFORE spawning it.
    //
    // This ordering is the fix for the invisible-worker family
    // (task-20260727-198f). It used to be the other way round: spawn, run
    // the readiness pipeline, then flip the molecule to Running. On a
    // healthy dispatch that put ~98 seconds between "a detached tmux worker
    // exists" and "anything on disk says so" (measured on
    // `task-20260727-cd79`: egress grant 10:03:22, `worker_spawned`
    // 10:05:01). Anything that ended this process inside that window — an
    // operator ^C on a dispatch that looked hung, a closed terminal, a host
    // suspend, an error return whose best-effort `terminate` did not take —
    // left a live worker with no ledger entry at all. Six of the fleet's 240
    // completed molecules carry that signature.
    //
    // A filesystem ledger and a fork/exec cannot commit atomically, so we
    // pick the recoverable failure over the invisible one: a molecule marked
    // Running with no worker is precisely what `orphan_scan` already finds
    // and heals, while a worker with no molecule record is visible to
    // nothing. See `dispatch_ledger` for the full argument; the
    // `DispatchRecorded` token below makes the order a compile-time
    // property rather than a convention this comment has to defend.
    let pre_dispatch_snapshot = mol.clone();
    let (mol, recorded) = {
        let (updated, token) = dispatch_ledger::commit_dispatch(
            &store,
            &mol,
            &dispatch_ledger::DispatchRecord {
                transport: pin_transport.then_some(transport_selection),
                worker: &wid,
                session_name: &session_name,
                adapter: &adapter,
                loop_ownership,
                model: preferred_model.as_deref(),
                tackled_by: tackled_by.clone(),
                worktree_path: &worktree_path,
                repo_root: &repo_root,
            },
        )
        .map_err(|e| {
            // Nothing has been spawned yet, but the worktree and branch from
            // step 7 exist. Undo them exactly as a spawn failure would.
            //
            // No `rollback_dispatch` here on purpose: `commit_dispatch` undoes
            // its own ledger writes before returning this error (it is the
            // only place holding the fleet lock, so a caller-side rollback
            // would deadlock on it). The two undos are therefore disjoint —
            // that one owns `state.json` and `fleet.json`, this one owns the
            // worktree and the branch — and neither can forget the other's
            // half. Falsifier for the ledger half:
            // `dispatch_ledger::tests::an_unwritable_event_log_refuses_the_\
            // dispatch_and_leaves_no_ledger_entry`.
            if pin_transport {
                if owns_worktree {
                    cleanup_partial_worktree(&repo_root, &worktree_path, &branch_name, false);
                }
            } else {
                cleanup_partial_tackle(
                    selected_backend,
                    &wid,
                    &repo_root,
                    &worktree_path,
                    &branch_name,
                    args.no_worktree,
                );
            }
            anyhow::anyhow!(
                "cs tackle: refusing to spawn a worker for {mol_id}: the dispatch \
                 could not be recorded ({e}). No worker was started — an \
                 unrecorded worker is invisible to `cs observe`, `cs patrol` and \
                 to its own `cs evolve`, so cosmon does not start one it cannot \
                 account for."
            )
        })?;
        (updated, token)
    };

    // Failure of spawn_and_prompt used to propagate via `?` straight to the
    // caller, leaving the branch and worktree we just created orphaned on
    // disk. Legacy failed spawns roll back the ledger and provisioning.
    // An attempted Codex Exec launch can have reached the worker before the
    // error was reported, so its branch and worktree are retained for audit.
    let spawn_outcome = match spawn_and_prompt(
        &backend,
        selected_backend,
        &wid,
        &session_name,
        &worktree_path,
        &prompt,
        args.permission_mode.as_deref(),
        &mol,
        &mol_state_dir,
        &state_dir,
        &adapter,
        project_config.adapters.as_ref(),
        preferred_model.as_deref(),
        &current_strong_set,
        &harness_args,
        &recorded,
        cmd_t0,
        args.resume,
    ) {
        Ok(outcome) => outcome,
        Err(e) => {
            let e = match e.downcast::<ExecLaunchUnresolved>() {
                Ok(failure) => {
                    if let Some(identity) = &failure.terminal {
                        let _ = dispatch_ledger::stamp_terminal_witness(
                            &store,
                            &mol.id,
                            failure.expected_process.as_ref(),
                            identity,
                        );
                    }
                    return Err(fail_exec_launch(
                        &store,
                        &state_dir,
                        &mol,
                        selected_backend,
                        failure,
                    ));
                }
                Err(other) => other,
            };

            if let Some(failure) = e.downcast_ref::<InprocessLoopFailure>() {
                if failure.progress.tools_executed > 0 {
                    let reason = format!(
                        "in-process {} agent loop failed after {} executed tool(s): {}. Partial work remains in the branch and worktree for audit.",
                        adapter.as_str(), failure.progress.tools_executed, failure.message
                    );
                    persist_inprocess_partial(&mol_state_dir, adapter.as_str(), failure);
                    super::collapse::collapse_one_with_kind(
                        &store,
                        &state_dir,
                        &mol_id,
                        &reason,
                        Some(cosmon_core::event_v2::CollapseReason::AgentLoopFailed),
                        None,
                    )?;
                    return Err(e);
                }
            }
            // The ex-ante harness receipt, on the path where the process did
            // NOT come up (ADR-177 Decision 5). Emitted *before* the rollback
            // so the log carries what was dispatched and that it failed to
            // launch: a harness that rejected a flag produces no echo at all,
            // and that silence must never be readable as "the setting was
            // silently accepted". No-op when nothing was pinned.
            emit_harness_settings_selected(
                &state_dir,
                &mol_id,
                &wid,
                adapter.as_str(),
                &harness_args,
                harness_version(adapter.as_str()).as_deref(),
                cosmon_core::event_v2::HarnessLaunchStatus::LaunchFailed,
            );
            if pin_transport {
                let rollback = mol.process.as_ref().map_or(
                    dispatch_ledger::DispatchRollbackResult::NotUndone,
                    |expected| {
                        dispatch_ledger::rollback_dispatch_incarnation(
                            &store,
                            &pre_dispatch_snapshot,
                            expected,
                        )
                    },
                );
                let rolled_back = match rollback {
                    dispatch_ledger::DispatchRollbackResult::NotUndone => false,
                    dispatch_ledger::DispatchRollbackResult::Undone => true,
                    dispatch_ledger::DispatchRollbackResult::MoleculeRestoredFleetCleanupFailed {
                        error,
                    } => {
                        eprintln!(
                            "Warning: molecule {mol_id} dispatch was restored, but fleet cleanup failed; worker {wid} may remain registered: {error}"
                        );
                        true
                    }
                };
                if rolled_back {
                    emit_worker_spawn_rolled_back(
                        &state_dir,
                        &mol_id,
                        &wid,
                        adapter.as_str(),
                        "spawn",
                    );
                }
                if rolled_back && owns_worktree {
                    cleanup_partial_worktree(&repo_root, &worktree_path, &branch_name, false);
                }
            } else {
                dispatch_ledger::rollback_dispatch(&store, &pre_dispatch_snapshot, &wid);
                emit_worker_spawn_rolled_back(&state_dir, &mol_id, &wid, adapter.as_str(), "spawn");
                cleanup_partial_tackle(
                    selected_backend,
                    &wid,
                    &repo_root,
                    &worktree_path,
                    &branch_name,
                    args.no_worktree,
                );
            }
            return Err(e);
        }
    };

    // The ex-ante harness receipt, on the path where the process DID come up.
    // One `harness_setting_selected` line per resolved key, carrying its
    // source, the realized argv fragment, the channel, the probed harness
    // version and the launch status (ADR-177 Decision 5). Emitted after the
    // spawn returns so `launch_status` is a fact rather than a hope.
    //
    // Read it as **dispatched at**, never "ran at": `selection_source` records
    // which branch of the resolver fired, and the resolver's output is
    // identical whether the harness later honours the setting, clamps it,
    // ignores it, or crashes. The ex-post half is the harness's own echo,
    // parsed separately.
    emit_harness_settings_selected(
        &state_dir,
        &mol_id,
        &wid,
        adapter.as_str(),
        &harness_args,
        harness_version(adapter.as_str()).as_deref(),
        cosmon_core::event_v2::HarnessLaunchStatus::Launched,
    );

    // The sandbox-posture receipt (issue #256): which approval and sandbox
    // layer the adapter launched its harness under, requested and realized,
    // read from the argv words the adapter actually carried. Only adapters
    // that declare a posture produce one.
    if let Some(words) = &spawn_outcome.posture_words {
        emit_sandbox_posture_selected(
            &state_dir,
            &mol_id,
            &wid,
            adapter.as_str(),
            words,
            harness_version(adapter.as_str()).as_deref(),
            cosmon_core::event_v2::HarnessLaunchStatus::Launched,
        );
    }

    let identity_recorded = spawn_outcome.terminal.as_ref().is_some_and(|identity| {
        let expected = spawn_outcome
            .terminal_expected_process
            .as_ref()
            .or(mol.process.as_ref());
        dispatch_ledger::stamp_terminal_witness(&store, &mol.id, expected, identity)
    });
    if pin_transport && !identity_recorded {
        return Err(fail_exec_launch(
            &store,
            &state_dir,
            &mol,
            selected_backend,
            ExecLaunchUnresolved::without_witness("creation identity could not be persisted"),
        ));
    }
    if spawn_outcome.terminal.is_some() && !identity_recorded {
        eprintln!(
            "cs tackle: terminal identity not recorded; read-only attachment will be unavailable"
        );
    }

    // Two post-spawn steps below presuppose a tmux-backed worker —
    // install_harvest_hook (kernel-level pane-died witness) and the
    // liveness re-check (catches a tmux worker that died between
    // `spawn_and_prompt` returning Ok and the fleet write). Direct-API
    // adapters (openai, anthropic, ADR-100 R2) run the agent loop
    // in-process and never create a tmux session — `backend.is_alive`
    // against the `*-inprocess` sentinel socket would always report
    // Dead and trigger a spurious tear-down of the worktree, eating
    // the synthesis the agent loop just wrote. Gating on
    // [`adapter_uses_tmux`] keeps the supervision invariant for tmux
    // adapters AND honours the in-process completion for Direct-API.
    //
    // This is the tactical GAP #1 fix from the academy smoke chronicle
    // `2026-05-18-grok-direct-api-smoke-result.md`. The longer-term
    // move (cosmon-ward GAP #3) promotes the verdict to a typed
    // `SupervisionMode` on [`ValidatedAdapterName`] so each branch of
    // the post-spawn pipeline is forced by the compiler to handle both
    // modes. See chronicle `2026-05-18-supervision-mode-tactical-gap1.md`
    // for the pattern divergence and the dette restante.
    if adapter_uses_tmux(&adapter) {
        // Arm the worker-exit → `cs done` bridge. The hook fires
        // whenever the session's pane dies (worker exits cleanly,
        // crashes, or is killed) and exec's `cs harvest` from the main
        // repo — outside the worktree — so the `cs done = not-the-worker`
        // invariant holds by construction. Idempotent on harvest side.
        //
        // ADR-052 child #4 (as amended by GAP #2 / SF-6, chronicle
        // `2026-05-18-cleanup-preserve-on-success.md`): the hook is the
        // strongly-preferred witness, but its installation failure no
        // longer wipes the worktree. The agent's spawn already
        // succeeded by the time we reach this block (spawn_and_prompt
        // returned Ok — the HTTP call completed, the agent loop wrote
        // an artefact, the tmux session is alive). Tearing the
        // worktree down here destroys real work as collateral damage
        // for a *supervision* failure that came after the work landed.
        //
        // The new contract: emit a forensic `SF6SupervisionSetupFailed`
        // event recording exactly which hook failed under which
        // adapter, log a loud warning to stderr, and *continue* — the
        // molecule will be registered as Running, the worktree and
        // branch survive, and the operator can either inspect the
        // worker's output by hand or rely on the periodic
        // `cs patrol --harvest` polling sweep as fallback supervision.
        // L9-aligned: work performed must be comptabilised; the SF-6
        // emission is the structural counter-measure that prevents the
        // operator from mistaking an unsupervised molecule for a
        // normally-supervised one.
        if let Err(e) = install_harvest_hook(
            selected_backend,
            &session_name,
            &mol_id,
            &repo_root,
            &mol_state_dir,
            spawn_outcome.terminal.as_ref().filter(|_| pin_transport),
        ) {
            emit_supervision_setup_failed_event(
                &mol_id,
                &wid,
                adapter.as_str(),
                "pane_died",
                &e.to_string(),
            );
            eprintln!(
                "cs tackle: warning — failed to install pane-died hook on \
                 {session_name}: {e}. Worker spawned and worktree preserved; \
                 supervision is missing (SF-6 event emitted). Worker exits \
                 will be detected by the periodic `cs patrol --harvest` \
                 sweep rather than the event-driven hook."
            );
        }

        // Final liveness re-check: a tight race still exists between
        // `spawn_and_prompt` returning Ok and this point — the worker
        // process might receive SIGSEGV / be kill -9'd / crash on a
        // second-turn input in those few milliseconds. If that happened,
        // leaving the molecule Running with a `WorkerData` entry would
        // restate the surface lie. So we re-observe, and if the session has
        // died in the meantime we roll the ledger entry back and tear down
        // the partial state.
        let still_alive = selected_backend.is_alive(&wid).unwrap_or(false);
        let status = if still_alive {
            cosmon_transport::readiness::detect_status(selected_backend, &wid)
                .unwrap_or(cosmon_transport::readiness::SessionStatus::Unknown)
        } else {
            cosmon_transport::readiness::SessionStatus::Dead
        };
        if !still_alive || status == cosmon_transport::readiness::SessionStatus::Dead {
            if pin_transport {
                return Err(fail_exec_launch(
                    &store,
                    &state_dir,
                    &mol,
                    selected_backend,
                    ExecLaunchUnresolved::without_witness(format!(
                        "worker did not survive setup (status={status})"
                    )),
                ));
            }

            dispatch_ledger::rollback_dispatch(&store, &pre_dispatch_snapshot, &wid);
            emit_worker_spawn_rolled_back(
                &state_dir,
                &mol_id,
                &wid,
                adapter.as_str(),
                &status.to_string(),
            );
            cleanup_partial_tackle(
                selected_backend,
                &wid,
                &repo_root,
                &worktree_path,
                &branch_name,
                args.no_worktree,
            );
            return Err(anyhow::anyhow!(
                "cs tackle: session {session_name} died right after spawn \
                 (status={status}); the dispatch record was rolled back and the \
                 partial tmux/branch/worktree cleaned up"
            ));
        }
    }

    // 9. Stamp the PID witness on the ledger entry written at step 8b.
    //
    //    Only the detached-local arm yields one, and only after the process
    //    exists — which is why it cannot be part of the pre-spawn commit.
    //    `orphan_scan`'s PID axis reads it back to authenticate liveness (a
    //    live or SIGSTOP'd worker matches its fingerprint and is never
    //    reset; a `kill -9`'d one no longer does). Best-effort: the molecule
    //    is already Running and supervised by its session, so a failed
    //    second write costs the PID axis, never the dispatch
    //    (noogram/cosmon#3 Defect 1).
    let mol = store.load_molecule(&mol_id).unwrap_or(mol);
    let updated = if let Some(witness) = &spawn_outcome.detached_local {
        if dispatch_ledger::stamp_pid_witness(&store, &mol_id, witness.pid, witness.pid_start_time)
        {
            store.load_molecule(&mol_id).unwrap_or(mol)
        } else {
            eprintln!(
                "cs tackle: warning — could not stamp the PID witness for \
                 {mol_id}; the dispatch is recorded and supervised, but \
                 `cs patrol`'s PID liveness axis will fall back to the \
                 session probe alone."
            );
            mol
        }
    } else {
        mol
    };

    // 9b'. Post-lock read-modify-write race detection (task-20260519-81d2).
    //
    // The `with_fleet_lock` block above held an exclusive flock for the
    // molecule save + worker registration, but every other in-tree
    // mutator that touches `state.json` (notably `cs tag`, `cs link`,
    // `cs decay`, `cs nucleate --blocks`) reads + modifies + writes
    // **without** taking that lock. A concurrent invocation that loaded
    // the molecule pre-flip can therefore stomp on our Running write
    // moments after we release the lock — the canonical read-modify-write
    // race. The empirically observed symptom (idea-20260518-52e9, 2026-05-18
    // 06:09): tmux session up, `worker_spawned` event durably on the wire,
    // fleet.json shows `desired = running`, but `state.json` still reads
    // `pending` with `total_steps = 0`; the worker spawns, writes its
    // capture artefact, and then `cs evolve` refuses because the molecule
    // never moved out of `pending`.
    //
    // We catch the divergence by reading the molecule back after the lock
    // and, if a concurrent writer has reverted our flip, rolling back the
    // partial spawn so the operator sees a hard error instead of a
    // stranded worker that the supervision layer cannot heal. Only the
    // tmux path is checked — the in-process branch (Direct-API adapters)
    // runs its agent loop synchronously inside `spawn_and_prompt` and its
    // race window is already closed by the time we land here. Formula-bound
    // acceptance later re-reads the exact dispatched step under the fleet lock.
    //
    // Caveat: this check still happens **outside** the fleet lock, so a
    // racer that writes between our read-back and the next observer can
    // still produce the same symptom; the proper structural fix is to
    // make every read-modify-write writer take `with_fleet_lock` (TODO
    // bead: see task-20260519-81d2 chronicle). The check narrows the
    // window from `cs tackle`'s entire setup phase down to a single
    // file read, which is sufficient to surface the failure mode the
    // operator would otherwise discover only when `cs evolve` refuses
    // inside the worker.
    if adapter_uses_tmux(&adapter) {
        let observed = store.load_molecule(&mol_id).map_err(|e| {
            anyhow::anyhow!("cs tackle: post-lock read-back of {mol_id} failed: {e}")
        })?;
        if matches!(
            observed.status,
            MoleculeStatus::Pending | MoleculeStatus::Queued
        ) {
            // ADR-097 / WS-1'' (delib-20260519-e6db W3 / adversary
            // F4.1) — emit the terminal partner of WorkerSpawnAttempted
            // *before* the WorkerId is removed from the fleet, so the
            // telemetry context (mol_id, worker_id, adapter_name) is
            // still on the wire. The TLA+ invariant
            // I3 — no_rollback_without_terminal_event hinges on this
            // ordering: a rollback that races the WorkerId removal
            // leaves WS-1 ambiguous.
            emit_worker_spawn_rolled_back(
                &state_dir,
                &mol_id,
                &wid,
                adapter.as_str(),
                &observed.status.to_string(),
            );

            anyhow::ensure!(!pin_transport, "Codex Exec dispatch changed during setup; resources preserved for audit, no cleanup of a possible replacement");

            // Roll back the worker registration (best-effort: another
            // writer may have already mutated fleet.json), then tear
            // down tmux + worktree + branch via the same helper that
            // pre-lock spawn failures use.
            // Best-effort rollback: swallow lock / save errors (ADR-131
            // Decision 2 — lexical guard, errors intentionally discarded as
            // the original `let _ = with_fleet_lock(…)` did).
            if let Ok(_g) = store.lock_fleet() {
                let mut fleet = store.load_fleet().unwrap_or_default();
                fleet.workers.remove(&wid);
                let _ = store.save_fleet(&fleet);
            }
            cleanup_partial_tackle(
                selected_backend,
                &wid,
                &repo_root,
                &worktree_path,
                &branch_name,
                args.no_worktree,
            );
            return Err(anyhow::anyhow!(
                "cs tackle: molecule {mol_id} was flipped to Running inside the \
                 fleet lock but a concurrent non-locking writer (likely `cs tag`, \
                 `cs link`, or another read-modify-write path) reverted it to {} \
                 after the lock released. Worker dispatch rolled back: tmux \
                 session terminated, worktree and branch removed, fleet entry \
                 cleared. Retry `cs tackle {mol_id}` once the conflicting writer \
                 has settled.",
                observed.status,
            ));
        }
    }

    // 9b''. First-turn realized-model watcher (round-4 / COND-1, D4).
    //
    // D4 demands `ModelObserved` on the FIRST assistant turn carrying a
    // concrete model id — not "at the next `cs wait` poll, if anyone runs
    // one". Neither `cs wait` nor `cs run` is guaranteed to exist for this
    // dispatch, so the emission consumer is attached to the dispatch itself:
    // a detached `cs realized-watch` re-exec that ticks the idempotent
    // capture core against the worktree we just created. Pane-independent by
    // construction (session-log resolution by cwd), so a worker that crashes
    // right after its first turn still gets its observation post-mortem.
    // Session-log adapters only: in-process providers (openai/anthropic/…)
    // emit at their own response seam.
    if matches!(adapter.as_str(), "claude" | "codex") {
        spawn_realized_watcher(
            &state_dir,
            &mol_id,
            &worktree_path,
            spawn_outcome.claude_config_dir.as_deref(),
        );
    }

    if let Some(ref dialogue) = spawn_outcome.codex_launch_dialogue {
        record_codex_launch_dialogue(&store, &state_dir, &mol_id, &wid, dialogue);
    }

    // 9c. In-process Direct-API completion emit — GAP #6 fix.
    //
    // Direct-API adapters (openai, anthropic) run the agent loop
    // *inside* `spawn_and_prompt`. By the time we reach this point the
    // synthesis has already been written and the in-process tokio
    // runtime has joined. Unlike tmux-backed adapters — whose
    // pane-died hook (`install_harvest_hook`) eventually exec's
    // `cs harvest` which in turn observes a Completed molecule and
    // fires `cs done` — there is no asynchronous witness for the
    // in-process branch. Without an explicit emit here, the molecule
    // sits forever in `Running`: `cs wait` times out (academy GAP #8),
    // `cs ensemble` paints the row as a dead pane (academy GAP #7),
    // and operators rightly conclude the pipeline is broken.
    //
    // The contract divergence: for tmux, the harvest hook owns the
    // completion-emit. For in-process, **`spawn_and_prompt` owns the
    // completion-emit** (driven from this call site). The canonical
    // sequence — Running→Completed transition, MoleculeStatusChanged
    // event, MoleculeCompleted event, log.md + briefing.md update,
    // pow seal — lives in `complete::complete_one`, so we call it
    // verbatim rather than re-implementing.
    //
    // L9 (work performed must be comptabilised): if the agent loop
    // ran and wrote a synthesis, the molecule MUST move to a
    // terminal state. Failing to do so loses real cognitive work
    // behind a stuck `Running` row.
    //
    // See chronicle `2026-05-18-gap6-inprocess-completion.md` and
    // smoke chronicle `2026-05-18-grok-direct-api-smoke-result-2.md`
    // §"Ce qui n'a pas marché" #2.
    if adapter_completes_inline(&adapter) {
        let work = spawn_outcome.inprocess_work.as_ref().ok_or_else(|| {
            anyhow::anyhow!("cs tackle: inline adapter returned without worker outcome")
        })?;
        let formula = formula.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "cs tackle: cannot accept inline worker output because formula `{}` is unavailable",
                updated.formula_id
            )
        })?;
        accept_worker_turn(
            &store,
            &state_dir,
            &mol_id,
            formula,
            work.expected_step,
            &work.synthesis,
            work.normal_termination,
            work.worktree_changed,
            work.step_started_at,
            &worktree_path,
            adapter.as_str(),
        )?;
    }

    // 10. Output.
    //
    // For in-process Direct-API adapters the molecule has already been
    // flipped to Completed by step 9b. Reflect the post-spawn status
    // (re-read from the store) so the JSON envelope and the human
    // surface tell the same story `cs wait` will read a moment later.
    let final_status = if adapter_completes_inline(&adapter) {
        store
            .load_molecule(&mol_id)
            .map_or(updated.status, |m| m.status)
    } else {
        updated.status
    };

    // Only tmux-pane adapters (`claude`/`aider`/`codex`/`opencode`) actually
    // start a tmux server we can attach to. The `local`/`ollama` floor spawns a
    // detached `cs local-worker` child, and `openai`/`anthropic` run the loop
    // in-process — for both, `tmux … attach` prints "no server running on …",
    // an alarming phantom on first contact (issue #5, item 5). Point the
    // operator at the log the worker actually writes instead.
    let uses_tmux = adapter_uses_tmux(&adapter);
    let worker_log = worker_log_path(&store, &mol_id);
    if ctx.json {
        let mut out = serde_json::json!({
            "command": "tackle",
            "molecule_id": mol_id.as_str(),
            "status": final_status.to_string(),
            "worktree": worktree_path.to_string_lossy(),
            "branch": branch_name,
            "adapter": adapter.as_str(),
            "spawned_at": Utc::now().to_rfc3339(),
        });
        if let Some(ref dialogue) = spawn_outcome.codex_launch_dialogue {
            out["launch_dialogue"] = serde_json::json!({
                "class": dialogue.class.as_str(),
                "codex_dialog": dialogue.evidence.as_deref().and_then(cosmon_core::dialogue::classify_codex_dialog).map(cosmon_core::dialogue::CodexDialogKind::as_str),
                "evidence": dialogue.evidence.as_deref(),
                "briefing_sent": false,
            });
        }
        if uses_tmux {
            out["tmux_session"] = serde_json::json!(session_name);
            // The attach line carries a UTF-8 locale when the spawn env
            // declares none — see `cosmon_transport::locale` for the measurement.
            out["attach"] = if pin_transport {
                serde_json::Value::Null
            } else {
                serde_json::json!(cosmon_transport::locale::attach_command_from_env(
                    &socket,
                    &session_name
                ))
            };
            if pin_transport {
                out["terminal"] =
                    serde_json::json!({"molecule": mol_id.as_str(), "command": "cs terminal"});
            }
        } else {
            // No tmux session exists for this adapter; expose the log path the
            // in-process / detached worker writes so tooling never emits a
            // dead `tmux attach` string.
            out["attach"] = serde_json::Value::Null;
            out["log"] = serde_json::json!(worker_log.to_string_lossy());
        }
        println!("{out}");
    } else {
        let kind_emoji = updated.kind.map_or("", |k| k.emoji());
        println!(
            "{kind_emoji} Tackling {session_name} ({})",
            updated.formula_id
        );
        println!("  molecule: {mol_id}");
        println!("  branch:   {branch_name}");
        println!("  worktree: {}", worktree_path.display());
        if uses_tmux {
            println!("  session:  {session_name}");
            if pin_transport {
                println!("  terminal: cs terminal {mol_id}");
            } else {
                println!(
                    "  attach:   {}",
                    cosmon_transport::locale::attach_command_from_env(&socket, &session_name)
                );
            }
        } else {
            // In-process/detached local worker: no tmux to attach to.
            println!("  log:      {}", worker_log.display());
        }
        if final_status == MoleculeStatus::Completed {
            println!(
                "  status:   completed (in-process agent loop returned; run `cs done {mol_id}` to merge)"
            );
        }
    }

    tracing::info!(
        target: "cosmon::dispatch", phase = "tackle.return",
        elapsed_ms = u64::try_from(cmd_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        "dispatch stage"
    );
    Ok(())
}

/// Path of the log an in-process / detached local worker writes, used for the
/// operator-facing guidance when the adapter has no tmux session to attach to.
///
/// The detached `local`/`ollama` worker appends to
/// `MOLECULE_DIR/local-worker.log` (see [`spawn_detached_local_worker`]); the
/// Direct-API `openai`/`anthropic` loop runs inline and leaves its trace in
/// `MOLECULE_DIR/log.md`. Both live under the molecule state directory, so we
/// point at `local-worker.log` when it exists and fall back to the molecule
/// directory otherwise.
fn worker_log_path(store: &FileStore, mol_id: &MoleculeId) -> PathBuf {
    let mol_dir = store.molecule_dir(mol_id);
    let detached = mol_dir.join("local-worker.log");
    if detached.exists() {
        detached
    } else {
        mol_dir.join("log.md")
    }
}

// ---------------------------------------------------------------------------
// Gate execution — shell command steps (bypass TransportBackend)
// ---------------------------------------------------------------------------

/// Execute a shell gate step: run the command, capture output, advance or
/// collapse the molecule based on exit code.
///
/// Gate steps bypass `TransportBackend` entirely — no tmux, no worktree
/// session. The command runs as a child process of the current `cs tackle`
/// invocation. Output is captured to `MOLECULE_DIR/gate-output.log`.
fn execute_gate(
    ctx: &Context,
    store: &FileStore,
    mol: MoleculeData,
    formula: &Formula,
    step: &cosmon_core::formula::Step,
) -> anyhow::Result<()> {
    let mol_id = mol.id.clone();
    let command = step.command.as_deref().unwrap_or("");
    let timeout_secs = step.gate_timeout_secs();
    let mol_dir = store.molecule_dir(&mol_id);
    let events_path = cosmon_filestore::resolve_state_dir(None).join("events.jsonl");

    emit_gate_started(&events_path, &mol_id, &step.id, command);

    // Mark molecule as Running.
    let mut updated = mol;
    if updated.status == MoleculeStatus::Pending || updated.status == MoleculeStatus::Queued {
        updated.status = MoleculeStatus::Running;
        updated.updated_at = Utc::now();
        store.save_molecule(&mol_id, &updated)?;
    }

    let work_dir = find_repo_root()?;
    // Trust gate (B5, RCE-by-clone): a gate step's `command` is a
    // repo-supplied shell string. Refuse to run it against an untrusted
    // clone until the operator vouches for the repository (`cs trust`).
    cosmon_cli::trust::ensure_trusted(&work_dir)?;
    let start = std::time::Instant::now();
    let child_result = super::gates::run_formula_gate(command, &work_dir, timeout_secs);
    let duration = start.elapsed();
    let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);

    match child_result {
        Ok((output, timed_out)) => {
            write_gate_log(&mol_dir, &mol_id, &step.id, command, &output, duration_ms);
            let exit_code = output.status.code().unwrap_or(-1);

            if output.status.success() && !timed_out {
                handle_gate_success(
                    ctx,
                    store,
                    &events_path,
                    &mol_id,
                    &updated,
                    formula,
                    step,
                    exit_code,
                    duration_ms,
                )?;
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                handle_gate_failure(
                    ctx,
                    store,
                    &events_path,
                    &mol_id,
                    &updated,
                    step,
                    exit_code,
                    &stderr,
                    timed_out,
                    &duration,
                    timeout_secs,
                )?;
            }
        }
        Err(e) => {
            let reason = format!("gate command failed to spawn: {e}");
            emit_gate_failed(&events_path, &mol_id, &step.id, -1, &reason);
            collapse_failed_step(store, &mol_id, &updated, &reason)?;
            return Err(anyhow::anyhow!(reason));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Native execution — direct Rust function call (bypass TransportBackend)
// ---------------------------------------------------------------------------

/// Execute a native step: call the registered Rust function, capture output,
/// advance or collapse the molecule based on the `Result`.
///
/// Native steps share the gate step's contract — no tmux, no worktree,
/// `gate-output.log` written, same `advance_gate_step` on success, same
/// collapse on failure. They differ only in the executor: a direct call
/// into an in-process `fn` looked up by key, instead of `sh -c`.
#[allow(clippy::too_many_lines)]
fn execute_native(
    ctx: &Context,
    store: &FileStore,
    mol: MoleculeData,
    formula: &Formula,
    step: &cosmon_core::formula::Step,
) -> anyhow::Result<()> {
    use crate::native;

    let mol_id = mol.id.clone();
    let native_key = step.native.as_deref().unwrap_or("");
    let mol_dir = store.molecule_dir(&mol_id);
    let events_path = cosmon_filestore::resolve_state_dir(None).join("events.jsonl");

    let _ = cosmon_state::event_log::emit_one(
        &events_path,
        cosmon_core::event_v2::EventV2::NativeStarted {
            molecule_id: mol_id.clone(),
            step_id: step.id.clone(),
            native_fn: native_key.to_owned(),
        },
        None,
    );

    let Some(func) = native::lookup(native_key) else {
        let reason = format!("native function not registered: {native_key}");
        let _ = cosmon_state::event_log::emit_one(
            &events_path,
            cosmon_core::event_v2::EventV2::NativeFailed {
                molecule_id: mol_id.clone(),
                step_id: step.id.clone(),
                error: reason.clone(),
            },
            None,
        );
        collapse_failed_step(store, &mol_id, &mol, &reason)?;
        return Err(anyhow::anyhow!(reason));
    };

    // Mark molecule as Running.
    let mut updated = mol;
    if updated.status == MoleculeStatus::Pending || updated.status == MoleculeStatus::Queued {
        updated.status = MoleculeStatus::Running;
        updated.updated_at = Utc::now();
        store.save_molecule(&mol_id, &updated)?;
    }

    let ctx_native = native::NativeCtx {
        mol_dir: mol_dir.clone(),
        step_id: step.id.clone(),
        work_dir: find_repo_root()?,
    };

    let start = std::time::Instant::now();
    let result = func(&ctx_native);
    let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    match result {
        Ok(out) => {
            native::write_log(&mol_dir, &step.id, native_key, &out, duration_ms);
            let _ = cosmon_state::event_log::emit_one(
                &events_path,
                cosmon_core::event_v2::EventV2::NativeCompleted {
                    molecule_id: mol_id.clone(),
                    step_id: step.id.clone(),
                    duration_ms,
                },
                None,
            );
            let formulas_dir = cosmon_filestore::resolve_formulas_dir(None);
            let formula_path = formulas_dir.join(format!("{}.formula.toml", updated.formula_id));
            advance_gate_step(ctx, store, &mol_id, &updated, formula, &formula_path)?;
            if ctx.json {
                let out_json = serde_json::json!({
                    "command": "tackle",
                    "molecule_id": mol_id.as_str(),
                    "mode": "native",
                    "step": step.id,
                    "native_fn": native_key,
                    "duration_ms": duration_ms,
                    "result": "completed",
                });
                println!("{out_json}");
            } else {
                println!(
                    "⚡ Native step passed: {mol_id} (step: {}, fn: {native_key}, {duration_ms}ms)",
                    step.id,
                );
            }
            Ok(())
        }
        Err(e) => {
            let err_msg = e.to_string();
            let fake_out = native::NativeOutput {
                log: format!("FAILED: {err_msg}"),
            };
            native::write_log(&mol_dir, &step.id, native_key, &fake_out, duration_ms);
            let tail = crate::text::tail_bytes(&err_msg, 500).to_owned();
            let _ = cosmon_state::event_log::emit_one(
                &events_path,
                cosmon_core::event_v2::EventV2::NativeFailed {
                    molecule_id: mol_id.clone(),
                    step_id: step.id.clone(),
                    error: tail.clone(),
                },
                None,
            );
            let final_status = collapse_failed_step(store, &mol_id, &updated, &err_msg)?;
            if ctx.json {
                let out_json = serde_json::json!({
                    "command": "tackle",
                    "molecule_id": mol_id.as_str(),
                    "mode": "native",
                    "step": step.id,
                    "native_fn": native_key,
                    "duration_ms": duration_ms,
                    "result": final_status,
                    "error": tail,
                });
                println!("{out_json}");
            } else {
                eprintln!(
                    "💥 Native step failed: {mol_id} (step: {}, fn: {native_key}): {tail}",
                    step.id,
                );
            }
            Err(anyhow::anyhow!("native step failed: {err_msg}"))
        }
    }
}

// ---------------------------------------------------------------------------
// Query execution — typed query over molecule state / events / artifacts
// ---------------------------------------------------------------------------

/// Execute a `[steps.query]` step: resolve the source, evaluate the
/// dot-path expression, bind the result into the molecule's `variables`
/// map, emit a `QueryStepEvaluated` event, and advance the molecule.
///
/// Replaces shell-outs of the form `cs --json observe ${id} | jq …`. The
/// failure surface is now a typed event a watchdog can consume, not a
/// silent pipe-failure.
fn execute_query(
    ctx: &Context,
    store: &FileStore,
    mol: MoleculeData,
    formula: &Formula,
    step: &cosmon_core::formula::Step,
) -> anyhow::Result<()> {
    let mol_id = mol.id.clone();
    let mol_dir = store.molecule_dir(&mol_id);
    let events_path = cosmon_filestore::resolve_state_dir(None).join("events.jsonl");

    let Some(query) = step.query.as_ref() else {
        anyhow::bail!("execute_query called on non-query step (internal bug)");
    };

    // Mark molecule as Running.
    let mut updated = mol;
    if updated.status == MoleculeStatus::Pending || updated.status == MoleculeStatus::Queued {
        updated.status = MoleculeStatus::Running;
        updated.updated_at = Utc::now();
        store.save_molecule(&mol_id, &updated)?;
    }

    // Resolve source.
    let (source_label, doc) = match resolve_query_source(store, &mol_id, &mol_dir, &query.source) {
        Ok(v) => v,
        Err(e) => {
            let reason = format!("query source resolution failed: {e}");
            updated.status = MoleculeStatus::Collapsed;
            updated.collapse_reason = Some(reason.clone());
            updated.updated_at = Utc::now();
            store.save_molecule(&mol_id, &updated)?;
            return Err(anyhow::anyhow!(reason));
        }
    };

    // Evaluate the expression.
    let resolved = match crate::dotpath::evaluate(&query.expr, &doc) {
        Ok(v) => v.clone(),
        Err(e) => {
            let reason = format!("query evaluation failed: {e}");
            updated.status = MoleculeStatus::Collapsed;
            updated.collapse_reason = Some(reason.clone());
            updated.updated_at = Utc::now();
            store.save_molecule(&mol_id, &updated)?;
            return Err(anyhow::anyhow!(reason));
        }
    };

    // Serialise the result back into the molecule's variables map. Strings
    // are stored verbatim (without the JSON quotes); other shapes are
    // JSON-encoded so the operator can read them back without ambiguity.
    let serialised = match &resolved {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    };

    updated
        .variables
        .insert(query.output_var.clone(), serialised.clone());
    updated.updated_at = Utc::now();
    store.save_molecule(&mol_id, &updated)?;

    // Write the captured output to a per-step artifact for the audit trail
    // (parity with `gate-output.log`).
    let log_content = format!(
        "# Query step {} (mol: {mol_id})\n# Source: {source_label}\n# Expr: {}\n# Output var: {}\n\n{}",
        step.id, query.expr, query.output_var, serialised,
    );
    let _ = fs::write(mol_dir.join("query-output.log"), log_content);

    // Emit the typed event.
    // Byte budget on an event field, not a frame width — and the serialised
    // query result carries whatever text the molecule holds, so the cut has
    // to land on a character boundary. See [`crate::text`].
    let preview = crate::text::truncate_bytes(&serialised, 512);
    let _ = cosmon_state::event_log::emit_one(
        &events_path,
        cosmon_core::event_v2::EventV2::QueryStepEvaluated {
            molecule_id: mol_id.clone(),
            step_id: step.id.clone(),
            expr: query.expr.clone(),
            source: source_label.clone(),
            output_var: query.output_var.clone(),
            result_preview: preview,
        },
        None,
    );

    let formulas_dir = cosmon_filestore::resolve_formulas_dir(None);
    let formula_path = formulas_dir.join(format!("{}.formula.toml", updated.formula_id));
    advance_gate_step(ctx, store, &mol_id, &updated, formula, &formula_path)?;

    if ctx.json {
        let out = serde_json::json!({
            "command": "tackle",
            "molecule_id": mol_id.as_str(),
            "mode": "query",
            "step": step.id,
            "expr": query.expr,
            "source": source_label,
            "output_var": query.output_var,
            "result": serialised,
        });
        println!("{out}");
    } else {
        println!(
            "🔎 Query step passed: {mol_id} (step: {}, {}={serialised})",
            step.id, query.output_var,
        );
    }
    Ok(())
}

/// Resolve a [`cosmon_core::formula::QuerySource`] to a JSON document
/// the dot-path evaluator can consume.
///
/// Today's surface is small: molecule `state.json`, `prompt.md`,
/// `briefing.md` (returned as `{"text": ...}` so dot-paths can still
/// access the body), and `events.jsonl` (returned as a JSON array).
fn resolve_query_source(
    store: &FileStore,
    mol_id: &MoleculeId,
    mol_dir: &Path,
    source: &cosmon_core::formula::QuerySource,
) -> anyhow::Result<(String, serde_json::Value)> {
    use cosmon_core::formula::QuerySource;
    match source {
        QuerySource::CurrentMoleculeState => {
            let mol = store.load_molecule(mol_id)?;
            let json = serde_json::to_value(&mol)?;
            Ok((format!("molecule:{mol_id}"), json))
        }
        QuerySource::MoleculeState(target_id) => {
            let mol = store.load_molecule(target_id)?;
            let json = serde_json::to_value(&mol)?;
            Ok((format!("molecule:{target_id}"), json))
        }
        QuerySource::Prompt => {
            let path = mol_dir.join("prompt.md");
            let text = fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("failed to read prompt.md at {}: {e}", path.display())
            })?;
            Ok(("prompt".to_owned(), serde_json::json!({ "text": text })))
        }
        QuerySource::Briefing => {
            let path = mol_dir.join("briefing.md");
            let text = fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("failed to read briefing.md at {}: {e}", path.display())
            })?;
            Ok(("briefing".to_owned(), serde_json::json!({ "text": text })))
        }
        QuerySource::Events => {
            let path = mol_dir.join("events.jsonl");
            let text = fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("failed to read events.jsonl at {}: {e}", path.display())
            })?;
            let mut arr: Vec<serde_json::Value> = Vec::new();
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    arr.push(v);
                }
            }
            Ok(("events".to_owned(), serde_json::Value::Array(arr)))
        }
    }
}

// ---------------------------------------------------------------------------
// LLM execution — checkpointed streaming step
// ---------------------------------------------------------------------------

/// Execute a `[steps.llm]` step: stream a completion from the registered
/// provider into the configured output path with checkpoint flushing,
/// retrying from the on-disk prefix on per-checkpoint stalls. Emits a
/// typed `ExternalChannelTimeout` event on stalls, retries up to
/// `max_retries`, and advances the molecule on success or collapses on
/// budget exhaustion.
#[allow(clippy::too_many_lines)]
fn execute_llm(
    ctx: &Context,
    store: &FileStore,
    mol: MoleculeData,
    formula: &Formula,
    step: &cosmon_core::formula::Step,
) -> anyhow::Result<()> {
    use crate::llm::{lookup_provider, run_attempt, FileSink, RunOutcome, SystemClock};
    use cosmon_core::event_v2::ExternalChannelTimeoutKind;

    let mol_id = mol.id.clone();
    let mol_dir = store.molecule_dir(&mol_id);
    let events_path = cosmon_filestore::resolve_state_dir(None).join("events.jsonl");

    let Some(spec) = step.llm.as_ref() else {
        anyhow::bail!("execute_llm called on non-llm step (internal bug)");
    };

    // Resolve provider before mutating molecule state — fail fast.
    let Some(provider) = lookup_provider(&spec.provider) else {
        let reason = format!(
            "unknown llm provider \"{}\" (registered providers: mock)",
            spec.provider,
        );
        let mut updated = mol;
        updated.status = MoleculeStatus::Collapsed;
        updated.collapse_reason = Some(reason.clone());
        updated.updated_at = Utc::now();
        store.save_molecule(&mol_id, &updated)?;
        return Err(anyhow::anyhow!(reason));
    };

    // Mark Running.
    let mut updated = mol;
    if updated.status == MoleculeStatus::Pending || updated.status == MoleculeStatus::Queued {
        updated.status = MoleculeStatus::Running;
        updated.updated_at = Utc::now();
        store.save_molecule(&mol_id, &updated)?;
    }

    // Resolve prompt body.
    let prompt = match (spec.prompt.as_deref(), spec.prompt_file.as_ref()) {
        (Some(s), _) => s.to_owned(),
        (None, Some(rel)) => {
            let path = mol_dir.join(rel);
            fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("failed to read prompt_file {}: {e}", path.display())
            })?
        }
        (None, None) => {
            anyhow::bail!("internal bug: llm step missing prompt (validator should reject)");
        }
    };

    // Output path is relative to the molecule directory.
    let output_full = mol_dir.join(&spec.output_path);
    let mut sink = FileSink::open(&output_full)?;

    let clock = SystemClock;
    let mut attempt = 1u32;
    let outcome = loop {
        let attempt_outcome = run_attempt(spec, &prompt, &mut sink, provider.as_ref(), &clock)?;
        match attempt_outcome {
            RunOutcome::Completed { .. } => break attempt_outcome,
            RunOutcome::Stalled {
                bytes_flushed,
                age_s,
            } => {
                let _ = cosmon_state::event_log::emit_one(
                    &events_path,
                    cosmon_core::event_v2::EventV2::ExternalChannelTimeout {
                        molecule_id: mol_id.clone(),
                        step_id: step.id.clone(),
                        provider: spec.provider.clone(),
                        kind: ExternalChannelTimeoutKind::Checkpoint,
                        age_s: Some(age_s),
                        bytes_flushed,
                        attempt,
                    },
                    None,
                );
                if attempt >= spec.max_retries {
                    break attempt_outcome;
                }
                attempt += 1;
            }
            RunOutcome::ProviderAborted {
                bytes_flushed,
                ref detail,
            } => {
                let _ = cosmon_state::event_log::emit_one(
                    &events_path,
                    cosmon_core::event_v2::EventV2::ExternalChannelTimeout {
                        molecule_id: mol_id.clone(),
                        step_id: step.id.clone(),
                        provider: spec.provider.clone(),
                        kind: ExternalChannelTimeoutKind::ProviderAborted,
                        age_s: None,
                        bytes_flushed,
                        attempt,
                    },
                    None,
                );
                let _ = detail;
                if attempt >= spec.max_retries {
                    break attempt_outcome;
                }
                attempt += 1;
            }
            RunOutcome::TotalBudgetExceeded { bytes_flushed } => {
                let _ = cosmon_state::event_log::emit_one(
                    &events_path,
                    cosmon_core::event_v2::EventV2::ExternalChannelTimeout {
                        molecule_id: mol_id.clone(),
                        step_id: step.id.clone(),
                        provider: spec.provider.clone(),
                        kind: ExternalChannelTimeoutKind::TotalBudget,
                        age_s: None,
                        bytes_flushed,
                        attempt,
                    },
                    None,
                );
                break attempt_outcome;
            }
        }
    };

    match outcome {
        RunOutcome::Completed {
            bytes_flushed,
            checkpoints,
        } => {
            let formulas_dir = cosmon_filestore::resolve_formulas_dir(None);
            let formula_path = formulas_dir.join(format!("{}.formula.toml", updated.formula_id));
            advance_gate_step(ctx, store, &mol_id, &updated, formula, &formula_path)?;
            if ctx.json {
                let out = serde_json::json!({
                    "command": "tackle",
                    "molecule_id": mol_id.as_str(),
                    "mode": "llm",
                    "step": step.id,
                    "provider": spec.provider,
                    "model": spec.model,
                    "bytes_flushed": bytes_flushed,
                    "checkpoints": checkpoints,
                    "result": "completed",
                });
                println!("{out}");
            } else {
                println!(
                    "🤖 LLM step passed: {mol_id} (step: {}, {bytes_flushed} bytes, {checkpoints} checkpoints)",
                    step.id,
                );
            }
            Ok(())
        }
        RunOutcome::Stalled { .. }
        | RunOutcome::ProviderAborted { .. }
        | RunOutcome::TotalBudgetExceeded { .. } => {
            let reason = format!("llm step failed after {attempt} attempt(s): {outcome:?}");
            let mut updated2 = store.load_molecule(&mol_id)?;
            updated2.status = MoleculeStatus::Collapsed;
            updated2.collapse_reason = Some(reason.clone());
            updated2.updated_at = Utc::now();
            store.save_molecule(&mol_id, &updated2)?;
            Err(anyhow::anyhow!(reason))
        }
    }
}

/// Emit a `GateStarted` event.
fn emit_gate_started(events_path: &Path, mol_id: &MoleculeId, step_id: &str, command: &str) {
    let _ = cosmon_state::event_log::emit_one(
        events_path,
        cosmon_core::event_v2::EventV2::GateStarted {
            molecule_id: mol_id.clone(),
            step_id: step_id.to_owned(),
            command: command.to_owned(),
        },
        None,
    );
}

/// Emit a `GateFailed` event.
fn emit_gate_failed(
    events_path: &Path,
    mol_id: &MoleculeId,
    step_id: &str,
    exit_code: i32,
    stderr_tail: &str,
) {
    let _ = cosmon_state::event_log::emit_one(
        events_path,
        cosmon_core::event_v2::EventV2::GateFailed {
            molecule_id: mol_id.clone(),
            step_id: step_id.to_owned(),
            exit_code,
            stderr_tail: stderr_tail.to_owned(),
        },
        None,
    );
}

/// Record a typed root-spawn refusal (COSMON-DEV #20 / contract-20A outcome 2).
///
/// Appended to `state/events.jsonl` as a `tackle_refused` line carrying the
/// [`RootRefusalReason`](cosmon_core::root_spawn_policy::RootRefusalReason)
/// token *before* any worker exists, so an audit (and the container repro
/// harness, which keys on `type == "tackle_refused"` and a `reason` matching
/// `root`) can tell a deliberate root-refusal apart from a crash. A refusal is
/// never a silent no-op — the anti-silent-spend discipline applied to the
/// privilege boundary. Best-effort: a write failure must not mask the refusal
/// the caller already returns.
///
/// `wid` is `None` when the refusal fires at the entry of `cs tackle`, where no
/// worker id has been minted yet — which is the nominal case since the gate was
/// hoisted there.
///
/// # One sink, appended and never created
///
/// The refusal exists to stop a root dispatcher from leaving root-owned residue
/// on a galaxy whose worker uid is not root, and `events.jsonl` is not exempt
/// from that: a `create(true)` here would make the refusal itself the very
/// thing it refuses, one file smaller. So the galaxy ledger is opened
/// append-only and a missing one is skipped. It exists from `cs init` onward,
/// so the refusal reaches it in every ordinary case — it is what the pinning
/// test and the container repro harness read.
///
/// This function used to write the same line to a **second**, molecule-local
/// file "defensively", and it *created* that file to do so — the write the
/// refusal exists to prevent, producing the artefact that then made the
/// refusal look recorded. It was the COSMON-DEV #20 shape in miniature: two
/// writers, two truths, and the truth an operator reads is whichever file
/// happened to be writable.
///
/// Two earlier versions of this comment called that file a sink, and both were
/// wrong. A molecule has **no event journal of its own.** A molecule directory
/// sometimes contains an `events.jsonl`, and when it does it holds diagnostic
/// probe records — measured across the development galaxy, 152 of the 164 that
/// exist contain nothing but `adapter_pane_signature_checked`, and the only
/// other types present anywhere are `adapter_liveness_probed`,
/// `model_observed` and `worker_spawn_attempted`. A molecule that ran to
/// completion without a pane probe has no such file either, so its absence
/// after a refusal was never a regression in visibility; there was nothing
/// there to lose.
///
/// Molecule-scoped visibility comes instead from
/// [`cosmon_state::journal::MoleculeJournal`], which *projects* this row out of
/// the galaxy ledger rather than storing a copy of it — so
/// `cs events journal <id>` says why a molecule never started without anything
/// having been written per-molecule at all.
///
/// Do not "fix" the absence by creating the file here; creating it is the
/// residue. And do not re-add a second sink: if a per-molecule file seems
/// needed, it is the projection that is missing a caller, not the ledger that
/// is missing a copy.
fn record_root_spawn_refusal(
    mol_id: &MoleculeId,
    wid: Option<&WorkerId>,
    reason: &cosmon_core::root_spawn_policy::RootRefusalReason,
) {
    let line = serde_json::json!({
        "type": "tackle_refused",
        "molecule_id": mol_id.as_str(),
        "worker_id": wid.map(WorkerId::as_str),
        "reason": reason.as_token(),
        "detail": reason.to_string(),
    });
    let events_path = cosmon_filestore::resolve_state_dir(None).join("events.jsonl");
    if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&events_path) {
        let _ = writeln!(f, "{line}");
    }
}

/// The operator-facing error a typed root-spawn refusal turns into.
///
/// One function, two call sites — the hoisted gate at the entry of
/// [`run`] and the deep gate in [`spawn_claude_and_prompt`] — so the two can
/// never drift into telling an operator two different things about the same
/// decision. The reporter verified this text against v0.4.0; it is unchanged.
fn root_spawn_refusal_error(
    mol_id: &MoleculeId,
    reason: &cosmon_core::root_spawn_policy::RootRefusalReason,
) -> anyhow::Error {
    // The trailing advice must match the refusal (issue #20). Telling an
    // operator who ALREADY set `COSMON_WORKER_UID` to set it is noise that
    // sends them down the wrong path; that reason carries its own remedy in
    // its Display, so we do not bolt a second one on.
    let next_step = match reason {
        cosmon_core::root_spawn_policy::RootRefusalReason::NoNonRootTarget => {
            " Set COSMON_WORKER_UID to a non-zero uid to enable \
             privilege-drop demotion, or run cs as a non-root user."
        }
        // Both of these carry their own remedy in their `Display`: the
        // unprovisioned one names the path that resisted the repair, the
        // shared-storage one names the uid to run as and the guide. A second,
        // vaguer remedy bolted on here would compete with it, and the operator
        // would follow whichever came last.
        cosmon_core::root_spawn_policy::RootRefusalReason::UnprovisionedTarget { .. }
        | cosmon_core::root_spawn_policy::RootRefusalReason::DemoteSharesRepositoryStorage {
            ..
        } => "",
    };
    anyhow::anyhow!(
        "cs tackle: {reason} (molecule {}).{next_step}",
        mol_id.as_str()
    )
}

/// Write captured gate output to `MOLECULE_DIR/gate-output.log`.
pub(super) fn write_gate_log(
    mol_dir: &Path,
    mol_id: &MoleculeId,
    step_id: &str,
    command: &str,
    output: &std::process::Output,
    duration_ms: u64,
) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let exit_code = output.status.code().unwrap_or(-1);
    let log_content = format!(
        "# Gate: {mol_id} (step: {step_id})\n\
         # Command: {command}\n\
         # Exit code: {exit_code}\n\
         # Duration: {duration_ms}ms\n\n\
         --- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}",
    );
    let _ = fs::write(mol_dir.join("gate-output.log"), &log_content);
}

/// Handle a successful gate step: emit event, advance molecule.
#[allow(clippy::too_many_arguments)]
fn handle_gate_success(
    ctx: &Context,
    store: &FileStore,
    events_path: &Path,
    mol_id: &MoleculeId,
    mol: &MoleculeData,
    formula: &Formula,
    step: &cosmon_core::formula::Step,
    exit_code: i32,
    duration_ms: u64,
) -> anyhow::Result<()> {
    let _ = cosmon_state::event_log::emit_one(
        events_path,
        cosmon_core::event_v2::EventV2::GateCompleted {
            molecule_id: mol_id.clone(),
            step_id: step.id.clone(),
            exit_code,
            duration_ms,
        },
        None,
    );

    let formulas_dir = cosmon_filestore::resolve_formulas_dir(None);
    let formula_path = formulas_dir.join(format!("{}.formula.toml", mol.formula_id));
    advance_gate_step(ctx, store, mol_id, mol, formula, &formula_path)?;

    if ctx.json {
        let out = serde_json::json!({
            "command": "tackle",
            "molecule_id": mol_id.as_str(),
            "mode": "gate",
            "step": step.id,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "result": "completed",
        });
        println!("{out}");
    } else {
        println!(
            "⚡ Gate passed: {mol_id} (step: {}, {duration_ms}ms)",
            step.id,
        );
    }
    Ok(())
}

/// Handle a failed gate step: emit event, collapse molecule.
#[allow(clippy::too_many_arguments)]
fn handle_gate_failure(
    ctx: &Context,
    store: &FileStore,
    events_path: &Path,
    mol_id: &MoleculeId,
    mol: &MoleculeData,
    step: &cosmon_core::formula::Step,
    exit_code: i32,
    stderr: &str,
    timed_out: bool,
    duration: &std::time::Duration,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let stderr_tail = crate::text::tail_bytes(stderr.trim(), 500).to_owned();
    let reason = if timed_out {
        format!(
            "gate timed out after {}s (limit: {timeout_secs}s)",
            duration.as_secs(),
        )
    } else {
        format!(
            "gate failed (exit {exit_code}): {}",
            stderr_tail.lines().last().unwrap_or("(no stderr)"),
        )
    };

    emit_gate_failed(
        events_path,
        mol_id,
        &step.id,
        if timed_out { -1 } else { exit_code },
        &stderr_tail,
    );

    let final_status = collapse_failed_step(store, mol_id, mol, &reason)?;

    if ctx.json {
        let out = serde_json::json!({
            "command": "tackle",
            "molecule_id": mol_id.as_str(),
            "mode": "gate",
            "step": step.id,
            "exit_code": exit_code,
            "result": final_status,
            "reason": reason,
        });
        println!("{out}");
    } else {
        eprintln!("💥 Gate failed: {mol_id} — {reason}");
    }
    Ok(())
}

/// Collapse a failed executor against fresh state, preserving concurrent edits.
///
/// A terminal state or a changed lifecycle/progression belongs to the actor
/// that wrote it. Metadata-only edits are retained when collapsing. A writer
/// racing the conditional save gets one reload before a conflict is returned.
fn collapse_failed_step(
    store: &dyn StateStore,
    mol_id: &MoleculeId,
    started: &MoleculeData,
    reason: &str,
) -> anyhow::Result<MoleculeStatus> {
    for attempt in 0..2 {
        let (mut current, revision) = store.load_molecule_revisioned(mol_id)?;
        if matches!(
            current.status,
            MoleculeStatus::Completed | MoleculeStatus::Collapsed
        ) || current.status != started.status
            || current.current_step != started.current_step
            || current.completed_steps != started.completed_steps
        {
            return Ok(current.status);
        }
        current.status = MoleculeStatus::Collapsed;
        current.collapse_reason = Some(reason.to_owned());
        current.updated_at = Utc::now();
        match store.save_molecule_if_revision(mol_id, &current, &revision) {
            Ok(()) => return Ok(current.status),
            Err(cosmon_core::error::CosmonError::RevisionConflict(_)) if attempt == 0 => {}
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("executor failure raced with another transition for {mol_id}")
}

/// Advance a molecule past a completed gate step.
///
/// Uses the same `evolve` logic as `cs evolve` to advance `current_step` and
/// mark completion if this was the last step.
fn advance_gate_step(
    ctx: &Context,
    store: &dyn StateStore,
    mol_id: &MoleculeId,
    mol: &MoleculeData,
    formula: &Formula,
    _formula_path: &Path,
) -> anyhow::Result<()> {
    use cosmon_core::evolve;

    let request = evolve::EvolveRequest {
        evidence: "gate step completed (exit 0)".to_owned(),
        timestamp: Utc::now(),
    };
    let outcome = evolve::evolve(
        mol.status,
        mol.current_step,
        &mol.completed_steps,
        formula,
        &request,
    )?;

    // Persist the step advancement.
    let (mut updated, revision) = store.load_molecule_revisioned(mol_id)?;
    if matches!(
        updated.status,
        MoleculeStatus::Completed | MoleculeStatus::Collapsed
    ) || updated.status != mol.status
        || updated.current_step != mol.current_step
        || updated.completed_steps != mol.completed_steps
    {
        anyhow::bail!("gate completion raced with another transition for {mol_id}");
    }
    let step_id = cosmon_core::id::StepId::new(&outcome.completed_step.id)?;
    updated.completed_steps.push(step_id);
    updated.updated_at = Utc::now();

    let is_completed = matches!(outcome.new_state, evolve::NewState::Completed);

    match &outcome.new_state {
        evolve::NewState::Active { current_step, .. } => {
            updated.current_step = *current_step;
        }
        evolve::NewState::Completed => {
            if formula.freeze_on_last_step {
                updated.status = MoleculeStatus::Frozen;
            } else {
                updated.status = MoleculeStatus::Completed;
            }
        }
        _ => {}
    }

    store.save_molecule_if_revision(mol_id, &updated, &revision)?;
    if updated.status == MoleculeStatus::Completed {
        super::harvest_queue::record_completion_head(&ctx.state_dir(), mol_id);
    }

    // Emit step-completed event.
    let events_path = ctx.state_dir().join("events.jsonl");
    let _ = cosmon_state::event_log::emit_one(
        &events_path,
        cosmon_core::event_v2::EventV2::MoleculeStepCompleted {
            molecule_id: mol_id.clone(),
            step: outcome.completed_step.index,
            total: formula.steps.len(),
            duration_ms: None,
            step_hash: None,
            evidence: Some("gate step completed (exit 0)".to_owned()),
        },
        None,
    );

    if is_completed {
        let _ = cosmon_state::event_log::emit_one(
            &events_path,
            cosmon_core::event_v2::EventV2::MoleculeCompleted {
                molecule_id: mol_id.clone(),
                duration_ms: None,
                reason: "all gate steps completed".to_owned(),
                summary: Some("gate step completed (exit 0)".to_owned()),
            },
            None,
        );
        if !ctx.json {
            println!("✅ Molecule {mol_id} completed (all steps done)");
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Molecule resolution (exact, prefix, fuzzy)
// ---------------------------------------------------------------------------

/// Resolve a molecule by exact ID, prefix, or substring match.
fn resolve_molecule(store: &FileStore, query: &str) -> anyhow::Result<MoleculeData> {
    // Try exact match first.
    if let Ok(exact_id) = MoleculeId::new(query) {
        if let Ok(mol) = store.load_molecule(&exact_id) {
            return Ok(mol);
        }
    }

    // List all molecules and search.
    let all = store.list_molecules(&MoleculeFilter::default())?;

    // Prefix match.
    let prefix_matches: Vec<_> = all
        .iter()
        .filter(|m| m.id.as_str().starts_with(query))
        .collect();

    if prefix_matches.len() == 1 {
        return Ok(prefix_matches[0].clone());
    }

    // Substring match across id, formula_id, title, and topic.
    let query_lower = query.to_lowercase();
    let substr_matches: Vec<_> = all
        .iter()
        .filter(|m| {
            let id_lower = m.id.as_str().to_lowercase();
            let formula_lower = m.formula_id.as_str().to_lowercase();
            let title_lower = m
                .variables
                .get("title")
                .map_or(String::new(), |s| s.to_lowercase());
            let topic_lower = m
                .variables
                .get("topic")
                .map_or(String::new(), |s| s.to_lowercase());
            id_lower.contains(&query_lower)
                || formula_lower.contains(&query_lower)
                || title_lower.contains(&query_lower)
                || topic_lower.contains(&query_lower)
        })
        .collect();

    match substr_matches.len() {
        0 => Err(anyhow::anyhow!("no molecule matching \"{query}\"")),
        1 => Ok(substr_matches[0].clone()),
        n => {
            // If prefix matched multiple, report those. Otherwise report substring matches.
            let matches = if prefix_matches.len() > 1 {
                &prefix_matches
            } else {
                &substr_matches
            };
            let lines: Vec<_> = matches
                .iter()
                .map(|m| {
                    let label = m
                        .variables
                        .get("topic")
                        .or_else(|| m.variables.get("title"))
                        .map_or_else(|| m.formula_id.as_str().to_owned(), String::clone);
                    format!("  {} ({})", m.id, label)
                })
                .collect();
            Err(anyhow::anyhow!(
                "ambiguous query \"{query}\" matches {n} molecules:\n{}",
                lines.join("\n")
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// FleetSpec loading
// ---------------------------------------------------------------------------

/// Load a [`FleetSpec`] for the current project.
///
/// Tries `.cosmon/fleet.toml` first (relative to the state directory's parent,
/// which is `.cosmon/`). If the file is missing or fails to parse, falls back
/// to [`FleetSpec::default_singleton()`] — a single-agent fleet that matches
/// today's solo-worker behavior exactly.
///
/// This function is infallible: the fleet-of-one path never errors.
fn load_fleet_spec(state_dir: &Path) -> FleetSpec {
    let fleet_toml_path = state_dir.parent().unwrap_or(state_dir).join("fleet.toml");

    match fs::read_to_string(&fleet_toml_path) {
        Ok(text) => FleetSpec::parse(&text).unwrap_or_else(|_| FleetSpec::default_singleton()),
        Err(_) => FleetSpec::default_singleton(),
    }
}

// ---------------------------------------------------------------------------
// Fleet briefing auto-injection
// ---------------------------------------------------------------------------

/// Try to auto-inject a briefing from the fleet template when `briefing.md`
/// does not exist.
///
/// Looks for `.cosmon/fleet.toml` (or the path given by the molecule's
/// `fleet_template` variable), parses it as a [`FleetSpec`], and searches
/// the `[[agents]]` entries for one whose name matches the molecule's
/// `formula_id`. If found and the agent has a `prompt`, the prompt is
/// written to `briefing_path` with a standard header so the bootstrap
/// prompt picks it up.
///
/// This is a **fallback**: if `briefing.md` already exists (written by a
/// parent planner), the caller never reaches this function.
fn try_inject_fleet_briefing(
    state_dir: &Path,
    mol: &MoleculeData,
    briefing_path: &Path,
) -> Option<String> {
    // Resolve fleet.toml: check molecule variable override, else .cosmon/fleet.toml.
    let fleet_toml_path = mol.variables.get("fleet_template").map_or_else(
        || {
            // state_dir is .cosmon/state/ — parent is .cosmon/
            state_dir.parent().unwrap_or(state_dir).join("fleet.toml")
        },
        PathBuf::from,
    );

    let toml_text = fs::read_to_string(&fleet_toml_path).ok()?;
    let spec = FleetSpec::parse(&toml_text).ok()?;

    // Convention: fleet agent name == molecule formula_id.
    let formula_name = mol.formula_id.as_str();
    let agent = spec
        .agents
        .iter()
        .find(|a| a.name.as_str() == formula_name)?;

    let prompt = agent.prompt.as_deref()?;
    if prompt.is_empty() {
        return None;
    }

    // Build the briefing with standard structure.
    let briefing = format!(
        "# Molecule: {mol_id}\n\n## Role\n\n{prompt}\n",
        mol_id = mol.id,
        prompt = prompt,
    );

    // Write to disk so subsequent reads (e.g. resume) find it.
    if let Some(parent) = briefing_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // committee-posture: exempt — the caller (`cs tackle`, step 4) delivers the
    // pointer on the very next statement, on whichever briefing this returns.
    if fs::write(briefing_path, &briefing)
        .and_then(|()| {
            cosmon_state::briefing_render::record_rendered_briefing(
                briefing_path.parent().unwrap_or(Path::new(".")),
            )
        })
        .is_ok()
    {
        eprintln!("auto-injected briefing from fleet agent \"{}\"", agent.name);
        Some(briefing)
    } else {
        // Write failed — proceed without briefing (current behavior).
        None
    }
}

// ---------------------------------------------------------------------------
// Formula loading
// ---------------------------------------------------------------------------

/// What resolving a molecule's `formula_id` against the registry actually
/// found (task-20260725-eb3b).
///
/// The distinction is load-bearing and used to be thrown away. A molecule
/// carries its formula **by id**, and `cs tackle` resolves that id against the
/// *mission project's* `.cosmon/formulas/` — not against the directory the
/// polymer germinated from. When a spore ships its own formulas and they were
/// never installed into that registry, the id resolves to nothing, every
/// per-step `adapter` / `model` pin the spore declared is unreachable, and the
/// run silently falls back to the adapter default. Collapsing that case into
/// `None` made "the formula was never found" indistinguishable from "the
/// formula deliberately pins nothing" — one is a broken dependency, the other
/// is a design choice, and the operator was shown the same silence for both.
///
/// Observed twice on full-lane spore runs: 23 nodes ran flat on one model
/// while the `model_selected` event reported `source = default` with a
/// fallback reason that read "no formula-step model pin".
enum FormulaResolution {
    /// The registry held the formula and it parsed.
    Loaded(Box<Formula>),
    /// No file at `<formulas_dir>/<id>.formula.toml` — an unresolvable
    /// reference, not an absent pin.
    NotFound { path: PathBuf },
    /// The file exists but could not be read (permissions, a broken symlink).
    Unreadable { path: PathBuf, error: String },
    /// The file exists and was read, but is not a valid formula.
    Unparseable { path: PathBuf, error: String },
}

impl FormulaResolution {
    /// The formula, if one was actually loaded.
    fn into_formula(self) -> Option<Formula> {
        match self {
            Self::Loaded(f) => Some(*f),
            _ => None,
        }
    }

    /// Why the id failed to resolve, in one sentence naming the id and the
    /// path that was searched — or `None` when the formula loaded fine.
    ///
    /// This is the sentence that replaces the misleading "no formula-step
    /// pin" in the recorded `fallback_reason`, and that `cs tackle` prints on
    /// stderr. Naming the searched path is the whole point: the remedy is to
    /// install the formula *there*, and an operator who is not told where
    /// cosmon looked cannot act on the warning.
    fn absence_reason(&self, formula_id: &str) -> Option<String> {
        match self {
            Self::Loaded(_) => None,
            Self::NotFound { path } => Some(format!(
                "formula `{formula_id}` not found in the registry (looked for {}); \
                 every per-step adapter/model pin it declares is unreachable",
                path.display()
            )),
            Self::Unreadable { path, error } => Some(format!(
                "formula `{formula_id}` could not be read from {} ({error}); \
                 every per-step adapter/model pin it declares is unreachable",
                path.display()
            )),
            Self::Unparseable { path, error } => Some(format!(
                "formula `{formula_id}` at {} failed to parse ({error}); \
                 every per-step adapter/model pin it declares is unreachable",
                path.display()
            )),
        }
    }
}

/// Resolve a molecule's `formula_id` against `.cosmon/formulas/`, keeping the
/// reason on failure.
///
/// [`load_formula_for_molecule`] is the `Option` view of this, kept for the
/// callers that only ask "is there a formula" and have nothing to say about
/// why there is not.
fn resolve_formula_for_molecule(mol: &MoleculeData) -> FormulaResolution {
    let formulas_dir = cosmon_filestore::resolve_formulas_dir(None);
    let path = formulas_dir.join(format!("{}.formula.toml", mol.formula_id));

    let toml_text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return FormulaResolution::NotFound { path }
        }
        Err(err) => {
            return FormulaResolution::Unreadable {
                path,
                error: err.to_string(),
            }
        }
    };
    match Formula::parse(&toml_text) {
        Ok(formula) => FormulaResolution::Loaded(Box::new(formula)),
        Err(err) => FormulaResolution::Unparseable {
            path,
            error: err.to_string(),
        },
    }
}

/// Try to load the formula for a molecule from .cosmon/formulas/.
fn load_formula_for_molecule(_state_dir: &std::path::Path, mol: &MoleculeData) -> Option<Formula> {
    resolve_formula_for_molecule(mol).into_formula()
}

/// Restate a `Default` adapter fallback in terms of the *real* cause when the
/// molecule's formula id did not resolve (task-20260725-eb3b).
///
/// Only the `Default` variant is touched, and only when the formula failed to
/// resolve: every other source came from a pin that actually fired, and a
/// formula that loaded and simply declares no `adapter` is a genuine absence
/// the existing wording already describes correctly.
#[cfg(test)]
fn sharpen_adapter_fallback(
    source: AdapterSelectionSource,
    formula_absence: Option<&str>,
) -> AdapterSelectionSource {
    cosmon_core::tackle_plan::sharpen_adapter_fallback(source, formula_absence)
}

/// The model sibling of [`sharpen_adapter_fallback`] — same rule, same reason.
#[cfg(test)]
fn sharpen_model_fallback(
    source: ModelSelectionSource,
    formula_absence: Option<&str>,
) -> ModelSelectionSource {
    cosmon_core::tackle_plan::sharpen_model_fallback(source, formula_absence)
}

// ---------------------------------------------------------------------------
// Prompt builder
// ---------------------------------------------------------------------------

/// Render the "run verification gates" step of the worker prompt.
///
/// If the project has configured any gate commands under `[gates]` in
/// `.cosmon/config.toml`, render them as an explicit numbered list so the
/// worker runs exactly what the project author specified. Otherwise fall
/// back to a neutral, language-agnostic instruction — cosmon does not
/// assume any particular toolchain.
#[cfg(test)]
fn render_gates_instruction(gates: &cosmon_core::config::GatesConfig) -> String {
    cosmon_core::tackle_plan::render_gates_instruction(gates)
}

/// The directory this dispatch's worker will actually run in — computed
/// *before* it exists, so `--dry-run` prints the same brief the real
/// dispatch would. Delegates to the pure decision half in
/// `cosmon_core::tackle_plan`.
#[cfg(test)]
fn predicted_sandbox_root(
    workdir: Option<&str>,
    no_worktree: bool,
    mol_id: &str,
    repo_root: Option<&Path>,
) -> Option<PathBuf> {
    cosmon_core::tackle_plan::predicted_sandbox_root(workdir, no_worktree, mol_id, repo_root)
}

/// Project the molecule fields the pure tackle decision reads
/// ([`cosmon_core::tackle_plan::MoleculeBrief`]) out of the state record —
/// the seam between the state port and the I/O-free plan builder.
fn molecule_brief(mol: &MoleculeData) -> cosmon_core::tackle_plan::MoleculeBrief<'_> {
    cosmon_core::tackle_plan::MoleculeBrief {
        id: &mol.id,
        kind: mol.kind,
        formula_id: &mol.formula_id,
        current_step: mol.current_step,
        total_steps: mol.total_steps,
        variables: &mol.variables,
        protected_paths: &mol.protected_paths,
    }
}

/// Build the bootstrap prompt that gives the agent full context.
///
/// Delegates to the pure prompt builder in `cosmon_core::tackle_plan`,
/// projecting the molecule record through [`molecule_brief`]. Kept here so
/// the extensive prompt regression tests below keep their historical
/// call shape (`&MoleculeData`).
#[cfg(test)]
fn build_prompt(
    mol: &MoleculeData,
    formula: Option<&Formula>,
    briefing: Option<&str>,
    config: &ProjectConfig,
    molecule_dir: &Path,
    adapter_name: &str,
    sandbox_root: Option<&Path>,
) -> String {
    cosmon_core::tackle_plan::build_prompt(
        &molecule_brief(mol),
        formula,
        briefing,
        config,
        molecule_dir,
        adapter_name,
        sandbox_root,
    )
}

// ---------------------------------------------------------------------------
// Git worktree
// ---------------------------------------------------------------------------

/// Resolve the git branch to start from, based on the molecule's
/// `BlockedBy` dependencies. If a dependency's branch (`feat/{dep_id}`)
/// exists locally, we branch from it so the worktree inherits the
/// predecessor's output. If multiple blocker branches exist, we pick the
/// one with the **most recent tip commit** (highest committer timestamp).
/// Falls back to `None` (= branch from HEAD/main) if no dependency branch
/// exists.
///
/// This aligns the git DAG with the cosmon DAG: the reviewer's branch
/// is a child of the writer's branch, so `wiki/article.md` is already
/// present without needing a merge into main first.
///
/// # Multi-blocker selection rule (decision task-20260712-2686, C6-2)
///
/// The intended rule is **most-recent-by-commit-timestamp**, matching this
/// function's historical contract and `docs/architectural-invariants.md`
/// §3c ("finds the most recent completed blocker's branch"). The prior
/// implementation returned the *first* blocker in `blocked_by()` iteration
/// order whose branch existed — an artefact of link-insertion order, not a
/// meaningful choice, and a silent drift from both the docstring and the
/// doctrine (C6-2). Iteration order must **not** decide the branch point.
///
/// A **fundamental git limitation** bounds this: a branch has a single
/// parent, so a worktree can inherit at most *one* sibling blocker's output.
/// When ≥2 blocker branches are still live (neither merged into `main`),
/// the selected start-point carries only the freshest one's output; the
/// others stay invisible until they merge. This case only arises on a
/// **manual** `cs tackle` with multiple un-`done` blockers — under `cs run`,
/// merge-before-dispatch (§3d) deletes each blocker branch before dispatch,
/// so this function returns `None` and `base = main` already holds every
/// merged output. We emit a warning (below) so the operator knows to prefer
/// `cs run` for true multi-blocker convergence.
/// Whether this `cs tackle` is an **exposed / multi-tenant** launch — a worker
/// spawned through the RPP API rather than by a local operator.
///
/// Signalled by `COSMON_API_REQUEST=1`, the envelope marker the rpp-adapter
/// sets on *every* subprocess it spawns (see
/// `cosmon-rpp-adapter::subprocess` — `.env(env::COSMON_API_REQUEST, "1")`).
/// It is the canonical "came through the hosted API" bit: always present on the
/// tenant path, absent for a local operator's `cs tackle`. Used by the egress
/// preflight (RÉSIDUEL SÉCU B, task-20260713-d436) to force hard enforcement so
/// a strict-local policy that cannot be kernel-enforced on an exposed host is
/// refused rather than degraded to an unconfined passthrough shell.
///
/// `env_lookup` is injected so the predicate is unit-testable without mutating
/// the process environment (same seam as `tackle_env`'s helpers).
fn egress_launch_is_exposed<F>(env_lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup("COSMON_API_REQUEST").as_deref() == Some("1")
}

/// Resolve the integration base to persist on the molecule at tackle time.
///
/// Precedence:
///
/// 1. `--base <branch>` — the operator names the trunk explicitly. The ref is
///    validated as an existing **local branch** (not a tag, not a remote-only
///    ref): `cs done` merges by checking that HEAD *is* that branch, so a base
///    that cannot be checked out would only surface as a `NotOnBase` refusal
///    much later, after the worker has already done its work.
/// 2. The base already persisted on the molecule — so a re-tackle (`--force`,
///    a resumed dispatch) keeps the trunk it was cut from without the operator
///    having to retype `--base`.
/// 3. `None` — no molecule-level base. The branch is cut from the ambient
///    `HEAD` and `cs done` falls back to `COSMON_BASE_BRANCH` → `origin/HEAD`
///    → `"main"`, exactly as before this flag existed.
///
/// # Errors
///
/// Returns an error when `--base` names a branch that does not exist locally.
/// Failing here is deliberate: the alternative is cutting the worker's branch
/// from the ambient HEAD while recording a base it will never merge into.
fn resolve_tackle_base(
    repo_root: &std::path::Path,
    requested: Option<&str>,
    persisted: Option<String>,
) -> anyhow::Result<Option<String>> {
    let Some(requested) = requested else {
        return Ok(persisted);
    };
    validate_base_flag(repo_root, requested).map(Some)
}

/// Validate a `--base <BRANCH>` value against the repository at `repo_root`.
///
/// The one refusal every writer of a molecule's `base_branch` shares —
/// `cs tackle --base`, `cs nucleate --base` (and its `--from` declarations),
/// and `cs run --base`. The policy lives in
/// [`cosmon_cli::base_branch::validate_requested_base`]; this wrapper supplies
/// the git probe and names the repository in the refusal.
///
/// # Errors
///
/// Returns an error naming the branch when it is blank or not a local branch.
pub(crate) fn validate_base_flag(
    repo_root: &std::path::Path,
    requested: &str,
) -> anyhow::Result<String> {
    use cosmon_cli::base_branch::{validate_requested_base, GitBranchProbe};
    validate_requested_base(requested, &GitBranchProbe::new(repo_root))
        .map_err(|e| anyhow::anyhow!("{e}\n(repository: {})", repo_root.display()))
}

fn resolve_branch_start_point(repo_root: &std::path::Path, mol: &MoleculeData) -> Option<String> {
    let blockers = mol.blocked_by();
    if blockers.is_empty() {
        return None;
    }

    // Collect every blocker whose `feat/{id}` branch exists locally, paired
    // with its tip's committer timestamp (unix seconds). `git log -1 --format=%ct
    // <ref>` both probes existence (non-zero exit if the ref is missing) and
    // reads the timestamp in a single call.
    let mut live: Vec<(String, i64)> = Vec::new();
    for dep_id in blockers {
        let branch = format!("feat/{dep_id}");
        let out = std::process::Command::new("git")
            .args([
                "-C",
                &repo_root.to_string_lossy(),
                "log",
                "-1",
                "--format=%ct",
                &format!("refs/heads/{branch}"),
            ])
            .output();
        if let Ok(o) = out {
            if o.status.success() {
                if let Ok(ts) = String::from_utf8_lossy(&o.stdout).trim().parse::<i64>() {
                    live.push((branch, ts));
                }
            }
        }
    }

    if live.len() >= 2 {
        eprintln!(
            "cs tackle: {} live blocker branches found; a git worktree inherits \
             a single parent, so branching from the most-recent blocker leaves \
             the others' output invisible until they merge. Prefer `cs run` \
             (merge-before-dispatch) for true multi-blocker convergence.",
            live.len()
        );
    }

    // Pick the most-recent tip. Ties are broken by `blocked_by()` order —
    // we only replace `best` on a *strictly* greater timestamp, so the
    // first-declared blocker wins an exact tie. Deterministic either way.
    let mut best: Option<(String, i64)> = None;
    for (branch, ts) in live {
        if best.as_ref().is_none_or(|(_, best_ts)| ts > *best_ts) {
            best = Some((branch, ts));
        }
    }
    best.map(|(branch, _)| branch)
}

/// Resolve this molecule's reviewed-tree pin to a git start point, or refuse
/// the dispatch.
///
/// Returns `Ok(None)` for the unpinned molecule — the overwhelming majority —
/// which leaves every existing dispatch path byte-identical. Returns
/// `Ok(Some(rev))` for a base known to carry the pinned tree. Returns `Err` when
/// the pin cannot be satisfied, which is the load-bearing half: choosing the
/// right base is a convenience, and refusing to launch onto the wrong artefact
/// is what makes the pin a constraint instead of a sentence in a contract.
///
/// # The candidate bases, and why these
///
/// `HEAD` first, because the ambient checkout is very often already right and
/// preferring it keeps the common case free of surprise. Then the molecule's
/// persisted base branch, then `main` — the two places a reviewed head lives
/// once the work under review has merged, which is the shape that produced the
/// measured incident: the seat was pinned to a tree that `main` carried while
/// the dispatching worktree sat on an older one.
///
/// The list is deliberately short and named rather than a search over all refs.
/// A pin is satisfied by a base a human can point at; scanning history for any
/// commit that happens to carry the tree would resolve pins nobody meant and
/// would make the failure mode "it found something" instead of "it refused".
fn resolve_reviewed_tree_pin(mol: &MoleculeData) -> anyhow::Result<Option<String>> {
    use cosmon_core::committee::{
        resolve_reviewed_tree, ReviewedTreeResolution, MIN_REVIEWED_TREE_PIN, REVIEWED_TREE_VAR,
    };

    let pin = mol.variables.get(REVIEWED_TREE_VAR).map(String::as_str);
    // Cheap exit before any git call: an unpinned molecule asks nothing of the
    // repository, and must not be made to require one.
    if matches!(
        resolve_reviewed_tree(pin, &[]),
        ReviewedTreeResolution::NotPinned
    ) {
        return Ok(None);
    }
    let repo_root = find_repo_root().map_err(|e| {
        anyhow::anyhow!(
            "molecule {} pins `{REVIEWED_TREE_VAR}` but this is not a git \
             repository ({e}), so the reviewed artefact cannot be resolved and \
             the seat must not launch onto whatever happens to be here",
            mol.id,
        )
    })?;

    let mut candidates: Vec<(String, String)> = Vec::new();
    for rev in ["HEAD"]
        .into_iter()
        .map(str::to_owned)
        .chain(mol.base_branch.clone())
        .chain(std::iter::once("main".to_owned()))
    {
        if candidates.iter().any(|(r, _)| *r == rev) {
            continue;
        }
        if let Some(tree) = git_tree_of(&repo_root, &rev) {
            candidates.push((rev, tree));
        }
    }

    match resolve_reviewed_tree(pin, &candidates) {
        ReviewedTreeResolution::NotPinned => Ok(None),
        ReviewedTreeResolution::Resolved { start_point, tree } => {
            eprintln!(
                "cs tackle: reviewed tree {} pinned by the contract — cutting the \
                 worktree from '{start_point}'.",
                &tree[..tree.len().min(12)],
            );
            Ok(Some(start_point))
        }
        ReviewedTreeResolution::Unreadable { pin } => anyhow::bail!(
            "molecule {} pins `{REVIEWED_TREE_VAR} = \"{pin}\"`, which is not a \
             git tree id (expected {MIN_REVIEWED_TREE_PIN}–40 hex characters). A \
             pin no reader can interpret enforces nothing while looking as \
             though it does, so it is refused rather than ignored",
            mol.id,
        ),
        ReviewedTreeResolution::Unsatisfiable { pin, offered } => anyhow::bail!(
            "molecule {} pins reviewed tree {pin}, and no available base carries \
             it: {}. The contract convened this seat to review a specific \
             artefact; dispatching it onto another would produce a verdict about \
             a tree nobody asked about while the seat's own files DECLARE the \
             pinned one — a claimed measurement never made. Fetch or check out \
             the reviewed head (e.g. `git worktree add` on the commit whose tree \
             is {pin}), or correct `{REVIEWED_TREE_VAR}` on the molecule",
            mol.id,
            if offered.is_empty() {
                "no candidate base could be resolved at all".to_owned()
            } else {
                offered
                    .iter()
                    .map(|(r, t)| format!("{r} → {}", &t[..t.len().min(12)]))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ),
    }
}

/// The tree id a git rev points at, or `None` when the rev does not resolve.
///
/// `<rev>^{{tree}}` rather than `<rev>` on purpose: the pin is on the bytes, so
/// a branch tip and a merge commit carrying the same content answer the same
/// thing here, which is what stops a seat being refused for sitting on the
/// merge of the very work it reviews.
fn git_tree_of(repo_root: &std::path::Path, rev: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "rev-parse",
            &format!("{rev}^{{tree}}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tree = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!tree.is_empty()).then_some(tree)
}

/// Find the git repository this galaxy's work belongs to.
///
/// Delegates to [`cosmon_cli::target_repo::resolve`]: the galaxy's `[project]
/// target_repo` declaration when it has one, and otherwise the repository
/// containing the current directory — the pre-existing behaviour, unchanged
/// for every galaxy that declares nothing.
pub(super) fn find_repo_root() -> anyhow::Result<PathBuf> {
    cosmon_cli::target_repo::resolve()
}

/// Create a git branch and worktree, idempotently.
///
/// When `start_point` is `Some("feat/mol-xxx")`, the branch is created
/// from that ref instead of HEAD. This aligns the git DAG with the
/// cosmon DAG: a reviewer's worktree branches from the writer's branch,
/// so it sees the writer's output without requiring a merge into main
/// first. Information flows through branch topology.
/// The pre-spawn pressure check: reclaim derived output, and nothing else.
///
/// Failures are reported and swallowed: a dispatch must not be blocked
/// because a build directory could not be tidied. The inverse — reclaiming
/// more than the derived tier to make room — is what is structurally
/// impossible here, since this function never reads
/// [`durable_eligibility`](cosmon_core::worktree_reclaim::durable_eligibility)
/// and the pass it calls removes no worktree under any flag (ADR-178).
fn run_pressure_check(ctx: &Context, store: &dyn cosmon_state::StateStore, repo_root: &Path) {
    let base = super::worktree_reclaim::base_branch(ctx, repo_root);
    let config = match super::worktree_reclaim::reclaim_config(ctx) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("pressure check skipped: {e}");
            return;
        }
    };
    match super::worktree_reclaim::run_pass(repo_root, &base, store, &config, true) {
        Ok(pass) => {
            if pass.removed.is_empty() {
                println!(
                    "pressure check: nothing reclaimable ({} worktree(s) withheld).",
                    pass.withheld.len()
                );
            } else {
                println!(
                    "pressure check: reclaimed derived output from {} worktree(s), {} entr(ies).",
                    pass.selected.len(),
                    pass.removed.len()
                );
            }
            for f in &pass.failures {
                eprintln!("  pressure check failure: {}", f.describe());
            }
        }
        Err(e) => eprintln!("pressure check skipped: {e}"),
    }
}

pub(super) fn create_worktree(
    repo_root: &std::path::Path,
    worktree_path: &std::path::Path,
    branch: &str,
    start_point: Option<&str>,
) -> anyhow::Result<()> {
    // The implementation moved to `cosmon_runtime::tackle_exec` (issue #54 /
    // U5) so the library executor and this CLI share one worktree seam — a
    // second copy of the idempotence probes is a first copy that will one
    // day disagree. Behaviour (idempotence, unborn-HEAD seeding, operator
    // identity pinning) is unchanged; only the error type is adapted.
    // The ownership receipt (issue #57 review, finding 1) is consumed by
    // the library executor's rollback seam; this CLI path keeps its own
    // `cleanup_partial_tackle`, so the receipt is not needed here.
    cosmon_runtime::tackle_exec::create_worktree(repo_root, worktree_path, branch, start_point)
        .map(|_ownership| ())
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// See [`cosmon_runtime::tackle_exec::ensure_base_commit`] — moved with
/// `create_worktree` (issue #54 / U5); this alias keeps the historical
/// call sites and tests in place.
#[cfg(test)]
use cosmon_runtime::tackle_exec::ensure_base_commit;
/// See [`cosmon_runtime::tackle_exec::git_config_value`] — moved with
/// `create_worktree` (issue #54 / U5).
use cosmon_runtime::tackle_exec::git_config_value;

// Fleet registration (`register_tackle_worker`) moved to
// `cosmon_runtime::dispatch_ledger` with the rest of the ledger
// (issue #54 / U5) — it was the ledger's only fallible post-write step and
// the two are one act.

/// Detach a `cs realized-watch` child for this dispatch (round-4 / COND-1).
///
/// Re-execs the current binary so the watcher and the dispatcher can never
/// skew versions, parks the child in its own process group (it must survive
/// `cs tackle` returning and any signal aimed at the operator's shell), and
/// silences its stdio — the watcher speaks only through `events.jsonl`.
/// Best-effort: a spawn failure costs the first-turn guarantee for this run
/// (the `cs wait`/`cs run` pollers and the completion seam still capture),
/// never the dispatch itself.
fn spawn_realized_watcher(
    state_dir: &Path,
    mol_id: &MoleculeId,
    worktree_path: &Path,
    // The `CLAUDE_CONFIG_DIR` the worker was launched under, straight from
    // the spawn that resolved it. Not re-resolved here: `cb next` advances a
    // round-robin balancer, so asking again would name a *different* account
    // and point the watcher at the wrong logs.
    claude_config_dir: Option<&str>,
) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = ProcessCommand::new(exe);
    command
        .args(cosmon_cli::realized_watcher::watcher_argv(
            mol_id.as_str(),
            worktree_path,
            state_dir,
            claude_config_dir.map(Path::new),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    // The child is deliberately not waited on: it outlives this process and
    // is reparented to init — no zombie, no supervision coupling.
    let _ = command.spawn();
}

/// Hand the residual submit patience to a process this one does not own
/// (COSMON #26-B).
///
/// Two steps, in this order, and the order is the whole design:
///
/// 1. **Write the record.** `briefing-pending.json` in the molecule's state
///    directory is the durable fact — "the last process to look saw an
///    unsubmitted briefing in this composer" — and it is written *before*
///    anything is spawned. If the spawn then fails, or the machine loses power
///    a millisecond later, the evidence survives for a human or a later pass.
///    A backstop that existed only as a live process would take its own
///    diagnosis to the grave.
/// 2. **Arm the child** via [`cosmon_cli::briefing_backstop::detach`], which
///    parks it in its own process group with silenced stdio and never waits on
///    it — see there for why each of those three is load-bearing, and for how
///    the same call is what the survival test kills its caller around.
///
/// Returns whether the child was armed. Best-effort by construction: a spawn
/// failure costs the durable half of the guarantee for this dispatch (the
/// record is still on disk), never the dispatch itself.
fn arm_briefing_backstop(
    mol_state_dir: &Path,
    mol_id: &MoleculeId,
    wid: &cosmon_core::id::WorkerId,
    socket: &str,
    prompt: &str,
) -> bool {
    // No needle means an all-whitespace briefing, which no composer scan can
    // recognise — there would be nothing for the backstop to look for, and a
    // record it cannot act on is worse than none.
    let Some(needle) = cosmon_transport::tmux::composer_needle(prompt) else {
        return false;
    };
    let record = cosmon_cli::briefing_backstop::BriefingPending {
        molecule: mol_id.as_str().to_owned(),
        worker: wid.name().to_owned(),
        socket: socket.to_owned(),
        needle: needle.to_owned(),
        recorded_at: chrono::Utc::now().to_rfc3339(),
        inband_seconds: BRIEFING_SUBMIT_INBAND_CAP.as_secs(),
        backstop_outcome: None,
        backstop_ended_at: None,
        backstop_nudges: None,
    };
    if let Err(e) = cosmon_cli::briefing_backstop::write(mol_state_dir, &record) {
        tracing::warn!(
            molecule = %mol_id.as_str(),
            error = %e,
            "briefing backstop: could not persist the pending record; the \
             durable retry cannot be armed"
        );
        return false;
    }

    cosmon_cli::briefing_backstop::detach(&cosmon_cli::briefing_backstop::backstop_argv(
        mol_state_dir,
    ))
}

// ---------------------------------------------------------------------------
// SessionStart hook (propulsion re-injection)
// ---------------------------------------------------------------------------

/// Install a Claude Code `SessionStart` hook in the worktree that calls
/// `cs prime --hook` at every turn boundary. This re-injects the current
/// step context so the worker never "forgets" to continue.
#[allow(dead_code)]
fn install_session_hook(worktree_path: &Path, mol_id: &str) {
    let claude_dir = worktree_path.join(".claude");
    let _ = std::fs::create_dir_all(&claude_dir);

    // Write settings.local.json with the SessionStart hook.
    let settings = serde_json::json!({
        "hooks": {
            "SessionStart": [{
                "type": "command",
                "command": format!("cs prime {mol_id}"),
            }]
        }
    });

    let settings_path = claude_dir.join("settings.local.json");
    if let Ok(json) = serde_json::to_string_pretty(&settings) {
        let _ = std::fs::write(&settings_path, json);
    }
}

// ---------------------------------------------------------------------------
// Session helpers
// ---------------------------------------------------------------------------

/// How long to wait for tmux to actually release a session name after
/// `kill-session` returns. Teardown is asynchronous on the server side; a
/// respawn issued the same millisecond can still collide.
const SESSION_RECLAIM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// A retackle-in-progress marker held across a forced respawn (COSMON #90).
///
/// Acquired right before a live pane is torn down (see `run`, step 8) and
/// released — the marker file removed — when this guard drops, which
/// `cs tackle`'s `run` reaches shortly after the new session is confirmed
/// alive, on every return path including an early error return. The marker
/// also self-expires ([`cosmon_core::retackle_lease::LEASE_TTL`]) so a
/// `cs tackle` process that is `kill -9`'d mid-retackle — the one path this
/// `Drop` cannot run on — does not wedge the molecule out of patrol's reach
/// forever.
struct RetackleLease {
    path: PathBuf,
}

impl RetackleLease {
    /// Write the marker into `mol_dir`. Refuses (rather than silently
    /// proceeding unprotected) when the write fails — the same posture as
    /// every other pre-flight check in this dispatch: a lease that cannot be
    /// proven written must not be assumed held.
    fn acquire(mol_dir: &std::path::Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(mol_dir).map_err(|e| {
            anyhow::anyhow!(
                "cs tackle: could not create molecule directory `{}` for the \
                 retackle lease: {e}",
                mol_dir.display()
            )
        })?;
        let path = cosmon_core::retackle_lease::lease_path(mol_dir);
        std::fs::write(&path, Utc::now().to_rfc3339()).map_err(|e| {
            anyhow::anyhow!(
                "cs tackle: could not write the retackle lease at `{}`: {e}. \
                 Refusing to tear down the live session unprotected — patrol's \
                 orphan sweep could freeze or collapse {} mid-retackle.",
                path.display(),
                mol_dir.display()
            )
        })?;
        Ok(Self { path })
    }
}

impl Drop for RetackleLease {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Tear down the tmux session occupying `session_name` and wait until the
/// name is genuinely free.
///
/// **Why this is a refusal and not a best-effort (COSMON #35 §3).** The old
/// code killed the session, slept 300 ms, and spawned regardless. When the
/// kill did not take, the operator got `tmux new-session failed: duplicate
/// session` — a message naming neither the socket nor the remedy — and the
/// documented recovery (`cs tackle --force`) could not be completed without
/// an undocumented `tmux kill-session` on a socket they had to reverse out of
/// the process table. Here the collision is either resolved or reported with
/// both names in hand.
fn reclaim_tmux_session(
    backend: &dyn cosmon_core::transport::TransportBackend,
    session_name: &str,
    socket: &str,
) -> anyhow::Result<()> {
    backend.terminate_session(session_name).map_err(|e| {
        anyhow::anyhow!(
            "cs tackle: could not tear down the existing tmux session \
             `{session_name}` on socket `{socket}` ({e}). Free it with \
             `tmux -L {socket} kill-session -t ={session_name}` and retry."
        )
    })?;

    let deadline = std::time::Instant::now() + SESSION_RECLAIM_TIMEOUT;
    loop {
        if !backend.session_exists(session_name).unwrap_or(false) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(anyhow::anyhow!(
                "cs tackle: tmux session `{session_name}` on socket `{socket}` \
                 survived its teardown and still holds the name, so the respawn \
                 would fail with `duplicate session`. It is most likely attached \
                 elsewhere; detach it, or free it with \
                 `tmux -L {socket} kill-session -t ={session_name}`, then retry."
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Tear down a *live* session under `--force` while holding the COSMON #90
/// retackle lease across the whole reclaim.
///
/// The lease is acquired **before** the kill and still held when this
/// returns — the caller (`run`) keeps it alive through the respawn that
/// follows and lets it drop (removing the marker) once that respawn is
/// verified alive, or on any error return along the way. `on_teardown` fires
/// once the old session is confirmed torn down, with the lease still in
/// force; it exists so a test can observe the marker file at exactly the
/// moment `cs patrol`'s orphan sweep would otherwise race it (see
/// `forced_reclaim_holds_the_lease_across_the_teardown` below), and is a
/// no-op (`|| {}`) at the real call site.
///
/// Generic over `cosmon_core::transport::TransportBackend` (not the concrete
/// `TmuxBackend` `run` otherwise uses) precisely so a test can drive it
/// against `cosmon_transport::MockBackend` instead of a real tmux server.
fn reclaim_live_session_under_lease(
    backend: &dyn cosmon_core::transport::TransportBackend,
    session_name: &str,
    socket: &str,
    mol_dir: &std::path::Path,
    on_teardown: impl FnOnce(),
) -> anyhow::Result<RetackleLease> {
    let lease = RetackleLease::acquire(mol_dir)?;
    reclaim_tmux_session(backend, session_name, socket)?;
    on_teardown();
    Ok(lease)
}

/// Reclaim the tmux seat `session_name` occupies, if one is present — the
/// whole decision `run` (step 8) delegates to, so the decision itself is
/// exercised by a test rather than left inline and untested.
///
/// Two cases, and only one needs a lease:
///
/// - **A live session** (`already_running`) is only reached under `--force`
///   (`run` already refused otherwise). Tearing it down here, followed by the
///   respawn that takes real time (worktree setup, dispatch commit, spawn,
///   liveness re-check), is exactly the window in which the molecule reads
///   like a genuine orphan to `cs patrol`'s orphan sweep: `Running`, assigned
///   worker, dead session. [`reclaim_live_session_under_lease`] holds the
///   COSMON #90 lease across that whole window so the sweep does not
///   freeze/collapse the molecule and release its dependents out from under
///   this retackle.
/// - **A carcass** (`session_present && !already_running`) is torn down
///   unconditionally — there is nothing left in it to protect, and leaving it
///   standing is the COSMON #35 deadlock itself. No lease: the molecule was
///   never protected by anything before this call, so it needs no new
///   protection here.
///
/// `on_teardown` is forwarded to [`reclaim_live_session_under_lease`] for the
/// live case (a no-op, `|| {}`, at the real call site); the carcass case
/// never calls it, since there is no lease window to observe.
#[allow(clippy::too_many_arguments)]
fn reclaim_session_if_present(
    backend: &dyn cosmon_core::transport::TransportBackend,
    session_present: bool,
    already_running: bool,
    session_name: &str,
    socket: &str,
    mol_id: &MoleculeId,
    mol_dir: &std::path::Path,
    on_teardown: impl FnOnce(),
) -> anyhow::Result<Option<RetackleLease>> {
    if !session_present {
        return Ok(None);
    }
    if already_running {
        Ok(Some(reclaim_live_session_under_lease(
            backend,
            session_name,
            socket,
            mol_dir,
            on_teardown,
        )?))
    } else {
        eprintln!(
            "cs tackle: reclaiming dead tmux session `{session_name}` \
             (no live pane behind it) before respawning {mol_id}."
        );
        reclaim_tmux_session(backend, session_name, socket)?;
        Ok(None)
    }
}

/// Report that a session already exists (idempotent success).
fn report_existing_session(
    ctx: &Context,
    mol: &MoleculeData,
    session_name: &str,
    socket: &str,
    worktree_path: &std::path::Path,
    branch_name: &str,
) {
    if ctx.json {
        let out = serde_json::json!({
            "command": "tackle",
            "molecule_id": mol.id.as_str(),
            "status": mol.status.to_string(),
            "tmux_session": session_name,
            "worktree": worktree_path.to_string_lossy(),
            "branch": branch_name,
            "already_running": true,
            "attach": cosmon_transport::locale::attach_command_from_env(socket, session_name),
        });
        println!("{out}");
    } else {
        let kind_emoji = mol.kind.map_or("", |k| k.emoji());
        println!(
            "{kind_emoji} Session already running for {} ({})",
            mol.id, mol.formula_id
        );
        println!("  session:  {session_name}");
        println!(
            "  attach:   {}",
            cosmon_transport::locale::attach_command_from_env(socket, session_name)
        );
        println!("  respawn:  cs tackle {} --force", mol.id);
    }
    // The second detection point for the invisible-worker family
    // (task-20260727-198f). This branch is the one moment `cs tackle` holds
    // both facts at once — a live session, and the molecule's own status —
    // and it used to say only "already running". On 2026-07-20 that message
    // was printed ten times against `task-20260720-79cc` while its molecule
    // sat `pending` and its worker worked; cosmon knew, and said nothing
    // that would let the operator act.
    if !matches!(mol.status, MoleculeStatus::Running | MoleculeStatus::Frozen) {
        eprintln!(
            "cs tackle: warning — session {session_name} is alive but molecule \
             {} reads `{}`. The worker's dispatch was never recorded, so it \
             cannot run `cs evolve` and its progress is not being counted. Its \
             commits are still real — look at branch `feat/{}`. Either let it \
             finish and merge that branch by hand, or restart it under a \
             recorded dispatch with `cs tackle {} --force`.",
            mol.id, mol.status, mol.id, mol.id,
        );
    }
}

/// Spawn a worker session via the Worker-Spawn Port Adapter named
/// `adapter`, wait for readiness, and send the bootstrap prompt.
///
/// `permission_mode_override` lets callers force a non-default mode
/// (e.g. `cs resurrect` reuses the molecule's default). When `None`
/// the per-kind default applies. The override flows only through the
/// Claude branch — Aider derives its permission flags from
/// [`Clearance`] (cf. [`cosmon_transport::aider::AiderPermissionFlags`]).
///
/// # ADR-097 / C8 — multi-Adapter dispatch
///
/// Pre-C8 this function unconditionally invoked `claude`, regardless
/// of the `--adapter` flag the operator passed: `AdapterSelected`
/// emitted `aider` while the tmux pane ran Claude. A academy smoke test
/// that ran Claude while the event claimed aider was the forcing
/// function. C8 replaced the implicit Claude routing with an
/// explicit `match` on the adapter name.
///
/// # ADR-099 / TS-0 — dispatch-site stability
///
/// The `adapter` parameter is `&ValidatedAdapterName`, not `&str`. The
/// only constructor for [`ValidatedAdapterName`] is
/// [`cosmon_core::spawn_seam::validate_adapter_name`], so this signature makes
/// "spawn-without-validation" a compile error. The catch-all match arm
/// below is genuinely unreachable from in-tree callers and exists as a
/// completeness guard: if a future PR adds a new adapter to the
/// registry but forgets to wire its branch here, the error fires at
/// runtime rather than dispatching silently through Claude. That is a
/// distinct invariant from the validation one TS-0 closes — keep both.
/// Side-channel results a spawn arm produces that the caller must persist on
/// the molecule's live-process record **after** it is bound (step 9 of
/// [`run`]).
///
/// Only the detached local-worker arm yields a witness today: its child PID
/// is not known until [`spawn_detached_local_worker`] has forked, which
/// happens *before* the `MoleculeProcess` is bound. Returning the PID here —
/// rather than trying to stamp it on a record that does not yet exist — is
/// the persistence half of the noogram/cosmon#3 Defect 1 fix. Before it, the
/// PID was written by a helper that ran when `molecule.process` was still
/// `None` (a silent no-op) and step 9 then bound a fresh record with
/// `pid: None`, so a local worker's PID never survived in `state.json` and
/// `orphan_scan`'s PID axis was inert. Tmux / in-process arms return
/// [`SpawnOutcome::default`] except a codex launch with a blocking menu
/// (their liveness is witnessed by tmux or the arm runs synchronously).
#[derive(Debug, Default, Clone)]
pub(super) struct SpawnOutcome {
    /// A codex menu observed at launch, before the briefing could be sent.
    /// The pane stays available for the operator; the caller records and pages
    /// this finding once the dispatch is registered.
    pub codex_launch_dialogue: Option<cosmon_core::dialogue::DialogueScan>,
    /// The detached local worker's PID and launch fingerprint, to be stamped
    /// on the `MoleculeProcess` so the runtime's PID-axis liveness check can
    /// authenticate it. `None` for every other adapter.
    pub detached_local: Option<DetachedLocalWitness>,
    /// Launch-bound terminal evidence; absent for unsupported or legacy spawns.
    pub terminal: Option<cosmon_core::terminal::TerminalIdentity>,
    /// Exact process prepared during supervised spawn, including its launch pin.
    /// Other spawns retain the caller's original dispatch snapshot for the CAS.
    pub terminal_expected_process: Option<cosmon_core::process::MoleculeProcess>,
    /// The Claude configuration directory this dispatch's worker was actually
    /// launched under (`CLAUDE_CONFIG_DIR`), when the claude arm resolved one.
    ///
    /// Carried out of the spawn because the realized-model watcher armed a few
    /// lines later cannot re-derive it: a `cb next`-routed account resolves to
    /// `~/.claude-accounts/<email>/`, which appears in no environment variable
    /// the detached child inherits. Before this field existed the watcher
    /// looked under `$HOME/.claude` and found nothing, for the entire life of
    /// every multi-account and every containerised run (task-20260727-3f46).
    /// `None` for every non-claude adapter, and for a claude dispatch that
    /// resolved no explicit config dir (the environment default applies).
    pub claude_config_dir: Option<String>,
    /// The observable outcome of an inline owned loop, or `None` for every
    /// pane-backed and detached arm. Formula-bound acceptance consumes this
    /// evidence; tool counts are deliberately not lifecycle authority.
    pub inprocess_work: Option<InprocessWork>,
    /// The permission-carrying argv words the adapter launched its harness
    /// with, for the sandbox-posture receipt (issue #256). `Some` for the
    /// adapters that declare a posture (claude, codex, agy, dsh), `None` for
    /// every other arm.
    pub posture_words: Option<Vec<String>>,
}

#[derive(Debug, thiserror::Error)]
#[error("Codex Exec transport launch was attempted; outcome unresolved and resources remain for audit: {message}")]
struct ExecLaunchUnresolved {
    message: String,
    terminal: Option<cosmon_core::terminal::TerminalIdentity>,
    expected_process: Option<cosmon_core::process::MoleculeProcess>,
}

impl ExecLaunchUnresolved {
    fn without_witness(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: None,
            expected_process: None,
        }
    }
}

/// A launch error alone is ambiguous. A successful absence probe permits
/// terminalizing the same dispatch while preserving its Git resources.
fn fail_exec_launch(
    store: &FileStore,
    state_dir: &Path,
    dispatched: &MoleculeData,
    backend: &dyn TransportBackend,
    failure: ExecLaunchUnresolved,
) -> anyhow::Error {
    if let Some(process) = dispatched
        .process
        .as_ref()
        .filter(|p| matches!(backend.is_alive(&p.worker_id), Ok(false)))
    {
        let reason = format!(
            "Codex Exec launch failed and the worker is absent: {}. Branch and worktree retained for audit.",
            failure.message
        );
        return match super::collapse::collapse_one_with_kind(
            store,
            state_dir,
            &dispatched.id,
            &reason,
            Some(cosmon_core::event_v2::CollapseReason::WorkerCrashed),
            Some(process),
        ) {
            Ok(_) => anyhow::anyhow!("{reason}"),
            Err(error) => anyhow::Error::new(failure)
                .context(format!("Could not record the failed dispatch: {error}")),
        };
    }
    anyhow::Error::new(failure)
}

/// The observable output of a synchronous in-process Direct-API agent loop.
///
/// Carried out of each direct-provider spawn so the dispatch site can publish
/// an explicitly declared response or prove a turn-scoped file deliverable,
/// then advance exactly the step that produced it.
#[derive(Debug, Clone)]
pub(super) struct InprocessWork {
    /// Final response text retained by the provider-neutral loop.
    pub synthesis: String,
    /// Whether the provider reported an ordinary completed response.
    pub normal_termination: bool,
    /// Turn-scoped witness that the worker changed the worktree.
    pub worktree_changed: bool,
    /// Wall-clock floor used to reject stale declared artifacts.
    pub step_started_at: std::time::SystemTime,
    /// Formula step this turn was dispatched to execute.
    pub expected_step: usize,
}

/// A synchronous loop error that retains the work it actually performed.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct InprocessLoopFailure {
    message: String,
    progress: cosmon_agent_harness::spine::LoopProgress,
}

/// The PID identity of a freshly-forked detached local worker.
#[derive(Debug, Clone)]
pub(super) struct DetachedLocalWitness {
    /// Operating-system PID of the detached `cs local-worker` child.
    pub pid: u32,
    /// Platform launch fingerprint captured with the PID (`None` when the
    /// platform did not surface one; the PID axis then stays optimistic).
    pub pid_start_time: Option<u64>,
}

/// Probe the harness binary's self-reported version, for the ex-ante
/// harness-settings receipt (ADR-177 Decision 5).
///
/// An echo is only interpretable against the version that produced it, and
/// flag semantics move between releases: a `-c model_reasoning_effort=high`
/// that a codex 0.153 honours may be spelled differently two releases later,
/// and a reader diffing an argv fragment against an echo needs to know which
/// release they are reading.
///
/// Returns `None` when the adapter has no probe-able binary, when the binary is
/// absent, or when it exits non-zero — an **absence**, never a claim. This runs
/// once per dispatch and only when at least one harness key was resolved, so it
/// costs an ordinary dispatch nothing.
fn harness_version(adapter: &str) -> Option<String> {
    let binary = match adapter {
        "codex" => "codex",
        "claude" => "claude",
        "agy" => "agy",
        // Every other adapter reaches here only with an empty harness map (the
        // render refuses a non-empty one), so there is nothing to interpret and
        // nothing to probe.
        _ => return None,
    };
    let output = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_owned())
    }
}

/// Flatten the resolved harness settings into the flat argv token list a
/// transport appends (ADR-177 / issue #65).
///
/// The structured [`HarnessArg`](cosmon_core::harness_settings::HarnessArg)
/// values carry the key, the value, the source and the channel because the
/// *event* needs all four; a command line needs only the tokens, in order. The
/// order is the resolver's (a `BTreeMap`), so two dispatches of the same map
/// produce the same command line — which is what makes the recorded argv
/// fragment diffable against the harness's own echo.
fn harness_argv(args: &[cosmon_core::harness_settings::HarnessArg]) -> Vec<String> {
    args.iter().flat_map(|a| a.argv.iter().cloned()).collect()
}

#[allow(clippy::too_many_arguments)]
// One `if` per early-returning arm plus a match over the rest: the length is
// the adapter roster, not a tangle. Splitting it would only move the roster.
#[allow(clippy::too_many_lines)]
pub(super) fn spawn_and_prompt(
    backend: &TmuxBackend,
    selected_backend: &dyn TransportBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    permission_mode_override: Option<&str>,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    state_dir: &std::path::Path,
    adapter: &ValidatedAdapterName,
    adapters_cfg: Option<&AdaptersConfig>,
    // The per-molecule model pin resolved by `resolve_model_selection`
    // (delib-20260704-b476 C1), or `None` when nothing pinned a model.
    // Adapter-uniform: each arm carries it in its own way — the claude arm
    // through the `ANTHROPIC_MODEL` closure-shadow, the Direct-API arms as
    // the top-priority override above their `[adapters.<name>].default_model`.
    // The id is opaque after the pre-spawn composition gate has refused every
    // decidable cross-family mismatch. Unknown/self-hosted pairs pass through.
    preferred_model: Option<&str>,
    // The resolved adapter's strong cost-class set — threaded to the claude
    // branch's probe-fallback layer so a cheap pin never silently escalates
    // to a strong model on a transient outage (task-20260705-ba98). Only the
    // claude branch pre-flights a fallback chain, so the other arms ignore it.
    strong_set: &[String],
    // The harness settings this dispatch resolved, already rendered onto this
    // adapter's own override channel by
    // `cosmon_core::harness_settings::render_harness_args` (ADR-177 / #65).
    // Empty on almost every dispatch, and an empty slice leaves every arm's
    // command byte-identical to the pre-#65 shape. Only the three arms with a
    // channel — codex (`-c k=v`), claude and agy (`--k v`, #245) — can receive a
    // non-empty slice: the render refuses any other adapter *before* the worktree lands,
    // so a setting is never silently dropped on an arm that would ignore it.
    harness_args: &[cosmon_core::harness_settings::HarnessArg],
    // Proof that this dispatch is already on the ledger. Unused by the body —
    // its whole job is to make "spawn a worker cosmon has not recorded"
    // unrepresentable. See [`super::dispatch_ledger`] for the six molecules
    // that were lost before this argument existed; a caller that spawns first
    // and records afterwards now fails to compile rather than failing
    // silently at 2.5 % per dispatch.
    recorded: &super::dispatch_ledger::DispatchRecorded,
    // `cs tackle`'s own entry instant, threaded down so every phase of the
    // dispatch profile shares one origin (COSMON #26-C).
    dispatch_t0: std::time::Instant,
    // Continue the interrupted in-process attempt from its last proven-safe
    // checkpoint (`cs tackle --resume`). Only the `openai` and `anthropic`
    // arms keep durable turn evidence, so any other adapter refuses it.
    resume: bool,
) -> anyhow::Result<SpawnOutcome> {
    if resume && !matches!(adapter.as_str(), "openai" | "anthropic") {
        return Err(anyhow::anyhow!(
            "cs tackle --resume: adapter `{}` keeps no durable turn evidence; only the \
             `openai` and `anthropic` in-process arms can be resumed",
            adapter.as_str()
        ));
    }
    // The token proves *a* dispatch was recorded; check it is *this* one.
    // Without this, a caller holding a stale token from an earlier molecule
    // would satisfy the type and reintroduce the exact hole the type exists
    // to close.
    if recorded.molecule() != &mol.id || recorded.worker() != wid {
        return Err(anyhow::anyhow!(
            "cs tackle: refusing to spawn — the dispatch record is for \
             ({}, {}) but this spawn is for ({}, {}). Recording and spawning \
             must name the same molecule and worker.",
            recorded.molecule(),
            recorded.worker().as_str(),
            mol.id,
            wid.as_str(),
        ));
    }
    // Per-Adapter override row (`[adapters.openai]`, `[adapters.anthropic]`)
    // — keys the Direct-API branches lift the api_key_env / base_url /
    // default_model from. `None` means "fall back to env-var + compile-time
    // defaults", which is the historical pre-C6 behaviour.
    let adapter_entry = adapters_cfg.and_then(|cfg| cfg.entry(adapter.as_str()));
    super::worker_supervise::check_configuration(adapter.as_str(), adapter_entry, mol_state_dir)?;
    // The detached local-worker arm is the only one that yields a PID witness
    // (noogram/cosmon#3 Defect 1); handle it with an early return so the
    // remaining match stays uniformly `Result<()>` and is wrapped into an
    // empty [`SpawnOutcome`] after the fact. `task-20260707-7d27` (hole #1):
    // the `local` floor and its `ollama` alias share the identical
    // `OpenAIProvider`-against-Ollama spawn path; the validated name
    // (`adapter.as_str()`) is threaded through so the floor's telemetry
    // stamps the name the operator selected — keeping the ADR-099 cat-test
    // (`adapter_selected == worker_spawned`) intact for both.
    if matches!(adapter.as_str(), BUILTIN_FLOOR_ADAPTER | "ollama") {
        return spawn_detached_local_worker(
            adapter.as_str(),
            wid,
            session_name,
            worktree_path,
            prompt,
            mol,
            mol_state_dir,
            state_dir,
            adapter_entry,
            preferred_model,
        );
    }
    // Every tmux / in-process arm below returns `()`; wrap the match's value
    // in an empty [`SpawnOutcome`] so the caller has a single uniform value
    // to persist.
    // The claude arm early-returns like the local one, because it is the other
    // arm with something to say: the config dir it resolved, which the
    // realized-model watcher needs and cannot recompute (see
    // [`SpawnOutcome::claude_config_dir`]).
    let mut terminal = None;
    let mut terminal_expected_process = None;
    let mut codex_attempted = false;
    let mut posture_words: Option<Vec<String>> = None;
    if adapter.as_str() == "claude" {
        let claude_config_dir = spawn_claude_and_prompt(
            backend,
            wid,
            session_name,
            worktree_path,
            prompt,
            permission_mode_override,
            mol,
            mol_state_dir,
            preferred_model,
            strong_set,
            &harness_argv(harness_args),
            dispatch_t0,
            &mut terminal,
            &mut posture_words,
        )?;
        return Ok(SpawnOutcome {
            terminal,
            terminal_expected_process: None,
            codex_launch_dialogue: None,
            detached_local: None,
            claude_config_dir,
            inprocess_work: None,
            posture_words,
        });
    }
    let worker_environment =
        cosmon_transport::spawn::molecule_environment(Some(mol_state_dir), Some(mol.id.as_str()));
    let mut outcome = match adapter.as_str() {
        "aider" => spawn_aider_and_prompt(
            backend,
            wid,
            session_name,
            worktree_path,
            prompt,
            mol,
            adapter_entry,
            preferred_model,
            &mut terminal,
            &worker_environment,
        )
        .map(|()| SpawnOutcome::default()),
        // Gap#5 (`task-20260615-df30`) — codex joins claude/aider as the
        // third external-CLI subprocess adapter. Same tmux-pane shape as
        // aider: spawn `codex exec '<prompt>'` into a pane, then assert
        // liveness through the substrate-agnostic `LiveProbe` contract.
        "codex" => spawn_codex_and_prompt(
            backend,
            selected_backend,
            wid,
            session_name,
            worktree_path,
            prompt,
            mol,
            mol_state_dir,
            state_dir,
            adapter_entry,
            preferred_model,
            &harness_argv(harness_args),
            &mut terminal,
            &mut terminal_expected_process,
            &mut codex_attempted,
            &mut posture_words,
        )
        .map_err(|error| {
            if codex_attempted
                && adapter_entry
                    .and_then(|entry| entry.mode.as_deref())
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("exec"))
            {
                anyhow::Error::new(ExecLaunchUnresolved {
                    message: error.to_string(),
                    terminal: terminal.clone(),
                    expected_process: terminal_expected_process
                        .clone()
                        .or_else(|| mol.process.clone()),
                })
            } else {
                error
            }
        })
        .map(|dialogue| SpawnOutcome {
            codex_launch_dialogue: dialogue,
            ..SpawnOutcome::default()
        }),
        // `task-20260615-556a` — opencode joins claude/aider/codex as the
        // fourth external-CLI subprocess adapter. Same tmux-pane shape as
        // codex: spawn `opencode run '<prompt>'` into a pane, then assert
        // liveness through the substrate-agnostic `LiveProbe` contract.
        "opencode" => spawn_opencode_and_prompt(
            backend,
            wid,
            session_name,
            worktree_path,
            mol_state_dir,
            prompt,
            adapter_entry,
            preferred_model,
            &mut terminal,
            &worker_environment,
        )
        .map(|()| SpawnOutcome::default()),
        "agy" => spawn_agy_and_prompt(
            backend,
            wid,
            session_name,
            worktree_path,
            mol_state_dir,
            prompt,
            adapter_entry,
            preferred_model,
            &harness_argv(harness_args),
            &mut terminal,
            &mut posture_words,
            &worker_environment,
        )
        .map(|()| SpawnOutcome::default()),
        "dsh" => spawn_dsh_and_prompt(
            backend,
            wid,
            session_name,
            worktree_path,
            mol_state_dir,
            prompt,
            adapter_entry,
            preferred_model,
            &mut terminal,
            &mut posture_words,
            &worker_environment,
        )
        .map(|()| SpawnOutcome::default()),
        "openai" => spawn_openai_session(
            wid,
            session_name,
            worktree_path,
            prompt,
            mol,
            mol_state_dir,
            state_dir,
            adapter_entry,
            preferred_model,
            resume,
        )
        .map(|work| SpawnOutcome {
            inprocess_work: Some(work),
            ..SpawnOutcome::default()
        }),
        "anthropic" => spawn_anthropic_session(
            wid,
            session_name,
            worktree_path,
            prompt,
            mol,
            mol_state_dir,
            state_dir,
            adapter_entry,
            preferred_model,
            resume,
        )
        .map(|work| SpawnOutcome {
            inprocess_work: Some(work),
            ..SpawnOutcome::default()
        }),
        // C5 of delib-20260519-a20b — `llama-cpp` (canonical) and
        // `llama` (legacy alias per ADR-106) both reach the same arm.
        // The in-process llama.cpp adapter was removed in the
        // pre-publication scope trim (delib-20260622-187a B1 / ADR-126),
        // so `spawn_llama_session` is now always the typed
        // `FeatureNotCompiled` stub. The registry row stays present so
        // the validation gate's promise ("an adapter listed in the
        // registry dispatches or fails loudly, never silently") holds.
        "llama-cpp" | "llama" => spawn_llama_session(
            wid,
            session_name,
            worktree_path,
            prompt,
            mol,
            mol_state_dir,
            adapter_entry,
            preferred_model,
        )
        .map(|()| SpawnOutcome::default()),
        // The `local` / `ollama` floor is handled by the early return above
        // (it is the only PID-witness arm), so it never reaches this match.
        // `validate_adapter_name` already refused any name not in the
        // dispatch registry; reaching the catch-all means a new adapter was
        // added to the registry without a matching branch here —
        // completeness invariant, not user error.
        other => Err(anyhow::anyhow!(
            "cs tackle: adapter '{other}' validated by validate_adapter_name but \
             not wired in spawn_and_prompt — this is a build-time bug, not \
             a runtime path. Add a match arm in spawn_and_prompt."
        )),
    }?;
    outcome.terminal = terminal;
    outcome.terminal_expected_process = terminal_expected_process;
    outcome.posture_words = posture_words;
    Ok(outcome)
}

/// `FeatureNotCompiled` stub for the `llama-cpp` adapter. The in-process
/// llama.cpp loop (the `cosmon-llama` / `cosmon-llama-sys` crates and the
/// `cosmon-provider` `llama` feature) was removed in the pre-publication
/// scope trim (delib-20260622-187a B1 / ADR-126). The `llama-cpp` row stays
/// in the dispatch registry (so `validate_adapter_name` never confuses
/// *unknown adapter* with *not compiled*); reaching this arm emits the typed
/// `FeatureNotCompiled` diagnostic ADR-100 R2 names. A Rust-native local-model
/// path for the "local-first autonomy" story will be reconsidered separately.
#[allow(clippy::too_many_arguments)]
fn spawn_llama_session(
    _wid: &cosmon_core::id::WorkerId,
    _session_name: &str,
    _worktree_path: &std::path::Path,
    _prompt: &str,
    _mol: &MoleculeData,
    _mol_state_dir: &std::path::Path,
    _adapter_entry: Option<&AdapterEntry>,
    _preferred_model: Option<&str>,
) -> anyhow::Result<()> {
    Err(anyhow::anyhow!(
        "cs tackle: the in-process `--adapter llama-cpp` loop was removed in \
         the cosmon scope trim (ADR-126); no local llama.cpp adapter ships in \
         this build. Run a llama-server as an OpenAI-compatible endpoint and \
         point `--adapter local` at it with [adapters.local].base_url, or use \
         another configured adapter."
    ))
}

/// Does `adapter` rely on tmux for its worker process and pane-died
/// supervision?
///
/// `claude` and `aider` spawn a real tmux session that cosmon supervises
/// through the kernel-level `pane-died` hook. `openai` and `anthropic`
/// are **Direct-API** adapters (ADR-100 R2) — the agent loop runs
/// in-process inside the `cs tackle` invocation, returns a synthesis
/// synchronously, and never creates a tmux session. The sentinel
/// socket `openai-inprocess` / `anthropic-inprocess` lives in the
/// `WorkerSpawnAttempted` envelope as honest evidence that no tmux is
/// involved.
///
/// This predicate is the structural gate for every tmux-postulated
/// step of the post-spawn pipeline:
/// - [`install_harvest_hook`] (only invoked for tmux-backed adapters)
/// - the post-spawn liveness re-check (`backend.is_alive` + readiness
///   probe) at the `tackle` call site
///
/// The pre-fix tmux-everywhere assumption was inscribed when Claude
/// Code was the only citizen of `spawn_and_prompt`; ADR-100 R2 broke
/// the symmetry and this helper makes the asymmetry typed at the
/// adapter boundary. The longer-term move (cosmon-ward GAP #3) is to
/// promote the decision into a `SupervisionMode` enum stored on
/// [`ValidatedAdapterName`] so the compiler — not a `match` on a
/// string — forces each branch of the pipeline to handle both modes.
/// See chronicle `2026-05-18-supervision-mode-tactical-gap1.md`.
pub(super) fn adapter_uses_tmux(adapter: &ValidatedAdapterName) -> bool {
    // `codex` is the third tmux-pane Adapter (delib-20260518-5178 §S7).
    // Per §D4 of that synthesis it deliberately reuses
    // `SupervisionMode::TmuxPane` rather than introducing a new
    // variant — so the answer here is also `true`. `opencode` is the
    // fourth, on the same footing (delib-20260615-73f9 / ADR-125,
    // task-20260615-556a) — an external CLI in a pane, supervised through
    // `pane-died`, not a Direct-API in-process loop. agy is the fifth, dsh
    // the sixth (#244).
    matches!(
        adapter.as_str(),
        "claude" | "aider" | "codex" | "opencode" | "agy" | "dsh"
    )
}

/// Does this adapter finish its agent loop before `cs tackle` returns?
///
/// `local` used to be included here by accident because every non-tmux
/// adapter was synchronous. It now has a detached worker transport, so only
/// the two direct API adapters retain the inline completion contract.
fn adapter_completes_inline(adapter: &ValidatedAdapterName) -> bool {
    matches!(adapter.as_str(), "openai" | "anthropic")
}

/// Accept one owned-loop turn against the formula step it was dispatched for.
///
/// **Pattern divergence from tmux adapters** — for `claude` / `aider`,
/// the `pane-died` hook installed by [`install_harvest_hook`] is the
/// async witness that eventually exec's `cs harvest`, which observes
/// the worker's self-completion (via `cs complete`) and then triggers
/// `cs done`. For `openai` / `anthropic` (Direct-API, ADR-100 R2), the
/// agent loop runs **inside** the `cs tackle` invocation: there is no
/// pane to die, no async exit signal, and no `cs complete` invoked by
/// the worker. Without an explicit emit at the spawn-call site, the
/// molecule sits indefinitely in `Running` and the entire pipeline
/// downstream of `cs wait` stalls (academy GAP #6 → #7 → #8 cascade).
///
/// The new contract this helper inscribes: **in-process `spawn_and_prompt`
/// owns the completion emit.** The canonical sequence —
/// Running→Completed status flip, `MoleculeStatusChanged` and
/// `MoleculeCompleted` events on events.jsonl, log.md append, briefing.md
/// rewrite, proof-of-work seal — is implemented exactly once in
/// [`super::complete::complete_one`]; we delegate to it verbatim so the
/// in-process completion is byte-identical to a manual `cs complete`.
///
/// Errors from `complete_one` are propagated so the operator sees
/// completion-emit failures immediately rather than discovering them
/// hours later via a stuck `cs wait`. The fleet lock has already been
/// released by the caller — `complete_one` re-acquires it for its own
/// load → save cycle.
///
/// See an internal chronicle for the L9
/// rationale and the failure mode this prevents.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn accept_worker_turn(
    store: &dyn StateStore,
    state_dir: &Path,
    mol_id: &MoleculeId,
    formula: &Formula,
    expected_step: usize,
    response_text: &str,
    normal_termination: bool,
    worktree_changed: bool,
    step_started_at: std::time::SystemTime,
    worktree: &Path,
    adapter: &str,
) -> anyhow::Result<()> {
    use cosmon_core::evolve::{self, EvolveRequest, NewState};
    use cosmon_core::worker_acceptance::{
        decide, AcceptanceEvidence, DeclaredArtifactEvidence, TerminationEvidence, WorktreeEvidence,
    };

    let observed = store.load_molecule(mol_id)?;
    let step = formula.steps.get(expected_step).ok_or_else(|| {
        anyhow::anyhow!(
            "worker acceptance step {expected_step} is outside formula `{}`",
            formula.name
        )
    })?;
    let step_id = cosmon_core::id::StepId::new(&step.id)?;
    if observed.status == MoleculeStatus::Collapsed {
        anyhow::bail!("worker acceptance refused: {mol_id} is collapsed");
    }
    if observed.completed_steps.contains(&step_id) {
        return Ok(());
    }
    if observed.current_step != expected_step {
        anyhow::bail!(
            "worker acceptance refused: dispatched step {} but molecule is now at step {}",
            expected_step,
            observed.current_step
        );
    }

    let missing = super::evolve::unsatisfied_expected_artifacts(
        &store.molecule_dir(mol_id),
        &step.expected_artifacts,
        Some(step_started_at),
    );
    let evidence_kind = decide(
        if normal_termination {
            TerminationEvidence::Normal
        } else {
            TerminationEvidence::NonNormal
        },
        step.response_artifact.as_deref(),
        response_text,
        if step.expected_artifacts.is_empty() {
            DeclaredArtifactEvidence::NotDeclared
        } else if missing.is_empty() {
            DeclaredArtifactEvidence::Satisfied
        } else {
            DeclaredArtifactEvidence::Missing
        },
        if worktree_changed {
            WorktreeEvidence::Changed
        } else {
            WorktreeEvidence::Unchanged
        },
    )
    .map_err(|error| anyhow::anyhow!("worker output rejected for step `{}`: {error}", step.id))?;

    let evidence = match evidence_kind {
        AcceptanceEvidence::ResponseArtifact => {
            let relative = step
                .response_artifact
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("response artifact decision lost its path"))?;
            let receipt = cosmon_cli::worker_acceptance::publish_response_artifact(
                &store.molecule_dir(mol_id),
                relative,
                response_text,
            )?;
            format!(
                "{adapter} worker published declared response artifact `{relative}` (sha256={})",
                receipt.sha256
            )
        }
        AcceptanceEvidence::DeclaredArtifacts => format!(
            "{adapter} worker produced fresh declared artifacts for step `{}`: {}",
            step.id,
            step.expected_artifacts.join(", ")
        ),
        AcceptanceEvidence::LegacyWorktreeChange => format!(
            "{adapter} worker terminated normally with a turn-scoped worktree change for legacy step `{}`",
            step.id
        ),
    };

    if let Some(verification) = step.verification.as_ref() {
        if !verification.criteria.is_empty() {
            cosmon_cli::trust::ensure_trusted(worktree)?;
            let output = ProcessCommand::new("sh")
                .arg("-c")
                .arg(&verification.criteria)
                .current_dir(worktree)
                .output()
                .map_err(|error| anyhow::anyhow!("failed to run verification command: {error}"))?;
            if !output.status.success() {
                anyhow::bail!(
                    "verification failed for step `{}`: {}{}",
                    step.id,
                    String::from_utf8_lossy(&output.stdout).trim(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
        }
    }

    let outcome = evolve::evolve(
        observed.status,
        observed.current_step,
        &observed.completed_steps,
        formula,
        &EvolveRequest {
            evidence: evidence.clone(),
            timestamp: Utc::now(),
        },
    )?;

    let updated = {
        let _guard = store.lock_fleet()?;
        let (mut current, revision) = store.load_molecule_revisioned(mol_id)?;
        // A recorded acceptance may be retried; collapsed work cannot be
        // accepted even when the step appears in its history.
        if current.status == MoleculeStatus::Collapsed {
            anyhow::bail!("worker acceptance raced with collapse for {mol_id}");
        }
        if current.completed_steps.contains(&step_id) {
            return Ok(());
        }
        if current.status == MoleculeStatus::Completed
            || current.status != observed.status
            || current.current_step != expected_step
        {
            anyhow::bail!(
                "worker acceptance raced with another transition: expected step {}, found {}",
                expected_step,
                current.current_step
            );
        }
        if let Some(backup) = cosmon_state::briefing_render::preserve_briefing_edit(
            &store.molecule_dir(mol_id),
            current.current_step + 1,
        )? {
            eprintln!(
                "warning: briefing.md changed since its last render (or has no render record); kept {}. \
Use --var-file key=path at nucleation to pass durable task content.",
                backup.display(),
            );
        }
        current.completed_steps.push(step_id);
        current.updated_at = Utc::now();
        current.last_progress_at = Some(current.updated_at);
        current.last_output_at = Some(current.updated_at);
        match outcome.new_state {
            NewState::Active { current_step, .. } => {
                current.current_step = current_step;
                current.status = MoleculeStatus::Running;
            }
            NewState::Completed => {
                current.current_step = current.total_steps;
                current.status = if current.freeze_on_last_step {
                    MoleculeStatus::Frozen
                } else {
                    MoleculeStatus::Completed
                };
            }
            _ => {}
        }
        store.save_molecule_if_revision(mol_id, &current, &revision)?;
        current
    };
    if updated.status == MoleculeStatus::Completed {
        super::harvest_queue::record_completion_head(state_dir, mol_id);
    }

    let events_path = state_dir.join("events.jsonl");
    let step_sequence = cosmon_state::event_log::emit_one(
        &events_path,
        cosmon_core::event_v2::EventV2::MoleculeStepCompleted {
            molecule_id: mol_id.clone(),
            step: outcome.completed_step.index,
            total: formula.steps.len(),
            duration_ms: None,
            step_hash: None,
            evidence: Some(evidence.clone()),
        },
        None,
    )
    .ok();
    if matches!(outcome.new_state, NewState::Completed) {
        let _ = cosmon_state::event_log::emit_one(
            &events_path,
            cosmon_core::event_v2::EventV2::MoleculeCompleted {
                molecule_id: mol_id.clone(),
                duration_ms: None,
                reason: "all formula steps accepted".to_owned(),
                summary: Some(evidence),
            },
            step_sequence,
        );
    }

    let molecule_dir = store.molecule_dir(mol_id);
    let log_path = molecule_dir.join("log.md");
    let existing = fs::read_to_string(&log_path).unwrap_or_default();
    let log = if existing.is_empty() {
        format!("# Evolution Log\n\n{}", outcome.log_entry)
    } else {
        format!("{existing}{}", outcome.log_entry)
    };
    fs::write(&log_path, log)?;
    let briefing_path = molecule_dir.join("briefing.md");
    if let Some(briefing) = outcome.briefing {
        let task = cosmon_core::briefing::render_task(&updated.variables);
        cosmon_state::briefing_render::write_generated_briefing(
            &briefing_path,
            format!("{task}{briefing}"),
        )?;
    } else {
        cosmon_state::briefing_render::write_generated_briefing(
            &briefing_path,
            "# Molecule Briefing\n\n**Status:** COMPLETED\n\nAll steps have been completed.\n",
        )?;
    }
    super::evolve::deliver_committee_posture_reference(&molecule_dir, &briefing_path)?;
    cosmon_state::briefing_render::record_rendered_briefing(&molecule_dir)?;
    Ok(())
}

/// What the receipt-overlay mint did, in one word the dispatch trace carries.
///
/// # Why an outcome and not an `Option`
///
/// The mint is best-effort by design, and it used to *also* be silent: a spawn
/// that failed to install the hook was byte-identical, in every recorded trace,
/// to a spawn that installed it. That made the receipt's own absence
/// undiagnosable downstream — "no receipt arrived" could equally mean the
/// prompt was never accepted or the hook was never there to sign it, and
/// nothing on the dispatch path could tell an operator which. Naming the two
/// states is what lets the trace answer that question; the `Option` shape
/// could not, because it discards the reason on the way out.
#[derive(Debug)]
enum ReceiptOverlay {
    /// The overlay exists at this path and will be passed to `claude --settings`.
    Installed(std::path::PathBuf),
    /// No overlay; the spawn proceeds without a hook. The string is a fixed
    /// diagnostic label, never an operator path or a captured error string.
    Unavailable(&'static str),
}

impl ReceiptOverlay {
    /// The value logged as `receipt_overlay=` on the dispatch trace.
    fn status(&self) -> &'static str {
        match *self {
            Self::Installed(_) => "installed",
            Self::Unavailable(_) => "unavailable",
        }
    }

    /// The overlay to hand the spawn, or `None` when there is none to hand.
    fn path(&self) -> Option<&std::path::Path> {
        match *self {
            Self::Installed(ref p) => Some(p.as_path()),
            Self::Unavailable(_) => None,
        }
    }
}

/// Mint this worker's briefing-receipt station and the `claude --settings`
/// overlay that registers the `UserPromptSubmit` hook on it.
///
/// Never fails a spawn: every error branch returns
/// [`ReceiptOverlay::Unavailable`], which the caller turns into "spawn without
/// an overlay" — exactly the pre-receipt behaviour. A receipt is an *extra*
/// signal on the submit path (`cosmon_transport::briefing_receipt`), and a
/// mechanism that could fail a spawn would be strictly worse than the composer
/// read it augments.
///
/// It is, however, no longer *silent*: both outcomes are journalled on the
/// `cosmon::dispatch` target before returning, so an operator reading a
/// dispatch can tell a missing hook from a missing prompt. `unavailable` is a
/// `warn!` rather than an `info!` on purpose — the CLI subscriber's default
/// floor is `warn`, so the branch that degrades the dispatch is the branch that
/// is visible without anyone having set `RUST_LOG` first.
///
/// The hook command names the running `cs` by absolute path — the binary that
/// is already built and is already dispatching this worker. That is the shape
/// the measurement recommends: not an interpreter, and above all not through a
/// version-manager shim, whose startup cost was 368 ms median and over a second
/// at the tail before a single line of the hook ran.
fn mint_briefing_receipt_overlay(
    wid: &cosmon_core::id::WorkerId,
    work_member: bool,
) -> ReceiptOverlay {
    mint_briefing_receipt_overlay_in(
        &cosmon_transport::briefing_receipt::receipt_root(),
        wid,
        work_member,
    )
}

/// [`mint_briefing_receipt_overlay`] against an explicit receipt root.
///
/// The root is a parameter for one reason: it is the seam a test uses to make
/// the mint genuinely fail (an unwritable root) without touching process-wide
/// environment, which is shared state no parallel test may mutate safely.
fn mint_briefing_receipt_overlay_in(
    root: &std::path::Path,
    wid: &cosmon_core::id::WorkerId,
    work_member: bool,
) -> ReceiptOverlay {
    use cosmon_transport::briefing_receipt as receipt;

    let outcome = (|| {
        let Ok(cs_bin) = std::env::current_exe() else {
            return ReceiptOverlay::Unavailable("current_exe");
        };
        let station = receipt::ReceiptStation::for_worker(root, wid);
        if station.ensure().is_err() {
            return ReceiptOverlay::Unavailable("station_dir");
        }
        // A fresh worker inherits no receipts. Sweeping here rather than only
        // on the send path means a re-tackled worker name starts clean even if
        // its predecessor died mid-dispatch.
        station.prune(std::time::Duration::from_secs(0));

        let overlay = station.dir().join("settings.json");
        if receipt::write_settings_overlay_for_work(&overlay, &cs_bin, &station, work_member)
            .is_err()
        {
            return ReceiptOverlay::Unavailable("overlay_write");
        }
        ReceiptOverlay::Installed(overlay)
    })();

    match outcome {
        ReceiptOverlay::Installed(_) => tracing::info!(
            target: "cosmon::dispatch",
            phase = "receipt.overlay",
            receipt_overlay = outcome.status(),
            "briefing receipt hook registered for this worker"
        ),
        ReceiptOverlay::Unavailable(reason) => tracing::warn!(
            target: "cosmon::dispatch",
            phase = "receipt.overlay",
            receipt_overlay = outcome.status(),
            reason,
            "briefing receipt hook not installed; this dispatch cannot be \
             acknowledged and a missing receipt proves nothing about the prompt"
        ),
    }
    outcome
}

/// Read the status-line setting from the same local files used for this
/// worker's user and project configuration. An unreadable file or an explicit
/// launch settings flag leaves the effective command unknown.
fn resolved_status_line_settings(
    config_dir: Option<&str>,
    worktree: &Path,
    harness_args: &[String],
) -> Option<serde_json::Value> {
    if harness_args
        .iter()
        .any(|arg| arg == "--settings" || arg.starts_with("--settings="))
    {
        return None;
    }
    let config = match config_dir {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".claude"),
    };
    let mut status_line = None;
    for path in [
        config.join("settings.json"),
        worktree.join(".claude/settings.json"),
        worktree.join(".claude/settings.local.json"),
    ] {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let settings: serde_json::Value = serde_json::from_str(&text).ok()?;
        let object = settings.as_object()?;
        if let Some(value) = object.get("statusLine") {
            status_line = Some(value.clone());
        }
    }
    Some(match status_line {
        Some(status) => serde_json::json!({"statusLine": status}),
        None => serde_json::json!({}),
    })
}

/// Extend the already-minted worker overlay with a private plan collector.
/// The receipt hooks stay in the same settings document. A failed composition
/// leaves the original overlay in place and lets the worker launch normally.
fn install_plan_observation_overlay(
    overlay: &Path,
    mol_state_dir: &Path,
    worker: &WorkerId,
    effective: Option<&serde_json::Value>,
    config_dir: Option<&str>,
    cosmon_home: Option<&Path>,
) -> std::io::Result<bool> {
    let binary = std::env::current_exe()?;
    let plan_root = mol_state_dir.join("plan-observations");
    let quote = cosmon_cli::tackle_env::shell_quote;
    let mut collector = format!(
        "{} plan-observation-hook {} {}",
        quote(&binary.to_string_lossy()),
        quote(&plan_root.to_string_lossy()),
        quote(worker.as_str())
    );
    if let (Some(config_dir), Some(home)) = (config_dir, cosmon_home) {
        // Identity is derived only from the resolved launch carrier, never
        // guessed from the default provider home. Failure keeps local sensing.
        if let Ok(key) =
            cosmon_state::plan_observation::AccountKey::for_claude_config(home, config_dir)
        {
            collector.push(' ');
            collector.push_str(&quote(key.as_str()));
        }
    }
    let Ok(status) =
        cosmon_state::plan_observation::claude_statusline_overlay(effective, &collector)
    else {
        return Ok(false);
    };
    let mut receipt: serde_json::Value = serde_json::from_slice(&fs::read(overlay)?)?;
    receipt["statusLine"] = status["statusLine"].clone();
    let pending = overlay.with_extension("pending");
    fs::write(&pending, serde_json::to_vec_pretty(&receipt)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&pending, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&pending, overlay)?;
    Ok(true)
}

/// Claude branch of [`spawn_and_prompt`] — the historical path.
// Composes two COSMON-DEV #20 fixes (root-spawn demotion + the out-of-worktree
// writable-dir grant), which together push this one line over the pedantic cap.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn spawn_claude_and_prompt(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    permission_mode_override: Option<&str>,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    // The chain-resolved model pin (delib-20260704-b476 C1), or `None` for
    // "no pin — the adapter's own default applies". Fed to
    // `resolve_worker_model` as the `preferred` model to pre-flight, then
    // injected through the `ANTHROPIC_MODEL` closure-shadow at spawn.
    preferred_model: Option<&str>,
    // The adapter's operator-declared strong cost-class set, threaded into
    // the probe-fallback layer so a cheap pin never silently escalates to a
    // strong model (task-20260705-ba98).
    strong_set: &[String],
    // Pre-rendered `--<key> <value>` token pairs for the harness settings this
    // dispatch resolved (ADR-177 / #65), appended verbatim to the claude
    // command. No allowlist: Claude Code's own parser rejects an unknown flag
    // at launch, loudly. Empty leaves the command byte-identical.
    harness_args: &[String],
    // `cs tackle`'s own entry instant, so every phase of the dispatch profile
    // shares one origin (COSMON #26-C).
    dispatch_t0: std::time::Instant,
    // Returns the `CLAUDE_CONFIG_DIR` this spawn resolved (`None` when none
    // applied), so the caller can hand it to the realized-model watcher —
    // resolving it a second time is not an option, since `cb next` advances a
    // round-robin balancer and would hand the watcher a *different* account.
    terminal: &mut Option<cosmon_core::terminal::TerminalIdentity>,
    // The permission-carrying argv words, for the sandbox-posture receipt.
    posture_words: &mut Option<Vec<String>>,
) -> anyhow::Result<Option<String>> {
    // `LiveProbe` is not imported here: this path calls the Claude probe's
    // inherent `await_live_with_status`, which keeps the pane verdict the
    // refusal below quotes. The trait's `await_live` is what the
    // substrate-agnostic spawn paths (aider, headless) use.
    use cosmon_transport::readiness::{ClaudeTuiProbe, Liveness};

    // Dispatch-latency instrumentation (COSMON #26-C). Every boundary below is
    // stamped against `dispatch_t0`, which is `cs tackle`'s OWN entry instant
    // threaded down from `run` — not a second clock started here. An earlier
    // version did start one, and its log read `worktree.ready=2424`,
    // `spawn.enter=0`: a profile whose phases do not share an origin cannot be
    // summed, and the reader has to know which line belongs to which clock.
    //
    // At `info` these are off by default (the CLI subscriber filters to `warn`
    // unless `RUST_LOG` says otherwise), so a normal dispatch pays only the
    // `Instant::elapsed` at each of eight points. `RUST_LOG=cosmon::dispatch=info`
    // turns the profile on without turning on everything else.
    let stage = |phase: &'static str| {
        tracing::info!(
            target: "cosmon::dispatch",
            phase,
            elapsed_ms = u64::try_from(dispatch_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
            "dispatch stage"
        );
    };
    stage("spawn.enter");

    let claude_bin = which_claude().unwrap_or_else(|| "claude".to_owned());
    let perm_mode = permission_mode_override.unwrap_or(default_permission_mode(mol));
    // Inject COSMON_MOL_DIR so the worker process knows the molecule state
    // directory without needing to call `cs observe`. Also inject
    // COSMON_PARENT_MOL_ID so any `cs nucleate` the worker issues can
    // auto-attach a DecayedFrom edge back to this molecule — this is the
    // structural enforcement of the lineage-conservation contract: a worker
    // that forgets `--blocked-by`/`--decayed-from` no longer orphans its
    // children because the env layer picks up the slack.
    //
    // CLAUDE_CONFIG_DIR (when set in the operator's shell) is propagated
    // through the same env-prefix mechanism so multi-account drivers like
    // `claude-account` / `pizzaiolo` can pin each worker to a specific
    // OAuth identity. The tmux server captures its env at startup and
    // hides every later shell override from `new-session`, so without an
    // explicit prefix here the variable is silently dropped. See
    // [`cosmon_cli::tackle_env::build_claude_command`] for the assembly
    // rules and [`cosmon_transport::tmux`] for why tmux behaves this way.
    let mol_dir_str = mol_state_dir.to_string_lossy();
    let parent_id_str = mol.id.as_str();

    // Resolve the Claude account config dir ONCE (it may advance the
    // round-robin balancer via `cb next`). The same value is used to
    // probe the model AND to launch the worker, so the worker runs under
    // the account we just probed, and the balancer is advanced exactly
    // once per spawn.
    let config_dir = cosmon_cli::tackle_env::resolve_claude_config_dir(
        cosmon_cli::tackle_env::run_cb_next,
        &|k| std::env::var(k).ok(),
    );

    // The identity questions, resolved once and used by every check below.
    // Reading them is pure — no probe, no process, no config write — so they sit
    // above the first fail-closed gate: the credential check needs to know which
    // uid will *read* the credential, and that is the demote target on a root
    // dispatch, not the dispatcher.
    let running_uid = nix::unistd::Uid::effective().as_raw();
    let demote_target =
        cosmon_core::root_spawn_policy::resolve_demote_target(|k| std::env::var(k).ok());

    // The THIRD door (issue #20, the login half contributed by @jdthaler).
    // `cs tackle --adapter claude` spawns an INTERACTIVE claude, and an
    // interactive claude with no credential does not stop on a dialog — measured
    // on 2.1.220, it boots all the way to the composer and sits there reading
    // `Not logged in · Run /login`. Every liveness signal cosmon has reports a
    // healthy worker; it will accept this briefing and never emit a token. Of
    // the three doors it is the quietest, so it gets the same treatment as the
    // other two: refuse here, before anything is live, with the remedy.
    //
    // Placed FIRST of the fail-closed gates, ahead of the consent pre-grant, so
    // a dispatch cosmon is about to refuse leaves no trace in the operator's
    // Claude Code config — and ahead of the paid model probe, so it costs
    // nothing. Scope is deliberate: this is the TUI path. See
    // [`cosmon_transport::claude_login`] for the measurement behind every
    // clause, including why an env API key is NOT accepted.
    let credential_uid = if running_uid == 0 {
        demote_target.unwrap_or(0)
    } else {
        running_uid
    };
    cosmon_transport::claude_login::check_tui_credentials(
        config_dir.as_deref(),
        credential_uid,
        |k| std::env::var(k).ok(),
        cosmon_transport::claude_login::security_keychain_probe,
    )
    .map_err(|refusal| {
        anyhow::anyhow!(
            "cs tackle: refusing to spawn a claude worker for molecule {}: {refusal}. {}",
            mol.id.as_str(),
            refusal.remedy(),
        )
    })?;

    // Pre-grant Claude Code's two startup consent dialogs for this worktree
    // BEFORE anything spawns (COSMON-DEV #20 / issue #20). Claude Code asks
    // "Is this a project you created or one you trust?" in any directory it has
    // not seen, and a fresh worktree is by definition unseen; the folder-trust
    // question is a property of the workspace and is asked regardless of
    // `--permission-mode` (measured against 2.1.220 under
    // `bypassPermissions` — the mode does NOT suppress it). Nobody is in front
    // of a worker's tmux pane to answer, and the readiness handshake's
    // keystroke answer is a race against a TUI still painting its first frame
    // — which is how @jdthaler's container worker sat on the dialog forever.
    // Pre-granting removes the race: the dialog is never rendered.
    //
    // Fail-closed, and deliberately placed BEFORE the model preflight so a
    // refusal costs no paid probe: if the consent cannot be pre-granted we
    // refuse the dispatch loudly instead of spawning a worker that will stop on
    // a question nobody can answer. A mute hang is worse than a stated refusal
    // — it holds the molecule `running` and reads as healthy.
    //
    // The routine is shared with the in-process dispatch path (the RPP API),
    // which omitted it until issue #81 point 4.
    let (consent_paths, _) = cosmon_transport::claude_trust::pregrant_worker_consent(
        config_dir.as_deref(),
        |k| std::env::var(k).ok(),
        worktree_path,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "cs tackle: refusing to spawn a claude worker for molecule {}: \
                 cannot pre-grant Claude Code's startup consent: {e}. \
                 Without this, the worker stops on Claude Code's folder-trust dialog \
                 with nobody to answer it.",
            mol.id.as_str(),
        )
    })?;

    // Model fallback chain (task-20260614-3116). The preferred model
    // (`ANTHROPIC_MODEL`, exported by the rpp-adapter from the `rpp.toml`
    // `claude_model` pin, default `claude-fable-5`) is no longer trusted
    // blindly: when the instance's Claude account has lost access to it,
    // the worker `claude` CLI does NOT exit on `model_not_found` — it
    // sits idle forever (a false-active worker the liveness probe cannot
    // tell apart from a slow one). We pre-flight the chain here and spawn
    // on the first model that actually answers; if none do, we fail fast
    // with a cause instead of spawning a doomed session. `effective_model`
    // is `Some(chosen)` when a pin resolved, or `None` on operator opt-out
    // (`claude_model = ""`), which preserves today's no-pin behaviour.
    //
    // ORDER IS LOAD-BEARING (COSMON-DEV #20 defect A2). That chain probes by
    // *running a real `claude -p ping`*, so it must never precede the
    // root-spawn policy: under `sudo cs tackle` with demotion disabled it
    // would put a live, paid, root cognitive process on the machine before
    // cosmon decides to refuse. `preflight_root_then_model` owns both steps
    // and chooses the probe's *identity* — never root: refused dispatches
    // never probe at all, and a demote probes as the demoted uid. The ordering
    // cannot be undone by a later edit that moves two statements past each
    // other. (`running_uid` / `demote_target` are resolved above, where the
    // credential check needs them; both reads are pure.)
    // COSMON-DEV #20 facet B (task-20260723-2aa4): a claude worker's cwd is its
    // worktree, but the molecule state / fleet lock / events.jsonl it writes on
    // `cs evolve` / `cs complete` live in the MAIN repo's out-of-worktree
    // `.cosmon/state/` (walk-up redirects a worktree's state host to the main
    // checkout). Under `acceptEdits` — the mode `cs thaw` and the patrol
    // backstop derive from a worker's `Clearance::Write`; this interactive path
    // uses `bypassPermissions`, see `default_permission_mode` — only writes
    // INSIDE the cwd auto-accept, so that out-of-worktree write trips a
    // permission prompt an unattended worker cannot answer — the container hang
    // Jesse Thaler reported. Declare the main-repo `.cosmon/` dir writable
    // via claude's first-class `--add-dir` (empirically confirmed 2026-07-23),
    // resolved with the SAME `walk_up_find_cosmon_dir_from` redirect `cs evolve`
    // uses, so the two agree by construction. `None` (no `.cosmon/` ancestor)
    // leaves the grant empty and the command byte-identical. Mirrors codex
    // dcba4e0.
    let writable_roots: Vec<_> = cosmon_filestore::walk_up_find_cosmon_dir_from(worktree_path)
        .into_iter()
        .collect();

    // Grant-reachability parity (issue #20 point 2). The `--add-dir` grant above
    // is emitted on every spawn path for every permission mode — that part has
    // no hole. What was asymmetric is the *question*: a demote has these very
    // paths verified against the target uid by `preflight_root_then_model`
    // below, while a non-root dispatch (`running_uid != 0`, the whole normal
    // fleet AND `cs` launched directly under a container's unprivileged uid)
    // verified nothing. `--add-dir` grants Claude Code authorization, never OS
    // ownership: on an image built as root and dropped to `USER 10001`, the
    // root-owned `.cosmon/` is granted, the worker starts, is declared live, and
    // fails EACCES on its first `cs evolve` — the same wedge the demote check
    // exists to prevent, through the door nobody guarded. Checked here, before
    // the paid model probe, so a doomed dispatch costs nothing.
    if running_uid != 0 {
        if let Some(blocked) = cosmon_transport::demote_provisioning::as_is_reachability_refusal(
            running_uid,
            demote_config_home(config_dir.as_deref(), |k| std::env::var(k).ok()).as_deref(),
            worktree_path,
            &writable_roots,
        ) {
            return Err(anyhow::anyhow!(
                "cs tackle: refusing to spawn a claude worker for molecule {}: \
                 uid {running_uid} cannot use the {:?} it must write: {}. \
                 `--add-dir` grants Claude Code authorization, not filesystem \
                 ownership — a worker spawned anyway would be declared live and \
                 then fail EACCES on its first `cs evolve` — or write its \
                 artefact and be unable to commit it. Fix the ownership or mode \
                 of that path (in a container, `chown -R {running_uid} {}`).",
                mol.id.as_str(),
                blocked.resource,
                blocked.path,
                blocked.path,
            ));
        }
    }

    let (root_decision, effective_model) = match preflight_root_then_model(
        running_uid,
        demote_target,
        // Used only on the demote path (defect A3, then issue #20): `--add-dir`
        // grants Claude *authorization*, never OS ownership, so the same dirs
        // the grant names must be OWNED by the demote target — the port chowns
        // them here, after `create_worktree` made them and before any worker
        // exists, then still refuses if the transfer did not take.
        //
        // `mol_state_dir` is listed alongside the walked-up `.cosmon` roots
        // rather than trusted to be under them: it is where the worker writes
        // its artefacts on `cs evolve` / `cs complete`, and a `COSMON_MOL_DIR`
        // override can put it outside every walked-up root. Listing it twice
        // when it is inside one is harmless (the chown skips already-owned
        // entries, and the check is idempotent); missing it once is the wedge.
        //
        // Constructed through `DemoteResources::for_dispatch` rather than as a
        // struct literal: the resource set is enumerated in ONE place, so the
        // worktree's git plumbing — the third resource this issue found missing
        // — is derived rather than remembered, and a fourth one cannot land on
        // this call site and not on the transport one.
        &DemoteResources::for_dispatch(
            worktree_path,
            writable_roots
                .iter()
                .cloned()
                .chain(std::iter::once(mol_state_dir.to_path_buf()))
                .collect(),
            demote_config_home(config_dir.as_deref(), |k| std::env::var(k).ok()),
            // The two files the pre-grant above wrote — as ROOT, on a root
            // dispatch, a few dozen lines before this (issue #20, the
            // consent-ownership door). The judge used to stat only the config
            // *directory*, which is worker-owned and therefore answered yes
            // while the `.claude.json` inside it was unopenable by the worker.
            // Claude Code does not report that: it reads the unreadable file as
            // a first run, replaces it, and renders the onboarding wizard
            // nobody is there to answer. Naming the files here puts them in
            // both the repair list and the judge list, which is the invariant
            // the surrounding port exists to keep.
            //
            // The ordering is load-bearing and it is satisfied here: the
            // pre-grant is above (`pregrant_startup_consent`), this preflight —
            // which chowns and then judges — is here, and no worker process
            // exists until `spawn_*` below.
            vec![
                consent_paths.config_file.clone(),
                consent_paths.settings_file.clone(),
            ],
            // The binary this dispatch will actually exec, so the port can ask
            // whether the DEMOTE TARGET can reach it. The external tester's
            // recipe carries `chmod o+x /root && chmod -R o+rX /root/.local` by
            // hand for exactly this reason; without it the pane execs nothing
            // and the molecule burns a slot producing silence.
            Some(&claude_bin),
        ),
        // The probe now runs under the identity the WORKER will hold — as the
        // demote target on a root dispatch, as the dispatcher otherwise — so
        // model resolution survives demotion (regression ND1) without any live
        // root cognition (defect A2).
        |identity| {
            resolve_worker_model(
                preferred_model,
                &claude_bin,
                mol_state_dir,
                config_dir.as_deref(),
                strong_set,
                identity,
            )
        },
    )? {
        // Outcome 2: no worker process — and no cognitive process — was ever
        // created; record the typed root-refusal so an audit tells this apart
        // from a crash, then bail.
        SpawnPreflight::Refused(reason) => {
            record_root_spawn_refusal(&mol.id, Some(wid), &reason);
            return Err(root_spawn_refusal_error(&mol.id, &reason));
        }
        SpawnPreflight::Proceed { decision, model } => (decision, model),
    };
    // Everything before this point is cosmon's own: config-dir resolution, the
    // three fail-closed gates, and the paid `claude --model <m> -p ping` probe
    // inside `resolve_worker_model`. The probe is a real cognitive round-trip
    // and is the one pre-spawn cost that is not cosmon's arithmetic.
    stage("preflight.model_resolved");

    // Briefing receipt (task-20260801-8620, measured in
    // `experiments/briefing-receipt-hook/RESULTS.md`). Mint the worker's
    // receipt station and the `--settings` overlay that registers the
    // `UserPromptSubmit` hook, so each briefing this worker is sent can be
    // *signed* by Claude Code instead of inferred from its composer.
    //
    // Entirely best-effort, and deliberately so. The hook is an extra signal on
    // top of the composer read, never a replacement for it — the composer
    // observed a submit in 15/15 measured production-shape trials while the
    // receipt failed to arrive in 6 % of dispatches where it was expected. A
    // worker that spawns without the overlay keeps the pre-receipt behaviour
    // exactly, so nothing here may be allowed to fail a spawn: a missing
    // `current_exe`, an unwritable temp dir, anything, and we simply pass
    // `None`.
    //
    // Best-effort, but not silent: the mint journals
    // `receipt_overlay=installed|unavailable` on `cosmon::dispatch` before it
    // returns, so the absence of a receipt later can be attributed to a hook
    // that was never installed rather than to a prompt that was never accepted.
    cosmon_state::plan_observation::FilePlanObservationStore::new(
        mol_state_dir.join("plan-observations"),
    )
    .retire(
        wid,
        cosmon_core::plan_observation::PlanSource::ClaudeStatusLine,
    )?;
    let receipt_mint =
        mint_briefing_receipt_overlay(wid, cosmon_cli::work_hook::is_current_member(mol_state_dir));
    let receipt_overlay = receipt_mint.path();
    if let Some(overlay) = receipt_overlay {
        // Per-project deny rules (`[worker].deny_rules`) become the harness's
        // own `permissions.deny`. Best-effort like the rest of the overlay.
        let deny_rules =
            cosmon_filestore::load_project_config(&cosmon_filestore::resolve_config_path(None))
                .unwrap_or_default()
                .worker
                .deny_rules;
        match cosmon_transport::briefing_receipt::add_deny_rules(overlay, &deny_rules) {
            Ok(true) => {
                tracing::info!(target: "cosmon::dispatch", phase = "deny.overlay", deny_rules = deny_rules.len());
            }
            Ok(false) => {}
            Err(_) => {
                tracing::warn!(target: "cosmon::dispatch", phase = "deny.overlay", deny_overlay = "unavailable");
            }
        }
        let settings =
            resolved_status_line_settings(config_dir.as_deref(), worktree_path, harness_args);
        match install_plan_observation_overlay(
            overlay,
            mol_state_dir,
            wid,
            settings.as_ref(),
            config_dir.as_deref(),
            super::codex_update::operator_cosmon_home().ok().as_deref(),
        ) {
            Ok(true) => {
                tracing::info!(target: "cosmon::dispatch", phase = "plan.overlay", plan_overlay = "installed");
            }
            Ok(false) => {
                tracing::info!(target: "cosmon::dispatch", phase = "plan.overlay", plan_overlay = "unavailable");
            }
            Err(_) => {
                tracing::warn!(target: "cosmon::dispatch", phase = "plan.overlay", plan_overlay = "unavailable");
            }
        }
    }

    *posture_words = Some(vec!["--permission-mode".to_owned(), perm_mode.to_owned()]);
    let claude_cmd = cosmon_cli::tackle_env::build_claude_command(
        &mol_dir_str,
        parent_id_str,
        &claude_bin,
        perm_mode,
        &writable_roots,
        // Root-spawn policy (contract-20A). The decision is composed AT the
        // binary token inside the builder — never spliced into the assembled
        // string, where a caller-influenced env value could divert it and
        // leave the real worker running as uid 0 (task-20260723-778a A1).
        &root_decision,
        receipt_overlay,
        harness_args,
        // The account was already resolved above; do not call `cb next`
        // a second time (it would double-advance the balancer).
        || None,
        // Feed back the already-resolved config dir and the probe-selected
        // model; every other variable falls through to the real env. We no
        // longer force `IS_SANDBOX` here — an operator-exported value still
        // passes through value-agnostically, but the root path is handled by
        // demotion below, not by re-arming the guard bypass.
        |k| match k {
            "ANTHROPIC_MODEL" => effective_model.clone(),
            "CLAUDE_CONFIG_DIR" => config_dir.clone(),
            other => std::env::var(other).ok(),
        },
    );

    *terminal = backend.spawn_worker_with_env_witnessed(
        session_name,
        &worktree_path.to_string_lossy(),
        &claude_cmd,
        &[],
    )?;
    stage("session.spawned");

    // First stage: a side-effect-free liveness poll (the substrate-agnostic
    // `poll_until_live` driver over `ClaudeTuiProbe`). Replaces the pre-fix
    // 1s blind sleep. The fix for task-4046 is to demand EVIDENCE that the
    // worker actually started, not just the absence of a tmux spawn error.
    // The driver requires at least one `Liveness::Live` observation within
    // the postcondition window — any of {Loading, TrustPrompt,
    // BypassPermsPrompt, Ready, Working, Blocked, AwaitingHuman} proves the
    // process printed something a live claude would print. `AwaitingHuman` is
    // in that set on purpose and carries the whole C0 argument: a screen
    // nobody named is still a screen something *painted*, so it answers this
    // question — "did the binary run?" — with the strongest possible yes,
    // while the dispatch gate below refuses it. The authority for the set is
    // `SessionStatus::liveness`; keep this list in step with it, because a
    // stale list here is how the next reader learns the wrong contract (issue
    // #20 got its wrong title from exactly that).
    // If the window expires with only Dead / Indeterminate, we
    // kill the carcass session and bail; the operator gets the truth.
    if let Err(e) = observe_spawn_postcondition(backend, wid) {
        maybe_terminate(backend, wid);
        return Err(e);
    }
    stage("pane.observable");

    // Second stage: block until the worker is alive and accepting work via
    // the substrate-agnostic `LiveProbe` contract (task-20260426-d781). The
    // Claude TUI's trust/permission-prompt handshake lives behind
    // `ClaudeTuiProbe::await_live_with_status` (it delegates to `wait_ready`);
    // this call site still *branches* only on `Live` vs not-`Live` — the pane
    // verdict that rides along is printed, never matched, so the decision of
    // which screens may be dispatched into stays in one place.
    // Before the task-4046 fix the
    // result was discarded (`let _status = ...`) — a classic surface-lie
    // pattern: success was inferred from the absence of a returned error,
    // not from the presence of observed liveness. We now match on the
    // verdict. Dead / Indeterminate-on-timeout / a probe error all tear down
    // the partial tmux state and surface a diagnostic pointing the operator
    // at `tmux -L <socket> capture-pane` so they can see what the session
    // actually said.
    match ClaudeTuiProbe::await_live_with_status(
        backend,
        wid,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(500),
    ) {
        Ok((_, Liveness::Live)) => {}
        Ok((_, Liveness::Dead)) => {
            maybe_terminate(backend, wid);
            let stderr_hint = worker_stderr_tail(mol_state_dir)
                .map(|t| format!(" worker.stderr: {t}."))
                .unwrap_or_default();
            return Err(anyhow::anyhow!(
                "cs tackle: claude session {session_name} died during startup; \
                 no worker registered.{stderr_hint} Inspect with \
                 `tmux -L {} capture-pane -pS - -t {session_name}` \
                 (set COSMON_SPAWN_NO_TEARDOWN=1 to keep the carcass)",
                backend.socket()
            ));
        }
        Ok((status, Liveness::Indeterminate)) => {
            // Quote the pane BEFORE tearing it down — after `maybe_terminate`
            // there is nothing left to capture, and the pane's own words are
            // what turn this refusal into a diagnosis instead of a re-run.
            let pane_hint = pane_tail_quote(backend, wid)
                .map(|t| format!(" Pane showed: {t}."))
                .unwrap_or_default();
            maybe_terminate(backend, wid);
            let stderr_hint = worker_stderr_tail(mol_state_dir)
                .map(|t| format!(" worker.stderr: {t}."))
                .unwrap_or_default();
            // `status` is the probe's own last verdict, not a guess. The
            // hard-coded `status=unknown` that stood here contradicted the
            // very next clause, which describes a consent screen the probe had
            // in fact recognised as `awaiting-human`.
            return Err(anyhow::anyhow!(
                "cs tackle: claude session {session_name} never reached a \
                 work-accepting state within 30s (status={status}). The pane is \
                 alive but is not a composer — typically an onboarding or \
                 consent screen waiting for a human (run `claude` once in this \
                 CLAUDE_CONFIG_DIR to answer it), or a binary that started and \
                 printed nothing recognisable.{pane_hint}{stderr_hint} \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}` \
                 then retry with --force \
                 (set COSMON_SPAWN_NO_TEARDOWN=1 to keep the carcass)",
                backend.socket()
            ));
        }
        Err(e) => {
            maybe_terminate(backend, wid);
            return Err(anyhow::anyhow!(
                "cs tackle: readiness wait failed for {session_name}: {e}. \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ));
        }
    }

    // The wait above is Claude Code's own boot: everything between
    // `session.spawned` and here is the harness reaching a composer, not cosmon
    // arithmetic. It is the term to subtract before claiming a cosmon-side cost.
    stage("readiness.live");

    // `send_input` is not a single write: it pastes, sleeps 500 ms for the TUI
    // to render, presses submit, and then runs its OWN bounded poll-and-re-press
    // loop until the composer reads clear. See `send_input.settled` from the
    // transport for that loop's cycle count and exit reason.
    //
    // Its final reading is deliberately NOT carried into the receipt below.
    // Doing so was tried, measured (1.09 s -> 14 ms) and withdrawn: the receipt
    // needs two observations spaced in time, not two counts of one observation.
    // See `run_briefing_submit_loop`.
    backend.send_input_observed(
        wid,
        prompt,
        &cosmon_cli::injection_provenance::tackle_briefing(&mol.id, mol_state_dir),
    )?;
    stage("briefing.paste.done");

    // Spawn-scale briefing-submit confirmation (BUG #6 — the paste-sans-submit
    // stall observed on the 2026-07-20 knowledge fleet: 4/11 workers sat
    // `healthy` but idle on `❯ [Pasted text #1 +86 lines]` for ~90 min, 0
    // tokens, because the briefing was pasted but the submitting `Enter` was
    // swallowed and never landed).
    //
    // `send_input` already re-sends `Enter` on a budget, but that budget is
    // spent in ~6 s. A fresh Claude worker rendering a large briefing paste on
    // a loaded fleet stays busy longer than that, swallows every re-`Enter`,
    // and the budget gives up — leaving the paste unsubmitted with no further
    // nudge until a patrol (which never fired here) notices. Manual recovery
    // was a single `tmux send-keys Enter` once the TUI settled.
    //
    // This confirmation keeps pressing submit on a spawn-scale window: it stops
    // the instant the worker is visibly `Working` (⏺ / Thinking — the acceptance
    // signal that the mission is producing tokens) and otherwise re-nudges the
    // submit key for as long as the composer still shows the
    // pasted-but-unsubmitted briefing.
    //
    // The *in-band* guarantee is exactly one window wide:
    // [`BRIEFING_SUBMIT_INBAND_CAP`], paid in band so a single stuck composer
    // cannot cost a serial dispatcher a quarter of an hour of throughput.
    // Nothing in *this process* presses submit after that window closes —
    // patience past it is handed to a detached `cs briefing-backstop` child
    // ([`arm_briefing_backstop`], COSMON #26-B), which is not this process and
    // therefore not this dispatcher's cost. See
    // [`BriefingSubmitDisposition::ProceedStillPending`].
    let confirm_t0 = std::time::Instant::now();
    let mut confirm_nudges: u32 = 0;
    let outcome = confirm_briefing_submitted(
        backend,
        wid,
        prompt,
        BRIEFING_SUBMIT_INBAND_CAP,
        &cosmon_cli::injection_provenance::tackle_briefing_submit(&mol.id, mol_state_dir),
        &mut confirm_nudges,
    );
    // The same typed delivery row the codex arm records (issue #40), so a
    // trace reader can tell a delivered briefing from a stranded one on every
    // adapter. Claude's disposition below is unchanged.
    cosmon_state::events::input_injection::emit_briefing_delivery(
        mol_state_dir,
        Some(&mol.id),
        wid,
        "claude",
        &cosmon_cli::injection_provenance::tackle_briefing(&mol.id, mol_state_dir),
        cosmon_cli::briefing_delivery::delivery_outcome(outcome),
        confirm_nudges,
        u64::try_from(confirm_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    // The outcome is named, not inferred from the elapsed time: a dispatch that
    // exits on a receipt and one that exits on the cap are indistinguishable by
    // duration alone whenever the receipt lands near the cap.
    tracing::info!(
        target: "cosmon::dispatch",
        phase = "confirm.done",
        elapsed_ms = u64::try_from(dispatch_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        confirm_ms = u64::try_from(confirm_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        outcome = ?outcome,
        cap_ms = u64::try_from(BRIEFING_SUBMIT_INBAND_CAP.as_millis()).unwrap_or(u64::MAX),
        "dispatch stage"
    );
    match briefing_submit_disposition(outcome) {
        BriefingSubmitDisposition::Proceed => {
            if outcome == BriefingSubmitOutcome::SessionGone {
                // Not "I could not look" — the session is not in the listing at
                // all. The worker died between the readiness probe and the
                // first composer capture, so there is no composer to press and
                // no point arming a durable backstop against it.
                tracing::warn!(
                    worker = %wid.name(),
                    session = %session_name,
                    "the worker's tmux session vanished before the briefing \
                     could be confirmed; nothing left to submit to"
                );
            }
            if outcome == BriefingSubmitOutcome::Unobservable {
                // The window closed without a receipt AND without a sighting of
                // the paste: the pane could not be read well enough to say
                // either way. Most likely the briefing went in and the capture
                // is what failed, so this stays non-fatal — but "I could not
                // look" is logged as itself, never as a delivery.
                tracing::warn!(
                    worker = %wid.name(),
                    session = %session_name,
                    "briefing delivery could not be confirmed: the composer was \
                     never read clear twice running and was never seen holding \
                     the paste either; proceeding without a receipt"
                );
            }
            Ok(config_dir)
        }
        // The composer STILL holds the pasted briefing when the in-band window
        // closed. Release the dispatcher and say so loudly. Deliberately NOT a
        // teardown: "still pending" is a heuristic read of a pane, and a misread
        // must not destroy a worker that may be doing real work (see
        // [`BriefingSubmitDisposition`]). It is where the guarantee changes
        // hands rather than ends: the pending record is persisted and a
        // detached `cs briefing-backstop` picks the pressing back up on a
        // twenty-minute budget, in a process nothing here can kill.
        BriefingSubmitDisposition::ProceedStillPending => {
            let armed =
                arm_briefing_backstop(mol_state_dir, &mol.id, wid, backend.socket(), prompt);
            tracing::warn!(
                worker = %wid.name(),
                session = %session_name,
                inband_seconds = BRIEFING_SUBMIT_INBAND_CAP.as_secs(),
                socket = %backend.socket(),
                durable_backstop = armed,
                "briefing still sat unsubmitted in the composer when the in-band \
                 window closed; releasing the dispatcher. A detached `cs \
                 briefing-backstop` keeps pressing submit (COSMON #26-B) and \
                 removes the molecule's briefing-pending.json only on a delivery \
                 receipt. Recover by hand with a bare submit (`tmux -L <socket> \
                 send-keys -H 0d -t <session>`). Inspect with `tmux -L <socket> \
                 capture-pane -pS - -t <session>`."
            );
            Ok(config_dir)
        }
    }
}

/// How long the spawn-time confirmation keeps re-nudging while the composer is
/// *visibly* still holding the unsubmitted briefing — and, because it runs on
/// the dispatch path, the whole of the submit guarantee cosmon offers today.
///
/// # Why this is seconds and not the old ninety (COSMON #26-A)
///
/// It used to be 90 s, and every dispatch paid all of it. The loop's only early
/// exit was `status == Working`, and on Claude Code 2.1.220 that arm is
/// unreachable: seven panes captured on 2026-07-30 — one idle, six mid-stream —
/// all classify as `AwaitingHuman`, never `Working`
/// (`crates/cosmon-transport/tests/fixtures/claude-tui-2.1.220/`). So the exit
/// condition never fired, the budget always ran out, and a serial dispatcher
/// paid a flat ~90 s tax per worker regardless of the job. That matches the flat
/// 92/93 s an external tester measured against jobs of 32 s and 53 s.
///
/// The fix is not a smaller timeout, it is a *receipt*: the loop now exits on
/// two consecutive [`Clear`](cosmon_transport::tmux::ComposerState::Clear)
/// readings — the briefing text we ourselves wrote is gone from the composer — which is observable on the TUI
/// we actually ship against. `Working` is a progress observation and never a
/// delivery condition again; the loop kernel cannot even see the status.
///
/// What is left for this cap to bound is the one branch that still costs
/// wall-clock: a composer that keeps *showing* the paste, or a pane we cannot
/// read. A few short retries is the honest size for that — pressing for a
/// minute and a half on the dispatch path buys a case the durable backstop
/// (#26-B, task-20260730-73a1) is what actually covers.
///
/// # What this window is, and what it is not (COSMON #26)
///
/// The field incident (task-20260724-c014) was workers sitting on
/// `❯ [Pasted text #1 +NN lines]` for >20 minutes with a 0-byte
/// `worker.stderr` and an empty worktree; a single manual submit at t+20 min
/// started them instantly, because by then the TUI was finally idle. The lesson
/// was that a *bounded* retry faces an *unbounded-delay* environment, and the
/// answer looked like "keep pressing far past this window".
///
/// It cannot be paid here. `confirm_briefing_submitted` is called from
/// `spawn_claude_and_prompt`, which is called from `cs tackle`. Whatever waits
/// there is the *dispatcher*: `cs run`, a patrol pass, a fleet loop — usually
/// serial. A window of a quarter of an hour fixed the worker at the whole
/// fleet's expense (the dispatch-blocking regression, A2).
///
/// An earlier attempt handed the residual patience to a detached *thread*. That
/// was a false promise: `cs tackle` returns within seconds of this call, and
/// `cs run` launches `cs tackle` as a child and waits on it, so the thread died
/// with the process long before it could nudge anything. It was removed rather
/// than kept as decoration.
///
/// # Where the patience went instead (COSMON #26-B)
///
/// Out of this process entirely. Past this cap, [`arm_briefing_backstop`]
/// writes the pending record to the molecule's state directory and re-execs
/// `cs briefing-backstop` as a detached child in its own process group. That
/// child is not a thread and not a descendant anything here waits on: it
/// survives `cs tackle` returning, `cs run` exiting, and a signal aimed at the
/// dispatcher's process group. It runs the same receipt kernel for twenty
/// minutes — the length of the observed stall — and removes the record only on
/// a delivery receipt.
///
/// So this cap is the edge of what the *dispatcher* pays, not the edge of the
/// guarantee. Inside it, a still-pending composer is nudged every
/// [`BRIEFING_SUBMIT_POLL`]. Past it, the outcome is typed
/// [`BriefingSubmitOutcome::StuckPasted`], logged loudly, and the pressing
/// continues somewhere the fleet loop is not waiting for it.
const BRIEFING_SUBMIT_INBAND_CAP: std::time::Duration = std::time::Duration::from_secs(8);

/// What the dispatcher does with a confirmation outcome.
///
/// # Why no variant aborts (A3)
///
/// "Still pending" is a *heuristic* read of a captured pane. The escalation
/// commit turned a persistently-true reading into `maybe_terminate` plus a
/// dispatch error, where the pre-fix code merely logged. That inverts the cost
/// of a detector misread: a false positive used to cost a `warn!` line, and
/// would now kill a worker that may be doing real work and fail an otherwise
/// live dispatch.
///
/// A worker that genuinely never submitted does no work and is cheap to notice
/// later; a worker destroyed by a misread is expensive and silent. So the
/// dispatch always proceeds, and the stuck case earns a loud warning rather
/// than a teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BriefingSubmitDisposition {
    /// Nothing more to do: the briefing is in, or plausibly so.
    Proceed,
    /// The composer still held the paste when the in-band budget ran out.
    ///
    /// The dispatcher is released and the condition is logged with the manual
    /// recovery command. What this variant promises is **no further nudging
    /// from this process** — which is not the same as no further nudging.
    /// [`arm_briefing_backstop`] persists the pending record and detaches a
    /// `cs briefing-backstop` child that resumes pressing on a twenty-minute
    /// budget (COSMON #26-B). The distinction is the point: the patience is
    /// real, and none of it is charged to the dispatcher.
    ProceedStillPending,
}

impl BriefingSubmitDisposition {
    /// Whether the dispatch continues. Always true — see the type's docs.
    ///
    /// Test-only because production has nothing to branch on: the invariant it
    /// states is enforced by the type having no abort variant. It exists so the
    /// regression test can assert that invariant by name rather than by the
    /// absence of an enum arm, which no future reader would notice being added.
    #[cfg(test)]
    fn proceeds(self) -> bool {
        matches!(self, Self::Proceed | Self::ProceedStillPending)
    }
}

/// Map a confirmation outcome onto what the dispatcher does next.
///
/// [`SessionGone`](BriefingSubmitOutcome::SessionGone) proceeds like the rest.
/// It is a fact rather than a heuristic — the worker's session is not in the
/// listing — but the response is the same: there is nothing left to press, and
/// nothing this window can usefully do about a worker that died between the
/// readiness probe and the first composer capture. It earns its own warning at
/// the call site instead of its own disposition.
fn briefing_submit_disposition(outcome: BriefingSubmitOutcome) -> BriefingSubmitDisposition {
    match outcome {
        BriefingSubmitOutcome::Delivered
        | BriefingSubmitOutcome::Unobservable
        | BriefingSubmitOutcome::SessionGone => BriefingSubmitDisposition::Proceed,
        BriefingSubmitOutcome::StuckPasted => BriefingSubmitDisposition::ProceedStillPending,
    }
}

// The receipt kernel — `BriefingSubmitStep`, `BriefingSubmitOutcome`,
// `briefing_submit_step`, `briefing_submit_deadline`, `run_briefing_submit_loop`
// and the two constants they rest on — lives on the library surface, in
// `cosmon_cli::briefing_backstop`. It is imported rather than defined here for
// one reason: the durable backstop (#26-B) runs the *same* loop from a
// different process on a much longer budget, and a receipt whose two
// implementations can drift is a receipt that means nothing on the path nobody
// watches. One kernel, two budgets.
use cosmon_cli::briefing_backstop::{
    run_briefing_submit_loop, BriefingSubmitOutcome, BRIEFING_SUBMIT_POLL,
};

/// Keep confirming that a freshly-delivered briefing actually left the
/// composer, re-nudging the submit key until the composer reads clear twice
/// running, or `budget` turns a visibly-stuck paste into a typed
/// [`BriefingSubmitOutcome::StuckPasted`].
///
/// Best-effort at the *tmux* seam: every read/write is allowed to fail without
/// escalating a delivered briefing into a hard spawn error (the worker may
/// already be working). A read error is
/// [`Unobservable`](cosmon_transport::tmux::ComposerState::Unobservable), which
/// neither manufactures a nudge nor signs a receipt.
///
/// Not best-effort at the *outcome* seam: the pre-fix version returned `()`
/// after a 90 s `warn!`, so a worker that never submitted was indistinguishable
/// from one that did. Every exit is now typed; the caller decides.
fn confirm_briefing_submitted(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
    prompt: &str,
    budget: std::time::Duration,
    provenance: &cosmon_core::injection::InjectionProvenance,
    // Bare submits this confirmation issued, for the delivery row (#40).
    nudges: &mut u32,
) -> BriefingSubmitOutcome {
    use cosmon_transport::tmux::ComposerState;
    let started = std::time::Instant::now();
    run_briefing_submit_loop(
        budget,
        &mut || {
            // A vanished session is `None`, not `Unobservable`: it stops the
            // loop at once rather than spending the rest of the window pressing
            // Enter at a worker that died between the readiness probe and here.
            let state = match backend.composer_state_for(wid, prompt) {
                Ok(state) => state,
                Err(cosmon_core::transport::TransportError::NotFound(_)) => return None,
                Err(_) => ComposerState::Unobservable,
            };
            // The session status is *observed* — it is useful when reading the
            // logs of a dispatch that went wrong — but it decides nothing. See
            // `briefing_submit_step` for why it is not even a parameter there.
            // `tracing` evaluates field expressions only when the callsite is
            // enabled, so the second capture-pane is paid at trace level only.
            tracing::trace!(
                worker = %wid.name(),
                composer = ?state,
                status = ?backend.capture_output(wid, 30).map_or(
                    cosmon_transport::readiness::SessionStatus::Unknown,
                    |pane| cosmon_transport::readiness::classify_output(&pane),
                ),
                "briefing-submit poll"
            );
            Some(state)
        },
        // Empty input == a bare submit keystroke (see `send_input`), which is
        // exactly the manual recovery that unstalled these workers.
        &mut || {
            *nudges = nudges.saturating_add(1);
            let _ = backend.send_input_observed(wid, "", provenance);
        },
        &mut || started.elapsed(),
        &mut || std::thread::sleep(BRIEFING_SUBMIT_POLL),
    )
}

// The demote-provisioning port (`path_usable_by_uid`, `demote_resource_checks`,
// `demote_config_home`) used to live here, in the CLI only. That is precisely
// how COSMON-DEV #20 defect A3 survived its first fix: the transport spawn path
// — `cs thaw`, the patrol respawn backstop — had no copy, so a root dispatcher
// demoted through that door with no provisioning check at all. The port now
// lives in `cosmon_transport::demote_provisioning` and BOTH demote call sites
// import it, so the asymmetry cannot be reintroduced by editing one crate.
use cosmon_transport::demote_provisioning::{
    demote_config_home, provision_and_decide_root_spawn, DemoteResources,
};

/// The outcome of the ordered pre-flight a claude spawn runs before it
/// creates anything live. See [`preflight_root_then_model`].
#[derive(Debug, PartialEq, Eq)]
enum SpawnPreflight {
    /// The root-spawn policy refused. No cognitive process ran, no worker
    /// exists; the caller records the typed refusal and aborts.
    Refused(cosmon_core::root_spawn_policy::RootRefusalReason),
    /// The dispatch may proceed under `decision`, spawning on `model`.
    Proceed {
        /// How the worker must be spawned (as-is, or behind a privilege drop).
        decision: cosmon_core::root_spawn_policy::RootSpawnDecision,
        /// The model to pin, or `None` for the adapter's own default.
        model: Option<String>,
    },
}

/// Run a claude spawn's pre-flight in the only order contract-20A permits:
/// **the root-spawn policy first, cognition second**.
///
/// # The fault this closes (COSMON-DEV #20 defect A2)
///
/// `spawn_claude_and_prompt` used to call [`resolve_worker_model`] — which
/// runs [`probe_claude_model`], i.e. a real `claude --model <m> -p ping` via
/// `Command::spawn()` — seventeen lines *before* it computed the root-spawn
/// decision. Under `sudo cs tackle` with demotion disabled, that paid, live
/// Claude process had already run to completion **as uid 0** by the time
/// cosmon decided to refuse. Contract-20A requires the refusal to precede any
/// live cognitive process, not merely the tmux worker (task-20260723-d66d F3,
/// task-20260723-7e12 F1).
///
/// The ordering is enforced structurally rather than by statement adjacency:
/// [`gate_cognitive_preflight`](cosmon_core::root_spawn_policy::gate_cognitive_preflight)
/// owns the probe closure and hands it a
/// [`PreflightIdentity`](cosmon_core::root_spawn_policy::PreflightIdentity)
/// rather than a yes/no. On `Refuse` the closure is never invoked, so no live
/// cognitive process precedes the refusal. On `Demote` the probe *does* run —
/// as the demoted uid, behind the same `setpriv` privilege drop the worker
/// gets — so the model the worker will use is resolved by the identity that
/// will use it, and never by root (COSMON-DEV #20 defect ND1). Only the
/// non-root path (`SpawnAsIs`) probes as the dispatcher itself, byte-identical
/// to pre-#20.
///
/// `resources` is used only on the demote path (COSMON-DEV #20 defect A3, and
/// issue #20 for the ordering). The worktree and the state dirs are chowned to
/// the target uid — they were created root-owned by this very `cs tackle`, so
/// no operator could have done it "before tackling" — and then all three
/// resources are probed; one the uid still cannot use turns the demote into a
/// typed refusal rather than a worker that starts and wedges on `EACCES`. The
/// config home is probed but never chowned: it is root's own home, not
/// cosmon's to give away.
///
/// `resolve_model` is injected so the ordering is observable in a unit test
/// without being root and without spawning a real `claude`.
///
/// # Errors
///
/// Propagates a model-resolution failure (the whole fallback chain probed
/// unreachable). A *refusal* is not an error here — it is
/// [`SpawnPreflight::Refused`], so the caller can record the typed event
/// before turning it into its own error.
fn preflight_root_then_model<M>(
    running_uid: u32,
    demote_target: Option<u32>,
    resources: &DemoteResources,
    resolve_model: M,
) -> anyhow::Result<SpawnPreflight>
where
    M: FnOnce(cosmon_core::root_spawn_policy::PreflightIdentity) -> anyhow::Result<Option<String>>,
{
    use cosmon_core::root_spawn_policy::gate_cognitive_preflight;

    // A demote first HANDS the target what the worker writes, then checks that
    // it can use it — the same shared port the transport spawn path calls
    // (defect A3, then issue #20 for the ordering). Both gestures live behind
    // one call precisely so neither can be applied without the other.
    let decision = provision_and_decide_root_spawn(running_uid, demote_target, resources);
    match gate_cognitive_preflight(&decision, resolve_model) {
        Err(reason) => Ok(SpawnPreflight::Refused(reason)),
        // Both surviving arms resolve a model; the gate chose WHICH IDENTITY
        // the probe ran as (regression ND1). A demoted dispatch is no longer
        // handed an unverified pin.
        Ok(resolved) => Ok(SpawnPreflight::Proceed {
            decision,
            model: resolved?,
        }),
    }
}

/// Default per-model timeout for the pre-flight availability probe.
///
/// The probe runs `claude -p` (print mode, one turn) which makes a single
/// API round-trip and exits. A model that is unreachable either errors
/// quickly (→ non-zero exit) or — the false-active symptom this whole fix
/// exists for — *hangs*. We bound it: a probe that has not finished within
/// this window is killed and treated as unavailable, so a hanging model
/// can never be selected (the very failure we are guarding against).
///
/// Sixty seconds leaves headroom for a healthy Claude Code process to start
/// under machine load while keeping the bounded-hang guarantee. Operators can
/// raise or lower it per dispatch environment with
/// `COSMON_MODEL_PROBE_TIMEOUT_SECS`.
const DEFAULT_MODEL_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const MODEL_PROBE_TIMEOUT_ENV: &str = "COSMON_MODEL_PROBE_TIMEOUT_SECS";

/// Resolve the bounded model-probe budget from its operator override.
///
/// An invalid or zero value is a configuration error rather than a silent
/// fallback: accepting it would make an operator believe a different safety
/// bound guarded the dispatch than the one actually used.
fn model_probe_timeout() -> anyhow::Result<std::time::Duration> {
    match std::env::var(MODEL_PROBE_TIMEOUT_ENV) {
        Ok(raw) => parse_model_probe_timeout(&raw).map_err(|reason| anyhow::anyhow!(reason)),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_MODEL_PROBE_TIMEOUT),
        Err(std::env::VarError::NotUnicode(_)) => Err(anyhow::anyhow!(
            "{MODEL_PROBE_TIMEOUT_ENV} must be a positive whole number of seconds"
        )),
    }
}

/// Parse the operator's model-probe budget without reading process state.
fn parse_model_probe_timeout(raw: &str) -> Result<std::time::Duration, String> {
    let seconds = raw.parse::<u64>().map_err(|_| {
        format!("{MODEL_PROBE_TIMEOUT_ENV} must be a positive whole number of seconds")
    })?;
    if seconds == 0 {
        return Err(format!(
            "{MODEL_PROBE_TIMEOUT_ENV} must be a positive whole number of seconds"
        ));
    }
    Ok(std::time::Duration::from_secs(seconds))
}

/// What an `"available"` verdict in a `model-selection.json` `probes` array
/// actually establishes — stamped into every trail this path writes.
///
/// A bare `"available"` was read as a property of the *pair* (this adapter will
/// accept this model) when it is a property of *one id under one CLI*. Two
/// codex seats consequently carry `{"model":"claude-opus-5","outcome":
/// "available"}` in their own trail, for a model codex rejects with an HTTP
/// 400. The probe was not wrong; it was unlabelled. Naming its scope beside its
/// verdict is the cheap half of the fix; `run` refuses a decidable
/// cross-family mismatch before dispatch while leaving unknown/self-hosted
/// tuples opaque.
const PROBE_SCOPE: &str = "`claude -p` under the worker's resolved account: proves the model id \
     resolves and that account can reach it. It does NOT validate the \
     (adapter, model) composition, and it never ran for a non-claude \
     adapter — see provider_diversity::classify_model_composition, which \
     classifies a decidable mismatch for refusal before dispatch.";

/// Resolve the effective model for a claude worker by pre-flighting the
/// fallback chain, or fail fast when no model in the chain answers
/// Returns `Ok(Some(model))` for the probe-selected model, `Ok(None)`
/// when the operator opted out of pinning (`claude_model = ""` → no
/// `ANTHROPIC_MODEL` in the env, preserve today's no-pin behaviour), or
/// `Err` when a pin was requested but the entire chain probed unreachable
/// — in which case the caller must NOT spawn (the worker would freeze).
///
/// The `preferred` model is the chain-resolved pin from
/// [`cosmon_core::tackle_plan::resolve_model_selection`]
/// (delib-20260704-b476 C1) — `--model` flag,
/// formula-step pin, `$COSMON_DEFAULT_MODEL` / `$ANTHROPIC_MODEL`, or a
/// config `default_model`, in precedence order — or `None` when nothing
/// pinned a model (the floor, byte-identical to today's no-pin path). Before
/// C1 this was read inline from `$ANTHROPIC_MODEL`; the resolution chain now
/// feeds it as a parameter so a per-molecule `--model` never mutates shared
/// session state (strong is never inherited).
///
/// Rollback hatch: `COSMON_MODEL_FALLBACK=0` skips probing entirely and
/// passes the preferred model through verbatim (pre-fix behaviour), for
/// the case where the probe itself is the problem on some host.
fn resolve_worker_model(
    preferred: Option<&str>,
    claude_bin: &str,
    mol_state_dir: &std::path::Path,
    config_dir: Option<&str>,
    // The adapter's operator-declared strong cost-class set
    // (`[adapters.claude].strong`, delib-20260704-b476 T1). Folded into
    // cosmon's intrinsic `DEFAULT_STRONG_MODELS` so the probe-fallback tail
    // never silently escalates a cheap pin to a strong model — the
    // `task-20260705-ba98` fix. Empty when none is declared (fail-open).
    strong_set: &[String],
    // The identity the probe must run as (COSMON-DEV #20 A2 / ND1). On a root
    // dispatch this is the demote target, so the probe measures the account the
    // worker will really authenticate with — and never runs as root.
    identity: cosmon_core::root_spawn_policy::PreflightIdentity,
) -> anyhow::Result<Option<String>> {
    use cosmon_core::model_chain::{decide_worker_model, DecidedModel};

    // Rollback hatch — pass the preferred model through unprobed.
    if std::env::var("COSMON_MODEL_FALLBACK").as_deref() == Ok("0") {
        return Ok(preferred
            .filter(|v| !v.is_empty())
            .map(std::borrow::ToOwned::to_owned));
    }

    let probe_timeout = model_probe_timeout()?;

    // Probe with the same Claude account the worker will run under, so
    // the verdict reflects the worker's real auth path.
    let decided = decide_worker_model(preferred, strong_set, |model| {
        probe_claude_model(claude_bin, model, config_dir, identity, probe_timeout)
    });

    match decided {
        Ok(DecidedModel::OptOut) => Ok(None),
        Ok(DecidedModel::Selected { model, selection }) => {
            record_model_selection(
                mol_state_dir,
                &serde_json::json!({
                    "outcome": "selected",
                    "chosen": model,
                    "probes": selection.probes,
                    // What "available" in `probes` above does and does NOT
                    // mean. It is the verdict of `claude -p` under the
                    // worker's own account: the id resolves and that account
                    // can reach it. It is NOT a statement that some other
                    // adapter would accept the id — this prober only ever
                    // runs on the claude path, and a trail that said
                    // "available" with no scope was read as though it did
                    // (two codex seats carry `claude-opus-5: available` in
                    // this very file). The composition of (adapter, model) is
                    // decided before dispatch by
                    // `provider_diversity::classify_model_composition`.
                    "probe_scope": PROBE_SCOPE,
                }),
            );
            if selection.probes.len() > 1 {
                eprintln!(
                    "cs tackle: preferred model unavailable; fell back to \
                     `{model}` (model-fallback fix task-20260614-3116). \
                     See {}/model-selection.json",
                    mol_state_dir.display()
                );
            }
            Ok(Some(model))
        }
        Err(no_model) => {
            record_model_selection(
                mol_state_dir,
                &serde_json::json!({
                    "outcome": "no-model-available",
                    "chosen": serde_json::Value::Null,
                    "probes": no_model.probed,
                    "probe_scope": PROBE_SCOPE,
                }),
            );
            if let Some(refusal) = claude_login_probe_refusal(&no_model.probed, config_dir) {
                return Err(anyhow::anyhow!("cs tackle: {refusal}"));
            }
            Err(anyhow::anyhow!(
                "cs tackle: {no_model}. Refusing to spawn a worker that would \
                 freeze on `model_not_found` (model-fallback fix \
                 task-20260614-3116); the instance's Claude account has no \
                 reachable model. Fix account access or set `claude_model` in \
                 rpp.toml, then retry. Trail: {}/model-selection.json",
                mol_state_dir.display()
            ))
        }
    }
}

/// Translate Claude Code's explicit login refusal into a configuration error.
///
/// Model probing is intentionally a real `claude -p` request, so it sees the
/// same configuration root and credential store as the worker.  A missing
/// configuration selector can make Claude report `Not logged in`; that says
/// nothing about model availability, and presenting it as fallback exhaustion
/// sends the operator to the wrong repair.  The probe record remains in the
/// model-selection trail, while this message names the configuration root and
/// credential path Claude used.
fn claude_login_probe_refusal(
    probed: &[cosmon_core::model_chain::ProbeRecord],
    config_dir: Option<&str>,
) -> Option<String> {
    let login_detail = probed.iter().find_map(|probe| {
        let detail = probe.detail.to_ascii_lowercase();
        (detail.contains("not logged in") || detail.contains("run /login"))
            .then_some(probe.detail.as_str())
    })?;
    let location = match config_dir.filter(|dir| !dir.is_empty()) {
        Some(dir) => format!(
            "CLAUDE_CONFIG_DIR is set to `{dir}`, so Claude Code used that directory as \
             its configuration home"
        ),
        None => "CLAUDE_CONFIG_DIR is not set, so Claude Code used its default \
                 configuration home (`$HOME/.claude`, credentials in the macOS Keychain on macOS)"
            .to_owned(),
    };
    Some(format!(
        "Claude Code could not authenticate while probing the requested model. {location}. \
         The probe reported: {login_detail}. Log in with that configuration home (`claude auth login`) or set \
         CLAUDE_CONFIG_DIR to the configured Claude Code home, then retry."
    ))
}

/// Persist the model-selection audit trail to the molecule state dir for
/// operator observability. Best-effort: a write failure must not abort a
/// spawn that is otherwise fine, so the error is logged, not propagated.
fn record_model_selection(mol_state_dir: &std::path::Path, value: &serde_json::Value) {
    let path = mol_state_dir.join("model-selection.json");
    let body = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    if let Err(e) = std::fs::write(&path, body) {
        eprintln!(
            "cs tackle: could not write model-selection trail to {}: {e}",
            path.display()
        );
    }
}

/// MCP configuration the model probe passes to Claude Code: no servers.
const PROBE_EMPTY_MCP_CONFIG: &str = r#"{"mcpServers":{}}"#;

/// Build the `claude` command line used by [`probe_claude_model`].
///
/// The probe asks one question — can the worker's account reach `model`? —
/// so it runs with `--strict-mcp-config` and an empty server list. Without
/// that, Claude Code starts every MCP server of the user's configuration
/// before answering, which dominated the probe's budget under load
/// (29.9 s against 5.7 s measured for the same model and account).
/// `CLAUDE_CONFIG_DIR` and the privilege-drop identity are left exactly as
/// the worker gets them, so the verdict still reflects the worker's account.
fn build_probe_command(
    claude_bin: &str,
    model: &str,
    config_dir: Option<&str>,
    identity: cosmon_core::root_spawn_policy::PreflightIdentity,
) -> std::process::Command {
    use std::process::{Command, Stdio};

    // Under a root dispatcher the probe is demoted with the SAME `setpriv`
    // privilege drop the worker gets, so no live cognition ever runs as root
    // (defect A2) and the verdict is measured against the worker's real
    // identity (regression ND1).
    let mut cmd = match identity {
        cosmon_core::root_spawn_policy::PreflightIdentity::AsIs => Command::new(claude_bin),
        cosmon_core::root_spawn_policy::PreflightIdentity::Demoted { to_uid } => {
            let mut c = Command::new("setpriv");
            c.arg("--reuid")
                .arg(to_uid.to_string())
                .arg("--regid")
                .arg(to_uid.to_string())
                .arg("--clear-groups")
                .arg("--")
                .arg(claude_bin);
            c
        }
    };
    cmd.arg("--model")
        .arg(model)
        .arg("-p")
        .arg("ping")
        .arg("--strict-mcp-config")
        .arg("--mcp-config")
        .arg(PROBE_EMPTY_MCP_CONFIG)
        .env("ANTHROPIC_MODEL", model)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    cmd
}

/// Probe whether `model` is usable by the worker's `claude` CLI.
///
/// Runs `claude --model <model> -p <trivial-prompt>` (print mode: one
/// turn, then exit) under the resolved `CLAUDE_CONFIG_DIR`, bounded by
/// the configured bounded timeout. Verdict:
/// - exit 0 → `ProbeOutcome::Available`;
/// - non-zero exit → unavailable, carrying the trimmed stderr tail as
///   the cause (e.g. the `model_not_found` message);
/// - timeout (killed) → unavailable, the false-active symptom itself;
/// - spawn failure (binary missing) → unavailable, carrying the io error.
///
/// This is the production prober; the selection logic is independently
/// unit-tested in `cosmon-core::model_chain` with an injected mock.
fn probe_claude_model(
    claude_bin: &str,
    model: &str,
    config_dir: Option<&str>,
    identity: cosmon_core::root_spawn_policy::PreflightIdentity,
    timeout: std::time::Duration,
) -> cosmon_core::model_chain::ProbeOutcome {
    use cosmon_core::model_chain::ProbeOutcome;

    let mut cmd = build_probe_command(claude_bin, model, config_dir, identity);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ProbeOutcome::Unavailable(format!("probe spawn failed: {e}")),
    };

    // std has no wait-with-timeout; poll try_wait until the deadline.
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return ProbeOutcome::Available;
                }
                let stderr = child
                    .stderr
                    .take()
                    .map(|mut s| {
                        use std::io::Read as _;
                        let mut buf = String::new();
                        let _ = s.read_to_string(&mut buf);
                        buf
                    })
                    .unwrap_or_default();
                let tail: String = stderr.trim().chars().rev().take(200).collect::<String>();
                let tail: String = tail.chars().rev().collect();
                let detail = if tail.is_empty() {
                    format!("exit {status}")
                } else {
                    format!("exit {status}: {tail}")
                };
                return ProbeOutcome::Unavailable(detail);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return ProbeOutcome::Unavailable(format!(
                        "probe timed out after {}s (model did not answer — the \
                         false-active symptom; set {MODEL_PROBE_TIMEOUT_ENV} to a \
                         higher positive value if host load delayed Claude Code startup)",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(e) => return ProbeOutcome::Unavailable(format!("probe wait failed: {e}")),
        }
    }
}

/// Aider branch of [`spawn_and_prompt`] (ADR-097 / C8).
///
/// Aider's CLI is fundamentally different from Claude's TUI — it
/// accepts the prompt as an `aider --message '<prompt>'` argument at
/// invocation time, so there is no bracketed-paste / second-Enter
/// dance to drive.
///
/// # Readiness
///
/// Liveness is asserted through the **same** substrate-agnostic
/// `LiveProbe` contract the Claude path uses — here the aider
/// implementation [`cosmon_transport::readiness::AiderProbe`], which
/// demands *evidence* aider actually printed its banner (or settled on
/// its `>` REPL prompt) before declaring the worker live. This replaces
/// the bespoke `2s` / `is_alive` loop that merely checked the tmux
/// session existed — a check that passes even for an `[exited]` carcass
/// pane, the surface lie. Routing through `await_live` means
/// `cs tackle` now waits for the real postcondition — *"aider answered
/// and is ready for input"* — for every adapter, and the aider prompt
/// is no longer fired at a REPL that never came up (the paste-stall at
/// `tmux.rs:441`).
#[allow(clippy::too_many_arguments)]
fn spawn_aider_and_prompt(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    mol: &MoleculeData,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    terminal: &mut Option<cosmon_core::terminal::TerminalIdentity>,
    worker_environment: &[(String, String)],
) -> anyhow::Result<()> {
    use cosmon_transport::aider;
    use cosmon_transport::readiness::LiveProbe as _;

    // Project the molecule's effective clearance through the
    // Aider-specific flag bundle (see
    // [`cosmon_transport::aider::AiderPermissionFlags`] — `Write` is
    // the safe default; `cs resurrect` keeps Claude's flow).
    let clearance = aider_clearance_for(mol);
    let mut config = aider::session_config(
        backend.socket(),
        session_name,
        worktree_path,
        clearance,
        aider_model(adapter_entry, preferred_model),
        Some(prompt.to_owned()),
    );

    config.environment.extend_from_slice(worker_environment);

    *terminal = aider::spawn_aider_session_witnessed(&config)
        .map_err(|e| anyhow::anyhow!("cs tackle: aider spawn failed: {e}"))?;

    // Postcondition: demand evidence aider actually came up, via the same
    // `LiveProbe` contract the Claude path uses (task-20260607-3345 / B5).
    // `AiderProbe::observe` returns `Live` only on aider's own banner / REPL
    // prompt — never from the mere existence of the tmux session — so an
    // `[exited]` carcass pane (binary missing, crash on launch) is caught
    // here instead of letting the prompt fire into a dead REPL. The default
    // `await_live` polls without perturbing the worker; aider needs no
    // prompt-answering handshake (`--yes-always` auto-confirms). A single
    // one-shot inline observation loop, no background watcher (godel's Q6).
    let probe = cosmon_transport::readiness::AiderProbe;
    match probe.await_live(
        backend,
        wid,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(200),
    ) {
        Ok(cosmon_transport::readiness::Liveness::Live) => Ok(()),
        Ok(other) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: aider session {session_name} never produced live \
                 output within 30s (last verdict={other}). Treating as a failed \
                 spawn; tearing down. Inspect with \
                 `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
        Err(e) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: aider readiness wait failed for {session_name}: {e}. \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
    }
}

/// Resolve `[adapters.codex].pass_api_key` (default `false`) and invoke
/// `warn` once per API-key var that is present in the dispatch env and about
/// to be stripped — an operator on API-key billing who did not opt in sees
/// why codex asks for login instead of debugging a silent 401.
///
/// `warn` is injected so the decision is testable without capturing stderr;
/// production callers pass [`warn_codex_api_key_stripped`].
fn resolve_codex_pass_api_key(adapter_entry: Option<&AdapterEntry>, warn: impl Fn(&str)) -> bool {
    let pass_api_key = adapter_entry.and_then(|e| e.pass_api_key).unwrap_or(false);
    if !pass_api_key {
        for var in ["OPENAI_API_KEY", "CODEX_API_KEY"] {
            if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
                warn(var);
            }
        }
    }
    pass_api_key
}

const EXTERNAL_GATEWAY_PROVIDER: &str = "cosmon_gateway";
const OPENCODE_GATEWAY_PROVIDER: &str = "cosmon-gateway";

/// Native launch material for an external CLI pointed at an
/// OpenAI-compatible gateway.
///
/// Credential values are deliberately separated from argv/config bytes. The
/// transport injects `environment` through tmux's per-session
/// environment channel, so state and pane logs can record the configuration
/// without recording the key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalGatewayLaunch {
    model: String,
    harness_args: Vec<String>,
    environment: Vec<(String, String)>,
}

/// Resolve one external-harness gateway row without reading global harness
/// configuration.
///
/// A `base_url` opts into this path. It requires an explicit credential
/// variable and model because falling through to a harness default would make
/// the selected endpoint and model disagree. `lookup` is the I/O port:
/// production supplies the process environment; tests supply a map.
fn external_gateway_launch_from(
    adapter: &str,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<ExternalGatewayLaunch>> {
    let Some(entry) = adapter_entry else {
        return Ok(None);
    };
    let Some(base_url) = entry.base_url.as_deref().filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let key_env = entry
        .api_key_env
        .as_deref()
        .filter(|value| is_environment_name(value))
        .ok_or_else(|| {
            anyhow::anyhow!("cs tackle: [adapters.{adapter}].base_url requires a valid api_key_env")
        })?;
    let key = lookup(key_env)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cs tackle: {adapter} gateway requires {key_env}"))?;
    let model = preferred_model
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            entry
                .default_model
                .clone()
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cs tackle: [adapters.{adapter}].base_url requires default_model or --model"
            )
        })?;

    let mut environment = vec![(key_env.to_owned(), key)];
    let (model, harness_args) = match adapter {
        "codex" => (
            model,
            vec![
                "-c".to_owned(),
                format!("model_provider={EXTERNAL_GATEWAY_PROVIDER}"),
                "-c".to_owned(),
                format!("model_providers.{EXTERNAL_GATEWAY_PROVIDER}.name=cosmon-gateway"),
                "-c".to_owned(),
                format!("model_providers.{EXTERNAL_GATEWAY_PROVIDER}.base_url={base_url}"),
                "-c".to_owned(),
                format!("model_providers.{EXTERNAL_GATEWAY_PROVIDER}.env_key={key_env}"),
                "-c".to_owned(),
                format!("model_providers.{EXTERNAL_GATEWAY_PROVIDER}.wire_api=responses"),
                "-c".to_owned(),
                format!("model_providers.{EXTERNAL_GATEWAY_PROVIDER}.requires_openai_auth=false"),
                "-c".to_owned(),
                format!("model_providers.{EXTERNAL_GATEWAY_PROVIDER}.supports_websockets=false"),
            ],
        ),
        "opencode" => {
            let models = std::collections::BTreeMap::from([(
                model.clone(),
                serde_json::json!({ "name": model.clone() }),
            )]);
            let inline = serde_json::json!({
                "provider": {
                    OPENCODE_GATEWAY_PROVIDER: {
                        "npm": "@ai-sdk/openai-compatible",
                        "name": "cosmon gateway",
                        "options": {
                            "baseURL": base_url,
                            "apiKey": format!("{{env:{key_env}}}"),
                        },
                        "models": models,
                    },
                },
            })
            .to_string();
            environment.push(("OPENCODE_CONFIG_CONTENT".to_owned(), inline));
            (format!("{OPENCODE_GATEWAY_PROVIDER}/{model}"), Vec::new())
        }
        _ => return Ok(None),
    };
    Ok(Some(ExternalGatewayLaunch {
        model,
        harness_args,
        environment,
    }))
}

fn is_environment_name(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

/// Production `warn` callback for [`resolve_codex_pass_api_key`].
fn warn_codex_api_key_stripped(var: &str) {
    eprintln!(
        "cs tackle: {var} present in dispatch env, stripped for codex worker \
         (opt in via [adapters.codex].pass_api_key = true)"
    );
}

fn mint_codex_work_hook_home(mol_state_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if !cosmon_cli::work_hook::is_current_member(mol_state_dir) {
        return None;
    }
    let home = mol_state_dir.join("codex-work-home");
    match std::env::current_exe()
        .map_err(anyhow::Error::from)
        .and_then(|bin| {
            cosmon_transport::codex::write_work_hook_home(&home, &bin).map_err(Into::into)
        }) {
        Ok(()) => Some(home),
        Err(error) => {
            tracing::warn!(target: "cosmon::dispatch", %error,
                "Codex work hook unavailable; member retains pull delivery");
            None
        }
    }
}

/// Codex branch of [`spawn_and_prompt`].
///
/// codex is `OpenAI`'s external CLI — a Node.js wrapper around a native
/// binary. Like aider it is **not** a Direct-API in-process adapter: it
/// runs its own agent loop inside a tmux pane and cosmon supervises the
/// pane, not the loop (see the 2026-05-19 codex-adapter chronicle,
/// *"codex — la soupape, pas le réacteur"*). The pane's cwd (set by
/// `tmux new-session -c <worktree>`) is the working directory, so no
/// `--cd` flag is needed.
///
/// # Interactive by default (task-20260711-246d)
///
/// The default mode is now `codex::CodexMode::Interactive` — the
/// steerable TUI, **parity with the claude adapter**: the pane stays open
/// after the task, the worker is driveable by `cs whisper`, and the prompt
/// is injected into the composer *after* readiness (mirroring
/// [`spawn_claude_and_prompt`]'s paste-then-Enter dance), which also
/// submits it. `[adapters.codex].mode = "exec"` selects the legacy
/// non-interactive `codex exec '<prompt>'` batch mode, where the prompt is
/// baked into the command and no injection happens.
///
/// # Readiness
///
/// Liveness is asserted through the **same** substrate-agnostic
/// `LiveProbe` contract every adapter uses — here
/// [`cosmon_transport::readiness::CodexProbe`], which demands *evidence*
/// codex actually printed its banner (the interactive TUI banner and the
/// `exec` preamble both name codex) before declaring the worker live. This
/// is the surface-lie guard applied to codex: an `[exited]` carcass pane
/// (binary missing on PATH, crash on launch) is caught here instead of the
/// prompt firing into a dead pane.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn spawn_codex_and_prompt(
    backend: &TmuxBackend,
    selected_backend: &dyn TransportBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    state_dir: &std::path::Path,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    // Pre-rendered `-c key=value` token pairs for the harness settings this
    // dispatch resolved (ADR-177 / #65). Structural: emitted in both launch
    // modes and outside the `extra_args` replacement set, so an operator who
    // overrides the interactive flags does not thereby lose the effort their
    // formula step pinned. Empty leaves the command byte-identical.
    harness_args: &[String],
    terminal: &mut Option<cosmon_core::terminal::TerminalIdentity>,
    terminal_expected_process: &mut Option<cosmon_core::process::MoleculeProcess>,
    attempted: &mut bool,
    posture_words: &mut Option<Vec<String>>,
) -> anyhow::Result<Option<cosmon_core::dialogue::DialogueScan>> {
    use cosmon_transport::codex;
    use cosmon_transport::readiness::LiveProbe as _;

    // Resolve the launch mode and interactive flags from `[adapters.codex]`.
    // Absent config → the interactive default (steerable, whisperable).
    let mode = adapter_entry.and_then(|e| e.mode.as_deref()).map_or(
        codex::CodexMode::Interactive,
        codex::CodexMode::from_config_str,
    );
    let extra_args = adapter_entry
        .map(|e| e.extra_args.clone())
        .unwrap_or_default();
    let update_policy = adapter_entry.and_then(|e| e.update).unwrap_or_default();
    let prelaunch_update = if update_policy == cosmon_core::config::CodexUpdatePolicy::Auto {
        super::codex_update::operator_cosmon_home().map_or_else(
            |error| super::codex_update::UpdateOutcome::Failed(error.to_string()),
            |home| {
                super::codex_update::update_before_launch(
                    &home,
                    &super::codex_update::InstalledCodex,
                )
            },
        )
    } else {
        super::codex_update::UpdateOutcome::Unchanged
    };
    if let Err(error) =
        super::codex_update::record_outcome(state_dir, mol_state_dir, &mol.id, &prelaunch_update)
    {
        tracing::warn!(target: "cosmon::dispatch", %error, "codex update result could not be recorded");
    }

    // Resolve the operator git identity to pin on the codex worker
    // (delib-20260717-194b, F3). codex runs its own git process out of cosmon's
    // reach, and env beats per-worktree `git config` (F2), so we thread the
    // operator identity through as `GIT_AUTHOR_*` / `GIT_COMMITTER_*`. The
    // worktree shares the repo config, so resolving from it yields the same
    // effective identity `git commit` would use. `None` on a bare checkout with
    // no configured identity — the command then stays byte-identical.
    let git_identity = match (
        git_config_value(worktree_path, "user.name"),
        git_config_value(worktree_path, "user.email"),
    ) {
        (Some(name), Some(email)) => Some(codex::GitIdentity { name, email }),
        _ => None,
    };

    // codex is resolved by bare name; the tmux pane's shell resolves it on
    // PATH at exec time, the same contract `preflight::adapter_binary`
    // already checks ("codex" present on PATH). An absent binary surfaces
    // here as an `[exited]` pane and is caught by the readiness probe below.
    // Blocage 2 (task-20260723-91db): a codex worker's cwd is its worktree, but
    // the fleet lock / molecule state / events.jsonl it must write on
    // `cs evolve` / `cs complete` live in the MAIN repo's out-of-worktree
    // `.cosmon/state/` (walk-up redirects a worktree's state host to the main
    // checkout). Codex's `workspace-write` sandbox makes only cwd + /tmp +
    // $TMPDIR writable, so that write is denied (`Operation not permitted`) and
    // the worker can never persist its audit or self-complete — the molecule
    // wedges `running` with a dead pane. Declare the main-repo `.cosmon/` dir
    // (which contains `state/`) writable via codex's first-class `--add-dir`
    // flag. `walk_up_find_cosmon_dir_from` resolves that dir from the worktree,
    // following the `.git` worktree pointer back to the main checkout — exactly
    // the same redirect `cs evolve` uses to find the state store, so the two
    // agree by construction. `None` (no `.cosmon/` ancestor — e.g. a bare CI
    // checkout) leaves `writable_roots` empty and the command byte-identical.
    let writable_roots = cosmon_filestore::walk_up_find_cosmon_dir_from(worktree_path)
        .into_iter()
        .collect::<Vec<_>>();

    // A gateway row becomes Codex's native provider overrides. Generated
    // defaults precede the operator's opaque `--harness` pairs, so an explicit
    // per-dispatch choice remains the last (winning) occurrence.
    let gateway = external_gateway_launch_from("codex", adapter_entry, preferred_model, |name| {
        std::env::var(name).ok()
    })?;
    let effective_model = gateway.as_ref().map_or_else(
        || preferred_model.map(str::to_owned),
        |value| Some(value.model.clone()),
    );
    let mut gateway_harness_args = gateway
        .as_ref()
        .map_or_else(Vec::new, |value| value.harness_args.clone());
    gateway_harness_args.extend_from_slice(harness_args);
    let launch_harness_args =
        codex_update_launch_args(&gateway_harness_args, update_policy, &prelaunch_update);
    let config = codex::CodexSessionConfig {
        socket: backend.socket().to_owned(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        binary: std::path::PathBuf::from("codex"),
        prompt: Some(prompt.to_owned()),
        mode,
        model: effective_model,
        extra_args,
        telemetry: None,
        pre_existing_worker: None,
        environment: gateway.map_or_else(Vec::new, |value| value.environment),
        git_identity,
        writable_roots,
        harness_args: launch_harness_args,
        pass_api_key: resolve_codex_pass_api_key(adapter_entry, warn_codex_api_key_stripped),
        work_hook_home: mint_codex_work_hook_home(mol_state_dir),
        mol_dir: Some(mol_state_dir.to_path_buf()),
        parent_mol_id: Some(mol.id.as_str().to_owned()),
    };

    *posture_words = Some(codex::posture_words(&config));

    // Once the transport effect is attempted, a lost response cannot establish
    // that creation did not happen. Preserve the ex-ante binding on any error.
    *attempted = true;
    let supervised = adapter_entry
        .and_then(|entry| entry.worker_exit_receipts)
        .unwrap_or(false);
    #[cfg(unix)]
    if supervised {
        let spawned = super::worker_supervise::spawn_codex(
            &config,
            selected_backend,
            state_dir,
            mol,
            wid,
            mol_state_dir,
        )?;
        *terminal = spawned.terminal;
        *terminal_expected_process = Some(spawned.expected_process);
    } else {
        *terminal = codex::spawn_codex_session_on(&config, selected_backend)?;
    }
    #[cfg(not(unix))]
    {
        let _ = terminal_expected_process;
        *terminal = codex::spawn_codex_session_on(&config, selected_backend)?;
    }

    // Postcondition: demand evidence codex actually came up, via the same
    // `LiveProbe` contract the claude/aider paths use. `CodexProbe::observe`
    // returns `Live` only on codex's own banner / preamble — never from the
    // mere existence of the tmux session — so an `[exited]` carcass pane is
    // caught here. A single one-shot inline observation loop, no background
    // watcher (godel's Q6).
    let probe = cosmon_transport::readiness::CodexProbe;
    match probe.await_live(
        selected_backend,
        wid,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(200),
    ) {
        Ok(cosmon_transport::readiness::Liveness::Live) => {}
        Ok(other) => {
            if mode == codex::CodexMode::Interactive {
                let _ = selected_backend.terminate(wid);
            }
            return Err(anyhow::anyhow!(
                "cs tackle: codex session {session_name} never produced live \
                 output within 30s (last verdict={other}). Treating as a failed \
                 setup; inspect with \
                 `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ));
        }
        Err(e) => {
            if mode == codex::CodexMode::Interactive {
                let _ = selected_backend.terminate(wid);
            }
            return Err(anyhow::anyhow!(
                "cs tackle: codex readiness wait failed for {session_name}: {e}. \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ));
        }
    }

    // Interactive mode: inject the prompt into the TUI composer, exactly as
    // the claude branch does. `codex exec` already baked the prompt into the
    // command line, so nothing is injected there.
    //
    // Then hold the injection to its delivery postcondition (issue #40). A
    // written briefing is not a submitted one: measured on codex 0.154.0, a
    // submit sent while codex still reads `model: loading` — which is after
    // the banner the readiness probe accepts — is dropped and the paste stays
    // as `[Pasted Content N chars]`. Observe the composer, re-issue the
    // submit while it holds the briefing, record the outcome, and fail the
    // spawn rather than report a worker that will never start.
    if mode == codex::CodexMode::Interactive {
        let updater = super::codex_update::InstalledCodex;
        let before = (update_policy == cosmon_core::config::CodexUpdatePolicy::Auto)
            .then(|| super::codex_update::CodexUpdater::version(&updater).ok())
            .flatten();
        let provenance = cosmon_cli::injection_provenance::codex_update(&mol.id, mol_state_dir);
        return codex_launch_before_briefing(
            backend,
            wid,
            update_policy,
            &provenance,
            || {
                anyhow::ensure!(
                    !supervised,
                    "automatic relaunch of a supervised incarnation is forbidden"
                );
                backend.terminate(wid)?;
                *terminal = codex::spawn_codex_session_witnessed(&config)?;
                let probe = cosmon_transport::readiness::CodexProbe;
                match probe.await_live(
                    backend,
                    wid,
                    std::time::Duration::from_secs(30),
                    std::time::Duration::from_millis(200),
                )? {
                    cosmon_transport::readiness::Liveness::Live => {}
                    other => {
                        return Err(anyhow::anyhow!(
                            "codex restart did not become live: {other}"
                        ))
                    }
                }
                if let (Some(from), Ok(to)) = (
                    before.as_ref(),
                    super::codex_update::CodexUpdater::version(&updater),
                ) {
                    let outcome = if from == &to {
                        super::codex_update::UpdateOutcome::Failed(
                            "restart notice appeared without a version change".to_owned(),
                        )
                    } else {
                        super::codex_update::UpdateOutcome::Updated {
                            from: from.clone(),
                            to,
                        }
                    };
                    super::codex_update::record_outcome(
                        state_dir,
                        mol_state_dir,
                        &mol.id,
                        &outcome,
                    )?;
                }
                Ok(())
            },
            || {
                deliver_codex_tackle_briefing(
                    backend,
                    wid,
                    prompt,
                    mol,
                    mol_state_dir,
                    session_name,
                )
            },
        );
    }

    Ok(None)
}

/// Add the per-launch check override only for `skip` or a verified pre-launch
/// version change. An ordinary `auto` launch still checks for updates.
fn codex_update_launch_args(
    harness_args: &[String],
    policy: cosmon_core::config::CodexUpdatePolicy,
    outcome: &super::codex_update::UpdateOutcome,
) -> Vec<String> {
    let mut args = harness_args.to_vec();
    if policy == cosmon_core::config::CodexUpdatePolicy::Skip
        || matches!(outcome, super::codex_update::UpdateOutcome::Updated { .. })
    {
        args.extend([
            "-c".to_owned(),
            "check_for_update_on_startup=false".to_owned(),
        ]);
    }
    args
}

/// How long `cs tackle` observes a codex worker's composer for a submitted
/// briefing before failing the spawn (issue #40).
///
/// Longer than the claude in-band window ([`BRIEFING_SUBMIT_INBAND_CAP`])
/// because the consequence differs: past this, a codex spawn is torn down, not
/// handed to a backstop. Measured on codex 0.154.0, a submit dropped during
/// startup was accepted when re-sent 3 s after the banner; the tmux seam's own
/// retry loop has usually cleared it before this window opens. The receipt
/// needs two clear readings one poll apart, so a delivered briefing costs
/// about two seconds here.
const CODEX_BRIEFING_DELIVERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// Persist and page a launch menu after the molecule is registered as running.
/// The worker pane remains available so the operator can resolve the menu.
fn record_codex_launch_dialogue(
    store: &dyn StateStore,
    state_dir: &std::path::Path,
    mol_id: &MoleculeId,
    wid: &WorkerId,
    dialogue: &cosmon_core::dialogue::DialogueScan,
) {
    use cosmon_core::event_v2::EventV2;
    use cosmon_core::tag::Tag;

    if let (Ok(tag), Ok(mut mol)) = (Tag::new("dialogue-blocked"), store.load_molecule(mol_id)) {
        if mol.tags.insert(tag) {
            mol.updated_at = Utc::now();
            let _ = store.save_molecule(mol_id, &mol);
        }
    }
    let _ = cosmon_state::event_log::emit_one(
        state_dir.join("events.jsonl"),
        EventV2::BlockingDialogueDetected {
            molecule_id: mol_id.clone(),
            worker_id: Some(wid.clone()),
            class: dialogue.class.as_str().to_owned(),
            action: "alerted".to_owned(),
            blocked_seconds: Some(0),
        },
        None,
    );
    super::patrol::spawn_notify_for_dialogue(
        mol_id,
        Some(wid),
        dialogue.class,
        super::patrol::DialogueAction::Alerted,
        Some(0),
        dialogue.evidence.as_deref(),
    );
    eprintln!(
        "cs tackle: codex launch is blocked by a {} dialogue ({}); no briefing was sent. \
         Resolve the menu in the live pane, then retackle with --force to \
         deliver the briefing.",
        dialogue.class.as_str(),
        dialogue.evidence.as_deref().unwrap_or("no evidence line")
    );
}

/// Inspect the live codex pane at the tackle briefing boundary.
fn codex_launch_dialogue(
    backend: &dyn TransportBackend,
    wid: &cosmon_core::id::WorkerId,
) -> anyhow::Result<Option<cosmon_core::dialogue::DialogueScan>> {
    use cosmon_core::dialogue::{
        classify_codex_dialog, classify_pane, CodexDialogKind, DialogueClass,
    };

    let pane = backend.capture_output(wid, 40)?;
    let kind = classify_codex_dialog(&pane);
    let scan = classify_pane(&pane);
    // A completed update can leave an informational restart notice in the
    // scrollback after the normal prompt appears. Keep observing that notice
    // elsewhere, but do not block briefing on it alone. A real blocking menu
    // in the same capture still wins.
    Ok(match kind {
        Some(CodexDialogKind::RestartRequired) if scan.class == DialogueClass::None => None,
        Some(_) => Some(scan),
        None => None,
    })
}

/// Send keys only when the live pane contains the recognised two-choice
/// update widget. The same seam serves launch and patrol observations.
pub(crate) fn select_codex_update_menu(
    backend: &dyn TransportBackend,
    wid: &WorkerId,
    pane: &str,
    policy: cosmon_core::config::CodexUpdatePolicy,
    provenance: &cosmon_core::injection::InjectionProvenance,
) -> anyhow::Result<bool> {
    use cosmon_core::dialogue::{codex_update_menu_move, CodexMenuMove};
    let select_update = match policy {
        cosmon_core::config::CodexUpdatePolicy::Auto => true,
        cosmon_core::config::CodexUpdatePolicy::Skip => false,
        cosmon_core::config::CodexUpdatePolicy::Operator => return Ok(false),
    };
    let Some(movement) = codex_update_menu_move(pane, select_update) else {
        return Ok(false);
    };
    // Re-capture immediately before acting; a disappeared menu must never
    // turn this Enter into a normal worker submission.
    if backend.capture_output(wid, 40)? != pane {
        return Ok(false);
    }
    match movement {
        CodexMenuMove::Down => backend.send_menu_direction(wid, true, provenance)?,
        CodexMenuMove::Up => backend.send_menu_direction(wid, false, provenance)?,
        CodexMenuMove::Stay => {}
    }
    backend.send_input_observed(wid, "", provenance)?;
    Ok(true)
}

/// Deliver only when the launch pane has no recognised codex menu.
/// A detected menu remains open for the operator and is reported by the caller.
fn codex_launch_before_briefing<F, R>(
    backend: &dyn TransportBackend,
    wid: &WorkerId,
    policy: cosmon_core::config::CodexUpdatePolicy,
    provenance: &cosmon_core::injection::InjectionProvenance,
    restart: R,
    deliver: F,
) -> anyhow::Result<Option<cosmon_core::dialogue::DialogueScan>>
where
    F: FnOnce() -> anyhow::Result<()>,
    R: FnOnce() -> anyhow::Result<()>,
{
    if policy == cosmon_core::config::CodexUpdatePolicy::Auto
        && cosmon_core::dialogue::classify_codex_dialog(&backend.capture_output(wid, 40)?)
            == Some(cosmon_core::dialogue::CodexDialogKind::RestartRequired)
    {
        restart()?;
        deliver()?;
        return Ok(None);
    }
    let dialogue = codex_launch_dialogue(backend, wid)?;
    if let Some(ref scan) = dialogue {
        let pane = backend.capture_output(wid, 40)?;
        if cosmon_core::dialogue::classify_codex_dialog(&pane)
            == Some(cosmon_core::dialogue::CodexDialogKind::UpdateAvailable)
            && select_codex_update_menu(backend, wid, &pane, policy, provenance)?
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            loop {
                let pane = backend.capture_output(wid, 40)?;
                let kind = cosmon_core::dialogue::classify_codex_dialog(&pane);
                if policy == cosmon_core::config::CodexUpdatePolicy::Auto
                    && kind == Some(cosmon_core::dialogue::CodexDialogKind::RestartRequired)
                {
                    restart()?;
                    deliver()?;
                    return Ok(None);
                }
                if policy == cosmon_core::config::CodexUpdatePolicy::Skip
                    && cosmon_core::dialogue::classify_pane(&pane).class
                        == cosmon_core::dialogue::DialogueClass::None
                {
                    deliver()?;
                    return Ok(None);
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(Some(scan.clone()));
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }
    if dialogue.is_some() {
        return Ok(dialogue);
    }
    deliver()?;
    Ok(None)
}

/// Deliver the interactive briefing and retain the existing receipt check.
fn deliver_codex_tackle_briefing(
    backend: &TmuxBackend,
    wid: &WorkerId,
    prompt: &str,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    session_name: &str,
) -> anyhow::Result<()> {
    use cosmon_cli::briefing_delivery::{deliver_briefing, require_delivered};

    let writer = cosmon_cli::injection_provenance::tackle_briefing(&mol.id, mol_state_dir);
    let submit = cosmon_cli::injection_provenance::tackle_briefing_submit(&mol.id, mol_state_dir);
    let started = std::time::Instant::now();
    let report = deliver_briefing(
        backend,
        wid,
        prompt,
        CODEX_BRIEFING_DELIVERY_BUDGET,
        &writer,
        &submit,
        &mut || started.elapsed(),
        &mut || std::thread::sleep(BRIEFING_SUBMIT_POLL),
    )?;
    cosmon_state::events::input_injection::emit_briefing_delivery(
        mol_state_dir,
        Some(&mol.id),
        wid,
        "codex",
        &writer,
        report.outcome,
        report.resubmits,
        u64::try_from(report.elapsed.as_millis()).unwrap_or(u64::MAX),
    );
    if let Err(undelivered) = require_delivered(wid, report) {
        let _ = backend.terminate(wid);
        return Err(anyhow::anyhow!(
            "cs tackle: {undelivered}. Treating as a failed spawn; tearing \
             down session {session_name} (issue #40)."
        ));
    }
    Ok(())
}

/// The session config the opencode arm spawns with.
///
/// Pure so the dispatch arm's carriage of the resolved model is testable
/// without tmux: issue #72 was an arm that recorded `ModelSelected` and then
/// built a config with no model. opencode is resolved by bare name; the tmux
/// pane's shell resolves it on PATH at exec time, the same contract
/// `preflight::adapter_binary` already checks. An absent binary surfaces as
/// an `[exited]` pane and is caught by the readiness probe.
fn opencode_session_config(
    socket: &str,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    environment: Vec<(String, String)>,
    preferred_model: Option<&str>,
) -> cosmon_transport::opencode::OpencodeSessionConfig {
    cosmon_transport::opencode::OpencodeSessionConfig {
        socket: socket.to_owned(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        binary: std::path::PathBuf::from("opencode"),
        prompt: Some(prompt.to_owned()),
        model: preferred_model.map(str::to_owned),
        session_title: None,
        telemetry: None,
        pre_existing_worker: None,
        environment,
    }
}

// The launch inputs travel as one flat argument list, like the opencode sibling.
#[allow(clippy::too_many_arguments)]
fn agy_session_config(
    socket: &str,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    environment: Vec<(String, String)>,
    preferred_model: Option<&str>,
    harness_args: &[String],
    driver: std::path::PathBuf,
) -> cosmon_transport::agy::AgySessionConfig {
    cosmon_transport::agy::AgySessionConfig {
        socket: socket.to_owned(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        binary: std::path::PathBuf::from("agy"),
        driver,
        prompt: Some(prompt.to_owned()),
        model: preferred_model.map(str::to_owned),
        harness_args: harness_args.to_vec(),
        telemetry: None,
        pre_existing_worker: None,
        environment,
    }
}

/// opencode branch of [`spawn_and_prompt`].
///
/// opencode (sst/opencode) is the external-CLI sibling of codex — a
/// coding-agent binary on PATH driven in its non-interactive automation
/// mode, `opencode run '<prompt>'` (the counterpart of `codex exec`). Like
/// codex it runs its own agent loop inside a tmux pane and cosmon supervises
/// the pane, not the loop (ADR-125). The pane's cwd
/// (set by `tmux new-session -c <worktree>`) is the working directory, so no
/// `--cwd` flag is needed.
///
/// This helper is a near-clone of [`spawn_codex_and_prompt`] — the
/// template the opencode arm was scoped to copy.
///
/// # Readiness
///
/// Liveness is asserted through the **same** substrate-agnostic
/// `LiveProbe` contract every adapter uses — here
/// [`cosmon_transport::readiness::OpencodeProbe`], which demands *evidence*
/// opencode actually printed its run preamble before declaring the worker
/// live. This is the surface-lie guard applied to opencode: an
/// `[exited]` carcass pane (binary missing on PATH, crash on launch) is
/// caught here instead of the prompt firing into a dead pane.
// The optional launch witness travels beside the existing adapter arguments.
#[allow(clippy::too_many_arguments)]
fn spawn_opencode_and_prompt(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    mol_state_dir: &std::path::Path,
    prompt: &str,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    terminal: &mut Option<cosmon_core::terminal::TerminalIdentity>,
    worker_environment: &[(String, String)],
) -> anyhow::Result<()> {
    use cosmon_transport::opencode;
    use cosmon_transport::readiness::LiveProbe as _;

    let gateway =
        external_gateway_launch_from("opencode", adapter_entry, preferred_model, |name| {
            std::env::var(name).ok()
        })?;
    let effective_model = gateway.as_ref().map_or_else(
        || preferred_model.map(str::to_owned),
        |value| Some(value.model.clone()),
    );
    let mut environment = gateway.map_or_else(Vec::new, |value| value.environment);
    environment.extend_from_slice(worker_environment);
    let mut config = opencode_session_config(
        backend.socket(),
        session_name,
        worktree_path,
        prompt,
        environment,
        effective_model.as_deref(),
    );

    let binding = opencode::OpencodeSessionBinding {
        worker_id: wid.clone(),
        title: format!("Cosmon {session_name} {:032x}", rand::random::<u128>()),
    };
    cosmon_filestore::atomic_write_durable(
        &mol_state_dir.join(opencode::SESSION_BINDING_FILE),
        &serde_json::to_vec(&binding)?,
    )?;
    config.session_title = Some(binding.title);

    *terminal = opencode::spawn_opencode_session_witnessed(&config)
        .map_err(|e| anyhow::anyhow!("cs tackle: opencode spawn failed: {e}"))?;

    // Postcondition: demand evidence opencode actually came up, via the same
    // `LiveProbe` contract the claude/aider/codex paths use.
    // `OpencodeProbe::observe` returns `Live` only on opencode's own run
    // preamble — never from the mere existence of the tmux session — so an
    // `[exited]` carcass pane is caught here. A single one-shot inline
    // observation loop, no background watcher (godel's Q6).
    let probe = cosmon_transport::readiness::OpencodeProbe;
    match probe.await_live(
        backend,
        wid,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(200),
    ) {
        Ok(cosmon_transport::readiness::Liveness::Live) => Ok(()),
        Ok(other) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: opencode session {session_name} never produced live \
                 output within 30s (last verdict={other}). Treating as a failed \
                 spawn; tearing down. Inspect with \
                 `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
        Err(e) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: opencode readiness wait failed for {session_name}: {e}. \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_agy_and_prompt(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    mol_dir: &std::path::Path,
    prompt: &str,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    harness_args: &[String],
    terminal: &mut Option<cosmon_core::terminal::TerminalIdentity>,
    posture_words: &mut Option<Vec<String>>,
    worker_environment: &[(String, String)],
) -> anyhow::Result<()> {
    use cosmon_transport::agy;
    use cosmon_transport::readiness::LiveProbe as _;

    let gateway = external_gateway_launch_from("agy", adapter_entry, preferred_model, |name| {
        std::env::var(name).ok()
    })?;
    let effective_model = gateway.as_ref().map_or_else(
        || preferred_model.map(str::to_owned),
        |value| Some(value.model.clone()),
    );
    let mut environment = gateway.map_or_else(Vec::new, |value| value.environment);
    environment.extend_from_slice(worker_environment);
    // The pane runs this same `cs` binary's hidden `agy-pane` driver (#240).
    let driver = std::env::current_exe().map_err(|e| {
        anyhow::anyhow!("cs tackle: cannot locate the cs binary for the agy pane driver: {e}")
    })?;
    let config = agy_session_config(
        backend.socket(),
        session_name,
        worktree_path,
        prompt,
        environment,
        effective_model.as_deref(),
        harness_args,
        driver,
    );

    *posture_words = Some(agy::posture_words());
    *terminal = agy::spawn_agy_session_witnessed(&config, mol_dir)
        .map_err(|e| anyhow::anyhow!("cs tackle: agy spawn failed: {e}"))?;

    let probe = cosmon_transport::readiness::AgyProbe;
    match probe.await_live(
        backend,
        wid,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(200),
    ) {
        Ok(cosmon_transport::readiness::Liveness::Live) => Ok(()),
        Ok(other) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: agy session {session_name} never produced live \
                 output within 30s (last verdict={other}). Treating as a failed \
                 spawn; tearing down. Inspect with \
                 `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
        Err(e) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: agy readiness wait failed for {session_name}: {e}. \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
    }
}

/// dsh branch of [`spawn_and_prompt`] (issue #244).
///
/// Checks the installed dsh version before any pane or dsh run, so a refusal
/// reaches the caller of `cs tackle` instead of dying in a pane, and the
/// molecule can be tackled again. The pane runs
/// this `cs` binary's hidden `dsh-pane` driver, which starts one headless dsh
/// run per turn. A model pin must be `<provider>/<model>`, carried as a
/// `--patch` overlay because headless dsh has no `--model` flag;
/// `[adapters.dsh].extra_args`, when set, replaces the default permission
/// arguments. dsh reads its provider credentials from its own launch
/// environment and `.env` files; cosmon passes none, so none reaches the
/// molecule state, the event log or the pane command.
#[allow(clippy::too_many_arguments)]
fn spawn_dsh_and_prompt(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    mol_dir: &std::path::Path,
    prompt: &str,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    terminal: &mut Option<cosmon_core::terminal::TerminalIdentity>,
    posture_words: &mut Option<Vec<String>>,
    worker_environment: &[(String, String)],
) -> anyhow::Result<()> {
    use cosmon_transport::dsh;
    use cosmon_transport::readiness::LiveProbe as _;

    if adapter_entry
        .and_then(|entry| entry.base_url.as_deref())
        .is_some_and(|url| !url.is_empty())
    {
        return Err(anyhow::anyhow!(
            "cs tackle: [adapters.dsh].base_url is not supported: dsh selects its \
             provider route in its own profile, so cosmon has no gateway to translate"
        ));
    }
    let binary = std::path::PathBuf::from("dsh");
    dsh::probe_version(&binary).map_err(|e| anyhow::anyhow!("cs tackle: {e}"))?;
    let model = preferred_model
        .map(dsh::DshModel::parse)
        .transpose()
        .map_err(|e| anyhow::anyhow!("cs tackle: {e}"))?;
    let permission_args = adapter_entry
        .map(|entry| entry.extra_args.clone())
        .filter(|args| !args.is_empty())
        .unwrap_or_else(|| dsh::DEFAULT_PERMISSION_ARGS.map(str::to_owned).to_vec());
    let driver = std::env::current_exe().map_err(|e| {
        anyhow::anyhow!("cs tackle: cannot locate the cs binary for the dsh pane driver: {e}")
    })?;
    let config = dsh::DshSessionConfig {
        socket: backend.socket().to_owned(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        binary,
        driver,
        prompt: Some(prompt.to_owned()),
        model,
        permission_args,
        telemetry: None,
        pre_existing_worker: None,
        environment: worker_environment.to_vec(),
    };

    *posture_words = Some(config.permission_args.clone());
    *terminal = dsh::spawn_dsh_session_witnessed(&config, mol_dir)
        .map_err(|e| anyhow::anyhow!("cs tackle: dsh spawn failed: {e}"))?;

    match cosmon_transport::readiness::DshProbe.await_live(
        backend,
        wid,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(200),
    ) {
        Ok(cosmon_transport::readiness::Liveness::Live) => Ok(()),
        Ok(other) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: dsh session {session_name} never opened a dsh Session \
                 within 30s (last verdict={other}). Treating as a failed spawn; \
                 tearing down. Inspect with \
                 `tmux -L {} capture-pane -pS - -t {session_name}` and the receipt \
                 {}",
                backend.socket(),
                mol_dir
                    .join(cosmon_transport::dsh_pane::RECEIPT_FILE)
                    .display()
            ))
        }
        Err(e) => {
            let _ = backend.terminate(wid);
            Err(anyhow::anyhow!(
                "cs tackle: dsh readiness wait failed for {session_name}: {e}. \
                 Inspect with `tmux -L {} capture-pane -pS - -t {session_name}`",
                backend.socket()
            ))
        }
    }
}

/// Map a molecule's posture to an Aider [`Clearance`].
///
/// The Adapter dispatch path defaults to `Write` (matching the
/// historical `register_tackle_worker` choice). A future ADR will
/// move this into [`MoleculeData`] once kind-driven clearance lands.
fn aider_clearance_for(_mol: &MoleculeData) -> Clearance {
    Clearance::Execute
}

/// Resolve the model identifier passed to `aider --model`, applying the
/// same precedence as the `openai` Direct-API branch
/// (see [`spawn_openai_session`]): **`--model` pin >
/// `.cosmon/config.toml` > env > compile-time default**.
///
/// 0. **Pin.** The chain-resolved `preferred_model` (delib-20260704-b476
///    C1) — a `cs tackle --model` flag or a formula-step `model =` pin —
///    is the top tier so a per-molecule choice wins over the galaxy
///    default (adapter-uniform with the claude carrier). Carried opaquely;
///    an invalid `(aider, model)` pair is aider's to reject at launch.
/// 1. **Config.** `[adapters.aider].default_model` in `.cosmon/config.toml`
///    is authoritative. This is the row that lets an operator point the
///    terminal-REPL aider co-pilot at Mistral (or any model) **without
///    recompiling** — closing the gap chronicled when the hard-coded
///    `kimi-k2.6` silently ignored the config (the C6 TOML loader the old
///    `aider_default_model` comment promised).
/// 2. **Env.** Aider's own native `AIDER_MODEL` env var, kept as the
///    middle tier so a shell-scoped override still works when no config
///    row is present (mirrors `OPENAI_MODEL` in the openai branch).
/// 3. **Compile-time default.** [`aider_default_model`] (`kimi-k2.6`),
///    matching the historical `AiderAdapter::default_for_dispatch` choice.
fn aider_model(adapter_entry: Option<&AdapterEntry>, preferred_model: Option<&str>) -> String {
    preferred_model
        .filter(|s| !s.is_empty())
        .map(std::borrow::ToOwned::to_owned)
        .or_else(|| adapter_entry.and_then(|e| e.default_model.clone()))
        .or_else(|| std::env::var("AIDER_MODEL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| aider_default_model().to_owned())
}

/// Compile-time default model identifier passed to `aider --model` when
/// neither `[adapters.aider].default_model` nor `AIDER_MODEL` is set.
/// Mirrors the `AiderAdapter::default_for_dispatch` choice (`kimi-k2.6`).
fn aider_default_model() -> &'static str {
    "kimi-k2.6"
}

/// `OpenAI` branch of [`spawn_and_prompt`] — the first **Direct-API** path
/// (ADR-100 R2 wave 2). Unlike `claude` / `aider`, no tmux session is
/// created: the in-process agent loop runs to completion inside this call.
///
/// # Adapter-config precedence (ADR-097 / C6, academy GAP #4)
///
/// API key, base URL, and model identifier all follow the same three-tier
/// resolution order: **`.cosmon/config.toml` > env > compile-time defaults**.
///
/// 1. **API key.** If `[adapters.openai].api_key_env = "XAI_API_KEY"` is
///    declared, that single env var is the authoritative source. Otherwise
///    the historical scan applies — first non-empty of `OPENAI_API_KEY`,
///    `XAI_API_KEY`, `MOONSHOT_API_KEY` wins.
/// 2. **Base URL.** `[adapters.openai].base_url` wins; otherwise the
///    `OPENAI_BASE_URL` env var; otherwise the vendor default
///    `https://api.openai.com` (with the `XAI_API_KEY` / `MOONSHOT_API_KEY`
///    fallbacks contributing their hard-coded vendor URLs only in the
///    env-scan path).
/// 3. **Model.** `[adapters.openai].default_model` > `OPENAI_MODEL` env >
///    `gpt-4o-mini`.
///
/// The structural reason the config tier is first: a free-rider build
/// (`openai`-named Adapter routed to xAI/Moonshot/`DeepSeek` via `base_url`)
/// is otherwise vulnerable to the "first vendor key in the shell wins
/// silently" trap — a request meant for `api.x.ai` could leak to
/// `api.openai.com` with a Grok model identifier, producing a 404. The
/// config row makes the binding authoritative.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn spawn_openai_session(
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    state_dir: &std::path::Path,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    resume: bool,
) -> anyhow::Result<InprocessWork> {
    let step_started_at = std::time::SystemTime::now();
    let baseline = if resume {
        WorktreeBaseline::continuing_attempt(worktree_path)
    } else {
        WorktreeBaseline::capture_at_head(worktree_path)
    };
    let (api_key, base_url) = openai_credentials(adapter_entry)
        .ok_or_else(|| anyhow::anyhow!(missing_openai_credentials_message(adapter_entry)))?;
    // `--model` / formula-pin (delib-20260704-b476 C1) is the top tier,
    // above the config `default_model`, so a per-molecule pin wins.
    let model = preferred_model
        .filter(|s| !s.is_empty())
        .map(std::borrow::ToOwned::to_owned)
        .or_else(|| adapter_entry.and_then(|e| e.default_model.clone()))
        .or_else(|| std::env::var("OPENAI_MODEL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "gpt-4o-mini".to_owned());

    // Capture the model id before it is moved into the provider — the
    // synthesis-persistence trailer names the model that produced the output.
    let model_label = model.clone();
    let (loop_budget, resolved_budget) = resolve_inprocess_budget(adapter_entry, &model)?;
    let provider = if let Some(url) = base_url {
        cosmon_provider::OpenAIProvider::with_base_url(api_key, model, url)
    } else {
        cosmon_provider::OpenAIProvider::new(api_key, model)
    }
    .with_request_budget(
        resolved_budget.max_input_tokens,
        resolved_budget.max_output_tokens,
    );
    let timeout_secs = resolve_local_timeout_secs(adapter_entry.and_then(|e| e.timeout_secs), None);
    let provider = provider.with_timeout(std::time::Duration::from_secs(timeout_secs));
    // One loop owner per molecule; a requested continuation is decided from
    // the durable evidence before anything is emitted or sent.
    let (_loop_owner, resume_state, timeout_secs) =
        prepare_inprocess_attempt(resume, mol, mol_state_dir, state_dir, timeout_secs)?;

    // Emit WorkerSpawnAttempted before the loop so the cat-test sees the
    // intent even if the HTTP call never lands.
    let invocation_uuid = format!(
        "openai-{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let provider = provider.with_usage_sink(Some(inprocess_usage_sink(
        mol,
        wid,
        state_dir,
        &invocation_uuid,
    )));
    let turn_journal = inprocess_turn_journal(
        mol,
        wid,
        state_dir,
        mol_state_dir,
        &invocation_uuid,
        "openai",
        &model_label,
        worktree_path,
    );
    let telemetry = cosmon_provider::openai::telemetry_for(
        mol.id.clone(),
        wid.clone(),
        mol_state_dir.to_owned(),
        invocation_uuid,
    );
    let cfg = cosmon_transport::spawn::SpawnConfig {
        socket: "openai-inprocess".into(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        clearance: cosmon_core::clearance::Clearance::Execute,
        prompt: Some(prompt.to_owned()),
        telemetry: Some(telemetry.clone()),
        pre_existing_worker: None,
    };
    provider
        .spawn(&cfg)
        .map_err(|e| anyhow::anyhow!("cs tackle: openai spawn-event emission failed: {e}"))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("cs tackle: tokio runtime build failed: {e}"))?;
    // The in-process shell tool does not inherit this process environment
    // wholesale; it copies a reviewed allowlist (`shell_environment`), which
    // includes `COSMON_MOL_DIR`. Set it here so the worker's `cs` reaches its
    // own molecule, as tmux workers do through their spawn argv.
    std::env::set_var("COSMON_MOL_DIR", mol_state_dir);
    let turn_input = cosmon_cli::work_turn_input::WorkTurnInput::discover(mol_state_dir)
        .map_err(|e| anyhow::anyhow!("cs tackle: work turn input failed: {e}"))?;
    let mut progress =
        cosmon_agent_harness::spine::LoopProgress::default().with_journal(turn_journal);
    if let Some(state) = resume_state {
        progress = progress.with_resume(state);
    }
    let outcome = if let Some(source) = turn_input.as_ref() {
        run_local_future_with_timeout(
            &rt,
            std::time::Duration::from_secs(timeout_secs),
            cosmon_agent_harness::spine::run_loop_counted_with_turn_input_and_progress_budgeted(
                &provider.clone().with_telemetry(Some(telemetry.clone())),
                prompt,
                worktree_path,
                Some(&telemetry),
                source,
                &mut progress,
                loop_budget,
            ),
        )
        .map_err(|_| format!("wall-clock deadline ({timeout_secs}s) elapsed"))
        .and_then(|result| result.map_err(|e| e.to_string()))
    } else {
        run_local_future_with_timeout(
            &rt,
            std::time::Duration::from_secs(timeout_secs),
            cosmon_provider::openai::run_agent_loop_counted_with_progress_budgeted(
                &provider,
                prompt,
                worktree_path,
                Some(&telemetry),
                &mut progress,
                loop_budget,
            ),
        )
        .map_err(|_| format!("wall-clock deadline ({timeout_secs}s) elapsed"))
        .and_then(|result| result.map_err(|e| e.to_string()))
    }
    .map_err(|message| InprocessLoopFailure {
        message: format!("cs tackle: openai agent loop failed: {message}"),
        progress,
    })?;

    // Persist the model's synthesis to the molecule state directory as durable
    // proof-of-work (parity with the local path). Best-effort: a write failure
    // must not undo a loop that did land real tool work.
    persist_inprocess_synthesis(mol_state_dir, "openai", &model_label, &outcome.synthesis);

    tracing::info!(
        target: "cosmon::tackle::openai",
        molecule = %mol.id.as_str(),
        session = session_name,
        bytes = outcome.synthesis.len(),
        tools_dispatched = outcome.tools_dispatched,
        "openai in-process agent loop completed"
    );
    Ok(InprocessWork {
        synthesis: outcome.synthesis,
        normal_termination: matches!(
            outcome.terminal_disposition,
            cosmon_agent_harness::TerminalDisposition::Normal
        ),
        worktree_changed: local_worker_produced_real_work(worktree_path, &baseline),
        step_started_at,
        expected_step: mol.current_step,
    })
}

/// Persist an in-process Direct-API loop's synthesis to
/// `MOLECULE_DIR/synthesis.md` as durable proof-of-work.
///
/// The tmux adapters leave their trail in the worktree and session log; the
/// detached `local` floor writes its own `synthesis.md`. The openai / anthropic
/// Direct-API loops used to discard the synthesis entirely — leaving a
/// completed molecule with no on-disk evidence of what the model produced. This
/// closes that gap: whenever the loop returns, its output lands on disk under
/// the molecule directory (never the worktree, which `cs done` destroys).
///
/// Best-effort by contract: a write failure is logged and swallowed so it can
/// never mask or undo a loop that already performed real tool work.
fn persist_inprocess_synthesis(
    mol_state_dir: &std::path::Path,
    adapter: &str,
    model: &str,
    synthesis: &str,
) {
    let path = mol_state_dir.join("synthesis.md");
    let body = format!(
        "# {adapter} synthesis\n\n**Model**: `{model}` (ADR-100 Direct-API in-process loop)\n\n---\n\n{synthesis}\n",
    );
    if let Err(e) = std::fs::write(&path, body) {
        tracing::warn!(
            target: "cosmon::tackle::inprocess",
            error = %e,
            path = %path.display(),
            "failed to write synthesis.md"
        );
    }
}

/// Preserve the observed portion of a failed loop in the molecule directory.
fn persist_inprocess_partial(mol_state_dir: &Path, adapter: &str, failure: &InprocessLoopFailure) {
    use std::fmt::Write as _;

    use cosmon_agent_harness::message_log::TranscriptRole;

    let mut body = format!(
        "# {adapter} partial synthesis\n\nAgent loop failed after {} executed tool(s).\n\n{}\n\n## Partial transcript\n",
        failure.progress.tools_executed, failure.message
    );
    for entry in &failure.progress.transcript {
        let role = match entry.role {
            TranscriptRole::Assistant => "assistant",
            TranscriptRole::Tool => "tool",
            _ => continue,
        };
        let _ = write!(body, "\n### {role}\n\n{}\n", entry.content);
    }
    if let Err(error) = fs::write(mol_state_dir.join("synthesis.md"), body) {
        tracing::warn!(%error, "failed to persist partial in-process synthesis");
    }
}

/// Default Ollama OpenAI-compat host root. The harness loop appends
/// `/v1/chat/completions` (see `OpenAIProvider::one_turn`), so the
/// host root is the bare `http://localhost:11434` — *not* the `…/v1`
/// form. Override via `[adapters.local].base_url`,
/// `COSMON_LOCAL_BASE_URL`, `OLLAMA_HOST`, or `OPENAI_BASE_URL`.
const DEFAULT_LOCAL_BASE_URL: &str = "http://localhost:11434";

/// Default local model served by Ollama. Chosen because it returns
/// *structured* `tool_calls` (not text) on the `/v1/chat/completions`
/// envelope — measured against the live Ollama install. By contrast
/// `qwen2.5-coder:7b` emitted the tool call as plain `content` and is
/// therefore NOT a safe default. Override via
/// `[adapters.local].default_model` or `COSMON_LOCAL_MODEL`.
const DEFAULT_LOCAL_MODEL: &str = "qwen3:8b";

/// Resolve the `local` / `ollama` floor's base URL: config `base_url` →
/// `COSMON_LOCAL_BASE_URL` → `OLLAMA_HOST` (Ollama's native var, normalized
/// to a full URL) → `OPENAI_BASE_URL` → compile-time Ollama default.
///
/// Extracted from [`run_local_agent_loop`] (task-20260719-f45b) so the
/// **dispatch-side preflight and the worker resolve the same endpoint**.
/// A preflight that probed a different URL than the worker later dialled
/// would be worse than no preflight at all: it would certify a host the
/// work never touches.
fn resolve_local_base_url(adapter_entry: Option<&AdapterEntry>) -> String {
    let raw = adapter_entry
        .and_then(|e| e.base_url.clone())
        .or_else(|| {
            std::env::var("COSMON_LOCAL_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            // `OLLAMA_HOST` is the native env var an Ollama user already sets
            // to point at a non-default daemon (`127.0.0.1:11434`,
            // `http://gpu-box:11434`, a bare host, …). Honoring it before the
            // generic `OPENAI_BASE_URL` means the local floor dials the daemon
            // the user actually configured instead of silently reverting to
            // `localhost:11434` (issue #5, item 6). Normalized to a full base
            // URL (scheme + port) because Ollama accepts scheme-less / port-less
            // forms the reqwest client cannot.
            std::env::var("OLLAMA_HOST")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|h| normalize_ollama_host(&h))
        })
        .or_else(|| {
            std::env::var("OPENAI_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_LOCAL_BASE_URL.to_owned());
    normalize_local_base_url(&raw)
}

/// Normalize the local adapter's host root once, before either the preflight
/// or the detached worker consumes it.
///
/// OpenAI-compatible server documentation commonly presents `…/v1`, while
/// both local paths append their own versioned route. Keeping the normalized
/// root at this shared seam prevents the preflight and worker from diverging.
fn normalize_local_base_url(raw: &str) -> String {
    raw.trim_end_matches('/')
        .strip_suffix("/v1")
        .unwrap_or(raw.trim_end_matches('/'))
        .to_owned()
}

/// Normalize an `OLLAMA_HOST` value into a full base URL the HTTP client can
/// dial.
///
/// Ollama accepts several scheme-less / port-less spellings — `127.0.0.1`,
/// `127.0.0.1:11434`, `gpu-box:11434`, `http://gpu-box`, `https://host/` — and
/// its own client fills in `http` and port `11434` when they are absent. The
/// reqwest client cannot, so a bare `OLLAMA_HOST=gpu-box` would otherwise be
/// dialed on port 80. This mirrors Ollama's defaults:
///
/// - no `://` scheme → prepend `http://`;
/// - no explicit port on the authority → append `:11434`;
/// - trailing slashes trimmed.
fn normalize_ollama_host(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => ("http", trimmed),
    };
    // `rest` is `authority[/path]`; only the authority (up to the first `/`)
    // carries the host:port we must complete.
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    // A `:` in the authority means a port is already present. Guard against an
    // IPv6 literal (`[::1]`) whose brackets contain colons but no port.
    let has_port = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .rsplit_once(']')
            .is_some_and(|(_, tail)| tail.starts_with(':'))
    } else {
        authority.contains(':')
    };
    let authority = if has_port || authority.is_empty() {
        authority.to_owned()
    } else {
        format!("{authority}:11434")
    };
    match path {
        Some(path) => format!("{scheme}://{authority}/{path}"),
        None => format!("{scheme}://{authority}"),
    }
}

/// Resolve the *effective* model the `local` / `ollama` floor will run:
/// chain-resolved `--model` pin → config `default_model` →
/// `COSMON_LOCAL_MODEL` → [`DEFAULT_LOCAL_MODEL`].
///
/// Note the return type is `String`, not `Option<String>`: by the time
/// the floor spawns, *some* concrete model is always chosen. This is why
/// "no model was selected" (`preferred_model == None`) is **not** the
/// fault condition it looks like — the floor is documented to mean "let
/// the adapter pick its own default", and it does. The real fault is a
/// model the backend cannot serve, which is what
/// [`preflight_local_adapter_model`] checks.
///
/// Extracted from [`run_local_agent_loop`] (task-20260719-f45b) so the
/// preflight and the worker cannot drift apart.
fn resolve_local_model(
    preferred_model: Option<&str>,
    adapter_entry: Option<&AdapterEntry>,
) -> String {
    resolve_local_model_with_origin(preferred_model, adapter_entry).0
}

/// Where the effective local model came from (COSMON #23).
///
/// Exists because the model alone is not actionable: a user who reads
/// `qwen3:8b` still cannot tell whether their config row was ignored or
/// never consulted. Naming the origin turns the notice from a fact into
/// a repair instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalModelOrigin {
    /// A chain-resolved pin reached the floor — `--model`, a formula-step
    /// `model =` pin, `$COSMON_DEFAULT_MODEL`, or an
    /// `[adapters.<name>].default_model` row read by the generic model
    /// chain. The chain's own `ModelSelectionSource` (carried on the
    /// `ModelSelected` event) records which of those it was; the notice
    /// only needs to say "something pinned this, it is not the default".
    Pin,
    /// The `[adapters.local].default_model` row, read directly by this
    /// resolver (the path taken when the generic chain did not surface
    /// the row — e.g. under the `ollama` adapter alias).
    ConfigRow,
    /// The `COSMON_LOCAL_MODEL` environment variable.
    EnvVar,
    /// Nothing selected a model: the compile-time
    /// [`DEFAULT_LOCAL_MODEL`].
    BuiltinDefault,
}

impl LocalModelOrigin {
    /// Human label naming the *mechanism*, so the user can find it again.
    fn label(self) -> &'static str {
        match self {
            Self::Pin => "--model / formula pin / config default_model",
            Self::ConfigRow => "[adapters.local].default_model",
            Self::EnvVar => "COSMON_LOCAL_MODEL",
            Self::BuiltinDefault => "built-in default",
        }
    }
}

/// [`resolve_local_model`], plus the origin of the answer.
fn resolve_local_model_with_origin(
    preferred_model: Option<&str>,
    adapter_entry: Option<&AdapterEntry>,
) -> (String, LocalModelOrigin) {
    if let Some(pin) = preferred_model.filter(|s| !s.is_empty()) {
        return (pin.to_owned(), LocalModelOrigin::Pin);
    }
    if let Some(row) = adapter_entry.and_then(|e| e.default_model.clone()) {
        return (row, LocalModelOrigin::ConfigRow);
    }
    if let Ok(env) = std::env::var("COSMON_LOCAL_MODEL") {
        if !env.is_empty() {
            return (env, LocalModelOrigin::EnvVar);
        }
    }
    (
        DEFAULT_LOCAL_MODEL.to_owned(),
        LocalModelOrigin::BuiltinDefault,
    )
}

/// The line every local dispatch prints on **stderr** naming the model it
/// resolved and the three ways to change it (COSMON #23).
///
/// Why this exists: an external tester ran the local floor repeatedly,
/// always got `qwen3:8b`, and concluded cosmon could not run any other
/// local model — the mechanisms existed but were reachable only from the
/// source. Discoverability is not a documentation problem when the tool
/// is already speaking: the dispatch itself is the cheapest place to say
/// what it chose and how to choose differently.
///
/// **stderr, not stdout**, on purpose: `cs tackle --dry-run` prints the
/// bootstrap prompt (or a JSON envelope) on stdout, and a notice mixed
/// into that stream would corrupt every downstream parse.
fn local_model_notice(model: &str, origin: LocalModelOrigin, base_url: &str) -> String {
    format!(
        "local adapter: model {model} (from {}), backend {base_url}\n  \
         change it with `--model <id>`, `[adapters.local].default_model = \"<id>\"` \
         in .cosmon/config.toml, or COSMON_LOCAL_MODEL=<id> \
         (default {DEFAULT_LOCAL_MODEL}; see docs/guides/local-model-selection.md)",
        origin.label()
    )
}

/// Escape hatch for [`preflight_local_adapter_model`]. Set to `1` to
/// dispatch without proving the backend can serve the model.
///
/// Deliberately narrow: it skips the *check*, never weakens it. An
/// operator who sets this is choosing to risk the collapse the preflight
/// exists to prevent.
const SKIP_PREFLIGHT_ENV: &str = "COSMON_SKIP_ADAPTER_PREFLIGHT";

/// Wall-clock budget for the preflight probe. Short: this sits on the
/// dispatch path, and an unreachable backend must surface fast rather
/// than stalling the operator's terminal.
const PREFLIGHT_TIMEOUT_SECS: u64 = 3;

/// Why a dispatch to the `local` / `ollama` floor was refused before any
/// molecule state changed (task-20260719-f45b).
///
/// Typed rather than a bare string so the caller can render a diagnostic
/// that names the *repair* — the two failures need different fixes
/// (start the daemon vs. pull the model), and a molecule refused for the
/// wrong stated reason wastes the operator's next move.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalPreflightError {
    /// The backend did not answer. The work never had a chance to run.
    Unreachable { base_url: String, detail: String },
    /// The server answered but rejected the configured credential. This is
    /// distinct from connectivity: changing the endpoint cannot repair it.
    Unauthorized {
        base_url: String,
        status: reqwest::StatusCode,
    },
    /// The backend answered, but does not serve the resolved model.
    /// `available` is what it *does* serve — empty means a bare daemon
    /// with nothing pulled, which is its own distinct diagnosis.
    ModelNotServed {
        base_url: String,
        model: String,
        available: Vec<String>,
    },
}

impl std::fmt::Display for LocalPreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable { base_url, detail } => {
                let claude = claude_fallback_hint();
                write!(
                    f,
                    "refusing to dispatch: the local adapter's backend at {base_url} \
                     is not reachable ({detail}). If an OpenAI-compatible server is already \
                     running (for example llama-server or vLLM), point the adapter to it \
                     with [adapters.local].base_url / COSMON_LOCAL_BASE_URL and configure \
                     its model and api_key_env as needed; see \
                     docs/guides/local-model-selection.md; ask the user before starting a \
                     server or downloading a model: either action can load another copy of \
                     the weights.{claude} \
                     The molecule is untouched and still tacklable — nothing was spawned \
                     and nothing collapsed."
                )
            }
            Self::Unauthorized { base_url, status } => write!(
                f,
                "refusing to dispatch: the local adapter's backend at {base_url} rejected \
                 its credential (HTTP {status}). Check [adapters.local].api_key_env and \
                 the named environment variable. The molecule is untouched and still \
                 tacklable — nothing was spawned and nothing collapsed."
            ),
            Self::ModelNotServed {
                base_url,
                model,
                available,
            } => {
                let served = if available.is_empty() {
                    "it serves no models at all".to_owned()
                } else {
                    format!("it serves: {}", available.join(", "))
                };
                let repair = if is_ollama_base_url(base_url) {
                    format!(
                        "If you choose to use Ollama, ask the user before starting a server \
                         or downloading a model (`ollama pull {model}`): downloading can load \
                         another copy of the weights"
                    )
                } else if available.is_empty() {
                    "Check the server's configured model inventory".to_owned()
                } else {
                    format!(
                        "Set COSMON_LOCAL_MODEL={} (one of the served ids: {})",
                        available[0],
                        available.join(", ")
                    )
                };
                write!(
                    f,
                    "refusing to dispatch: the local adapter resolved to model \
                     '{model}', but the backend at {base_url} cannot serve it — \
                     {served}. First, if an OpenAI-compatible server is already running \
                     (for example llama-server or vLLM), point the adapter to it with \
                     [adapters.local].base_url / COSMON_LOCAL_BASE_URL and configure its \
                     model and api_key_env as needed; see docs/guides/local-model-selection.md. \
                     {repair} or pin one that exists via --model / \
                     [adapters.local].default_model / COSMON_LOCAL_MODEL. \
                     The molecule is untouched and still \
                     tacklable — nothing was spawned and nothing collapsed."
                )
            }
        }
    }
}

/// Whether the endpoint is recognisably the conventional Ollama deployment.
///
/// The `local` adapter deliberately supports arbitrary OpenAI-compatible
/// servers, so Ollama-specific repairs are reserved for its conventional port
/// or an endpoint whose hostname identifies it.
fn is_ollama_base_url(base_url: &str) -> bool {
    let normalized = base_url.to_ascii_lowercase();
    normalized.contains("ollama")
        || normalized.contains("localhost:11434")
        || normalized.contains("127.0.0.1:11434")
        || normalized.contains("[::1]:11434")
}

/// Optional recovery hint for installations that already have Claude Code.
fn claude_fallback_hint() -> &'static str {
    let available = std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join("claude").is_file()));
    if available {
        " Or dispatch with `--adapter claude`."
    } else {
        ""
    }
}

/// Resolve the configured credential for an OpenAI-compatible local server.
/// Ollama ignores the sentinel; servers that require authentication receive
/// the value declared by their adapter row.
fn local_api_key(adapter_entry: Option<&AdapterEntry>) -> String {
    local_api_key_from(adapter_entry, |name| std::env::var(name).ok())
}

/// Apply the local credential policy to a supplied environment lookup.
/// Keeping the lookup injectable makes the configured binding testable without
/// mutating the process environment shared by parallel tests.
fn local_api_key_from<F>(adapter_entry: Option<&AdapterEntry>, lookup: F) -> String
where
    F: FnOnce(&str) -> Option<String>,
{
    adapter_entry
        .and_then(|entry| entry.api_key_env.as_deref())
        .and_then(lookup)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "ollama".to_owned())
}

/// Ollama's OpenAI-compat `/v1/models` envelope.
///
/// `data` is `Option<Vec<_>>`, not `Vec<_>`: a freshly-installed Ollama
/// with nothing pulled answers `{"object":"list","data":null}`, and a
/// non-optional field makes that *parse error* — which would misreport
/// the exact empty-daemon case this preflight exists to catch as an
/// unreachable backend. Observed live on 2026-07-20.
#[derive(serde::Deserialize)]
struct PreflightModelsResponse {
    #[serde(default)]
    data: Option<Vec<PreflightModelEntry>>,
}

#[derive(serde::Deserialize)]
struct PreflightModelEntry {
    id: String,
}

/// Prove the `local` / `ollama` backend can actually serve `model`
/// before a molecule is committed to it (task-20260719-f45b, ASK 2).
///
/// This is the guard whose absence let two molecules die: cosmon spawned
/// a worker against a reachable-but-empty Ollama, the worker asked for a
/// model that was never pulled, died in ~30 s, and the patrol collapsed
/// the molecule — a *terminal* state, so the work was lost and had to be
/// re-nucleated by hand.
///
/// Fail-closed by design: an unreachable backend refuses just as an
/// unservable model does. Both mean the work cannot run, and refusing a
/// dispatch is strictly recoverable where a collapse is not.
///
/// Probes `/v1/models` (the OpenAI-compat surface) rather than Ollama's
/// native `/api/tags`, because `/v1` is the surface the worker itself
/// dials — proving the endpoint the work will actually use.
fn preflight_local_adapter_model(
    base_url: &str,
    model: &str,
    api_key: &str,
    timeout: std::time::Duration,
) -> Result<(), LocalPreflightError> {
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let client = match reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return Err(LocalPreflightError::Unreachable {
                base_url: base_url.to_owned(),
                detail: format!("http client build failed: {e}"),
            })
        }
    };

    let resp = client.get(&url).bearer_auth(api_key).send().map_err(|e| {
        LocalPreflightError::Unreachable {
            base_url: base_url.to_owned(),
            detail: format!("{e}"),
        }
    })?;

    if matches!(
        resp.status(),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return Err(LocalPreflightError::Unauthorized {
            base_url: base_url.to_owned(),
            status: resp.status(),
        });
    }

    if !resp.status().is_success() {
        return Err(LocalPreflightError::Unreachable {
            base_url: base_url.to_owned(),
            detail: format!("HTTP {}", resp.status()),
        });
    }

    let parsed: PreflightModelsResponse =
        resp.json().map_err(|e| LocalPreflightError::Unreachable {
            base_url: base_url.to_owned(),
            detail: format!("unreadable /v1/models response: {e}"),
        })?;

    let available: Vec<String> = parsed
        .data
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.id)
        .collect();

    if available.iter().any(|m| m == model) {
        return Ok(());
    }

    Err(LocalPreflightError::ModelNotServed {
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        available,
    })
}

/// Default per-request HTTP timeout, in **seconds**, for the `local` /
/// `ollama` floor (task-20260707-7d27, academy banc Mode C, hole #3).
///
/// [`OpenAIProvider`](cosmon_provider::OpenAIProvider) hard-codes 60 s in
/// its constructors — far too short for a single-GPU oracle where a cold
/// 120 B load costs minutes and a warm reasoning-model turn or a queued
/// request routinely exceeds 60 s. The floor overrides that with this
/// 10-minute default: generous enough to absorb a cold big-model load,
/// still finite so a genuinely wedged daemon eventually surfaces SF-1
/// rather than hanging the worker forever. Override with
/// `[adapters.<name>].timeout_secs` or `COSMON_LOCAL_TIMEOUT`.
const DEFAULT_LOCAL_TIMEOUT_SECS: u64 = 600;

/// Build the usage recorder for one in-process worker attempt.
///
/// The history id carries the molecule, worker and the attempt's own
/// invocation id, so a re-tackle starts a new cumulative history instead of
/// extending the previous attempt's.
fn inprocess_usage_sink(
    mol: &MoleculeData,
    wid: &cosmon_core::id::WorkerId,
    state_dir: &Path,
    invocation_uuid: &str,
) -> std::sync::Arc<cosmon_cli::harness_usage::HarnessUsageRecorder> {
    std::sync::Arc::new(cosmon_cli::harness_usage::HarnessUsageRecorder::new(
        state_dir,
        wid.clone(),
        cosmon_cli::harness_usage::attempt_history_id(&mol.id, wid, invocation_uuid),
        None,
    ))
}

/// Take the molecule's loop ownership and, when `resume` is set, decide from
/// disk whether the interrupted attempt can be continued.
///
/// Returns the ownership guard (held for the whole loop), the checkpoint to
/// continue from (`None` for a fresh attempt) and the wall-clock budget left:
/// a continuation inherits the time its attempt already spent, so a restart
/// never refreshes the deadline.
///
/// # Errors
/// A refusal names the fact the evidence does not establish; nothing was
/// recorded, emitted or sent when it is returned.
fn prepare_inprocess_attempt(
    resume: bool,
    mol: &MoleculeData,
    mol_state_dir: &Path,
    state_dir: &Path,
    timeout_secs: u64,
) -> anyhow::Result<(
    cosmon_state::harness_checkpoint::LoopOwner,
    Option<cosmon_agent_harness::spine::ResumeState>,
    u64,
)> {
    let owner = cosmon_state::harness_checkpoint::acquire_loop_owner(mol_state_dir)
        .map_err(|e| anyhow::anyhow!("cs tackle: {e}"))?;
    if !resume {
        return Ok((owner, None, timeout_secs));
    }
    let candidate =
        cosmon_state::harness_checkpoint::load_resumable(state_dir, mol_state_dir, &mol.id)
            .map_err(|e| anyhow::anyhow!("cs tackle --resume: {e}"))?;
    let remaining = candidate
        .plan
        .remaining_secs(timeout_secs)
        .map_err(|e| anyhow::anyhow!("cs tackle --resume: {e}"))?;
    Ok((
        owner,
        Some(cosmon_agent_harness::spine::ResumeState {
            plan: candidate.plan,
            log: candidate.log,
        }),
        remaining,
    ))
}

/// Build the durable turn evidence journal for one in-process worker attempt.
///
/// Records go to the galaxy ledger under `state_dir`, the stream the molecule
/// journal projects; blobs go under the molecule directory, which `cs done`
/// does not destroy. The history id is the one the attempt's usage records
/// carry.
#[allow(clippy::too_many_arguments)]
fn inprocess_turn_journal(
    mol: &MoleculeData,
    wid: &cosmon_core::id::WorkerId,
    state_dir: &Path,
    mol_state_dir: &Path,
    invocation_uuid: &str,
    adapter: &str,
    requested_model: &str,
    worktree_path: &Path,
) -> std::sync::Arc<cosmon_agent_harness::TurnJournal> {
    let worktree_digest =
        cosmon_core::harness_turn::BlobDigest::of(worktree_path.to_string_lossy().as_bytes())
            .as_str()
            .to_owned();
    let store = cosmon_state::harness_checkpoint::FileTurnEvidenceStore::new(
        state_dir,
        mol_state_dir,
        mol.id.clone(),
        wid.clone(),
        cosmon_cli::harness_usage::attempt_history_id(&mol.id, wid, invocation_uuid),
    );
    // What the attempt ran against. A continuation compares every one of these
    // and refuses on any difference: a changed formula step, model, adapter or
    // worktree is a new admission, not a continuation.
    std::sync::Arc::new(
        cosmon_agent_harness::TurnJournal::new(std::sync::Arc::new(store))
            .with_pin("adapter", adapter)
            .with_pin("requested_model", requested_model)
            .with_pin(
                "formula",
                format!(
                    "{}:{}/{}",
                    mol.formula_id, mol.current_step, mol.total_steps
                ),
            )
            .with_pin("worktree", worktree_digest),
    )
}

/// Resolve the in-process loop budgets for `model` from the adapter row.
///
/// Returns the harness [`cosmon_agent_harness::LoopBudget`] plus the request-level bounds the
/// provider sends and checks. A zero or overflowing value is refused here, at
/// dispatch, rather than discovered mid-run.
pub(crate) fn resolve_inprocess_budget(
    adapter_entry: Option<&AdapterEntry>,
    model: &str,
) -> anyhow::Result<(
    cosmon_agent_harness::LoopBudget,
    cosmon_core::config::ResolvedLoopBudget,
)> {
    let resolved = adapter_entry
        .map(|e| e.loop_budget(model))
        .transpose()
        .map_err(|e| anyhow::anyhow!("cs tackle: invalid loop budget for model {model:?}: {e}"))?
        .unwrap_or_default();
    let budget = cosmon_agent_harness::LoopBudget::new(
        resolved.max_turns,
        resolved.max_tool_calls,
        resolved.max_input_tokens,
    )
    .map_err(|e| anyhow::anyhow!("cs tackle: invalid loop budget for model {model:?}: {e}"))?;
    Ok((budget, resolved))
}

/// Resolve the `local` / `ollama` floor's per-request HTTP timeout, in
/// seconds (task-20260707-7d27, hole #3).
///
/// Precedence: `[adapters.<name>].timeout_secs` (`cfg`) →
/// `COSMON_LOCAL_TIMEOUT` (`env`, parsed as a positive integer number of
/// seconds) → [`DEFAULT_LOCAL_TIMEOUT_SECS`]. A non-numeric, empty, or
/// zero env value is ignored (falls through to the default) rather than
/// silently disabling the timeout — a zero timeout on `reqwest` means
/// *no* timeout, which would re-open the "hang forever" failure mode this
/// fix exists to bound.
///
/// Pure over its two inputs so the precedence is unit-testable without
/// touching the process environment.
fn resolve_local_timeout_secs(cfg: Option<u64>, env: Option<&str>) -> u64 {
    cfg.filter(|&s| s > 0)
        .or_else(|| {
            env.and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&s| s > 0)
        })
        .unwrap_or(DEFAULT_LOCAL_TIMEOUT_SECS)
}

/// `local` branch of [`spawn_and_prompt`] — the walking-skeleton
/// local-default Adapter.
///
/// # Why this reuses `OpenAIProvider` (the R-openai route)
///
/// The deliberation's synthesis ranked three routes to a multi-turn
/// local loop on a cost/generality curve and chose **R-openai**: point
/// the already-proven `openai` Adapter at Ollama's OpenAI-compat `/v1`
/// endpoint. Ollama serves `/v1/chat/completions` with native
/// structured `tool_calls`, so the existing
/// [`cosmon_agent_harness::run_loop`] spine — multi-turn, tool
/// dispatch, the four loop invariants — drives the local model with
/// **zero new provider code**. carnot's "irreversible loss to refuse"
/// was writing a bespoke `OllamaProvider: Provider`; this branch
/// honours that by reusing the openai envelope verbatim.
///
/// # Credentials
///
/// Ollama ignores the bearer token on its OpenAI-compat endpoint, so a
/// sentinel `"ollama"` key is injected — no `OPENAI_API_KEY` is
/// required (that is the whole point: ZERO Claude Code, ZERO cloud
/// key, in the default path). The base URL and model are resolved
/// config → env → compile-time default.
///
/// # Synthesis artefact
///
/// Unlike [`spawn_openai_session`] (which discards the returned text),
/// this branch persists `synthesis.md` to the molecule's state dir —
/// mirroring [`spawn_llama_session`] — so the molecule's proof-of-work
/// trail carries the local model's output and the smoke test's
/// `test -s <mol_dir>/synthesis.md` passes.
///
/// The loop deliberately runs in a separate session. A local model can take
/// minutes on a real task; tying that lifetime to the caller makes an RPP
/// tackle request wait for inference and eventually time out. A separate
/// process group cuts the tie to the one-shot CLI while the normal parent path
/// immediately records the Running molecule and its worker.
#[allow(clippy::too_many_arguments)]
fn spawn_detached_local_worker(
    adapter_name: &str,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    state_dir: &std::path::Path,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
) -> anyhow::Result<SpawnOutcome> {
    let job = LocalWorkerJob {
        adapter_name: adapter_name.to_owned(),
        worker_id: wid.as_str().to_owned(),
        session_name: session_name.to_owned(),
        worktree_path: worktree_path.to_owned(),
        prompt: prompt.to_owned(),
        molecule_id: mol.id.as_str().to_owned(),
        molecule_dir: mol_state_dir.to_owned(),
        state_dir: state_dir.to_owned(),
        adapter_entry: adapter_entry.cloned(),
        preferred_model: preferred_model.map(str::to_owned),
    };
    let job_path = mol_state_dir.join("local-worker-job.json");
    let bytes = serde_json::to_vec(&job)
        .map_err(|e| anyhow::anyhow!("cs tackle: could not serialize local worker job: {e}"))?;
    fs::write(&job_path, bytes).map_err(|e| {
        anyhow::anyhow!(
            "cs tackle: could not write detached local worker job {}: {e}",
            job_path.display()
        )
    })?;

    let executable = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cs tackle: could not resolve current cs executable: {e}"))?;
    let log_path = mol_state_dir.join("local-worker.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| anyhow::anyhow!("cs tackle: could not open {}: {e}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| anyhow::anyhow!("cs tackle: could not clone local worker log handle: {e}"))?;

    let mut command = ProcessCommand::new(executable);
    command
        .arg("local-worker")
        .arg("--job")
        .arg(&job_path)
        .current_dir(worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = command
        .spawn()
        .map_err(|e| anyhow::anyhow!("cs tackle: could not detach local worker: {e}"))?;

    // The detached process is the ground-truth liveness witness for both the
    // RPP tackle ceiling and the runtime's `orphan_scan` PID axis. Return its
    // PID + launch fingerprint so the caller can stamp it on the
    // `MoleculeProcess` it is *about* to bind (step 9 of `run`).
    //
    // This replaces the earlier `record_detached_local_worker_pid` helper,
    // which loaded the molecule and tried to patch `molecule.process` in
    // place. That never worked: at this point in the tackle flow the process
    // record has not been bound yet (`molecule.process == None`), so the
    // patch was a silent no-op, and step 9 then bound a *fresh* record with
    // `pid: None` — overwriting nothing and persisting nothing. The PID axis
    // was therefore inert for every real local worker (noogram/cosmon#3
    // Defect 1). Threading the witness up so step 9 binds the record *with*
    // the PID is the durable fix.
    Ok(SpawnOutcome {
        terminal: None,
        terminal_expected_process: None,
        codex_launch_dialogue: None,
        detached_local: Some(DetachedLocalWitness {
            pid: child.id(),
            pid_start_time: process_start_time(child.id()),
        }),
        // Not a claude dispatch — no Claude configuration routing to report.
        claude_config_dir: None,
        // Detached arm: its work is witnessed by the child process, not by an
        // in-process tool-dispatch count.
        inprocess_work: None,
        // The local floor declares no sandbox posture.
        posture_words: None,
    })
}

/// Mark a detached local worker terminal once its process has returned.
///
/// The molecule's completion and the worker's lifecycle are distinct: the
/// former records formula progress, while this status retracts the live-worker
/// claim used by the RPP tackle ceiling. Keeping the terminal record preserves
/// forensic identity without allowing it to consume a concurrent-worker slot.
fn mark_detached_local_worker_stopped(
    store: &FileStore,
    mol_id: &MoleculeId,
    worker_id: &WorkerId,
) -> anyhow::Result<()> {
    let _guard = store.lock_fleet()?;
    let mut molecule = store.load_molecule(mol_id)?;
    if let Some(process) = molecule
        .process
        .as_mut()
        .filter(|p| p.worker_id == *worker_id)
    {
        process.status = WorkerStatus::Stopped;
        store.save_molecule(mol_id, &molecule)?;
    }
    Ok(())
}

/// The integration base of the molecule this job serves.
///
/// The detached local worker has no [`Context`] to ask for the galaxy's
/// `[project] trunk_branch`, so it walks up from the state dir frozen in its
/// own [`LocalWorkerJob`]. A missing or unreadable config is not an error: it
/// means the galaxy never named its trunk, and resolution falls through to
/// `origin/HEAD` exactly as before (task-20260729-b016).
fn job_base_branch(job: &LocalWorkerJob, mol: &MoleculeData) -> String {
    let configured_trunk = cosmon_filestore::load_project_config(
        &cosmon_filestore::resolve_config_path_from(&job.state_dir),
    )
    .ok()
    .and_then(|cfg| cfg.project.trunk_branch);
    cosmon_cli::base_branch::resolve(
        &job.worktree_path,
        mol.base_branch.as_deref(),
        configured_trunk.as_deref(),
    )
}

/// Entry point for the detached local worker. It is intentionally not a
/// second tackle path: all dispatch choices are frozen in [`LocalWorkerJob`],
/// and this process only owns inference plus the terminal lifecycle emit.
pub fn run_local_worker(args: &LocalWorkerArgs) -> anyhow::Result<()> {
    let body = fs::read(&args.job).map_err(|e| {
        anyhow::anyhow!(
            "cs local-worker: could not read {}: {e}",
            args.job.display()
        )
    })?;
    let job: LocalWorkerJob = serde_json::from_slice(&body)
        .map_err(|e| anyhow::anyhow!("cs local-worker: invalid job {}: {e}", args.job.display()))?;
    let store = FileStore::new(&job.state_dir);
    let mol_id: MoleculeId = job
        .molecule_id
        .parse()
        .map_err(|e| anyhow::anyhow!("cs local-worker: invalid molecule id: {e}"))?;
    let wid = WorkerId::new(&job.worker_id)?;
    let mol = store.load_molecule(&mol_id)?;

    // Stamp the step start BEFORE running the loop. The acceptance-artifact
    // guard below rejects any declared artifact whose mtime predates this — a
    // file left over from a previous tackle is not proof that *this* turn did
    // work (Jesse #4, the "older than step start" clause).
    let step_start = std::time::SystemTime::now();

    // Snapshot the worktree BEFORE the loop so publishing can be turn-scoped.
    // Everything downstream — the real-work guard, the artifact boundary, the
    // commit, the synthesis listing — asks "what changed since this instant?",
    // never "how does this branch differ from main?". On `--no-worktree` the
    // worker sits on the operator's own checkout, where those two questions
    // have very different answers (see [`WorktreeBaseline`]).
    // Diff against the molecule's OWN trunk, not a hardcoded `main`
    // (task-20260725-61fa): on a molecule tackled with `--base <other>`, a
    // `merge-base HEAD main` would report the entire `main`↔base delta as this
    // worker's output.
    let baseline = WorktreeBaseline::capture(&job.worktree_path, &job_base_branch(&job, &mol));

    let result = run_local_agent_loop(
        &job.adapter_name,
        &wid,
        &job.session_name,
        &job.worktree_path,
        &job.prompt,
        &mol,
        &job.molecule_dir,
        &job.state_dir,
        job.adapter_entry.as_ref(),
        job.preferred_model.as_deref(),
    );
    // The returned synthesis body is already persisted to `synthesis.md` inside
    // the agent loop; the completion decision below deliberately does NOT trust
    // it (a synthesis body is not a work product — Jesse #4), so the value is
    // dropped here.
    let synthesis = match result {
        Ok(synthesis) => synthesis,
        Err(error) => {
            let _ = append_local_worker_failure(&job.molecule_dir, &error);
            return match mark_detached_local_worker_stopped(&store, &mol_id, &wid) {
                Ok(()) => Err(error),
                Err(mark_error) => Err(error.context(format!(
                    "cs local-worker: additionally failed to mark worker {wid} stopped: {mark_error}"
                ))),
            };
        }
    };

    // Surface the deliverables the worker produced in its worktree as RPP
    // artifacts (under COSMON_ARTIFACT_DIR), deterministically — do NOT rely on
    // a weak local model honoring the formula's RESULT CONTRACT. This closes the
    // gap where `GET /v1/molecules/{id}/artifacts` returned nothing even though
    // the worker committed real code to the worktree (cosmon-ward b127).
    if let Err(error) = sync_worktree_deliverables_to_artifact_dir(&job.worktree_path, &baseline) {
        let _ = append_local_worker_failure(&job.molecule_dir, &error);
        return match mark_detached_local_worker_stopped(&store, &mol_id, &wid) {
            Ok(()) => Err(error),
            Err(mark_error) => Err(error.context(format!(
                "cs local-worker: additionally failed to mark worker {wid} stopped: {mark_error}"
            ))),
        };
    }

    publish_local_worker_output(&job, &mol_id, &baseline);

    let acceptance = (|| {
        let formula = load_formula_for_molecule(&job.state_dir, &mol).ok_or_else(|| {
            anyhow::anyhow!(
                "cs local-worker: cannot accept output because formula `{}` is unavailable",
                mol.formula_id
            )
        })?;
        accept_worker_turn(
            &store,
            &job.state_dir,
            &mol_id,
            &formula,
            mol.current_step,
            &synthesis,
            true,
            local_worker_produced_real_work(&job.worktree_path, &baseline),
            step_start,
            &job.worktree_path,
            &job.adapter_name,
        )
    })();
    if let Err(error) = acceptance {
        let _ = append_local_worker_failure(&job.molecule_dir, &error);
        return match mark_detached_local_worker_stopped(&store, &mol_id, &wid) {
            Ok(()) => Err(error),
            Err(mark_error) => Err(error.context(format!(
                "cs local-worker: additionally failed to mark worker {wid} stopped: {mark_error}"
            ))),
        };
    }
    mark_detached_local_worker_stopped(&store, &mol_id, &wid)
}

/// Hand a finished local worker's output to the operator: commit it, then
/// state on `synthesis.md` where it actually is.
///
/// Commit (noogram/cosmon #25): a local worker has no shell and no git, so its
/// output used to stay *uncommitted* in the worktree — and `cs done` then
/// refused teardown with "worktree has uncommitted changes (1 file(s)) — use
/// --force to override: ?? main.rs". The documented `cs init` → `git init` →
/// `cs demo` path dead-ended on a flag no first-contact user has any reason to
/// know. Committing is the honest fix: teardown is clean *and* `cs done` merges
/// the branch, so the deliverable lands in the project the operator started in
/// rather than in a `.worktrees/` directory teardown deletes.
///
/// Report (noogram/cosmon #24): the model's own account of where its files went
/// is prose. cosmon appends the ground truth, read off the disk.
///
/// Best-effort by construction: the work is already on disk and already
/// published to the artifact dir, so either failure is a line on the worker log,
/// never a lost molecule.
fn publish_local_worker_output(
    job: &LocalWorkerJob,
    mol_id: &MoleculeId,
    baseline: &WorktreeBaseline,
) {
    let outcome = match commit_worktree_deliverables(&job.worktree_path, mol_id, baseline) {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = append_local_worker_failure(&job.molecule_dir, &error);
            LocalPublishOutcome::default()
        }
    };
    if let Err(error) =
        append_local_artifact_report(&job.molecule_dir, &job.worktree_path, &outcome, baseline)
    {
        let _ = append_local_worker_failure(&job.molecule_dir, &error);
    }
}

/// What the publisher actually did with this turn's deliverables.
///
/// A bare `bool` could not express the third possibility the same-file
/// collision creates — *"the worker changed this file, and cosmon deliberately
/// did not commit it"* — so a refusal was indistinguishable from an ordinary
/// uncommitted deliverable and the operator was never told which files were
/// held back or why.
#[derive(Debug, Clone, Default)]
struct LocalPublishOutcome {
    /// Whether the *published* deliverables are in `HEAD` when publishing ends.
    committed: bool,
    /// Deliverables deliberately NOT committed because the operator already had
    /// uncommitted work in the same file. See [`WorktreeBaseline::pre_dirty`].
    withheld: Vec<PathBuf>,
}

/// A git pathspec that matches exactly one path, with no wildmatch expansion.
///
/// # Why this is not decoration (double-model review of #24/#25, Claude D1)
///
/// Git pathspecs are wildmatch *patterns*. `--` ends option parsing; it does
/// **not** disable globbing. So a worker file literally named `a[bc].txt` also
/// matches an unrelated `ab.txt`, and `git add -- 'a[bc].txt'` stages the
/// operator's file too — re-opening, through git's own expansion, the exact
/// "never commit pre-existing operator work" hole the turn-scoping closed. The
/// `:(literal)` magic prefix turns the pattern back into a name.
fn literal_pathspec(rel_path: &Path) -> String {
    format!(":(literal){}", rel_path.to_string_lossy())
}

/// Commit every deliverable a local worker produced **during this turn**, onto
/// the branch its worktree has checked out.
///
/// Scoped three times over. By path: cosmon-internal paths (`.cosmon/`,
/// `target/`, `.git/`) are never staged, so the molecule's own state never
/// rides along in a work commit. By *turn*: only paths that changed since
/// `baseline` was captured are staged ([`turn_scoped_deliverables`]), so
/// pre-existing operator work — untracked files, earlier commits on the branch
/// — is never swept into a worker's commit. By *authorship*: a path the
/// operator already had **uncommitted** content in when the turn began is
/// refused outright and reported, never committed.
///
/// That third scope is the answer to the same-file collision. Turn-scoping is
/// path-scoped, not hunk-scoped: it stores one whole-file fingerprint, so when
/// operator and worker edit the same file it can only say *"this path changed"*
/// — and `git commit -- <path>` then publishes the whole file, operator hunks
/// included. A before-hash cannot separate the hunks, so the publisher does the
/// only safe thing it can prove: it declines, leaves the file exactly as the
/// worker left it on disk, and hands the decision to the operator. Refusing is
/// not discarding.
///
/// Every pathspec is `:(literal)` ([`literal_pathspec`]) — git pathspecs glob,
/// and a worker filename containing `[`, `*` or `?` would otherwise match, stage
/// and commit unrelated operator files.
///
/// The commit carries an explicit pathspec, so a change the operator had staged
/// in the index but not committed is left staged rather than published by a
/// worker that never touched it.
///
/// The committer identity falls back to a cosmon-owned one only when the
/// repository has none configured — a fresh `git init` on a machine with no
/// global `user.email` is exactly the first-contact case #25 came from, and
/// `git commit` there fails with "Please tell me who you are". An operator who
/// *has* an identity keeps it. Hooks are skipped (`--no-verify`): a worker's
/// output commit must not be gated on the project's local commit hooks.
fn commit_worktree_deliverables(
    worktree: &Path,
    mol_id: &MoleculeId,
    baseline: &WorktreeBaseline,
) -> anyhow::Result<LocalPublishOutcome> {
    let rels = turn_scoped_deliverables(worktree, baseline)?;
    let mut staged: Vec<String> = Vec::new();
    let mut withheld: Vec<PathBuf> = Vec::new();
    for rel in &rels {
        if ignored_artifact_path(rel) {
            continue;
        }
        let rel_path = git_path_to_path(rel);
        if !rel_path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            anyhow::bail!("git reported an unsafe worktree path: {rel:?}");
        }
        if baseline.collides_with_operator_work(rel) {
            tracing::warn!(
                path = %rel_path.display(),
                "not auto-committing this worker deliverable: the operator already \
                 had uncommitted changes in the same file, and a whole-file commit \
                 would publish them under the worker's authorship"
            );
            withheld.push(rel_path);
            continue;
        }
        staged.push(literal_pathspec(&rel_path));
    }
    if staged.is_empty() {
        return Ok(LocalPublishOutcome {
            committed: false,
            withheld,
        });
    }
    let mut add_args = vec!["add", "--"];
    add_args.extend(staged.iter().map(String::as_str));
    git_stdout(worktree, &add_args)?;
    // Nothing left to commit *for these paths*: their content already matches
    // HEAD, so the deliverables are committed and no empty commit is minted.
    // `git diff --cached --quiet -- <paths>` exits 1 when they differ. The
    // pathspec matters: without it, an unrelated staged change would make this
    // look like work to publish.
    let mut cached_args = vec!["diff", "--cached", "--quiet", "--"];
    cached_args.extend(staged.iter().map(String::as_str));
    if git_stdout(worktree, &cached_args).is_ok() {
        return Ok(LocalPublishOutcome {
            committed: true,
            withheld,
        });
    }

    let message = format!("feat({mol_id}): local worker output");
    let mut args: Vec<String> = Vec::new();
    if !git_identity_configured(worktree) {
        args.extend(
            [
                "-c",
                "user.name=cosmon local worker",
                "-c",
                "user.email=worker@cosmon.local",
            ]
            .iter()
            .map(|s| (*s).to_owned()),
        );
    }
    args.extend(
        ["commit", "--no-verify", "-q", "-m", &message, "--"]
            .iter()
            .map(|s| (*s).to_owned()),
    );
    args.extend(staged.iter().cloned());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git_stdout(worktree, &arg_refs)?;
    Ok(LocalPublishOutcome {
        committed: true,
        withheld,
    })
}

/// Whether this repository can produce a commit without an injected identity.
fn git_identity_configured(worktree: &Path) -> bool {
    ["user.email", "user.name"].iter().all(|key| {
        git_stdout(worktree, &["config", "--get", key])
            .is_ok_and(|out| !String::from_utf8_lossy(&out).trim().is_empty())
    })
}

/// Append cosmon's ground-truth listing of what the local worker produced to
/// `synthesis.md` (noogram/cosmon #24 + #25 discoverability half).
///
/// The model's prose is left untouched — it is the worker's account of its own
/// work — but the *authoritative* answer to "where is my output?" is appended
/// underneath it, read off the disk rather than from the model. Every path is
/// absolute and verified to exist, and the section names both locations that
/// matter to the operator: where the file is now, and where `cs done` will
/// leave it once the branch is merged.
fn append_local_artifact_report(
    molecule_dir: &Path,
    worktree: &Path,
    outcome: &LocalPublishOutcome,
    baseline: &WorktreeBaseline,
) -> anyhow::Result<()> {
    let synthesis_path = molecule_dir.join("synthesis.md");
    if !synthesis_path.exists() {
        return Ok(());
    }
    let report = local_artifact_report(worktree, outcome, baseline)?;
    if report.is_empty() {
        return Ok(());
    }
    let mut body = fs::read_to_string(&synthesis_path).map_err(|e| {
        anyhow::anyhow!(
            "cs local-worker: could not read {}: {e}",
            synthesis_path.display()
        )
    })?;
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&report);
    fs::write(&synthesis_path, body).map_err(|e| {
        anyhow::anyhow!(
            "cs local-worker: could not write {}: {e}",
            synthesis_path.display()
        )
    })
}

/// Render the ground-truth artifact section, or the empty string when the
/// worker produced nothing (the real-work guard has its own, louder say).
fn local_artifact_report(
    worktree: &Path,
    outcome: &LocalPublishOutcome,
    baseline: &WorktreeBaseline,
) -> anyhow::Result<String> {
    use std::fmt::Write;

    let repo_root = repo_root_of_worktree(worktree);
    let mut lines = String::new();
    for rel in turn_scoped_deliverables(worktree, baseline)? {
        if ignored_artifact_path(&rel) {
            continue;
        }
        let rel_path = git_path_to_path(&rel);
        let absolute = worktree.join(&rel_path);
        if !absolute.is_file() {
            continue;
        }
        let _ = writeln!(lines, "- `{}`", absolute.display());
        if let Some(root) = repo_root.as_deref() {
            let _ = writeln!(
                lines,
                "  - after teardown: `{}`",
                root.join(&rel_path).display()
            );
        }
    }
    if lines.is_empty() && outcome.withheld.is_empty() {
        return Ok(String::new());
    }

    let mut out = String::from("\n---\n\n## Files this worker produced (verified on disk)\n\n");
    out.push_str(&lines);
    out.push('\n');
    if !lines.is_empty() {
        out.push_str(if outcome.committed {
            "These files are committed on this molecule's branch. `cs done` merges \
             that branch, which is what puts them at the `after cs done` path above; \
             the worktree itself is removed by teardown.\n"
        } else {
            "These files are NOT committed — `cs done` will refuse teardown until \
             they are (or will need `--force`, which discards them).\n"
        });
    }
    if !outcome.withheld.is_empty() {
        out.push_str(
            "\n### Not auto-committed (pre-existing operator changes)\n\n\
             The worker changed these files, but each already held uncommitted \
             changes of yours when the turn began. Committing the whole file would \
             publish your hunks under the worker's authorship, and a whole-file \
             fingerprint cannot separate them — so cosmon left them alone. They are \
             on disk exactly as the worker left them; review and commit what you \
             want:\n\n",
        );
        for rel_path in &outcome.withheld {
            let _ = writeln!(out, "- `{}`", worktree.join(rel_path).display());
        }
    }
    Ok(out)
}

/// The main checkout of the repository a linked worktree belongs to.
///
/// `git rev-parse --git-common-dir` resolves to the *shared* `.git` directory
/// (the main checkout's), whose parent is the repository root the operator
/// started in — the answer to "where will my file be after teardown?".
fn repo_root_of_worktree(worktree: &Path) -> Option<PathBuf> {
    let raw = git_stdout(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    let common = String::from_utf8(raw).ok()?;
    let common = Path::new(common.trim());
    if common.as_os_str().is_empty() {
        return None;
    }
    common.parent().map(Path::to_owned)
}

/// Mirror the files a local worker produced in its worktree into the RPP
/// artifact directory (`$COSMON_ARTIFACT_DIR`), so a thin `cosmon-remote` client
/// can fetch them via `GET /v1/molecules/{id}/artifacts` without any out-of-band
/// shell access to the worktree.
///
/// "Produced" = tracked files that differ from the worktree's merge-base with
/// `base` — the molecule's integration branch, not a hardcoded `main` — plus
/// new untracked files. Git paths are read as NUL-delimited bytes.
/// Paths internal to cosmon (`.cosmon/`, `target/`, `.git/`) are skipped.
///
/// The artifact listing is flat, so each source path is encoded as
/// `path-<hex-encoded-path-bytes>`. This mapping is reversible and injective:
/// unlike separator replacement, no two distinct paths can overwrite each other.
/// The boundary accepts only regular files no larger than
/// [`MAX_SYNCED_ARTIFACT_BYTES`]; symlinks and every other special file are
/// rejected. Copy and discovery failures are returned so the local worker cannot
/// report success without publishing its promised artifacts.
///
/// A no-op when `$COSMON_ARTIFACT_DIR` is unset (non-RPP tackle).
fn sync_worktree_deliverables_to_artifact_dir(
    worktree: &Path,
    baseline: &WorktreeBaseline,
) -> anyhow::Result<()> {
    let artifact_dir = match std::env::var("COSMON_ARTIFACT_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => return Ok(()),
    };
    sync_worktree_deliverables(worktree, &artifact_dir, baseline)
}

/// Whether a finished local worker produced *real work* worth booking as a
/// completed molecule (BUG #4 / Jesse #4).
///
/// The `local` / `ollama` floor drives a weak, operator-supplied model that
/// returns `Ok` from the agent loop as long as the *transport* did not error —
/// entirely independent of whether the model did any work. Jesse's clean-room
/// audit reproduced the failure on cs 0.2.2: a task-work molecule whose brief
/// was "reply with the single word hello, create no files" reached `completed`
/// with energy untouched, an EMPTY branch, and a synthesis body of just
/// "hello." A second run dumped a fabricated `<tool_result name="edit_file">`
/// transcript as raw text into `synthesis.md` — the silent-false-success on file.
///
/// The lesson: **a synthesis body is not a work product.** The auto-generated
/// `synthesis.md` wrapper always exists, and any chat model emits *some* text,
/// so "non-empty synthesis" is a thin proxy that a no-op turn passes trivially
/// (the prior guard did exactly that). Real work on this floor is a
/// **deliverable in the worktree** — a tracked diff against `main` or an
/// untracked file that is not cosmon-internal (`.cosmon/`, `target/`, `.git/`).
///
/// This does not break a genuine *text* deliverable: the formula's RESULT
/// CONTRACT directs such a deliverable to a file (e.g. `result.md`), which the
/// local sandboxed loop lands in the worktree and this guard then counts. A
/// mission that produces no file at all is chatter, not a task-work
/// deliverable, and must not be booked completed.
///
/// Turn-scoped, not branch-wide: the deliverable must have appeared or changed
/// since `baseline` was captured at the start of this turn. Re-tackling a
/// molecule whose branch already differs from `main` therefore no longer passes
/// the guard on the strength of a *previous* turn's output.
///
/// Fail-closed: if the worktree cannot even be inspected (git failure) we
/// cannot prove work happened, so we report `false` and let the caller surface
/// the molecule for attention rather than complete it on faith.
fn local_worker_produced_real_work(worktree: &Path, baseline: &WorktreeBaseline) -> bool {
    match turn_scoped_deliverables(worktree, baseline) {
        Ok(rels) => rels.iter().any(|rel| !ignored_artifact_path(rel)),
        Err(error) => {
            tracing::warn!(
                worktree = %worktree.display(),
                error = %error,
                "real-work guard could not inspect worktree deliverables; treating as no work"
            );
            false
        }
    }
}

/// Maximum artifact size accepted at the RPP boundary (16 MiB).
const MAX_SYNCED_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;

/// The worktree's deliverable state *before* a local worker ran — the "before"
/// half of the turn-scoped diff.
///
/// [`discover_worktree_deliverables`] answers "how does this worktree differ
/// from `main`?", which is a **branch-wide** question. Publishing needs a
/// narrower one: "what did *this* worker change during *this* turn?". The two
/// coincide only in the ordinary case — a freshly created molecule worktree
/// that starts identical to `main`.
///
/// They diverge, dangerously, on `--no-worktree` (gated behind
/// `COSMON_ALLOW_NO_WORKTREE=1`), where the worker is parked on the operator's
/// own checkout: every pre-existing untracked file and every pre-existing
/// branch commit is "a difference from `main`" that the worker never touched.
/// Staging and committing that set puts unrelated operator work into a
/// worker's commit, on whatever branch the operator has checked out — commonly
/// `main`. Snapshotting first, and publishing only the set-difference, is what
/// makes the publisher safe on that path (and stops a no-op re-tackle on an
/// already-diverged branch from passing the real-work guard).
#[derive(Debug, Clone, Default)]
struct WorktreeBaseline {
    /// Fingerprint per already-differing path.
    ///
    /// `None` = the path existed in the pre-run difference but could not be
    /// fingerprinted. Two unfingerprintable observations compare equal, so an
    /// unreadable pre-existing file is never claimed as this turn's output.
    entries: std::collections::BTreeMap<Vec<u8>, Option<u64>>,
    /// Paths that already held **uncommitted** content when the turn began:
    /// dirty tracked files (staged or not) plus pre-existing untracked files.
    ///
    /// These are the collision candidates. A worker that edits one of them
    /// produces a file whose bytes are part operator, part worker, and the
    /// fingerprint cannot say which is which — so [`commit_worktree_deliverables`]
    /// refuses to publish it rather than commit the operator's hunks.
    ///
    /// Deliberately *not* every pre-existing difference: a path that differs
    /// from `main` because an earlier turn **committed** it is safe to commit
    /// wholesale, because `HEAD` already contains that content and the new
    /// commit's diff is only what changed since. Only uncommitted content can
    /// ride along.
    pre_dirty: std::collections::BTreeSet<Vec<u8>>,
    /// Whether the pre-run snapshot could be taken at all.
    ///
    /// `false` fails the turn-scoped filter **closed**: nothing is attributed
    /// to this turn. Without a "before" we cannot prove the worker authored
    /// anything, and a publisher that cannot prove authorship must not commit.
    observed: bool,
    /// The molecule's integration base — the trunk deliverable discovery
    /// diffs against.
    ///
    /// Resolved once at capture through
    /// [`cosmon_cli::base_branch::resolve`], so a molecule tackled with
    /// `--base release/2.0` reports what it changed relative to *its* trunk.
    /// Before this field the diff was taken against the literal `main`, which
    /// on any other base attributed the whole `main`↔base delta to the worker.
    base: String,
}

impl WorktreeBaseline {
    /// Capture against the exact commit checked out when an inline turn starts.
    ///
    /// Keeping the resolved object id (rather than the symbolic `HEAD`) makes a
    /// commit created by the worker remain visible in the post-turn diff.
    fn capture_at_head(worktree: &Path) -> Self {
        let base = git_stdout(worktree, &["rev-parse", "HEAD"])
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "HEAD".to_owned());
        Self::capture(worktree, &base)
    }

    /// The baseline of a continuation (`cs tackle --resume`).
    ///
    /// The attempt being continued already wrote into this worktree, and that
    /// work is the molecule's own, so it must count as output of the run that
    /// finishes it. Capturing the dirty state at resume time would instead
    /// treat it as pre-existing and reject a worker that changed nothing *since
    /// the restart*. Nothing is attributed to an operator here: a continuation
    /// has no record of any uncommitted content that predates its attempt.
    fn continuing_attempt(worktree: &Path) -> Self {
        let base = git_stdout(worktree, &["rev-parse", "HEAD"])
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "HEAD".to_owned());
        Self {
            entries: std::collections::BTreeMap::new(),
            pre_dirty: std::collections::BTreeSet::new(),
            observed: true,
            base,
        }
    }

    /// A worktree that differed from `main` in no way before the turn — the
    /// ordinary freshly linked molecule worktree, where turn-scoped and
    /// branch-wide discovery coincide.
    #[cfg(test)]
    fn pristine() -> Self {
        Self {
            entries: std::collections::BTreeMap::new(),
            pre_dirty: std::collections::BTreeSet::new(),
            observed: true,
            base: cosmon_cli::base_branch::DEFAULT_BASE_BRANCH.to_owned(),
        }
    }

    /// Snapshot the worktree's pre-run deliverable state.
    ///
    /// Discovery failure is not fatal here: it yields an *unobserved* baseline,
    /// which the filter treats as "attribute nothing to this turn" rather than
    /// as "attribute everything".
    fn capture(worktree: &Path, base: &str) -> Self {
        match discover_worktree_deliverables(worktree, base) {
            Ok(rels) => {
                // Conservative on failure: if we cannot tell which paths were
                // already dirty, treat every pre-existing difference as a
                // collision candidate. Refusing to auto-commit is recoverable
                // (the files are on disk and reported); committing an
                // operator's uncommitted work is not.
                let pre_dirty = uncommitted_worktree_paths(worktree).unwrap_or_else(|error| {
                    tracing::warn!(
                        worktree = %worktree.display(),
                        error = %error,
                        "could not read the pre-run dirty set; treating every pre-existing \
                         difference as operator work"
                    );
                    rels.iter().cloned().collect()
                });
                Self {
                    entries: rels
                        .into_iter()
                        .map(|rel| {
                            let fingerprint = fingerprint_worktree_path(worktree, &rel);
                            (rel, fingerprint)
                        })
                        .collect(),
                    pre_dirty,
                    observed: true,
                    base: base.to_owned(),
                }
            }
            Err(error) => {
                tracing::warn!(
                    worktree = %worktree.display(),
                    error = %error,
                    "could not snapshot pre-run worktree state; this turn will publish nothing"
                );
                Self {
                    base: base.to_owned(),
                    ..Self::default()
                }
            }
        }
    }

    /// Whether `rel` looks different now than it did before the turn.
    fn changed_since(&self, worktree: &Path, rel: &[u8]) -> bool {
        let now = fingerprint_worktree_path(worktree, rel);
        !matches!(self.entries.get(rel), Some(before) if *before == now)
    }

    /// Whether publishing `rel` would commit content the operator wrote.
    ///
    /// True exactly when the operator already had uncommitted content in that
    /// path before the turn began — the same-file collision. See
    /// [`WorktreeBaseline::pre_dirty`].
    fn collides_with_operator_work(&self, rel: &[u8]) -> bool {
        self.pre_dirty.contains(rel)
    }
}

/// Paths whose on-disk content is not what `HEAD` records — dirty tracked files
/// (staged or unstaged) plus untracked files — as git-native byte paths.
///
/// This is a strictly narrower question than "how does this worktree differ from
/// `main`?": it asks what is *uncommitted*, which is the only content a
/// whole-file worker commit can wrongly attribute. Read before the worker runs,
/// it is the operator's claim on those files.
fn uncommitted_worktree_paths(
    worktree: &Path,
) -> anyhow::Result<std::collections::BTreeSet<Vec<u8>>> {
    let mut rels: std::collections::BTreeSet<Vec<u8>> = git_nul_paths(
        worktree,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?
    .into_iter()
    .collect();
    rels.extend(git_nul_paths(
        worktree,
        &["diff", "-z", "--name-only", "HEAD"],
    )?);
    Ok(rels)
}

/// Content fingerprint of one worktree-relative path, or `None` when it is not
/// a readable regular file.
///
/// Content, not mtime: a worker that rewrites a file within the filesystem's
/// timestamp granularity must still be seen to have changed it.
fn fingerprint_worktree_path(worktree: &Path, rel: &[u8]) -> Option<u64> {
    use std::hash::{Hash, Hasher};

    let rel_path = git_path_to_path(rel);
    if !rel_path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let path = worktree.join(rel_path);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    metadata.len().hash(&mut hasher);
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

/// The deliverables *this turn* produced: branch-wide discovery restricted to
/// the paths that actually changed since `baseline` was captured.
///
/// This is the single definition of "the worker's output" used by the real-work
/// guard, the artifact boundary, the commit, and the synthesis report, so the
/// four can never disagree about what the worker did.
fn turn_scoped_deliverables(
    worktree: &Path,
    baseline: &WorktreeBaseline,
) -> anyhow::Result<std::collections::BTreeSet<Vec<u8>>> {
    let discovered = discover_worktree_deliverables(worktree, &baseline.base)?;
    if !baseline.observed {
        return Ok(std::collections::BTreeSet::new());
    }
    Ok(discovered
        .into_iter()
        .filter(|rel| baseline.changed_since(worktree, rel))
        .collect())
}

/// Discover the paths a local worker produced in its worktree, as
/// git-native NUL-safe byte paths relative to the worktree root.
///
/// "Produced" = tracked files that differ from the worktree's merge-base with
/// `main`, plus new untracked files. Cosmon-internal paths (`.cosmon/`,
/// `target/`, `.git/`) are *not* filtered here — callers apply
/// [`ignored_artifact_path`] themselves so both the artifact-sync boundary and
/// the real-work guard share one discovery.
///
/// This is the **branch-wide** half of the answer. Every consumer goes through
/// [`turn_scoped_deliverables`], which subtracts the pre-run
/// [`WorktreeBaseline`], so nobody attributes pre-existing differences to this
/// turn's worker.
fn discover_worktree_deliverables(
    worktree: &Path,
    base: &str,
) -> anyhow::Result<std::collections::BTreeSet<Vec<u8>>> {
    let mut rels = std::collections::BTreeSet::new();
    rels.extend(git_nul_paths(
        worktree,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?);
    match git_stdout(worktree, &["merge-base", "HEAD", base]) {
        Ok(base) => {
            let base = std::str::from_utf8(&base)
                .map_err(|_| anyhow::anyhow!("git merge-base returned non-UTF-8 object id"))?
                .trim();
            if base.is_empty() {
                anyhow::bail!("git merge-base returned an empty object id");
            }
            rels.extend(git_nul_paths(
                worktree,
                &["diff", "-z", "--name-only", "--diff-filter=ACMR", base],
            )?);
        }
        Err(error) if !rels.is_empty() => {
            // Fresh RPP galaxies can have a feature worktree but no base
            // ref yet. Untracked worker output is still a real deliverable and
            // must cross the artifact boundary; only tracked-diff discovery is
            // unavailable in this repository shape.
            tracing::warn!(
                worktree = %worktree.display(),
                base = %base,
                error = %error,
                "artifact sync could not resolve the base merge-base; publishing untracked deliverables"
            );
        }
        Err(error) => return Err(error),
    }
    Ok(rels)
}

fn sync_worktree_deliverables(
    worktree: &Path,
    artifact_dir: &Path,
    baseline: &WorktreeBaseline,
) -> anyhow::Result<()> {
    let rels = turn_scoped_deliverables(worktree, baseline)?;
    if rels.is_empty() {
        return Ok(());
    }

    fs::create_dir_all(artifact_dir).map_err(|error| {
        anyhow::anyhow!(
            "could not create artifact directory {}: {error}",
            artifact_dir.display()
        )
    })?;
    for rel in rels {
        if ignored_artifact_path(&rel) {
            continue;
        }
        let rel_path = git_path_to_path(&rel);
        if !rel_path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            anyhow::bail!("git reported an unsafe artifact path: {rel:?}");
        }
        let src = worktree.join(rel_path);
        let metadata = fs::symlink_metadata(&src)
            .map_err(|error| anyhow::anyhow!("could not lstat {}: {error}", src.display()))?;
        if !metadata.file_type().is_file() {
            anyhow::bail!("refusing non-regular worktree artifact {}", src.display());
        }
        if metadata.len() > MAX_SYNCED_ARTIFACT_BYTES {
            anyhow::bail!(
                "refusing artifact {} ({} bytes exceeds {} byte limit)",
                src.display(),
                metadata.len(),
                MAX_SYNCED_ARTIFACT_BYTES
            );
        }
        let dst = artifact_dir.join(artifact_filename(&rel));
        if let Ok(existing) = fs::symlink_metadata(&dst) {
            if existing.file_type().is_symlink() {
                anyhow::bail!("refusing symlink destination {}", dst.display());
            }
        }
        fs::copy(&src, &dst).map_err(|error| {
            anyhow::anyhow!(
                "could not copy {} to {}: {error}",
                src.display(),
                dst.display()
            )
        })?;
    }
    Ok(())
}

fn git_stdout(worktree: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = ProcessCommand::new("git")
        .current_dir(worktree)
        .args(args)
        .output()
        .map_err(|error| anyhow::anyhow!("could not run git {args:?}: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        anyhow::bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
}

fn git_nul_paths(worktree: &Path, args: &[&str]) -> anyhow::Result<Vec<Vec<u8>>> {
    Ok(git_stdout(worktree, args)?
        .split(|byte| *byte == b'\0')
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn ignored_artifact_path(path: &[u8]) -> bool {
    matches!(path, b".cosmon" | b"target" | b".git")
        || path.starts_with(b".cosmon/")
        || path.starts_with(b"target/")
        || path.starts_with(b".git/")
}

fn artifact_filename(path: &[u8]) -> String {
    let mut encoded = String::with_capacity("path-".len() + path.len() * 2);
    encoded.push_str("path-");
    for byte in path {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

#[cfg(unix)]
fn git_path_to_path(path: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt as _;
    PathBuf::from(std::ffi::OsString::from_vec(path.to_vec()))
}

#[cfg(not(unix))]
fn git_path_to_path(path: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(path).as_ref())
}

fn append_local_worker_failure(molecule_dir: &Path, error: &anyhow::Error) -> std::io::Result<()> {
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(molecule_dir.join("local-worker.log"))?;
    writeln!(log, "local worker failed: {error:#}")
}

#[allow(clippy::too_many_arguments)]
fn run_local_agent_loop(
    // The validated adapter name the operator selected — `local` (the
    // bare-tackle floor) or its `ollama` alias (task-20260707-7d27 hole #1).
    // Threaded through so telemetry stamps the *selected* name, not a
    // hard-coded floor constant, keeping the ADR-099 cat-test honest.
    adapter_name: &str,
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    // The galaxy state directory: usage records go to its ledger, as in the
    // openai and anthropic arms, not to the molecule's own log.
    state_dir: &std::path::Path,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
) -> anyhow::Result<String> {
    // base_url: config → COSMON_LOCAL_BASE_URL → OPENAI_BASE_URL →
    // compile-time Ollama default. The provider's `normalize_base_url`
    // strips a stray trailing `/v1` so either the host-root or the
    // vendor-doc `…/v1` form is accepted.
    //
    // Shared with the dispatch-side preflight (task-20260719-f45b) — see
    // `resolve_local_base_url` for why they must not drift.
    let base_url = resolve_local_base_url(adapter_entry);

    // model: --model pin → config → COSMON_LOCAL_MODEL → compile-time
    // default. The chain-resolved pin (delib-20260704-b476 C1) is top tier.
    let model = resolve_local_model(preferred_model, adapter_entry);

    // Per-request timeout (hole #3): config `timeout_secs` →
    // `COSMON_LOCAL_TIMEOUT` (seconds) → 10-minute floor default. Without
    // this override the provider's 60 s constructor timeout killed every
    // cold big-model load and most warm reasoning turns at exactly 60 s.
    let timeout_secs = resolve_local_timeout_secs(
        adapter_entry.and_then(|e| e.timeout_secs),
        std::env::var("COSMON_LOCAL_TIMEOUT").ok().as_deref(),
    );

    // Sentinel API key — Ollama's OpenAI-compat endpoint ignores the
    // bearer token. The provider redacts it on every Debug/Display
    // site (it is a `Secret`), so the sentinel never leaks to a log.
    let provider = cosmon_provider::OpenAIProvider::with_base_url(
        local_api_key(adapter_entry),
        model.clone(),
        base_url.clone(),
    )
    .with_timeout(std::time::Duration::from_secs(timeout_secs));

    let invocation_uuid = format!(
        "local-{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let provider = provider.with_usage_sink(Some(inprocess_usage_sink(
        mol,
        wid,
        state_dir,
        &invocation_uuid,
    )));
    // The `local` floor reuses `OpenAIProvider` against Ollama. Stamp the
    // provider-level IFBDD events (`WorkerSpawnAttempted`,
    // `AdapterLivenessProbed`) with the validated floor name, not the
    // provider's `"openai"` class constant — otherwise events.jsonl claims a
    // remote endpoint for a strictly-local run, breaching the ADR-099 cat-test
    // (`adapter_selected == worker_spawned`) on the DEFAULT dispatch path
    // (task-20260614-a63c, audit GAP #1). The name is the *selected* floor
    // name — `local` or the `ollama` alias (hole #1) — not a hard-coded
    // constant, so the alias path stamps `ollama` and the cat-test holds.
    let telemetry = cosmon_provider::openai::telemetry_for(
        mol.id.clone(),
        wid.clone(),
        mol_state_dir.to_owned(),
        invocation_uuid,
    )
    .with_adapter_name(adapter_name);
    let cfg = cosmon_transport::spawn::SpawnConfig {
        socket: "local-inprocess".into(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        clearance: cosmon_core::clearance::Clearance::Execute,
        prompt: Some(prompt.to_owned()),
        telemetry: Some(telemetry.clone()),
        pre_existing_worker: None,
    };
    provider
        .spawn(&cfg)
        .map_err(|e| anyhow::anyhow!("cs tackle: local spawn-event emission failed: {e}"))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("cs tackle: tokio runtime build failed: {e}"))?;
    let synthesis = run_local_future_with_timeout(
        &rt,
            std::time::Duration::from_secs(timeout_secs),
            cosmon_provider::openai::run_local_sandboxed_agent_loop(
                &provider,
                prompt,
                worktree_path,
                Some(&telemetry),
            ),
        )
        .map_err(|_| anyhow::anyhow!(
            "cs tackle: local worker wall-clock limit ({timeout_secs}s) elapsed; worker was terminated"
        ))?
        .map_err(|e| {
            anyhow::anyhow!(
                "cs tackle: local agent loop failed (is `ollama serve` running at \
                 {base_url}, and does model `{model}` support /v1 tool-calling?): {e}"
            )
        })?;

    // Persist synthesis.md so the molecule's proof-of-work trail carries
    // the local model's output (mirrors spawn_llama_session). Best-effort:
    // a write failure must not undo a completed loop.
    let synthesis_path = mol_state_dir.join("synthesis.md");
    let body = format!(
        "# local synthesis\n\n\
         **Model**: `{model}` via `{base_url}` (Ollama OpenAI-compat)\n\n\
         ---\n\n\
         {synthesis}\n",
    );
    if let Err(e) = std::fs::write(&synthesis_path, &body) {
        tracing::warn!(
            target: "cosmon::tackle::local",
            error = %e,
            path = %synthesis_path.display(),
            "failed to write synthesis.md"
        );
    }

    tracing::info!(
        target: "cosmon::tackle::local",
        molecule = %mol.id.as_str(),
        session = session_name,
        bytes = synthesis.len(),
        "local in-process agent loop completed"
    );
    Ok(synthesis)
}

/// Run a local-worker future under its wall-clock limit inside the runtime that
/// owns the timer driver.
///
/// `tokio::time::timeout` binds to the current Tokio reactor when its future is
/// created. Detached local workers construct their runtime here, so creating
/// the timeout before `Runtime::block_on` panics instead of reaching Ollama.
fn run_local_future_with_timeout<F, T>(
    runtime: &tokio::runtime::Runtime,
    timeout: std::time::Duration,
    future: F,
) -> Result<T, tokio::time::error::Elapsed>
where
    F: Future<Output = T>,
{
    runtime.block_on(async move { tokio::time::timeout(timeout, future).await })
}

/// Resolve `OpenAI` credentials and optional base URL.
///
/// Three-tier precedence: **config > env > defaults** (academy GAP #4 /
/// docs/architectural-invariants.md §8n).
///
/// * When `adapter_entry.api_key_env` is set, that env var is the single
///   authoritative source. The historical multi-vendor scan is skipped
///   entirely — declaring the binding in `.cosmon/config.toml` shuts the
///   silent-leak trap closed.
/// * When `adapter_entry.api_key_env` is absent, the historical scan
///   applies: first non-empty of `OPENAI_API_KEY`, `XAI_API_KEY`,
///   `MOONSHOT_API_KEY` wins, each carrying its hard-coded vendor URL as
///   the env-tier fallback.
/// * `adapter_entry.base_url` (config tier) always wins over both the
///   `OPENAI_BASE_URL` env var (env tier) and the vendor default (env-scan
///   fallback / compile-time default).
fn openai_credentials(adapter_entry: Option<&AdapterEntry>) -> Option<(String, Option<String>)> {
    // Config-declared binding short-circuits the multi-vendor scan. The
    // operator named exactly which env var holds the credential; we honour
    // it and refuse to silently fall through to a sibling.
    if let Some(entry) = adapter_entry {
        if let Some(key_env) = entry.api_key_env.as_deref() {
            let key = std::env::var(key_env).ok().filter(|s| !s.is_empty())?;
            // config.base_url > env OPENAI_BASE_URL > None (provider default)
            let url = entry.base_url.clone().or_else(|| {
                std::env::var("OPENAI_BASE_URL")
                    .ok()
                    .filter(|s| !s.is_empty())
            });
            return Some((key, url));
        }
    }

    // Historical free-rider scan (pre-C6 behaviour, preserved when no
    // [adapters.openai].api_key_env is declared). First non-empty key
    // wins; each contributes its hard-coded vendor URL as a default.
    for (key_env, default_url) in [
        ("OPENAI_API_KEY", None),
        ("XAI_API_KEY", Some("https://api.x.ai")),
        ("MOONSHOT_API_KEY", Some("https://api.moonshot.ai")),
    ] {
        if let Ok(key) = std::env::var(key_env) {
            if !key.is_empty() {
                // config.base_url > env OPENAI_BASE_URL > vendor default
                let url = adapter_entry
                    .and_then(|e| e.base_url.clone())
                    .or_else(|| {
                        std::env::var("OPENAI_BASE_URL")
                            .ok()
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| default_url.map(ToOwned::to_owned));
                return Some((key, url));
            }
        }
    }
    None
}

/// The refusal message for a missing `--adapter openai` credential —
/// (issue #99) names the SPECIFIC env var the operator configured instead of
/// a generic vendor list, so a security-jury seat pointed at `OpenRouter` (or
/// any other OpenAI-compatible vendor via `[adapters.openai].api_key_env`)
/// fails loudly with the one variable that would actually unblock it, rather
/// than a message that only ever mentions `OPENAI_API_KEY` / `XAI_API_KEY` /
/// `MOONSHOT_API_KEY` regardless of what is configured. A missing key must
/// refuse the dispatch, never silently downgrade the jury to fewer seats.
fn missing_openai_credentials_message(adapter_entry: Option<&AdapterEntry>) -> String {
    match adapter_entry.and_then(|e| e.api_key_env.as_deref()) {
        Some(key_env) => format!(
            "cs tackle: --adapter openai requires {key_env} to be set in the \
             environment (declared by [adapters.openai].api_key_env in \
             .cosmon/config.toml)"
        ),
        None => "cs tackle: --adapter openai requires one of OPENAI_API_KEY / \
                  XAI_API_KEY / MOONSHOT_API_KEY to be set in the environment \
                  (or [adapters.openai].api_key_env in .cosmon/config.toml)"
            .to_owned(),
    }
}

/// `Anthropic` branch of [`spawn_and_prompt`] — the second **Direct-API** path
/// (ADR-100 R2 wave 3). Mirrors
/// [`spawn_openai_session`] verbatim, swapping the `OpenAI` envelope for the
/// `Anthropic` `/v1/messages` envelope (header `x-api-key`, top-level `system`
/// field, `stop_reason` instead of `finish_reason`, `input_schema` instead of
/// `parameters`).
///
/// Why this exists as a distinct branch rather than a generic Direct-API
/// dispatcher: ADR-098 §6 trigger #3 (cat-test cross-Adapter) demands that
/// the existing claude.rs subprocess Adapter and this Anthropic Direct-API
/// Adapter produce convergent `events.jsonl` traces for an identical
/// briefing. Two independent code paths are the structural invariant; a
/// shared helper would erase the very divergence the cat-test exists to
/// detect.
///
/// # Adapter-config precedence (ADR-097 / C6, academy GAP #4)
///
/// Same three-tier order as [`spawn_openai_session`]: **config > env >
/// defaults**.
///
/// 1. `[adapters.anthropic].api_key_env` names the env var to read; absent
///    means `ANTHROPIC_API_KEY`.
/// 2. `[adapters.anthropic].base_url` > `ANTHROPIC_BASE_URL` > provider
///    default (`https://api.anthropic.com`).
/// 3. `[adapters.anthropic].default_model` > `ANTHROPIC_MODEL` >
///    [`crate::cmd::config::ANTHROPIC_DEFAULT_MODEL`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn spawn_anthropic_session(
    wid: &cosmon_core::id::WorkerId,
    session_name: &str,
    worktree_path: &std::path::Path,
    prompt: &str,
    mol: &MoleculeData,
    mol_state_dir: &std::path::Path,
    state_dir: &std::path::Path,
    adapter_entry: Option<&AdapterEntry>,
    preferred_model: Option<&str>,
    resume: bool,
) -> anyhow::Result<InprocessWork> {
    let step_started_at = std::time::SystemTime::now();
    let baseline = if resume {
        WorktreeBaseline::continuing_attempt(worktree_path)
    } else {
        WorktreeBaseline::capture_at_head(worktree_path)
    };
    let key_env = adapter_entry
        .and_then(|e| e.api_key_env.as_deref())
        .unwrap_or("ANTHROPIC_API_KEY");
    let api_key = std::env::var(key_env)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cs tackle: --adapter anthropic requires {key_env} to be set in the environment \
                 (or [adapters.anthropic].api_key_env in .cosmon/config.toml)"
            )
        })?;
    // `--model` / formula-pin (delib-20260704-b476 C1) tops the chain,
    // above the config `default_model`.
    let model = preferred_model
        .filter(|s| !s.is_empty())
        .map(std::borrow::ToOwned::to_owned)
        .or_else(|| adapter_entry.and_then(|e| e.default_model.clone()))
        .or_else(|| {
            std::env::var("ANTHROPIC_MODEL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| crate::cmd::config::ANTHROPIC_DEFAULT_MODEL.to_owned());
    let base_url = adapter_entry.and_then(|e| e.base_url.clone()).or_else(|| {
        std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .filter(|s| !s.is_empty())
    });

    // Capture the model id before it is moved into the provider — the
    // synthesis-persistence trailer names the model that produced the output.
    let model_label = model.clone();
    let (loop_budget, resolved_budget) = resolve_inprocess_budget(adapter_entry, &model)?;
    let provider = if let Some(url) = base_url {
        cosmon_provider::AnthropicProvider::with_base_url(api_key, model, url)
    } else {
        cosmon_provider::AnthropicProvider::new(api_key, model)
    }
    .with_request_budget(
        resolved_budget.max_input_tokens,
        resolved_budget.max_output_tokens,
    );
    let timeout_secs = resolve_local_timeout_secs(adapter_entry.and_then(|e| e.timeout_secs), None);
    let provider = provider.with_timeout(std::time::Duration::from_secs(timeout_secs));
    // One loop owner per molecule; a requested continuation is decided from
    // the durable evidence before anything is emitted or sent.
    let (_loop_owner, resume_state, timeout_secs) =
        prepare_inprocess_attempt(resume, mol, mol_state_dir, state_dir, timeout_secs)?;

    // Emit WorkerSpawnAttempted before the loop so the cat-test sees the
    // intent even if the HTTP call never lands.
    let invocation_uuid = format!(
        "anthropic-{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let provider = provider.with_usage_sink(Some(inprocess_usage_sink(
        mol,
        wid,
        state_dir,
        &invocation_uuid,
    )));
    let turn_journal = inprocess_turn_journal(
        mol,
        wid,
        state_dir,
        mol_state_dir,
        &invocation_uuid,
        "anthropic",
        &model_label,
        worktree_path,
    );
    let telemetry = cosmon_provider::anthropic::telemetry_for(
        mol.id.clone(),
        wid.clone(),
        mol_state_dir.to_owned(),
        invocation_uuid,
    );
    let cfg = cosmon_transport::spawn::SpawnConfig {
        socket: "anthropic-inprocess".into(),
        session_name: session_name.to_owned(),
        work_dir: worktree_path.to_string_lossy().into_owned(),
        clearance: cosmon_core::clearance::Clearance::Execute,
        prompt: Some(prompt.to_owned()),
        telemetry: Some(telemetry.clone()),
        pre_existing_worker: None,
    };
    provider
        .spawn(&cfg)
        .map_err(|e| anyhow::anyhow!("cs tackle: anthropic spawn-event emission failed: {e}"))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("cs tackle: tokio runtime build failed: {e}"))?;
    // Same molecule context and work-turn input as the chat-completions arm:
    // the shell tool reaches its own molecule through `COSMON_MOL_DIR`, and a
    // declared work roster's pending evidence rides on the next request.
    std::env::set_var("COSMON_MOL_DIR", mol_state_dir);
    let turn_input = cosmon_cli::work_turn_input::WorkTurnInput::discover(mol_state_dir)
        .map_err(|e| anyhow::anyhow!("cs tackle: work turn input failed: {e}"))?;
    let mut progress =
        cosmon_agent_harness::spine::LoopProgress::default().with_journal(turn_journal);
    if let Some(state) = resume_state {
        progress = progress.with_resume(state);
    }
    let outcome = if let Some(source) = turn_input.as_ref() {
        run_local_future_with_timeout(
            &rt,
            std::time::Duration::from_secs(timeout_secs),
            cosmon_provider::anthropic::run_agent_loop_counted_with_turn_input_and_progress_budgeted(
                &provider,
                prompt,
                worktree_path,
                Some(&telemetry),
                source,
                &mut progress,
                loop_budget,
            ),
        )
    } else {
        run_local_future_with_timeout(
            &rt,
            std::time::Duration::from_secs(timeout_secs),
            cosmon_provider::anthropic::run_agent_loop_counted_with_progress_budgeted(
                &provider,
                prompt,
                worktree_path,
                Some(&telemetry),
                &mut progress,
                loop_budget,
            ),
        )
    }
    .map_err(|_| format!("wall-clock deadline ({timeout_secs}s) elapsed"))
    .and_then(|result| result.map_err(|e| e.to_string()))
    .map_err(|message| InprocessLoopFailure {
        message: format!("cs tackle: anthropic agent loop failed: {message}"),
        progress,
    })?;

    persist_inprocess_synthesis(mol_state_dir, "anthropic", &model_label, &outcome.synthesis);

    tracing::info!(
        target: "cosmon::tackle::anthropic",
        molecule = %mol.id.as_str(),
        session = session_name,
        bytes = outcome.synthesis.len(),
        tools_dispatched = outcome.tools_dispatched,
        "anthropic in-process agent loop completed"
    );
    Ok(InprocessWork {
        synthesis: outcome.synthesis,
        normal_termination: matches!(
            outcome.terminal_disposition,
            cosmon_agent_harness::TerminalDisposition::Normal
        ),
        worktree_changed: local_worker_produced_real_work(worktree_path, &baseline),
        step_started_at,
        expected_step: mol.current_step,
    })
}

/// Install the harvest hook on `session_name` so `pane-died` triggers
/// `cs harvest` from a sibling shell rooted at `repo_root`.
///
/// Rooting the exec in the **main repo** (not the worktree) is the
/// structural enforcement of the `cs done = not-the-worker` invariant:
/// the shell the hook spawns has no cwd inheritance from the worker,
/// so the harvest (and the `cs done` it exec's) runs as a sibling of
/// the dying worker, never as the worker itself.
///
/// # Mandatory — ADR-052 child #4
///
/// Pre-ADR-052 this was best-effort: install errors were logged and
/// swallowed, and liveness was backstopped by polling (`cs patrol
/// --harvest`). That let the dfd8 / 192a class of ghosts slip through:
/// the hook silently failed to arm and nobody noticed until the morning
/// after. ADR-052 §D4 #5 retires polling as the primary mechanism and
/// promotes the pane-died hook to a hard precondition — if we cannot
/// install the event-driven witness, we refuse to report the molecule
/// as `Running`. The caller is expected to run [`cleanup_partial_tackle`]
/// and propagate the error to the operator.
///
/// The periodic `cs patrol --harvest` sweep survives as the belt-and-
/// suspenders for the residual class where the hook *did* install but
/// tmux lost it (server restart). It is no longer the primary signal.
///
/// # Errors
///
/// Returns the transport error from `install_pane_died_hook` verbatim
/// so the caller can log a diagnostic and tear down partial state.
pub(super) fn install_harvest_hook(
    backend: &dyn TransportBackend,
    session_name: &str,
    mol_id: &MoleculeId,
    repo_root: &std::path::Path,
    molecule_dir: &std::path::Path,
    terminal_identity: Option<&cosmon_core::terminal::TerminalIdentity>,
) -> Result<(), cosmon_core::transport::TransportError> {
    let cs_bin = std::env::current_exe()
        .map_or_else(|_| "cs".to_owned(), |p| p.to_string_lossy().into_owned());
    // shell_quote is module-private to tmux.rs, so we do the quoting here
    // for values that flow into a single-quoted shell expression. Only
    // single quotes in the inputs matter; paths with spaces survive the
    // outer `run-shell '…'` wrapper.
    let safe_repo = repo_root.to_string_lossy().replace('\'', "'\\''");
    let safe_bin = cs_bin.replace('\'', "'\\''");
    let safe_mol = mol_id.as_str().replace('\'', "'\\''");
    let mut launch_option = String::new();
    #[cfg(unix)]
    if let Some(receipts) = cosmon_state::worker_exit::FileWorkerExitStore::current(molecule_dir)
        .map_err(cosmon_core::transport::TransportError::Io)?
    {
        let expected = serde_json::to_string(&receipts.request().identity)
            .map_err(|error| cosmon_core::transport::TransportError::Io(error.to_string()))?;
        launch_option = format!(" --worker-launch '{}'", expected.replace('\'', "'\\''"));
    }
    if let Some(identity) = terminal_identity {
        let encoded = serde_json::to_string(identity)
            .map_err(|error| cosmon_core::transport::TransportError::Io(error.to_string()))?;
        launch_option = format!(
            "{launch_option} --terminal-identity '{}'",
            encoded.replace('\'', "'\\''")
        );
    }
    // `#{pane_dead_status}` is a tmux format that expands to the exit
    // status of the dead pane in the hook context. When tmux cannot
    // supply it (older versions, unusual pane types) the literal string
    // appears in argv — `cs harvest` treats any unparseable value as
    // "no information" and emits `exit_code = None`.
    let command = format!(
        "cd '{safe_repo}' && '{safe_bin}' harvest --molecule '{safe_mol}' \
         --from-pane-died --exit-code '#{{pane_dead_status}}'{launch_option} \
         >/dev/null 2>&1 || true"
    );
    backend.install_exit_hook(session_name, &command)
}

/// Emit a forensic `EventV2::SF6SupervisionSetupFailed` receipt to
/// the local events.jsonl when a post-spawn supervision step fails
/// after the worker has already produced a real artefact on disk.
///
/// Used exclusively from the `cs tackle` post-spawn pipeline — at the
/// moment, only the `install_pane_died_hook` failure path. The receipt
/// names the adapter and the specific hook that failed, plus a
/// truncated copy of the underlying error, so a later operator audit
/// can attribute drift between expected supervision coverage and
/// observed reality without re-running the call.
///
/// Best-effort: any I/O or serialise failure is silently swallowed
/// (same `trace-not-lock` discipline as the briefing seal — telemetry
/// failure must never block the hot path). The caller logs a user-
/// facing warning regardless of whether this event lands.
///
/// The `error` field is truncated to 500 bytes to keep events.jsonl
/// row sizes bounded; a 500-byte tail captures the actionable
/// classification (tmux error class, errno) without bloating the log.
fn emit_supervision_setup_failed_event(
    mol_id: &MoleculeId,
    wid: &WorkerId,
    adapter_name: &str,
    hook_name: &str,
    error: &str,
) {
    let events_path = cosmon_filestore::resolve_state_dir(None).join("events.jsonl");
    emit_supervision_setup_failed_event_to(
        &events_path,
        mol_id,
        wid,
        adapter_name,
        hook_name,
        error,
    );
}

/// Inner form of [`emit_supervision_setup_failed_event`] that takes the
/// events.jsonl path explicitly. Factored out so unit tests can point
/// at a temp directory without setting `COSMON_STATE_DIR` (env var
/// manipulation is global and racy under `cargo test --jobs N`).
///
/// `error` is truncated to 500 bytes — a 500-byte tail captures the
/// actionable classification (tmux error class, errno) without
/// bloating the events.jsonl row. The truncation is done on a UTF-8
/// boundary so the resulting string remains valid Rust `String`.
fn emit_supervision_setup_failed_event_to(
    events_path: &Path,
    mol_id: &MoleculeId,
    wid: &WorkerId,
    adapter_name: &str,
    hook_name: &str,
    error: &str,
) {
    let truncated_error = truncate_at_utf8_boundary(error, 500);
    let _ = cosmon_state::event_log::emit_one(
        events_path,
        cosmon_core::event_v2::EventV2::SF6SupervisionSetupFailed {
            mol_id: mol_id.clone(),
            worker_id: wid.clone(),
            adapter_name: adapter_name.to_owned(),
            hook_name: hook_name.to_owned(),
            error: truncated_error,
        },
        None,
    );
}

/// Truncate `s` to at most `max_bytes` bytes, falling back to the
/// nearest preceding UTF-8 char boundary. Appends `…` (single
/// codepoint, 3 bytes UTF-8) when truncation occurred so an audit can
/// tell at a glance that the field was clipped.
fn truncate_at_utf8_boundary(s: &str, max_bytes: usize) -> String {
    crate::text::truncate_bytes(s, max_bytes)
}

/// Undo every side-effect `cs tackle` has taken on the filesystem before
/// the fleet write lands. Used on the error paths between
/// `create_worktree` and the `with_fleet_lock` block where the spawn
/// itself failed (`spawn_and_prompt` returned `Err`) or the post-spawn
/// liveness re-check found a dead worker — i.e. the molecule never
/// produced any usable artefact and the on-disk side-effects are
/// strictly orphan state the operator would have to clean up by hand.
/// Symmetry on the failed-spawn path: tackle either commits everything
/// or nothing.
///
/// **Not** invoked when `install_harvest_hook` fails post-spawn — the
/// worker is alive and its work is real; see
/// [`emit_supervision_setup_failed_event`] and the
/// `2026-05-18-cleanup-preserve-on-success.md` chronicle for the
/// preserve-on-success contract.
///
/// All calls are best-effort. A cleanup failure MUST NOT shadow the
/// original error the caller is about to return — the operator needs to
/// see the spawn/readiness diagnostic, not a branch-delete failure.
fn cleanup_partial_tackle(
    backend: &dyn TransportBackend,
    wid: &cosmon_core::id::WorkerId,
    repo_root: &Path,
    worktree_path: &Path,
    branch_name: &str,
    no_worktree: bool,
) {
    // Failure cleanup must also reach dead or unlisted sessions. Keep the
    // backend's exact-name / bound-identity teardown authority intact.
    if !spawn_no_teardown(|k| std::env::var(k).ok()) {
        let _ = backend.terminate_session(wid.as_str());
    }
    cleanup_partial_worktree(repo_root, worktree_path, branch_name, no_worktree);
}

fn cleanup_partial_worktree(
    repo_root: &Path,
    worktree_path: &Path,
    branch_name: &str,
    no_worktree: bool,
) {
    if no_worktree {
        return;
    }
    let _ = std::process::Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "worktree",
            "remove",
            "--force",
            &worktree_path.to_string_lossy(),
        ])
        .output();
    let _ = std::process::Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "branch",
            "-D",
            branch_name,
        ])
        .output();
}

/// Default proof-of-life window for the spawn postcondition.
///
/// Widened from the historical 2 s to 12 s on 2026-06-02 after the
/// hosted tenant 503 was traced to a pure cold-start timing race: on a cold
/// container, claude's first TUI
/// frame — including the trust prompt, which **is** a recognised marker
/// (`readiness::TRUST_PROMPT_ALT`) — renders *after* 2 s, so the
/// postcondition timed out, tore the tmux session down, and surfaced as
/// `503 tackle_unavailable` at the adapter. The detector was never the
/// problem; the window was. The second-stage `wait_ready` budget is
/// already 30 s, so only this first proof-of-life gate was hardcoded
/// too tight. See ADR-093 (Alternative D, reversed by this evidence).
const DEFAULT_SPAWN_POSTCONDITION_SECS: u64 = 12;

/// Resolve the proof-of-life window from `COSMON_SPAWN_POSTCONDITION_SECS`,
/// falling back to [`DEFAULT_SPAWN_POSTCONDITION_SECS`].
///
/// A missing, empty, unparseable, or zero value yields the default —
/// the operator override can only *set* a positive window, never
/// disable the gate (a zero-length window would make every spawn fail).
/// `env_lookup` is injected so the resolution is unit-testable without
/// touching the process environment.
fn spawn_postcondition_window<F>(env_lookup: F) -> std::time::Duration
where
    F: Fn(&str) -> Option<String>,
{
    let secs = env_lookup("COSMON_SPAWN_POSTCONDITION_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_SPAWN_POSTCONDITION_SECS);
    std::time::Duration::from_secs(secs)
}

/// Whether a failed-spawn carcass should be **kept** for inspection
/// rather than torn down, controlled by `COSMON_SPAWN_NO_TEARDOWN`.
///
/// Debug affordance: when set to `1` / `true`,
/// `cs tackle` leaves the dead tmux pane in place on a spawn-postcondition
/// (or readiness) failure so the operator can run the `capture-pane`
/// hint already printed in the error message and see what the session
/// actually rendered. Off by default — production tear-down is the norm.
/// `env_lookup` is injected for the same testability reason as
/// [`spawn_postcondition_window`].
fn spawn_no_teardown<F>(env_lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup("COSMON_SPAWN_NO_TEARDOWN").is_some_and(|v| {
        let t = v.trim();
        t == "1" || t.eq_ignore_ascii_case("true")
    })
}

/// Tear down a failed-spawn carcass **unless** the operator asked to
/// keep it via `COSMON_SPAWN_NO_TEARDOWN` (see [`spawn_no_teardown`]).
///
/// Centralises the `terminate`-on-failure gesture so every claude-startup
/// failure path honours the debug affordance consistently.
fn maybe_terminate(backend: &TmuxBackend, wid: &cosmon_core::id::WorkerId) {
    if spawn_no_teardown(|k| std::env::var(k).ok()) {
        return;
    }
    let _ = backend.terminate_session(wid.as_str());
}

/// Poll the newly-spawned session at 200ms cadence within the proof-of-life
/// window ([`spawn_postcondition_window`], default
/// [`DEFAULT_SPAWN_POSTCONDITION_SECS`]) and require evidence that claude
/// actually printed something a live process would print.
///
/// The contract: we return `Ok(())` the first time we observe any of
/// `{Loading, TrustPrompt, Ready, Working, Blocked}`. We return `Err` if
/// the budget elapses with only `Dead` or `Unknown` observations.
///
/// Rationale: the pre-fix code slept 1s blindly and trusted
/// `spawn_claude`'s success as proof of a live worker. That is how the
/// surface lie happened — tmux spawned, claude exec failed silently
/// under `remain-on-exit`, the session became an `[exited]` carcass, and
/// the rest of tackle barrelled on to write `Running` to the surface.
/// This function is the structural counter-measure: it demands real
/// evidence before letting the caller proceed.
///
/// The window is env-configurable (`COSMON_SPAWN_POSTCONDITION_SECS`) and
/// defaults wide enough to clear a cold-container first-frame render —
/// see [`DEFAULT_SPAWN_POSTCONDITION_SECS`] for the tenant-demo
/// cold-start evidence that motivated widening it from 2 s.
fn observe_spawn_postcondition(
    backend: &TmuxBackend,
    wid: &cosmon_core::id::WorkerId,
) -> anyhow::Result<()> {
    use cosmon_transport::readiness::{poll_until_live, ClaudeTuiProbe, Liveness};
    // The postcondition is the substrate-agnostic "demand evidence of
    // liveness, no perturbation" poll (task-20260426-d781). The Claude-TUI
    // pane parse lives behind `ClaudeTuiProbe::observe`; this function only
    // owns the spawn-specific window and the operator-facing diagnostic.
    let window = spawn_postcondition_window(|k| std::env::var(k).ok());
    let probe = ClaudeTuiProbe;
    match poll_until_live(
        &probe,
        backend,
        wid,
        window,
        std::time::Duration::from_millis(200),
    ) {
        Ok(Liveness::Live) => Ok(()),
        // Dead / Indeterminate / a probe transport error all mean "no
        // evidence the worker came alive within the window" — the same
        // failed-spawn verdict the pre-refactor loop produced.
        Ok(other) => Err(anyhow::anyhow!(
            "cs tackle: spawn postcondition failed — session {} never \
             produced live-worker output within {}s (last verdict={other}). \
             Treating as a failed spawn; tearing down. Inspect with \
             `tmux -L {} capture-pane -pS - -t {}` (set \
             COSMON_SPAWN_NO_TEARDOWN=1 to keep the carcass; raise \
             COSMON_SPAWN_POSTCONDITION_SECS for slower cold starts)",
            wid.name(),
            window.as_secs(),
            backend.socket(),
            wid.name(),
        )),
        Err(e) => Err(anyhow::anyhow!(
            "cs tackle: spawn postcondition probe failed for session {}: {e}. \
             Inspect with `tmux -L {} capture-pane -pS - -t {}`",
            wid.name(),
            backend.socket(),
            wid.name(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve the absolute path to the `claude` binary.
fn which_claude() -> Option<String> {
    std::process::Command::new("which")
        .arg("claude")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Read a short tail of the worker's captured `stderr` for spawn diagnostics.
///
/// The worker `claude` is a detached tmux grand-child whose fd 2 is
/// redirected to `<mol_dir>/worker.stderr` (see
/// [`cosmon_cli::tackle_env::build_claude_command`]). When it dies at startup
/// — the Claude Code v2.x root/bypass refusal
/// (`console.error(…), process.exit(1)`) is the canonical case
/// (task-20260720-18bb / BUG #6) — the cause lands *there*, not in the pane
/// the readiness probe reads via `capture-pane`. Surfacing the last lines
/// turns an opaque "died during startup / status=unknown" into an actionable
/// message. Best-effort: a missing or unreadable file yields `None` so the
/// diagnostic degrades to the pane-inspection hint alone.
fn worker_stderr_tail(mol_state_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(mol_state_dir.join("worker.stderr")).ok()?;
    let tail: Vec<&str> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(6)
        .collect();
    if tail.is_empty() {
        return None;
    }
    // `tail` is newest-first; reverse back to chronological order.
    let lines: Vec<&str> = tail.into_iter().rev().collect();
    Some(lines.join(" | "))
}

/// What the pane was actually showing, as one quotable line.
///
/// A refusal that names no evidence costs a re-run: each of the four doors
/// behind noogram/cosmon#20 was diagnosed from a captured pane, and an
/// operator who is told only "did not reach a known state" has to go and
/// capture it again. So the diagnostic carries the pane's own words — the
/// difference between *five minutes* and *reproduce it yourself*.
///
/// Best-effort by construction: a session that has already died cannot be
/// captured, and that must never turn a truthful refusal into an error.
///
/// # Why the head and not only the tail
///
/// This used to quote the last six non-empty lines and nothing else, and on the
/// screen that actually blocks a container dispatch that is close to useless:
/// Claude Code's first-run theme wizard ends in a syntax-highlighting *code
/// sample*, so the refusal quoted `console.log("Hello, World!")` and never the
/// words `Let's get started.` — the operator was handed a puzzle instead of a
/// door name. These screens put their identity in the headline and their
/// mechanics at the foot, so the quote carries both ends and elides the middle.
fn pane_tail_quote(backend: &TmuxBackend, wid: &cosmon_core::id::WorkerId) -> Option<String> {
    /// Leading lines kept — enough for a banner plus the screen's own headline.
    const HEAD: usize = 2;
    /// Trailing lines kept — the selection cursor and whatever footer it wears.
    const TAIL: usize = 6;

    let raw = backend.capture_output(wid, 30).ok()?;
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    // Short enough to quote whole: eliding would only lose evidence.
    if lines.len() <= HEAD + TAIL {
        return Some(lines.join(" | "));
    }

    let head = lines[..HEAD].join(" | ");
    let tail = lines[lines.len() - TAIL..].join(" | ");
    Some(format!("{head} | … | {tail}"))
}

/// Default permission mode based on molecule kind.
fn default_permission_mode(_mol: &MoleculeData) -> &'static str {
    // All workers run in bypass mode for full autonomy.
    // The molecule kind and formula steps provide guardrails —
    // permission mode is not the right place to add friction.
    "bypassPermissions"
}

/// Resolve the absolute path to the global cosmon config,
/// `~/.config/cosmon/config.toml` (Q5a extension).
///
/// Honours `$COSMON_CONFIG_HOME` for test isolation, falling back to
/// `$HOME/.config` — the **same** convention as `security.toml` /
/// `galaxies.toml` / `daemons.toml` (`cs security`), deliberately
/// **not** `dirs::config_dir()` (which lands in
/// `~/Library/Application Support` on macOS) and **not**
/// [`cosmon_filestore::resolve_config_path`]'s `global_config_fallback`
/// (which points at `~/.cosmon/config.toml`, the walk-up terminus
/// reached *outside* a galaxy). This is the operator's machine-wide
/// adapter preference, a separate surface from the per-galaxy
/// `.cosmon/config.toml`.
pub(super) fn global_adapter_config_path() -> PathBuf {
    let config_home = std::env::var_os("COSMON_CONFIG_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config"),
        PathBuf::from,
    );
    config_home.join("cosmon").join("config.toml")
}

/// Parse **only** the `[adapters]` section of the global config at `path`,
/// if the file exists and is well-formed (Q5a extension).
///
/// Best-effort by construction: a missing file, an I/O error, or a TOML
/// parse failure all yield `None` so the resolver falls through to the
/// built-in `"local"` floor — a malformed global config must never abort
/// dispatch. A bespoke `#[derive(Deserialize)]` struct (rather than the
/// full [`cosmon_core::config::ProjectConfig`]) is used so unrelated
/// global-config sections are ignored and the `[project]` table is not
/// required.
fn load_global_adapters(path: &Path) -> Option<AdaptersConfig> {
    #[derive(serde::Deserialize)]
    struct GlobalAdaptersOnly {
        #[serde(default)]
        adapters: Option<AdaptersConfig>,
    }
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: GlobalAdaptersOnly = toml::from_str(&text).ok()?;
    parsed.adapters
}

/// The **strong cost-class** set for `adapter_name` (delib-20260704-b476 C4).
/// Delegates to the pure decision half in `cosmon_core::tackle_plan`.
fn adapter_strong_set(
    project_adapters: Option<&AdaptersConfig>,
    global_adapters: Option<&AdaptersConfig>,
    adapter_name: &str,
) -> Vec<String> {
    cosmon_core::tackle_plan::adapter_strong_set(project_adapters, global_adapters, adapter_name)
}

/// Fold the fleet `events.jsonl` into the strong-dispatch records the ceiling
/// counts (delib-20260704-b476 C4) — the `cs reconcile` idiom, never a mutable
/// counter file.
///
/// Reads every persisted [`EventV2::ModelSelected`](cosmon_core::event_v2::EventV2::ModelSelected)
/// that pinned a concrete model (`model: Some`) and projects it to a
/// [`DispatchRecord`](cosmon_core::model_budget::DispatchRecord). The floor
/// (`model: None`) is never strong, so it is skipped. Best-effort by
/// construction: a missing or unreadable log yields an empty vec (the ceiling
/// then sees zero prior strong dispatches and honours the pin) — the count is
/// telemetry-derived and must never abort a spawn because the log is unhappy.
/// Fold the local `events.jsonl` for the strong-dispatch records the ceiling
/// counts, distinguishing a **trustworthy absence** from an **unreadable** log.
///
/// A genuinely absent log (`NotFound` — a fresh galaxy that has never
/// dispatched) is `Ok(empty)`: a real zero the ceiling may trust. A log that
/// *exists but cannot be read/parsed* is `Err(())`: the count is unknown, and
/// the caller must map it to [`cosmon_core::model_budget::LocalHistory::Unavailable`]
/// so the budget gate **fails closed** rather than treating unknown history as
/// zero (the `unreadable → empty` bug, C3 of `delib-20260711-c6c8`).
fn load_strong_dispatch_records(
    state_dir: &Path,
) -> Result<Vec<cosmon_core::model_budget::DispatchRecord>, ()> {
    let path = cosmon_state::event_log::resolve_events_log_path(state_dir);
    let envelopes = match cosmon_state::event_log::read_all(&path) {
        Ok(envelopes) => envelopes,
        // A never-created log is a genuine zero, not an unreadable one.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        // The log exists but could not be read — unknown count, fail closed.
        Err(_) => return Err(()),
    };
    Ok(envelopes
        .into_iter()
        .filter_map(|env| match env.event {
            cosmon_core::event_v2::EventV2::ModelSelected {
                adapter_name,
                model: Some(model),
                selected_at,
                ..
            } => Some(cosmon_core::model_budget::DispatchRecord {
                adapter_name,
                model,
                selected_at,
            }),
            _ => None,
        })
        .collect())
}

/// Resolve the Worker-Spawn Port Adapter name (ADR-097 / C6; ADR-108 Q5a
/// chain). The chain now lives in `cosmon_core::tackle_plan`, where its
/// six levels are documented; this test-only wrapper keeps the historical
/// call shape for the regression tests below.
#[cfg(test)]
fn resolve_adapter_selection(
    flag: Option<&str>,
    formula_step_adapter: Option<(&str, &str, &str)>,
    env_default: Option<&str>,
    adapters_cfg: Option<&AdaptersConfig>,
    config_path: &Path,
    global_adapters_cfg: Option<&AdaptersConfig>,
    global_config_path: &Path,
) -> (String, AdapterSelectionSource) {
    cosmon_core::tackle_plan::resolve_adapter_selection(
        flag,
        formula_step_adapter,
        env_default,
        adapters_cfg,
        config_path,
        global_adapters_cfg,
        global_config_path,
    )
}

/// The model env tier of the resolution chain (delib-20260704-b476 C1):
/// `$COSMON_DEFAULT_MODEL` (the canonical name), else the legacy
/// `$ANTHROPIC_MODEL` (the carrier the rpp-adapter already exports from
/// `rpp.toml`'s `claude_model` pin, honoured for backward compatibility).
///
/// Returns `(value, var_name)` for the first set-and-non-empty var, or
/// `None`. Shared by `cs tackle`'s chain (which threads the var name into
/// the recorded source) and `cs resurrect` (which needs only the value, and
/// must keep honouring `$ANTHROPIC_MODEL` exactly as it did before C1 lifted
/// the inline env read out of `resolve_worker_model`).
pub(super) fn env_default_model() -> Option<(String, &'static str)> {
    std::env::var("COSMON_DEFAULT_MODEL")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|v| (v, "COSMON_DEFAULT_MODEL"))
        .or_else(|| {
            std::env::var("ANTHROPIC_MODEL")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|v| (v, "ANTHROPIC_MODEL"))
        })
}

/// Resolve the per-molecule **model** pin (delib-20260704-b476 C1) — the
/// model sibling of the adapter chain. The chain now lives in
/// `cosmon_core::tackle_plan`, where its six levels are documented; this
/// test-only wrapper keeps the historical call shape for the regression
/// tests below.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn resolve_model_selection(
    flag: Option<&str>,
    formula_step_model: Option<(&str, &str, &str)>,
    env_default: Option<(&str, &str)>,
    adapter_name: &str,
    adapters_cfg: Option<&AdaptersConfig>,
    config_path: &Path,
    global_adapters_cfg: Option<&AdaptersConfig>,
    global_config_path: &Path,
) -> (Option<String>, ModelSelectionSource) {
    cosmon_core::tackle_plan::resolve_model_selection(
        flag,
        formula_step_model,
        env_default,
        adapter_name,
        adapters_cfg,
        config_path,
        global_adapters_cfg,
        global_config_path,
    )
}

/// Resolve the per-Adapter [`LoopOwnership`] axis (ADR-103). The decision
/// lives in `cosmon_core::tackle_plan::resolve_loop_ownership`, which
/// returns any unknown-`ownership` warning as data; this test-only wrapper
/// keeps the historical print-and-return shape for the tests below.
#[cfg(test)]
fn resolve_loop_ownership(
    adapter_name: &str,
    from_validator: LoopOwnership,
    entry: Option<&AdapterEntry>,
) -> LoopOwnership {
    let (ownership, warning) =
        cosmon_core::tackle_plan::resolve_loop_ownership(adapter_name, from_validator, entry);
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    ownership
}

// ---------------------------------------------------------------------------
// Stress-test seal gate (ADR-085 §M4 — Layer 1 + bypass receipt)
// ---------------------------------------------------------------------------

/// Refuse `cs tackle` of a stress-test molecule that lacks the
/// pre-commitment seal (Layer 1 of ADR-085 §Decision §2). When
/// `bypass_seal` is true, mint a typed
/// [`BypassReceipt`](cosmon_core::molecule_class::BypassReceipt) +
/// [`EventV2::SealBypassed`](cosmon_core::event_v2::EventV2::SealBypassed)
/// instead of refusing.
///
/// # Errors
///
/// - Refuses with [`anyhow::Error`] wrapping
///   [`cosmon_runtime::guard::SealGuardError::SealMissing`] when the
///   stress-test seal is incomplete and `--bypass-seal` was not passed.
/// - Refuses if `--bypass-seal` was passed without a non-empty
///   `--bypass-reason` (the receipt must record *why*).
fn enforce_stress_test_seal(
    store: &FileStore,
    state_dir: &Path,
    mol: &MoleculeData,
    bypass_seal: bool,
    bypass_reason: Option<&str>,
) -> anyhow::Result<()> {
    use cosmon_runtime::guard::{check_prior_seal, emit_seal_bypassed, SealGuardError};

    if !mol.class.requires_seal() {
        return Ok(());
    }

    let mol_dir = store.molecule_dir(&mol.id);
    let events_path = cosmon_state::event_log::resolve_events_log_path(state_dir);
    // `force = bypass_seal` makes the guard return the report instead of
    // a refusal error; we still need the report's `missing_condition` to
    // stamp into the BypassReceipt for forensic accountability.
    let report = match check_prior_seal(mol, &mol_dir, &events_path, bypass_seal) {
        Ok(r) => r,
        Err(e) => return Err(anyhow::anyhow!("{e}")),
    };
    if report.is_sealed() {
        return Ok(());
    }

    // Reaching here ⇒ bypass_seal was true and the seal is incomplete.
    let reason = bypass_reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "--bypass-seal requires a non-empty --bypass-reason \"<…>\" \
                 (ADR-085 §3.5: silent overrides are forbidden)"
            )
        })?;

    let receipt = cosmon_core::molecule_class::BypassReceipt {
        molecule_id: mol.id.clone(),
        actor: "operator".to_owned(),
        reason: reason.to_owned(),
        bypassed_at: Utc::now(),
        frame_hash: hash_artifact(&mol_dir),
        bypassed_condition: report.missing_condition().to_owned(),
    };
    let receipt_json = serde_json::to_vec_pretty(&receipt)
        .map_err(|e| anyhow::anyhow!("failed to serialize BypassReceipt: {e}"))?;
    let receipt_path = mol_dir.join("bypass-receipt.json");
    std::fs::write(&receipt_path, &receipt_json)
        .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", receipt_path.display()))?;
    let receipt_b3 = cosmon_hash::Hash::of_bytes(&receipt_json).to_hex();

    // Defensive: a write failure here would mean the operator sees
    // refusal even though they passed --bypass-seal. emit_seal_bypassed
    // refuses a blank reason; we already validated, so the unwrap-on-Ok
    // is sound.
    let _ = emit_seal_bypassed(&events_path, &mol.id, receipt_b3, reason)
        .map_err(|e| anyhow::anyhow!("failed to emit SealBypassed: {e}"))?;

    eprintln!(
        "warning: cs tackle bypassed stress-test seal on {} \
         (condition={}); BypassReceipt written to {}",
        mol.id,
        report.missing_condition(),
        receipt_path.display()
    );
    // Suppress unused-import lint when SealGuardError is matched only
    // for its From impl path. Reference it explicitly.
    let _: Option<SealGuardError> = None;
    Ok(())
}

/// BLAKE3 hash of `frame.md` if present, else `briefing.md`, else the
/// 64-zero sentinel. The frame artefact distinguishes a bypass that
/// knew the framing from one that pre-dated framing entirely (ADR-085
/// §3.5 — `frame_hash` is forensic, not load-bearing).
fn hash_artifact(mol_dir: &Path) -> String {
    for name in ["frame.md", "briefing.md"] {
        if let Ok(bytes) = std::fs::read(mol_dir.join(name)) {
            return cosmon_hash::Hash::of_bytes(&bytes).to_hex();
        }
    }
    "0".repeat(64)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod issue61_pressure_check {
    /// Falsifier 5 — the pressure check fires **before** the spawn.
    ///
    /// Asserted on source order because the property is an ordering, and the
    /// only alternative — driving a real dispatch — needs tmux and a live
    /// adapter, which is exactly the thing that is not running when this
    /// matters. The two anchors are the call itself and the worktree
    /// creation it must precede; moving either past the other fails here.
    #[test]
    fn the_pressure_check_precedes_worktree_creation() {
        let src = include_str!("tackle.rs");
        let check = src
            .find("run_pressure_check(ctx, &store, &repo_root);")
            .expect("the pressure check must be called from the dispatch path");
        let create = src
            .find("create_worktree(&repo_root, &wt_dir, &branch_name, start_point.as_deref())?;")
            .expect("the dispatch path must still create the worktree");
        assert!(
            check < create,
            "the pressure check must run before the worktree it makes room for"
        );
    }

    /// …and it may never reach durable content. `cs tackle` does not name
    /// `durable_eligibility`, `advisory_durable_paths` or any whole-worktree
    /// removal at all: the tier-1 limit is a fact about this file, not a
    /// promise in a comment (ADR-178).
    #[test]
    fn the_dispatch_path_never_names_the_durable_predicate() {
        // Comments are excluded: a doc link that *names* the predicate to say
        // this file must not call it is documentation, not a call. What is
        // scanned is the code.
        let src: String = include_str!("tackle.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let src = src.as_str();
        for forbidden in [
            ["durable", "eligibility"].join("_"),
            ["advisory", "durable", "paths"].join("_"),
            ["durable", "advisory"].join("_"),
            ["remove", "dir", "all"].join("_"),
        ] {
            let hits = src.matches(forbidden.as_str()).count();
            assert_eq!(
                hits, 0,
                "cs tackle must not reach `{forbidden}` — the pressure check \
                 governs the derived tier only"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    mod failure_revision;
    mod terminal_writers;
    mod worker_transport;

    use std::collections::HashMap;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use chrono::Utc;
    use cosmon_core::id::{FleetId, FormulaId, MoleculeId};
    use cosmon_core::kind::MoleculeKind;
    use cosmon_core::molecule::MoleculeStatus;
    use cosmon_filestore::FileStore;
    use cosmon_runtime::dispatch_ledger::register_tackle_worker;
    use cosmon_state::{MoleculeData, StateStore};
    use cosmon_transport::demote_provisioning::{path_usable_by_uid, RequiredAccess};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn gate_failure_records_utf8_tail_and_persists_collapsed_state() -> anyhow::Result<()> {
        for leading in ["é", "👻"] {
            let (_tmp, state_dir) = make_store();
            let store = FileStore::new(&state_dir);
            let mut mol = sample_molecule("task-20261212-abcd", MoleculeStatus::Running);
            store.save_molecule(&mol.id, &mol)?;
            let events_path = state_dir.join("events.jsonl");
            let ctx = Context {
                verbose: false,
                json: false,
                config: Some(state_dir),
            };
            let formula = Formula::parse(
                "formula = 'utf8-gate'\n[[steps]]\nid = 'check'\ntitle = 'Check'\ncommand = 'false'\n",
            )?;
            let ending = "a".repeat(499);
            let stderr = format!("{leading}{ending}");
            let id = mol.id.clone();
            handle_gate_failure(
                &ctx,
                &store,
                &events_path,
                &id,
                &mut mol,
                &formula.steps[0],
                7,
                &stderr,
                false,
                &std::time::Duration::from_secs(1),
                30,
            )?;
            assert_eq!(store.load_molecule(&id)?.status, MoleculeStatus::Collapsed);
            let events = cosmon_state::event_log::read_all(&events_path)?;
            let tail = events.iter().find_map(|envelope| match &envelope.event {
                cosmon_core::event_v2::EventV2::GateFailed {
                    stderr_tail,
                    exit_code: 7,
                    ..
                } => Some(stderr_tail.as_str()),
                _ => None,
            });
            assert_eq!(tail, Some(ending.as_str()));
            assert!(tail.is_some_and(|s| s.len() <= 500 && stderr.ends_with(s)));
        }
        Ok(())
    }

    #[test]
    fn tackle_launch_recognises_codex_update_dialogue_before_briefing() {
        use cosmon_core::dialogue::DialogueClass;
        use cosmon_transport::mock::MockBackend;
        use std::cell::Cell;

        let backend = MockBackend::new();
        let agent = cosmon_core::transport::AgentDefinition {
            id: cosmon_core::id::AgentId::new("codex-launch-a85").unwrap(),
            role: cosmon_core::agent::AgentRole::Implementation,
            command: "codex".to_owned(),
            args: vec![],
            cwd: None,
        };
        let config = cosmon_core::transport::RuntimeConfig::default();
        let wid = backend.spawn(&agent, &config).unwrap().id;
        for (pane, expected) in [
            (
                "Update available! 0.154.0 → 0.157.0\nPress enter to update",
                Some(DialogueClass::Unknown),
            ),
            (
                "Select Reasoning Level for model\n› 1. Medium\n  2. High",
                Some(DialogueClass::Unknown),
            ),
            (
                "Approaching rate limits\nSwitch to a lower credit usage model?\n› 1. Switch",
                Some(DialogueClass::MoneyStake),
            ),
            (
                "Update ran successfully! Please restart.\n› Ask codex to do anything",
                None,
            ),
            (
                "Update ran successfully! Please restart.\nSelect Reasoning Level for model\n› 1. Medium",
                Some(DialogueClass::Unknown),
            ),
        ] {
            backend.set_canned_output(pane);
            let sends = Cell::new(0);
            let finding = codex_launch_before_briefing(&backend, &wid,
                cosmon_core::config::CodexUpdatePolicy::Operator,
                &cosmon_core::injection::InjectionProvenance::unattributed(),
                || Ok(()), || {
                sends.set(sends.get() + 1);
                Ok(())
            })
            .unwrap();
            assert_eq!(finding.map(|scan| scan.class), expected, "pane: {pane}");
            assert_eq!(sends.get(), usize::from(expected.is_none()), "pane: {pane}");
        }
    }

    #[test]
    fn default_codex_update_menu_is_accepted_before_briefing() {
        use cosmon_transport::mock::{MockBackend, MockCall};
        let backend = MockBackend::new();
        let agent = cosmon_core::transport::AgentDefinition {
            id: cosmon_core::id::AgentId::new("codex-update-default").unwrap(),
            role: cosmon_core::agent::AgentRole::Implementation,
            command: "codex".to_owned(),
            args: vec![],
            cwd: None,
        };
        let wid = backend
            .spawn(&agent, &cosmon_core::transport::RuntimeConfig::default())
            .unwrap()
            .id;
        backend.set_canned_output(include_str!(
            "../../../../tests/fixtures/codex-update-menu-real.txt"
        ));
        assert_eq!(
            codex_launch_dialogue(&backend, &wid)
                .unwrap()
                .map(|scan| scan.class),
            Some(cosmon_core::dialogue::DialogueClass::Unknown)
        );
        let pane = backend.capture_output(&wid, 40).unwrap();
        let acted = select_codex_update_menu(
            &backend,
            &wid,
            &pane,
            cosmon_core::config::CodexUpdatePolicy::Auto,
            &cosmon_core::injection::InjectionProvenance::unattributed(),
        )
        .unwrap();
        assert!(acted);
        let keys: Vec<_> = backend
            .calls()
            .iter()
            .filter_map(|call| match call {
                MockCall::MenuDirection { down, .. } => Some(if *down { "Down" } else { "Up" }),
                MockCall::SendInput { input, .. } if input.is_empty() => Some("Enter"),
                _ => None,
            })
            .collect();
        assert_eq!(keys, ["Enter"]);
    }

    #[test]
    fn launch_restart_notice_restarts_before_delivering_brief() {
        use cosmon_transport::mock::MockBackend;
        use std::cell::RefCell;
        let backend = MockBackend::new();
        let agent = cosmon_core::transport::AgentDefinition {
            id: cosmon_core::id::AgentId::new("codex-restart-launch").unwrap(),
            role: cosmon_core::agent::AgentRole::Implementation,
            command: "codex".to_owned(),
            args: vec![],
            cwd: None,
        };
        let wid = backend
            .spawn(&agent, &cosmon_core::transport::RuntimeConfig::default())
            .unwrap()
            .id;
        backend.set_canned_output("Update ran successfully! Please restart Codex");
        let actions = RefCell::new(Vec::new());
        let finding = codex_launch_before_briefing(
            &backend,
            &wid,
            cosmon_core::config::CodexUpdatePolicy::Auto,
            &cosmon_core::injection::InjectionProvenance::unattributed(),
            || {
                actions.borrow_mut().push("restart");
                Ok(())
            },
            || {
                actions.borrow_mut().push("brief");
                Ok(())
            },
        )
        .unwrap();
        assert!(finding.is_none());
        assert_eq!(*actions.borrow(), ["restart", "brief"]);
    }

    #[test]
    fn codex_update_skip_moves_to_skip_and_operator_sends_nothing() {
        use cosmon_transport::mock::{MockBackend, MockCall};
        let pane = include_str!("../../../../tests/fixtures/codex-update-menu-real.txt");
        let backend = MockBackend::new();
        let agent = cosmon_core::transport::AgentDefinition {
            id: cosmon_core::id::AgentId::new("codex-update-choice").unwrap(),
            role: cosmon_core::agent::AgentRole::Implementation,
            command: "codex".to_owned(),
            args: vec![],
            cwd: None,
        };
        let wid = backend
            .spawn(&agent, &cosmon_core::transport::RuntimeConfig::default())
            .unwrap()
            .id;
        backend.set_canned_output(pane);
        let stamp = cosmon_core::injection::InjectionProvenance::unattributed();
        assert!(!select_codex_update_menu(
            &backend,
            &wid,
            pane,
            cosmon_core::config::CodexUpdatePolicy::Operator,
            &stamp
        )
        .unwrap());
        assert!(!backend.calls().iter().any(|call| matches!(
            call,
            MockCall::SendInput { .. } | MockCall::MenuDirection { .. }
        )));
        assert!(select_codex_update_menu(
            &backend,
            &wid,
            pane,
            cosmon_core::config::CodexUpdatePolicy::Skip,
            &stamp
        )
        .unwrap());
        let calls = backend.calls();
        let keys: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                MockCall::MenuDirection { down, .. } => Some(if *down { "Down" } else { "Up" }),
                MockCall::SendInput { input, .. } if input.is_empty() => Some("Enter"),
                _ => None,
            })
            .collect();
        assert_eq!(keys, ["Down", "Enter"]);
        let skip_selected = "Update available! 0.159.0 → 0.159.2\n  1. Update\n› 2. Skip";
        backend.set_canned_output(skip_selected);
        assert!(select_codex_update_menu(
            &backend,
            &wid,
            skip_selected,
            cosmon_core::config::CodexUpdatePolicy::Auto,
            &stamp
        )
        .unwrap());
        let keys: Vec<_> = backend
            .calls()
            .iter()
            .filter_map(|call| match call {
                MockCall::MenuDirection { down, .. } => Some(if *down { "Down" } else { "Up" }),
                MockCall::SendInput { input, .. } if input.is_empty() => Some("Enter"),
                _ => None,
            })
            .collect();
        assert_eq!(keys, ["Down", "Enter", "Up", "Enter"]);
        backend.set_canned_output("Select Reasoning Level\n› 1. Medium\n  2. High");
        assert!(!select_codex_update_menu(
            &backend,
            &wid,
            "Select Reasoning Level\n› 1. Medium\n  2. High",
            cosmon_core::config::CodexUpdatePolicy::Auto,
            &stamp
        )
        .unwrap());
        assert_eq!(
            backend
                .calls()
                .iter()
                .filter(|call| matches!(
                    call,
                    MockCall::SendInput { .. } | MockCall::MenuDirection { .. }
                ))
                .count(),
            4
        );
    }

    #[test]
    fn codex_update_policy_changes_only_the_worker_launch_argv() {
        use super::super::codex_update::UpdateOutcome;
        use cosmon_core::config::CodexUpdatePolicy as Policy;
        let pinned = vec!["-c".to_owned(), "model_reasoning_effort=high".to_owned()];
        assert_eq!(
            codex_update_launch_args(&pinned, Policy::Auto, &UpdateOutcome::Unchanged),
            pinned
        );
        assert_eq!(
            codex_update_launch_args(&pinned, Policy::Operator, &UpdateOutcome::Unchanged),
            pinned
        );
        let skip = codex_update_launch_args(&pinned, Policy::Skip, &UpdateOutcome::Unchanged);
        assert_eq!(&skip[..2], &pinned);
        assert_eq!(&skip[2..], ["-c", "check_for_update_on_startup=false"]);
        let updated = UpdateOutcome::Updated {
            from: "1".to_owned(),
            to: "2".to_owned(),
        };
        assert_eq!(
            codex_update_launch_args(&pinned, Policy::Auto, &updated),
            skip
        );
    }

    /// COSMON #90 — the writer half of the retackle lease. `acquire` must
    /// write a marker `cosmon_core::retackle_lease` reads back as fresh, and
    /// dropping the guard must remove it — the RAII half that releases the
    /// lease on every `run` return path, success or error, without each
    /// return site having to remember to clean up.
    #[test]
    fn retackle_lease_writes_a_fresh_marker_and_drop_removes_it() {
        let tmp = TempDir::new().unwrap();
        let mol_dir = tmp.path().join("molecules").join("cs-20260927-lea3");
        let lease_path = cosmon_core::retackle_lease::lease_path(&mol_dir);
        assert!(!lease_path.exists());

        let before = Utc::now();
        let lease = RetackleLease::acquire(&mol_dir).unwrap();
        assert!(lease_path.exists());

        let written_at = std::fs::read_to_string(&lease_path).unwrap();
        let written_at = chrono::DateTime::parse_from_rfc3339(written_at.trim())
            .unwrap()
            .with_timezone(&Utc);
        assert!(written_at >= before);
        assert!(cosmon_core::retackle_lease::is_fresh(
            written_at,
            Utc::now()
        ));

        drop(lease);
        assert!(
            !lease_path.exists(),
            "dropping the lease guard must remove the marker file"
        );
    }

    #[test]
    fn dispatch_claim_waits_then_names_the_winning_worker_adapter_and_model() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let pending = sample_molecule("task-20260928-a119", MoleculeStatus::Pending);
        store.save_molecule(&pending.id, &pending).unwrap();

        let first_claim = store.acquire_dispatch_lock(&pending.id).unwrap();
        let (attempted_tx, attempted_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let other_store = store.clone();
        let stale_snapshot = pending.clone();
        let loser = std::thread::spawn(move || {
            attempted_tx.send(()).unwrap();
            let _claim = other_store
                .acquire_dispatch_lock(&stale_snapshot.id)
                .unwrap();
            let result = refresh_after_dispatch_claim(
                &other_store,
                &stale_snapshot,
                false,
                &cosmon_core::tackle::TackledBy::Human,
            )
            .map(|_| String::new())
            .unwrap_or_else(|error| error.to_string());
            result_tx.send(result).unwrap();
        });
        attempted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(result_rx.recv_timeout(Duration::from_millis(50)).is_err());

        let worker = WorkerId::new("winning-worker").unwrap();
        let mut winner = pending;
        winner.status = MoleculeStatus::Running;
        winner.bind_process(
            cosmon_core::process::MoleculeProcess::new(worker, "winning-worker".to_owned())
                .with_adapter_name("local")
                .with_model(Some("model-pinned")),
        );
        store.save_molecule(&winner.id, &winner).unwrap();
        drop(first_claim);

        let error = result_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        loser.join().unwrap();
        assert!(error.contains("winning-worker"), "{error}");
        assert!(error.contains("local"), "{error}");
        assert!(error.contains("model-pinned"), "{error}");
    }

    #[test]
    fn resident_rechecks_pilot_hold_after_dispatch_claim() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let pending = sample_molecule("task-20260928-b119", MoleculeStatus::Pending);
        store.save_molecule(&pending.id, &pending).unwrap();
        let mut claimed = pending.clone();
        claimed
            .tags
            .insert(cosmon_core::tag::Tag::new("hold:pilot").unwrap());
        store.save_molecule(&claimed.id, &claimed).unwrap();

        let _claim = store.acquire_dispatch_lock(&pending.id).unwrap();
        let error = refresh_after_dispatch_claim(
            &store,
            &pending,
            false,
            &cosmon_core::tackle::TackledBy::runtime(42),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("pilot holds"), "{error}");
        assert_eq!(
            store.load_molecule(&pending.id).unwrap().status,
            MoleculeStatus::Pending
        );
    }

    #[test]
    fn second_tackle_refuses_running_molecule_without_process() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let pending = sample_molecule("task-20260928-c119", MoleculeStatus::Pending);
        store.save_molecule(&pending.id, &pending).unwrap();
        let mut running = pending.clone();
        running.status = MoleculeStatus::Running;
        store.save_molecule(&running.id, &running).unwrap();

        let _claim = store.acquire_dispatch_lock(&pending.id).unwrap();
        let error = refresh_after_dispatch_claim(
            &store,
            &pending,
            false,
            &cosmon_core::tackle::TackledBy::Human,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("already running"), "{error}");
    }

    #[test]
    fn issue122_purged_worker_leaves_existing_worktree_admissible_to_force_tackle() {
        let (tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mut running = sample_molecule("task-20260929-1223", MoleculeStatus::Running);
        running.current_step = 1;
        let worker_id = cosmon_core::id::WorkerId::new("w-issue122").unwrap();
        running.assigned_worker = Some(worker_id.clone());
        store.save_molecule(&running.id, &running).unwrap();
        let worktree = tmp.path().join(".worktrees").join(running.id.as_str());
        std::fs::create_dir_all(&worktree).unwrap();

        let mut fleet = cosmon_state::Fleet::new();
        let mut worker = cosmon_state::WorkerData::new(
            worker_id.clone(),
            cosmon_core::id::AgentId::new("a").unwrap(),
            cosmon_core::agent::AgentRole::Implementation,
            cosmon_core::clearance::Clearance::Write,
            cosmon_core::worker::WorkerStatus::Active,
        );
        worker.desired = cosmon_core::worker::DesiredState::Running;
        worker.current_molecule = Some(running.id.clone());
        fleet.workers.insert(worker_id.clone(), worker);
        store.save_fleet(&fleet).unwrap();
        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        super::super::purge::run(
            &ctx,
            &super::super::purge::Args {
                worker: Some(worker_id.to_string()),
                force: false,
                status: None,
                role: None,
                allow_unharvested: true,
                worktrees: false,
                sessions: false,
                dry_run: false,
            },
        )
        .unwrap();

        let _claim = store.acquire_dispatch_lock(&running.id).unwrap();
        let resumed = refresh_after_dispatch_claim(
            &store,
            &running,
            true,
            &cosmon_core::tackle::TackledBy::Human,
        )
        .unwrap();
        assert_eq!(resumed.status, MoleculeStatus::Running);
        assert_eq!(resumed.current_step, 1);
        assert!(worktree.is_dir());
        assert!(store.load_fleet().unwrap().workers.is_empty());
    }

    #[test]
    fn if_needed_compares_only_what_the_caller_passed() {
        let process = cosmon_core::process::MoleculeProcess::new(
            cosmon_core::id::WorkerId::new("w-1").unwrap(),
            "w-1".to_owned(),
        )
        .with_adapter_name("claude")
        .with_model(Some("m-1"));
        use IfNeededVerdict::*;
        assert_eq!(
            if_needed_verdict(&process, None, None, true),
            AlreadyDispatched
        );
        assert_eq!(
            if_needed_verdict(&process, Some("claude"), Some("m-1"), true),
            AlreadyDispatched
        );
        assert_eq!(
            if_needed_verdict(&process, Some("codex"), None, true),
            Mismatch
        );
        assert_eq!(
            if_needed_verdict(&process, None, Some("m-2"), true),
            Mismatch
        );
        assert_eq!(if_needed_verdict(&process, None, None, false), DeadWorker);
        assert_eq!(
            if_needed_verdict(&process, Some("codex"), None, false),
            Mismatch
        );
    }

    /// COSMON #90 — the end-to-end shape of the fix: a *live* session torn
    /// down under `--force` must be protected by a fresh lease for the whole
    /// width of the teardown, and the lease must be gone once the caller
    /// (`run`) is done with it.
    ///
    /// Drives `reclaim_session_if_present` — the exact function `run` (step
    /// 8) delegates its whole reclaim decision to, `already_running` included
    /// — against `MockBackend` (the same injectable transport double
    /// `cmd::patrol`'s tests already use for `TransportBackend`-generic
    /// logic) rather than a real tmux server, with a session actually
    /// registered alive on it first so the reclaim has a live pane to kill.
    /// The `on_teardown` hook fires from *inside* the reclaim, once the old
    /// session is confirmed torn down but before the lease is released — the
    /// exact moment `cs patrol`'s orphan sweep would otherwise race it — so
    /// this asserts the lease from the same vantage point the race actually
    /// occurs at, not merely before/after the call. Driving the decision
    /// function itself (not the inner `reclaim_live_session_under_lease`
    /// directly) means a mutation to the `already_running` gate — e.g.
    /// silently disabling it — is a real, non-vacuous test failure here.
    #[test]
    fn forced_reclaim_holds_the_lease_across_the_teardown() {
        use cosmon_core::id::AgentId;
        use cosmon_core::transport::{AgentDefinition, RuntimeConfig, TransportBackend as _};
        use cosmon_transport::MockBackend;

        let tmp = TempDir::new().unwrap();
        let mol_id = MoleculeId::new("cs-20260927-race1").unwrap();
        let mol_dir = tmp.path().join("molecules").join(mol_id.as_str());
        let lease_path = cosmon_core::retackle_lease::lease_path(&mol_dir);
        let session_name = "cs-20260927-race1-w";

        let backend = MockBackend::new();
        backend
            .spawn(
                &AgentDefinition {
                    id: AgentId::new(session_name).unwrap(),
                    role: AgentRole::Implementation,
                    command: "claude".to_owned(),
                    args: Vec::new(),
                    cwd: None,
                },
                &RuntimeConfig::default(),
            )
            .unwrap();
        assert!(
            backend
                .is_alive(&cosmon_core::id::WorkerId::new(session_name).unwrap())
                .unwrap(),
            "fixture must start with a live session for the reclaim to kill"
        );

        let observed_during_teardown = std::cell::Cell::new(None);
        let lease = reclaim_session_if_present(
            &backend,
            true, // session_present
            true, // already_running — the forced-live-reclaim case
            session_name,
            "cosmon-test-socket",
            &mol_id,
            &mol_dir,
            || {
                let fresh = std::fs::read_to_string(&lease_path).ok().is_some_and(|s| {
                    chrono::DateTime::parse_from_rfc3339(s.trim())
                        .ok()
                        .is_some_and(|written_at| {
                            cosmon_core::retackle_lease::is_fresh(
                                written_at.with_timezone(&Utc),
                                Utc::now(),
                            )
                        })
                });
                observed_during_teardown.set(Some(fresh));
            },
        )
        .unwrap();

        assert_eq!(
            observed_during_teardown.get(),
            Some(true),
            "the lease must exist and be fresh at the moment the old session \
             is confirmed torn down"
        );
        assert!(
            !backend
                .is_alive(&cosmon_core::id::WorkerId::new(session_name).unwrap())
                .unwrap(),
            "the old session must actually be dead by the time the hook fires"
        );
        let lease =
            lease.expect("the live-reclaim case (already_running=true) must return a held lease");
        assert!(
            lease_path.exists(),
            "the lease is still held by the caller after the reclaim returns"
        );

        drop(lease);
        assert!(
            !lease_path.exists(),
            "the lease must be gone once the caller is done with it (`run` \
             returning drops it on every path, success or error)"
        );
    }

    // ── COSMON-DEV #20 defect A2: no live cognition before the refuse ──
    //
    // `resolve_model` here stands in for the real `resolve_worker_model`,
    // whose first act is `probe_claude_model` → `claude --model <m> -p ping`
    // via `Command::spawn()`. Counting its invocations is counting live,
    // paid Claude processes. The seam exists precisely so this is observable
    // from a test that is not root and spawns nothing.

    /// A scratch worktree the demote target can genuinely use, and that
    /// target's uid.
    ///
    /// The ordering tests below need a demote that actually **proceeds**, so
    /// the provisioning checks must pass for real. Since issue #20 those checks
    /// run *after* the port chowns the worktree to the target — which is the
    /// whole fix — but a chown only lands when the process may perform it. So:
    /// on an ordinary (non-root) test host the target is the scratch dir's own
    /// owner, and the chown is a no-op the checks then approve; on a root host
    /// the target is the conventional worker uid and the chown is performed for
    /// real, which is the production shape. Either way nothing is faked and the
    /// guard is never bypassed.
    fn demotable_scratch() -> (TempDir, u32, DemoteResources) {
        let tmp = TempDir::new().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let owner = std::fs::metadata(tmp.path()).unwrap().uid();
        let target = if owner == 0 {
            cosmon_core::root_spawn_policy::CONVENTIONAL_WORKER_UID
        } else {
            owner
        };
        let resources = DemoteResources::for_dispatch(tmp.path(), vec![], None, vec![], None);
        (tmp, target, resources)
    }

    /// Under a root dispatcher with demotion disabled (`COSMON_WORKER_UID=off`
    /// and friends), the pre-flight must refuse having spawned NOTHING
    /// cognitive. Before the fix the probe ran first, so a root `claude`
    /// process existed before cosmon declined.
    #[test]
    fn root_refuse_spawns_no_cognitive_probe() {
        let probes = std::cell::Cell::new(0_u32);
        let outcome =
            preflight_root_then_model(0, None, &DemoteResources::default(), |_identity| {
                probes.set(probes.get() + 1);
                Ok(Some("claude-fable-5".to_owned()))
            })
            .expect("a refusal is an outcome, not an error");
        assert_eq!(
            probes.get(),
            0,
            "a live claude process ran as root before the refusal"
        );
        assert_eq!(
            outcome,
            SpawnPreflight::Refused(
                cosmon_core::root_spawn_policy::RootRefusalReason::NoNonRootTarget
            )
        );
    }

    /// The root door, end to end through the ordered pre-flight: a root
    /// dispatcher with a perfectly good demote target is **refused**, typed,
    /// and nothing cognitive runs.
    ///
    /// Red before the refusal landed: this returned
    /// `Proceed { decision: Demote { to_uid: target } }` after chowning the
    /// scratch worktree away to that uid. The reason it is refused is not that
    /// the target is unreachable — it is reachable, `demotable_scratch` makes
    /// sure of it — but that making the demotion *work* means handing that uid
    /// the repository's shared object store and shared refs. See
    /// `cosmon_core::root_spawn_policy::decide_root_spawn`.
    #[test]
    fn root_dispatch_with_a_good_target_refuses_and_runs_no_cognition() {
        let (_tmp, target, resources) = demotable_scratch();
        let probes = std::cell::Cell::new(0_u32);
        let outcome = preflight_root_then_model(0, Some(target), &resources, |_identity| {
            probes.set(probes.get() + 1);
            Ok(Some("probed-fallback".to_owned()))
        })
        .expect("a refusal is an outcome, not an error");

        assert_eq!(
            outcome,
            SpawnPreflight::Refused(
                cosmon_core::root_spawn_policy::RootRefusalReason::DemoteSharesRepositoryStorage {
                    uid: target,
                },
            ),
        );
        assert_eq!(
            probes.get(),
            0,
            "a live claude process ran before the refusal",
        );
    }

    /// The refusal does not depend on what the paths look like — it precedes
    /// the question.
    ///
    /// Same dispatch twice, once with a state dir the target can write and once
    /// with one it cannot. Both refuse, with the *same* reason. This is what
    /// "refuse the path" means as opposed to "refuse this instance of it": the
    /// `UnprovisionedTarget` verdict is no longer reachable from this funnel,
    /// because nothing gets far enough to `stat` anything. That verdict keeps
    /// its own coverage in `root_spawn_policy` and `demote_provisioning`, where
    /// the dormant arm is entered explicitly.
    #[test]
    fn the_root_refusal_precedes_any_look_at_the_paths() {
        for reachable in [true, false] {
            let tmp = TempDir::new().unwrap();
            let state = tmp.path().join(".cosmon");
            std::fs::create_dir_all(&state).unwrap();
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
            let mode = if reachable { 0o700 } else { 0o500 };
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(mode)).unwrap();
            let target = std::fs::metadata(tmp.path()).unwrap().uid();

            let probes = std::cell::Cell::new(0_u32);
            let outcome = preflight_root_then_model(
                0,
                Some(target),
                &DemoteResources::for_dispatch(tmp.path(), vec![state.clone()], None, vec![], None),
                |_| {
                    probes.set(probes.get() + 1);
                    Ok(Some("claude-fable-5".to_owned()))
                },
            )
            .expect("a refusal is an outcome, not an error");

            assert_eq!(
                outcome,
                SpawnPreflight::Refused(
                    cosmon_core::root_spawn_policy::RootRefusalReason::DemoteSharesRepositoryStorage {
                        uid: target,
                    },
                ),
                "state dir reachable={reachable}: the reason must not vary with \
                 the paths, because the paths are never consulted",
            );
            assert_eq!(probes.get(), 0, "state dir reachable={reachable}");
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    /// A dead model chain cannot turn the refusal into an error.
    ///
    /// The resolver here fails for every identity. If the gate ever ran it
    /// before deciding, this would be `Err` instead of a typed refusal — and an
    /// operator would get "no reachable model" for a dispatch that was going to
    /// be declined on security grounds whatever the model chain said.
    #[test]
    fn a_dead_model_chain_does_not_mask_the_root_refusal() {
        let (_tmp, target, resources) = demotable_scratch();
        let outcome = preflight_root_then_model(0, Some(target), &resources, |_identity| {
            Err(anyhow::anyhow!("no reachable model"))
        })
        .expect("the refusal must win over the model chain");
        assert!(matches!(
            outcome,
            SpawnPreflight::Refused(
                cosmon_core::root_spawn_policy::RootRefusalReason::DemoteSharesRepositoryStorage { .. }
            ),
        ));
    }

    /// The entire non-root fleet path is unchanged: the probe runs exactly
    /// once, as the dispatcher, and its verdict — not the raw pin — is what the
    /// worker spawns on.
    #[test]
    fn non_root_probes_once_and_spawns_on_the_probed_model() {
        use cosmon_core::root_spawn_policy::PreflightIdentity;

        let probes = std::cell::Cell::new(0_u32);
        let seen = std::cell::Cell::new(None);
        let outcome =
            preflight_root_then_model(1000, Some(10001), &DemoteResources::default(), |identity| {
                probes.set(probes.get() + 1);
                seen.set(Some(identity));
                Ok(Some("probe-selected".to_owned()))
            })
            .expect("non-root proceeds");
        assert_eq!(probes.get(), 1);
        assert_eq!(seen.get(), Some(PreflightIdentity::AsIs));
        assert_eq!(
            outcome,
            SpawnPreflight::Proceed {
                decision: cosmon_core::root_spawn_policy::RootSpawnDecision::SpawnAsIs,
                model: Some("probe-selected".to_owned()),
            }
        );
    }

    /// A model-resolution failure on the non-root path still propagates —
    /// the ordering fix must not swallow the "no reachable model" abort that
    /// keeps a doomed worker from being spawned at all.
    #[test]
    fn non_root_model_failure_still_aborts() {
        let outcome = preflight_root_then_model(
            1000,
            Some(10001),
            &DemoteResources::default(),
            |_identity| Err(anyhow::anyhow!("no reachable model")),
        );
        assert!(outcome.is_err(), "a dead model chain must still abort");
    }

    // ── COSMON-DEV #20 defect A3: provisioning the demoted identity ────

    /// The reviewers' predicted failure, made observable without root: a
    /// directory the target uid neither owns nor can reach through group or
    /// other bits is NOT usable by it. This is the shape of root's `/root`
    /// (0700, root-owned) that a worker demoted with the environment preserved
    /// would look for its credentials in.
    #[test]
    fn a_private_dir_is_not_usable_by_a_foreign_uid() {
        let tmp = TempDir::new().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        // 4_294_967_000 is not the owner, not the gid, and `other` has no bits.
        assert!(
            !path_usable_by_uid(tmp.path(), 4_294_967_000, RequiredAccess::Write),
            "a 0700 dir must not read as usable by a uid that does not own it"
        );
        // The owner, by the same arithmetic, can use it.
        let owner = std::fs::metadata(tmp.path()).unwrap().uid();
        assert!(path_usable_by_uid(
            tmp.path(),
            owner,
            RequiredAccess::ReadWrite
        ));
    }

    /// The check is not a blanket refusal: applying the `chmod` remedy makes
    /// the same directory usable again by the uid that will run there.
    #[test]
    fn the_chmod_remedy_makes_a_dir_usable_again() {
        let tmp = TempDir::new().unwrap();
        let owner = std::fs::metadata(tmp.path()).unwrap().uid();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(
            !path_usable_by_uid(tmp.path(), owner, RequiredAccess::Write),
            "a read-only dir cannot host the worker's `cs evolve` writes"
        );
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(path_usable_by_uid(tmp.path(), owner, RequiredAccess::Write));
    }

    /// A path that does not exist yet is judged by its nearest existing
    /// ancestor: the worker would have to create it, which is a write there.
    #[test]
    fn a_missing_path_is_judged_by_its_nearest_existing_ancestor() {
        let tmp = TempDir::new().unwrap();
        let owner = std::fs::metadata(tmp.path()).unwrap().uid();
        let missing = tmp.path().join("does/not/exist");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(!path_usable_by_uid(&missing, owner, RequiredAccess::Write));
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(path_usable_by_uid(&missing, owner, RequiredAccess::Write));
    }

    /// The check is not a blanket refusal *of the non-root path*: the entire
    /// fleet still dispatches.
    ///
    /// The mirror-image mistake of the bug this lineage is about would be to
    /// ground every dispatch, so the counterweight is stated here at the same
    /// funnel. A non-root dispatcher with the identical resources proceeds, and
    /// proceeds on the probed model.
    #[test]
    fn the_non_root_path_still_proceeds_at_the_same_funnel() {
        let tmp = TempDir::new().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let me = nix::unistd::Uid::effective().as_raw();
        let outcome = preflight_root_then_model(
            me,
            Some(10001),
            &DemoteResources::for_dispatch(tmp.path(), vec![], None, vec![], None),
            |_| Ok(Some("resolved-as-the-dispatcher".to_owned())),
        )
        .expect("a non-root dispatch proceeds");
        assert_eq!(
            outcome,
            SpawnPreflight::Proceed {
                decision: cosmon_core::root_spawn_policy::RootSpawnDecision::SpawnAsIs,
                model: Some("resolved-as-the-dispatcher".to_owned()),
            },
        );
    }

    // The receipt kernel these exercise lives in `cosmon_cli::briefing_backstop`
    // (see the import comment above `confirm_briefing_submitted`). The tests
    // stay here, next to the dispatcher whose latency contract they state.
    use cosmon_cli::briefing_backstop::{
        briefing_submit_deadline, briefing_submit_step, BriefingSubmitStep,
        BRIEFING_CLEAR_CONFIRMATIONS,
    };

    // ── BUG #6 / COSMON #26-A: the briefing delivery receipt ────────────
    // The paste-sans-submit stall (2026-07-20 knowledge fleet) gave this loop
    // its job; the 2026-07-30 measurement gave it its exit condition. Delivery
    // is proven by the disappearance of OUR OWN briefing text from the
    // composer — the only observation in the chain that matches a string we
    // wrote rather than guessing at TUI chrome, and the only one that has not
    // drifted. `Working` is a progress observation and never a delivery
    // condition: it is unreachable on Claude Code 2.1.220, which is why every
    // dispatch used to pay the whole budget.

    #[test]
    fn briefing_submit_step_nudges_a_pending_composer() {
        use cosmon_transport::tmux::ComposerState;
        // The reported stall: the composer still shows `❯ [Pasted text …]`.
        // Keep pressing Enter, whatever the clear streak was before.
        assert_eq!(
            briefing_submit_step(ComposerState::Pending, 0),
            BriefingSubmitStep::Nudge
        );
        assert_eq!(
            briefing_submit_step(ComposerState::Pending, BRIEFING_CLEAR_CONFIRMATIONS),
            BriefingSubmitStep::Nudge
        );
    }

    #[test]
    fn briefing_submit_step_signs_the_receipt_only_on_two_clear_readings() {
        use cosmon_transport::tmux::ComposerState;
        // One clear frame is not a receipt: the composer repaints, and a single
        // capture can catch it mid-redraw with the placeholder momentarily
        // absent. Look again.
        assert_eq!(
            briefing_submit_step(ComposerState::Clear, 1),
            BriefingSubmitStep::Wait
        );
        assert_eq!(
            briefing_submit_step(ComposerState::Clear, BRIEFING_CLEAR_CONFIRMATIONS),
            BriefingSubmitStep::Delivered
        );
    }

    #[test]
    fn briefing_submit_step_never_signs_a_receipt_on_an_unreadable_pane() {
        use cosmon_transport::tmux::ComposerState;
        // THE point of the three-state type. "I could not look" must never
        // reach `Delivered`, at any streak — including a streak the caller
        // failed to reset.
        for streak in [0, 1, BRIEFING_CLEAR_CONFIRMATIONS, u8::MAX] {
            assert_eq!(
                briefing_submit_step(ComposerState::Unobservable, streak),
                BriefingSubmitStep::Wait,
                "an unreadable pane at streak {streak} must decide nothing"
            );
        }
    }

    #[test]
    fn briefing_submit_deadline_exits_immediately_on_a_confirmed_delivery() {
        // The whole point of #26-A: a receipt short-circuits the clock. If this
        // ever consults the budget again, the flat dispatch tax is back.
        for elapsed in [
            std::time::Duration::ZERO,
            BRIEFING_SUBMIT_INBAND_CAP,
            BRIEFING_SUBMIT_INBAND_CAP * 100,
        ] {
            assert_eq!(
                briefing_submit_deadline(
                    elapsed,
                    BriefingSubmitStep::Delivered,
                    BRIEFING_SUBMIT_INBAND_CAP
                ),
                Some(BriefingSubmitOutcome::Delivered)
            );
        }
    }

    #[test]
    fn briefing_submit_deadline_keeps_nudging_a_pending_composer_for_the_whole_budget() {
        use std::time::Duration;
        // A pending composer inside the budget is never abandoned: the observed
        // workers submitted fine on a later nudge, so every tick that still sees
        // the paste must keep the loop alive.
        assert_eq!(
            briefing_submit_deadline(
                Duration::ZERO,
                BriefingSubmitStep::Nudge,
                BRIEFING_SUBMIT_INBAND_CAP
            ),
            None
        );
        assert_eq!(
            briefing_submit_deadline(
                BRIEFING_SUBMIT_INBAND_CAP - BRIEFING_SUBMIT_POLL,
                BriefingSubmitStep::Nudge,
                BRIEFING_SUBMIT_INBAND_CAP
            ),
            None
        );
    }

    #[test]
    fn briefing_submit_deadline_escalates_a_stuck_paste_rather_than_giving_up() {
        // Past the budget with the paste still in the composer: the worker has
        // done zero work. This must be a TYPED give-up the caller can log and
        // name, never a silent return indistinguishable from a real submit.
        assert_eq!(
            briefing_submit_deadline(
                BRIEFING_SUBMIT_INBAND_CAP,
                BriefingSubmitStep::Nudge,
                BRIEFING_SUBMIT_INBAND_CAP
            ),
            Some(BriefingSubmitOutcome::StuckPasted)
        );
    }

    #[test]
    fn briefing_submit_deadline_gives_up_unobservably_when_it_could_never_look() {
        // Budget spent without a receipt and without ever sighting the paste.
        // Distinct from `StuckPasted` on purpose: the caller's warning says "I
        // could not confirm", which is true, instead of "the paste is stuck",
        // which would be a guess.
        assert_eq!(
            briefing_submit_deadline(
                BRIEFING_SUBMIT_INBAND_CAP - BRIEFING_SUBMIT_POLL,
                BriefingSubmitStep::Wait,
                BRIEFING_SUBMIT_INBAND_CAP
            ),
            None
        );
        assert_eq!(
            briefing_submit_deadline(
                BRIEFING_SUBMIT_INBAND_CAP,
                BriefingSubmitStep::Wait,
                BRIEFING_SUBMIT_INBAND_CAP
            ),
            Some(BriefingSubmitOutcome::Unobservable)
        );
    }

    /// Drive the confirmation loop on virtual time and report how long the
    /// caller was made to wait, plus how many nudges landed.
    fn simulate_briefing_submit(
        budget: std::time::Duration,
        mut state_at: impl FnMut(std::time::Duration) -> cosmon_transport::tmux::ComposerState,
    ) -> (BriefingSubmitOutcome, std::time::Duration, usize) {
        let clock = std::cell::Cell::new(std::time::Duration::ZERO);
        let nudges = std::cell::Cell::new(0_usize);
        let outcome = run_briefing_submit_loop(
            budget,
            // Always `Some`: these cases are about what a *live* session's
            // composer says. The vanished-session exit has its own test, in the
            // kernel's own module.
            &mut || Some(state_at(clock.get())),
            &mut || nudges.set(nudges.get() + 1),
            &mut || clock.get(),
            &mut || clock.set(clock.get() + BRIEFING_SUBMIT_POLL),
        );
        (outcome, clock.get(), nudges.get())
    }

    /// The receipt needs two observations SPACED IN TIME, not two counts of
    /// one observation (COSMON #26-C, withdrawn seam).
    ///
    /// `cs tackle` briefly seeded this loop with the `ComposerState` its own
    /// paste loop had just seen, turning the nominal receipt from two 1 s-apart
    /// looks into one seeded look plus a confirming look ~14 ms later. Measured
    /// 1.09 s -> 14 ms, and refuted in adversarial review: a transient frame
    /// that merely lacks the paste — a redraw carrying a spinner or a scrolled
    /// transcript — reads `Clear`, and two samples 14 ms apart of a repainting
    /// terminal are one sample counted twice.
    ///
    /// # What this test does and does not pin
    ///
    /// It pins the KERNEL's cost: an unseeded delivery waits one full poll
    /// between its two looks. It does **not** pin the caller: a future change
    /// that memoised `confirm_briefing_submitted`'s first probe, or handed the
    /// loop a stale reading through its `probe` closure, would leave this green.
    /// The claim was overstated in review and is corrected here rather than
    /// left standing — a test that advertises a guarantee it does not check is
    /// worse than no test, because it retires the suspicion that would have
    /// found the gap.
    #[test]
    fn the_receipt_costs_one_full_poll_between_its_two_looks() {
        let (outcome, waited, nudges) =
            simulate_briefing_submit(BRIEFING_SUBMIT_INBAND_CAP, |_| {
                cosmon_transport::tmux::ComposerState::Clear
            });

        assert_eq!(outcome, BriefingSubmitOutcome::Delivered);
        assert_eq!(
            nudges, 0,
            "a composer that is already clear must never be nudged"
        );
        assert_eq!(
            waited, BRIEFING_SUBMIT_POLL,
            "the two readings backing a receipt must be separated by a poll; a \
             receipt signed without that gap is one observation counted twice"
        );
    }

    /// The part of the guarantee that IS structural: a receipt costs two calls
    /// to the probe, so the kernel cannot sign one from a single look however
    /// its caller is written.
    ///
    /// Weaker than the spacing claim above and honest about it — a caller that
    /// returns a cached reading from its first probe call still defeats this.
    /// What it does rule out is the kernel growing a shortcut of its own.
    #[test]
    fn a_receipt_costs_two_probe_calls() {
        let clock = std::cell::Cell::new(std::time::Duration::ZERO);
        let probes = std::cell::Cell::new(0_usize);
        let outcome = run_briefing_submit_loop(
            BRIEFING_SUBMIT_INBAND_CAP,
            &mut || {
                probes.set(probes.get() + 1);
                Some(cosmon_transport::tmux::ComposerState::Clear)
            },
            &mut || {},
            &mut || clock.get(),
            &mut || clock.set(clock.get() + BRIEFING_SUBMIT_POLL),
        );

        assert_eq!(outcome, BriefingSubmitOutcome::Delivered);
        assert_eq!(
            probes.get(),
            2,
            "the receipt must rest on two looks at the pane, not on one"
        );
    }

    /// THE latency test (COSMON #26-A, acceptance 4).
    ///
    /// The measured symptom was a flat ~90 s per dispatch against jobs of 32 s
    /// and 53 s: the loop's only early exit was `status == Working`, and on
    /// Claude Code 2.1.220 that arm is unreachable (all seven captured panes,
    /// idle and streaming, classify as `AwaitingHuman`), so the budget always
    /// ran out. A worker that submitted instantly cost the dispatcher the whole
    /// window anyway.
    ///
    /// The nominal path — briefing gone from the composer — must now cost the
    /// polls the receipt needs and nothing more. Driven on the injected clock,
    /// so the assertion is about wall-clock cost without spending it.
    #[test]
    fn the_nominal_dispatch_costs_polls_not_a_budget() {
        use cosmon_transport::tmux::ComposerState;
        let (outcome, waited, nudges) =
            simulate_briefing_submit(BRIEFING_SUBMIT_INBAND_CAP, |_| ComposerState::Clear);

        assert_eq!(
            outcome,
            BriefingSubmitOutcome::Delivered,
            "a composer that no longer holds our briefing IS the receipt"
        );
        assert_eq!(
            nudges, 0,
            "nothing to nudge: the briefing already left the composer"
        );
        // One sleep between the two confirming captures, and that is all.
        assert!(
            waited <= BRIEFING_SUBMIT_POLL * u32::from(BRIEFING_CLEAR_CONFIRMATIONS),
            "the nominal dispatch waited {waited:?}"
        );
        // Stated a second time in the units of the regression, so a future
        // reader sees what this number is guarding rather than an arbitrary
        // bound: the old flat tax was 90 s per worker.
        assert!(
            waited < std::time::Duration::from_secs(10),
            "the flat per-dispatch tax is back: {waited:?}"
        );
    }

    /// REGRESSION (double-model review of the #24/#25 fix, A2 — the
    /// dispatch-blocking one).
    ///
    /// `confirm_briefing_submitted` runs **synchronously inside `cs tackle`**.
    /// Whatever it waits is charged to the dispatcher — `cs run`, a patrol
    /// pass, a fleet loop — which is usually serial. The worst case (a composer
    /// that never clears) must release the dispatcher at the in-band cap.
    #[test]
    fn a_stuck_composer_releases_the_dispatcher_at_the_in_band_cap() {
        use cosmon_transport::tmux::ComposerState;
        // The composer never clears — the exact stall, worst case.
        let (outcome, waited, nudges) =
            simulate_briefing_submit(BRIEFING_SUBMIT_INBAND_CAP, |_| ComposerState::Pending);

        assert_eq!(
            outcome,
            BriefingSubmitOutcome::StuckPasted,
            "a composer still holding the paste is not 'delivered'"
        );
        assert!(
            waited <= BRIEFING_SUBMIT_INBAND_CAP + BRIEFING_SUBMIT_POLL,
            "the dispatcher must be released at the in-band cap, waited {waited:?}"
        );
        assert!(
            nudges > 1,
            "the in-band window must still press submit repeatedly, not once"
        );
    }

    /// A pane that can never be captured must also release the dispatcher, and
    /// must not be reported as a delivery.
    #[test]
    fn an_unreadable_pane_releases_the_dispatcher_without_a_receipt() {
        use cosmon_transport::tmux::ComposerState;
        let (outcome, waited, nudges) =
            simulate_briefing_submit(BRIEFING_SUBMIT_INBAND_CAP, |_| ComposerState::Unobservable);

        assert_eq!(outcome, BriefingSubmitOutcome::Unobservable);
        assert!(waited <= BRIEFING_SUBMIT_INBAND_CAP + BRIEFING_SUBMIT_POLL);
        assert_eq!(
            nudges, 0,
            "a capture failure must never manufacture a submit keystroke"
        );
    }

    /// The receipt is two consecutive *successful* captures. An unreadable
    /// frame between two clear ones resets the count rather than being spliced
    /// out of the record — otherwise "clear, blind, clear" would sign a receipt
    /// that no single pair of readings supports.
    #[test]
    fn an_unreadable_frame_resets_the_clear_streak() {
        use cosmon_transport::tmux::ComposerState;
        let script = [
            ComposerState::Clear,
            ComposerState::Unobservable,
            ComposerState::Clear,
            ComposerState::Clear,
        ];
        let probes = std::cell::Cell::new(0_usize);
        let (outcome, _, _) = simulate_briefing_submit(BRIEFING_SUBMIT_INBAND_CAP, |_| {
            let i = probes.get();
            probes.set(i + 1);
            script.get(i).copied().unwrap_or(ComposerState::Clear)
        });

        assert_eq!(outcome, BriefingSubmitOutcome::Delivered);
        assert_eq!(
            probes.get(),
            script.len(),
            "the receipt must be signed by the last two clear readings, not by \
             the clear one that a blind frame separated from them"
        );
    }

    /// The honest statement of today's submit guarantee (COSMON #26).
    ///
    /// The in-band window is no longer the *nominal* cost of a dispatch — a
    /// delivered briefing exits on its receipt — so what this pins is the cost
    /// of the pathological branch, which the dispatcher pays serially:
    ///
    /// - short enough that a stuck composer cannot tax a fleet loop (the A2
    ///   regression, and the flat 90 s tax #26-A removed);
    /// - long enough to be worth calling a retry, not the one swallowed `Enter`
    ///   that started BUG #6.
    ///
    /// The pressing that continues past this window is the detached
    /// `cs briefing-backstop` (#26-B). That is what lets this number stay
    /// small: the short cap is now a statement about *who pays*, not about how
    /// long cosmon is willing to keep trying.
    #[test]
    fn the_in_band_window_is_a_few_short_retries() {
        assert!(
            BRIEFING_SUBMIT_INBAND_CAP <= std::time::Duration::from_secs(15),
            "the submit confirmation runs synchronously inside `cs tackle`; a \
             window of {BRIEFING_SUBMIT_INBAND_CAP:?} is charged to every serial \
             dispatcher whose worker hits the stuck branch. Patience past this \
             point belongs to the durable backstop, #26-B."
        );
        assert!(
            BRIEFING_SUBMIT_INBAND_CAP >= BRIEFING_SUBMIT_POLL * 3,
            "a window of {BRIEFING_SUBMIT_INBAND_CAP:?} reinstates BUG #6, where \
             a TUI busy rendering a large paste swallowed every nudge before the \
             retry gave up"
        );
    }

    /// A composer that clears *inside* the window — the common slow start —
    /// must be caught, and the loop must stop the moment the receipt is signed.
    ///
    /// This is the actual field win the fix keeps: repeated submit presses
    /// across the window, not a single one at t+0.
    #[test]
    fn a_late_submit_inside_the_window_is_still_caught() {
        use cosmon_transport::tmux::ComposerState;
        // Well past the first nudge, comfortably inside the window.
        let late = BRIEFING_SUBMIT_INBAND_CAP / 2;
        let (outcome, waited, nudges) =
            simulate_briefing_submit(BRIEFING_SUBMIT_INBAND_CAP, |elapsed| {
                if elapsed >= late {
                    ComposerState::Clear
                } else {
                    ComposerState::Pending
                }
            });

        assert_eq!(outcome, BriefingSubmitOutcome::Delivered);
        assert!(waited >= late && waited <= BRIEFING_SUBMIT_INBAND_CAP);
        assert!(
            nudges > 1,
            "the paste must be re-submitted on every pending tick until it lands, \
             not pressed once and abandoned"
        );
    }

    /// REGRESSION (double-model review, A3). A "still pending" reading is a
    /// *heuristic* over a captured pane. Before the fix a false positive cost a
    /// `warn!`; after it, it killed the worker and errored the dispatch. A
    /// detector misread must not destroy an otherwise-live worker, so no
    /// confirmation outcome maps to a fatal dispatch error any more.
    #[test]
    fn no_briefing_submit_outcome_kills_the_dispatch() {
        for outcome in [
            BriefingSubmitOutcome::Delivered,
            BriefingSubmitOutcome::Unobservable,
            BriefingSubmitOutcome::StuckPasted,
            BriefingSubmitOutcome::SessionGone,
        ] {
            let disposition = briefing_submit_disposition(outcome);
            assert!(
                disposition.proceeds(),
                "{outcome:?} must not abort the dispatch: {disposition:?}"
            );
        }
        // ...and the stuck case is the one that earns the loud warning. It
        // promises no further nudging: a durable backstop is COSMON #26.
        assert_eq!(
            briefing_submit_disposition(BriefingSubmitOutcome::StuckPasted),
            BriefingSubmitDisposition::ProceedStillPending
        );
        assert_eq!(
            briefing_submit_disposition(BriefingSubmitOutcome::Delivered),
            BriefingSubmitDisposition::Proceed
        );
    }

    // ── RÉSIDUEL SÉCU B: exposed launch → fail-closed egress ────────────
    // (task-20260713-d436). `cs tackle` must project the exposed /
    // multi-tenant posture onto the egress enforcement requirement, so a
    // strict-local policy that cannot be kernel-enforced on this host is
    // *refused*, never degraded to an unconfined passthrough shell.

    /// `COSMON_API_REQUEST=1` is the exposed / multi-tenant marker.
    #[test]
    fn egress_launch_is_exposed_reads_api_request_marker() {
        // The RPP adapter sets exactly "1"; a local operator tackle has it
        // unset. Nothing else counts as exposed.
        assert!(egress_launch_is_exposed(
            |k| (k == "COSMON_API_REQUEST").then(|| "1".to_owned())
        ));
        assert!(!egress_launch_is_exposed(|_| None));
        // A stray non-"1" value (e.g. "0", "true", empty) is NOT exposed —
        // the marker is the exact envelope token, not any truthy string.
        assert!(!egress_launch_is_exposed(
            |k| (k == "COSMON_API_REQUEST").then(|| "0".to_owned())
        ));
        assert!(!egress_launch_is_exposed(
            |k| (k == "COSMON_API_REQUEST").then(|| "true".to_owned())
        ));
        assert!(!egress_launch_is_exposed(
            |k| (k == "COSMON_API_REQUEST").then(String::new)
        ));
    }

    /// The load-bearing security assertion: an exposed launch forces the
    /// enforcement requirement true, which — composed with the pre-spawn
    /// preflight — turns a strict-local dispatch on a non-netns host into a
    /// hard `Refused`. Without the projection the same host would take
    /// `DegradedAdvisory` (unjailed passthrough) — the fail-open the
    /// re-review flagged (task-20260713-c5ad §FIX B).
    #[test]
    fn exposed_strict_launch_without_netns_is_refused_not_degraded() {
        use cosmon_core::egress::{EgressJail, EgressPolicy, EgressPreflight};

        let exposed =
            egress_launch_is_exposed(|k| (k == "COSMON_API_REQUEST").then(|| "1".to_owned()));
        // Operator did NOT set COSMON_EGRESS_REQUIRE_NETNS; the exposure
        // alone must supply the requirement.
        let require_netns = false || exposed;
        assert!(
            require_netns,
            "exposed launch must require hard enforcement"
        );

        // Strict-local policy, host cannot build a netns jail (macOS / any
        // non-Linux, or a hardened Linux kernel).
        let decision = EgressJail::preflight(
            EgressPolicy::DenyExternal,
            /* netns */ &cosmon_core::egress::NetnsProbe::not_linux(),
            require_netns,
            /* exposed_multi_tenant */ true,
        );
        assert!(
            matches!(decision, EgressPreflight::Refused { .. }),
            "exposed strict launch on a non-netns host must fail closed, got {decision:?}"
        );
    }

    /// A *remote* exposed launch (`AllowAll`) is unaffected: egress is a
    /// conscious remote opt-in, so forcing the requirement still preflights
    /// `Ready` — the projection only bites strict-local workers.
    #[test]
    fn exposed_remote_launch_still_ready() {
        use cosmon_core::egress::{EgressJail, EgressPolicy, EgressPreflight};

        let require_netns =
            egress_launch_is_exposed(|k| (k == "COSMON_API_REQUEST").then(|| "1".to_owned()));
        let decision = EgressJail::preflight(
            EgressPolicy::AllowAll,
            /* netns */ &cosmon_core::egress::NetnsProbe::not_linux(),
            require_netns,
            /* exposed_multi_tenant */ true,
        );
        assert!(
            matches!(decision, EgressPreflight::Ready),
            "remote (AllowAll) exposed launch must not be refused, got {decision:?}"
        );
    }

    /// A *local operator* strict launch (marker absent) keeps the trusted
    /// single-operator default: degrade to advisory, not refuse. The
    /// projection must not tighten the non-exposed path.
    #[test]
    fn local_operator_strict_launch_degrades_not_refused() {
        use cosmon_core::egress::{EgressJail, EgressPolicy, EgressPreflight};

        let require_netns = egress_launch_is_exposed(|_| None); // no marker
        assert!(!require_netns);
        let decision = EgressJail::preflight(
            EgressPolicy::DenyExternal,
            /* netns */ &cosmon_core::egress::NetnsProbe::not_linux(),
            require_netns,
            /* exposed_multi_tenant */ false,
        );
        assert!(
            matches!(decision, EgressPreflight::DegradedAdvisory { .. }),
            "local operator strict launch should degrade, not refuse, got {decision:?}"
        );
    }

    // ── Model-fallback observability (task-20260614-3116) ──────────────

    /// The selection trail is persisted to `<mol_dir>/model-selection.json`
    /// so the operator can see which model actually backed a tackle (and,
    /// on a fallback, why the preferred one was skipped).
    #[test]
    fn record_model_selection_writes_observable_json() {
        let dir = TempDir::new().unwrap();
        let value = serde_json::json!({
            "outcome": "selected",
            "chosen": "claude-opus-4-8",
            "probes": [
                {"model": "claude-fable-5", "outcome": "unavailable", "detail": "model_not_found"},
                {"model": "claude-opus-4-8", "outcome": "available", "detail": ""},
            ],
        });
        record_model_selection(dir.path(), &value);

        let written = std::fs::read_to_string(dir.path().join("model-selection.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(parsed["chosen"], "claude-opus-4-8");
        assert_eq!(parsed["outcome"], "selected");
        assert_eq!(parsed["probes"][0]["model"], "claude-fable-5");
        assert_eq!(parsed["probes"][0]["outcome"], "unavailable");
    }

    /// A probe against a non-existent binary must resolve to
    /// `Unavailable` (carrying the spawn error) rather than panicking —
    /// the whole point is that an unreachable model never hangs the spawn.
    #[test]
    fn probe_missing_binary_is_unavailable_not_panic() {
        use cosmon_core::model_chain::ProbeOutcome;
        let outcome = probe_claude_model(
            "/nonexistent/claude-binary-xyz",
            "claude-fable-5",
            None,
            cosmon_core::root_spawn_policy::PreflightIdentity::AsIs,
            DEFAULT_MODEL_PROBE_TIMEOUT,
        );
        match outcome {
            ProbeOutcome::Unavailable(reason) => assert!(reason.contains("probe spawn failed")),
            ProbeOutcome::Available => panic!("a missing binary cannot be available"),
        }
    }

    /// The probe must not start the user's MCP servers: it carries
    /// `--strict-mcp-config` with an empty server list, while the account
    /// (`CLAUDE_CONFIG_DIR`) and the model stay exactly as the worker's.
    #[test]
    fn probe_command_skips_mcp_servers_and_keeps_account_and_model() {
        let cmd = build_probe_command(
            "claude",
            "claude-sonnet-5-5",
            Some("/cfg/account"),
            cosmon_core::root_spawn_policy::PreflightIdentity::AsIs,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
        let at = args
            .iter()
            .position(|a| a == "--mcp-config")
            .unwrap_or_else(|| panic!("no --mcp-config in {args:?}"));
        let config: serde_json::Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(config, serde_json::json!({"mcpServers": {}}));
        assert_eq!(args[..4], ["--model", "claude-sonnet-5-5", "-p", "ping"]);

        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs["CLAUDE_CONFIG_DIR"].as_deref(), Some("/cfg/account"));
        assert_eq!(
            envs["ANTHROPIC_MODEL"].as_deref(),
            Some("claude-sonnet-5-5")
        );
    }

    /// A loaded host can delay CLI startup without making the model
    /// unavailable. The probe must honour a larger supplied budget, while a
    /// shorter supplied budget still refuses a process that does not answer.
    #[cfg(unix)]
    #[test]
    fn model_probe_budget_distinguishes_slow_startup_from_a_hung_model() {
        use cosmon_core::model_chain::ProbeOutcome;

        let dir = TempDir::new().unwrap();
        let claude = dir.path().join("slow-claude");
        std::fs::write(&claude, "#!/bin/sh\nsleep 1\nexit 0\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let binary = claude.to_str().expect("temporary paths are UTF-8");

        let timed_out = probe_claude_model(
            binary,
            "claude-sonnet-5",
            None,
            cosmon_core::root_spawn_policy::PreflightIdentity::AsIs,
            std::time::Duration::from_millis(100),
        );
        assert!(matches!(timed_out, ProbeOutcome::Unavailable(ref reason)
            if reason.contains(MODEL_PROBE_TIMEOUT_ENV)));

        let available = probe_claude_model(
            binary,
            "claude-sonnet-5",
            None,
            cosmon_core::root_spawn_policy::PreflightIdentity::AsIs,
            std::time::Duration::from_secs(2),
        );
        assert_eq!(available, ProbeOutcome::Available);
    }

    /// The environment parser refuses values that would silently erase the
    /// probe's bounded-hang guarantee.
    #[test]
    fn model_probe_timeout_requires_positive_whole_seconds() {
        assert_eq!(
            parse_model_probe_timeout("90").unwrap(),
            std::time::Duration::from_secs(90)
        );
        for invalid in ["", "0", "-1", "1.5", "slow"] {
            assert!(parse_model_probe_timeout(invalid).is_err(), "{invalid}");
        }
    }

    /// A Claude login failure is a configuration refusal, not evidence that
    /// every model in the fallback chain is unavailable.  Scheduler-launched
    /// residents can lose `CLAUDE_CONFIG_DIR`; the probe then reaches Claude
    /// Code's default config and reports its missing login as a model failure
    /// unless this boundary preserves the cause.
    #[test]
    fn missing_config_dir_login_failure_is_not_reported_as_model_exhaustion() {
        let dir = TempDir::new().unwrap();
        let claude = dir.path().join("claude-login-refusal");
        std::fs::write(
            &claude,
            "#!/bin/sh\necho 'Not logged in · Run /login' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();

        let err = resolve_worker_model(
            Some("claude-sonnet-5"),
            claude.to_str().expect("temporary paths are UTF-8"),
            dir.path(),
            None,
            &[],
            cosmon_core::root_spawn_policy::PreflightIdentity::AsIs,
        )
        .expect_err("an unauthenticated probe must refuse");
        let message = err.to_string();

        assert!(
            message.contains("CLAUDE_CONFIG_DIR is not set"),
            "{message}"
        );
        assert!(message.contains("`$HOME/.claude`"), "{message}");
        assert!(
            !message.contains("no model in the fallback chain is available"),
            "{message}"
        );
    }

    /// Test helper: thread a name through the TS-0 validator so tests
    /// can call functions that take `&ValidatedAdapterName`. Production
    /// code goes through the same `validate_adapter_name` call from
    /// `cmd::tackle::tackle`; tests reuse it rather than minting a
    /// backdoor constructor (which would undermine the typestate).
    fn validated(name: &str) -> ValidatedAdapterName {
        let (v, _supervision, _ownership) = validate_adapter_name(
            name,
            &["claude".to_owned(), "aider".to_owned(), "codex".to_owned()],
        )
        .expect("test name must be a built-in adapter");
        v
    }

    fn make_store() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().to_path_buf();
        let store = FileStore::new(&path);
        store.save_fleet(&cosmon_state::Fleet::default()).unwrap();
        // Write config.toml with project_id so the project identity guard passes.
        std::fs::write(
            tmp.path().join("config.toml"),
            "[project]\nproject_id = \"test-0000\"\n",
        )
        .unwrap();
        (tmp, path)
    }

    /// The detached worker must create its timeout while a Tokio reactor is
    /// entered; creating it before `block_on` panics before the first model
    /// request and leaves no artifact to synchronize.
    #[test]
    fn local_worker_timeout_enters_runtime_before_construction() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result =
            run_local_future_with_timeout(&runtime, std::time::Duration::from_secs(1), async {
                "completed"
            });

        assert_eq!(result.ok(), Some("completed"));
    }

    fn sample_molecule(id: &str, status: MoleculeStatus) -> MoleculeData {
        MoleculeData {
            harvest_reason: None,
            id: MoleculeId::new(id).unwrap(),
            fleet_id: FleetId::new("default").unwrap(),
            formula_id: FormulaId::new("idea-to-plan").unwrap(),
            status,
            variables: HashMap::from([("title".to_owned(), "Test molecule".to_owned())]),
            assigned_worker: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            total_steps: 3,
            current_step: 0,
            completed_steps: Vec::new(),
            collapse_reason: None,
            collapse_cause: None,
            collapse_reason_kind: None,
            collapsed_step: None,
            links: Vec::new(),
            kind: Some(MoleculeKind::Idea),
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

    /// A detached local worker retracts its live-process claim before exit.
    #[test]
    fn detached_local_worker_marks_its_process_stopped() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mut molecule = sample_molecule("task-20260715-stop", MoleculeStatus::Running);
        let worker_id = WorkerId::new("local-worker-stop").unwrap();
        molecule.bind_process(cosmon_core::process::MoleculeProcess::new(
            worker_id.clone(),
            "local-stop",
        ));
        store.save_molecule(&molecule.id, &molecule).unwrap();

        mark_detached_local_worker_stopped(&store, &molecule.id, &worker_id).unwrap();

        let reloaded = store.load_molecule(&molecule.id).unwrap();
        assert_eq!(
            reloaded.process.as_ref().map(|process| &process.status),
            Some(&WorkerStatus::Stopped),
            "the terminal local worker must no longer advertise an active process"
        );
    }

    // ── Multi-blocker branch selection (decision task-20260712-2686, C6-2) ──

    /// Run a git command in `dir`, panicking on failure. Commit-time env
    /// vars (`GIT_COMMITTER_DATE`/`GIT_AUTHOR_DATE`) are threaded through so
    /// tests can pin a branch tip's `%ct` timestamp deterministically.
    fn git_in(dir: &Path, env: &[(&str, &str)], args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(dir).args(args).env("LC_ALL", "C");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("git spawn");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Initialise a throwaway git repo with a `main` root commit, and return
    /// its path (owned by the returned `TempDir`).
    fn init_repo() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        git_in(&root, &[], &["init", "-q", "-b", "main"]);
        git_in(&root, &[], &["config", "user.email", "t@test"]);
        git_in(&root, &[], &["config", "user.name", "test"]);
        std::fs::write(root.join("seed"), "seed").unwrap();
        git_in(&root, &[], &["add", "-A"]);
        let date = "2026-01-01T00:00:00 +0000";
        git_in(
            &root,
            &[("GIT_COMMITTER_DATE", date), ("GIT_AUTHOR_DATE", date)],
            &["commit", "-q", "-m", "seed"],
        );
        (tmp, root)
    }

    /// REGRESSION (task-20260722-44ce, external tester Matteo Cacciari / LPTHE).
    /// A freshly `git init`'d repo has an unborn HEAD and no commits — the exact
    /// state the documented `cs init` → `git init` → `cs demo` path leaves. Before
    /// the fix, `create_worktree` ran `git branch feat/<mol>` from HEAD and git
    /// aborted with `fatal: not a valid object name: 'main'`, a hard first-run
    /// wall. `create_worktree` must now seed a base commit and succeed with NO
    /// manual `git commit` step. RED before the fix, GREEN after.
    #[test]
    fn create_worktree_seeds_base_commit_on_unborn_head() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        // Fresh `git init` only — no commit. Identity is set so the seed commit
        // uses it, but the repo is deliberately commit-less (unborn HEAD).
        git_in(&root, &[], &["init", "-q", "-b", "main"]);
        git_in(&root, &[], &["config", "user.email", "t@test"]);
        git_in(&root, &[], &["config", "user.name", "test"]);

        // Precondition: HEAD does not resolve (the tester's exact starting state).
        assert!(
            !std::process::Command::new("git")
                .args([
                    "-C",
                    &root.to_string_lossy(),
                    "rev-parse",
                    "--verify",
                    "HEAD"
                ])
                .output()
                .unwrap()
                .status
                .success(),
            "test setup must start from an unborn HEAD"
        );

        let wt = root.join(".worktrees").join("task-20260722-44ce");
        create_worktree(&root, &wt, "feat/task-20260722-44ce", None)
            .expect("create_worktree must succeed on a fresh `git init` repo");

        // The feature branch exists and the worktree is materialized.
        assert!(
            std::process::Command::new("git")
                .args([
                    "-C",
                    &root.to_string_lossy(),
                    "rev-parse",
                    "--verify",
                    "feat/task-20260722-44ce",
                ])
                .output()
                .unwrap()
                .status
                .success(),
            "feat/<mol> branch must exist after tackle on an empty repo"
        );
        assert!(wt.join(".git").exists(), "worktree must be checked out");
    }

    /// The unborn-HEAD seed must succeed with NO *local* git identity — a fresh
    /// `git init` sets none. A newcomer's very first command must not die on
    /// `Please tell me who you are`. On a bare CI checkout (no global identity
    /// either) this exercises the `-c user.*` fallback; on a dev machine with a
    /// global identity the operator's identity is used — both must produce a
    /// commit. No process-global env mutation, so it is parallel-safe.
    #[test]
    fn ensure_base_commit_seeds_without_local_identity() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        git_in(&root, &[], &["init", "-q", "-b", "main"]);

        ensure_base_commit(&root).expect("seed commit must succeed without a local identity");

        assert!(
            std::process::Command::new("git")
                .args([
                    "-C",
                    &root.to_string_lossy(),
                    "rev-parse",
                    "--verify",
                    "HEAD"
                ])
                .output()
                .unwrap()
                .status
                .success(),
            "HEAD must resolve after the seed commit"
        );
    }

    /// The seed must NEVER fire over existing history: a repo that already has a
    /// commit is left byte-for-byte identical (same HEAD sha, no new commit).
    /// cosmon must not fabricate commits on top of a user's real work.
    #[test]
    fn ensure_base_commit_leaves_existing_history_untouched() {
        let (_tmp, root) = init_repo();
        let head_before = String::from_utf8(
            std::process::Command::new("git")
                .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        ensure_base_commit(&root).expect("ensure_base_commit is a no-op on a repo with history");

        let head_after = String::from_utf8(
            std::process::Command::new("git")
                .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(
            head_before, head_after,
            "cosmon must not create a commit over existing history"
        );
    }

    /// Nested paths and names containing the old `__` separator publish as
    /// distinct artifacts. A newline in the third name proves git's NUL path
    /// protocol is preserved instead of being split as text lines.
    #[test]
    fn artifact_sync_uses_injective_nul_safe_path_names() {
        let (_tmp, root) = init_repo();
        let artifacts = root.join("artifacts");
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/result.md"), "nested").unwrap();
        std::fs::write(root.join("src__result.md"), "flat").unwrap();
        std::fs::write(root.join("line\nbreak.md"), "newline").unwrap();

        sync_worktree_deliverables(&root, &artifacts, &WorktreeBaseline::pristine()).unwrap();

        let nested = artifact_filename(b"src/result.md");
        let flat = artifact_filename(b"src__result.md");
        let newline = artifact_filename(b"line\nbreak.md");
        assert_ne!(nested, flat, "the mapping must not flatten collisions");
        assert_eq!(
            std::fs::read_to_string(artifacts.join(nested)).unwrap(),
            "nested"
        );
        assert_eq!(
            std::fs::read_to_string(artifacts.join(flat)).unwrap(),
            "flat"
        );
        assert_eq!(
            std::fs::read_to_string(artifacts.join(newline)).unwrap(),
            "newline"
        );
    }

    /// A freshly initialised RPP galaxy may not name its seed branch `main`.
    /// Its untracked worker output must still reach the artifact directory;
    /// otherwise a valid source file is stranded before the fente.
    #[test]
    fn artifact_sync_publishes_untracked_output_without_main_ref() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        git_in(root, &[], &["init", "-q", "-b", "trunk"]);
        git_in(root, &[], &["config", "user.email", "t@test"]);
        git_in(root, &[], &["config", "user.name", "test"]);
        std::fs::write(root.join("seed"), "seed").unwrap();
        git_in(root, &[], &["add", "seed"]);
        git_in(root, &[], &["commit", "-q", "-m", "seed"]);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn is_prime(_: u64) -> bool { true }",
        )
        .unwrap();

        let artifacts = root.join("artifacts");
        sync_worktree_deliverables(root, &artifacts, &WorktreeBaseline::pristine()).unwrap();

        assert_eq!(
            std::fs::read_to_string(artifacts.join(artifact_filename(b"src/lib.rs"))).unwrap(),
            "pub fn is_prime(_: u64) -> bool { true }"
        );
    }

    /// A worktree symlink must never be dereferenced across the RPP boundary.
    #[cfg(unix)]
    #[test]
    fn artifact_sync_rejects_symlink_without_copying_target() {
        let (_tmp, root) = init_repo();
        let artifacts = root.join("artifacts");
        std::os::unix::fs::symlink("/etc/passwd", root.join("result.md")).unwrap();

        let error = sync_worktree_deliverables(&root, &artifacts, &WorktreeBaseline::pristine())
            .unwrap_err();

        assert!(error.to_string().contains("non-regular"));
        assert!(
            !artifacts.join(artifact_filename(b"result.md")).exists(),
            "the symlink target must not be copied"
        );
    }

    /// An unwritable artifact destination is a terminal publication error, not
    /// a best-effort omission that lets the local worker report success.
    #[test]
    fn artifact_sync_surfaces_destination_failures() {
        let (_tmp, root) = init_repo();
        let artifact_file = root.join("not-a-directory");
        std::fs::write(root.join("result.md"), "deliverable").unwrap();
        std::fs::write(&artifact_file, "blocker").unwrap();

        let error =
            sync_worktree_deliverables(&root, &artifact_file, &WorktreeBaseline::pristine())
                .unwrap_err();

        assert!(error
            .to_string()
            .contains("could not create artifact directory"));
    }

    /// Jesse #4 REGRESSION — the audit repro. A non-empty synthesis with an
    /// empty branch is the no-op-with-chatter case: the model emitted text
    /// ("hello." / a fabricated tool-result dump) but created no file. This
    /// reached `completed` on cs 0.2.2 because the old guard accepted any
    /// non-empty synthesis. It must now be refused (guard returns `false`), so
    /// the caller leaves the molecule NOT-completed.
    #[test]
    fn real_work_guard_rejects_chatter_only_no_op() {
        let (_tmp, root) = init_repo();
        // Whatever the model said, an empty branch is not a work product.
        assert!(!local_worker_produced_real_work(
            &root,
            &WorktreeBaseline::pristine()
        ));
    }

    /// Jesse #4: a clean worktree (a weak model's no-op turn) is refused —
    /// nothing changed since the seed commit, so there is no deliverable.
    #[test]
    fn real_work_guard_rejects_clean_worktree() {
        let (_tmp, root) = init_repo();
        assert!(!local_worker_produced_real_work(
            &root,
            &WorktreeBaseline::pristine()
        ));
    }

    /// Jesse #4: a worktree deliverable is real work — a model that wrote code
    /// (or wrote its text deliverable to a file per the RESULT CONTRACT).
    #[test]
    fn real_work_guard_accepts_worktree_deliverable() {
        let (_tmp, root) = init_repo();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn f() {}").unwrap();
        assert!(local_worker_produced_real_work(
            &root,
            &WorktreeBaseline::pristine()
        ));
    }

    /// Jesse #4: a text deliverable honouring the RESULT CONTRACT — the model
    /// wrote its answer to `result.md` in the worktree — is real work. This is
    /// the boundary that must NOT break: a genuine text mission passes because
    /// it produced a file, while chatter-only does not.
    #[test]
    fn real_work_guard_accepts_result_md_text_deliverable() {
        let (_tmp, root) = init_repo();
        std::fs::write(root.join("result.md"), "# Answer\n\nThe reply is: hello.\n").unwrap();
        assert!(local_worker_produced_real_work(
            &root,
            &WorktreeBaseline::pristine()
        ));
    }

    /// REGRESSION (double-model review of #24/#25, Defect 1). Publishing must
    /// be **turn-scoped**: a file that already differed from `main` before the
    /// worker ran is the operator's, not the worker's, and must never be
    /// staged. Branch-wide discovery cannot tell the two apart, which is how
    /// `--no-worktree` could commit unrelated user work.
    #[test]
    fn turn_scoped_discovery_excludes_pre_existing_untracked_files() {
        let (_tmp, root) = init_repo();
        std::fs::write(root.join("operator-notes.txt"), "mine, not the worker's").unwrap();

        let baseline = WorktreeBaseline::capture(&root, "main");
        std::fs::write(root.join("worker-output.txt"), "the worker's").unwrap();

        let scoped = turn_scoped_deliverables(&root, &baseline).unwrap();

        assert!(
            scoped.contains(b"worker-output.txt".as_slice()),
            "this turn's file must be published: {scoped:?}"
        );
        assert!(
            !scoped.contains(b"operator-notes.txt".as_slice()),
            "a file that pre-dated the turn is not this worker's output: {scoped:?}"
        );
    }

    /// The counterpart: a pre-existing file the worker *edits* IS this turn's
    /// output. Turn-scoping must not be a blanket "ignore what was already
    /// there" — it compares content, so an edit is seen.
    #[test]
    fn turn_scoped_discovery_includes_pre_existing_files_the_worker_edits() {
        let (_tmp, root) = init_repo();
        std::fs::write(root.join("shared.txt"), "before").unwrap();

        let baseline = WorktreeBaseline::capture(&root, "main");
        std::fs::write(root.join("shared.txt"), "after — the worker changed it").unwrap();

        let scoped = turn_scoped_deliverables(&root, &baseline).unwrap();

        assert!(
            scoped.contains(b"shared.txt".as_slice()),
            "an edited pre-existing file is this turn's output: {scoped:?}"
        );
    }

    /// Read the paths one commit touched, newest first.
    fn head_paths(root: &Path) -> Vec<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["show", "--name-only", "--format=", "HEAD"])
            .env("LC_ALL", "C")
            .output()
            .expect("git show");
        assert!(out.status.success(), "git show failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// The content of `rel` as `HEAD` records it, or `None` when `HEAD` has no
    /// such path.
    fn head_blob(root: &Path, rel: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["show", &format!("HEAD:{rel}")])
            .env("LC_ALL", "C")
            .output()
            .expect("git show blob");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn test_mol_id() -> MoleculeId {
        MoleculeId::new("task-20260724-73f5").expect("molecule id")
    }

    /// REGRESSION (double-model review of the #24/#25 fix, "same-file
    /// collision" — reported independently by both reviewers).
    ///
    /// The turn-scoped baseline is **path**-scoped, not hunk-scoped: it stores
    /// one whole-file fingerprint per already-differing path. So when the
    /// operator has an *uncommitted* edit to a file and the `--no-worktree`
    /// worker edits the SAME file, the fingerprint changes, the path is
    /// selected as this turn's output, and `git commit -- <path>` publishes the
    /// whole resulting file — operator hunks included. That is a narrow
    /// re-opening of the exact hole the turn-scoping was written to close.
    ///
    /// The publisher must refuse the collision rather than guess: the operator's
    /// pre-existing work must not reach `HEAD` under a worker's authorship.
    #[test]
    fn worker_commit_refuses_a_file_the_operator_had_already_edited() {
        let (_tmp, root) = init_repo();
        std::fs::write(root.join("shared.txt"), "committed line\n").unwrap();
        git_in(&root, &[], &["add", "-A"]);
        git_in(&root, &[], &["commit", "-q", "-m", "shared"]);

        // The operator edits it and does NOT commit — a dirty tracked file.
        std::fs::write(root.join("shared.txt"), "committed line\nOPERATOR HUNK\n").unwrap();

        let baseline = WorktreeBaseline::capture(&root, "main");

        // The worker (running `--no-worktree`, i.e. in the operator's own
        // checkout) appends to that same file, and writes a file of its own.
        std::fs::write(
            root.join("shared.txt"),
            "committed line\nOPERATOR HUNK\nworker line\n",
        )
        .unwrap();
        std::fs::write(root.join("worker-only.txt"), "the worker's\n").unwrap();

        let outcome =
            commit_worktree_deliverables(&root, &test_mol_id(), &baseline).expect("publish");

        let touched = head_paths(&root);
        assert!(
            touched.contains(&"worker-only.txt".to_owned()),
            "the worker's own file must still be published: {touched:?}"
        );
        assert!(
            !touched.contains(&"shared.txt".to_owned()),
            "a file the operator had already edited must NOT be committed by the \
             worker — its pre-existing hunks would ride along: {touched:?}"
        );
        assert_eq!(
            head_blob(&root, "shared.txt").as_deref(),
            Some("committed line\n"),
            "the operator's uncommitted hunk must not have reached HEAD"
        );
        assert!(
            outcome
                .withheld
                .iter()
                .any(|p| p == Path::new("shared.txt")),
            "the refusal must be surfaced to the operator, not silent: {:?}",
            outcome.withheld
        );
        // The operator's edit is untouched on disk — refusing to publish must
        // not mean discarding.
        assert_eq!(
            std::fs::read_to_string(root.join("shared.txt")).unwrap(),
            "committed line\nOPERATOR HUNK\nworker line\n"
        );
    }

    /// REGRESSION (Claude review D1). Git pathspecs are wildmatch patterns, not
    /// literals — `--` ends *option* parsing, it does not disable globbing. A
    /// worker file named `a[bc].txt` therefore also matches the operator's
    /// untouched `ab.txt`, which `git add`/`git commit` then sweep into the
    /// worker's commit. Every pathspec must be `:(literal)`.
    #[test]
    fn worker_commit_does_not_glob_operator_files_into_the_commit() {
        let (_tmp, root) = init_repo();
        // The operator's file. Pre-existing, untracked, never touched by the
        // worker — and a wildmatch of the worker's filename.
        std::fs::write(root.join("ab.txt"), "OPERATOR FILE\n").unwrap();

        let baseline = WorktreeBaseline::capture(&root, "main");

        // The worker's file this turn. Its name contains glob metacharacters.
        std::fs::write(root.join("a[bc].txt"), "worker\n").unwrap();

        commit_worktree_deliverables(&root, &test_mol_id(), &baseline).expect("publish");

        let touched = head_paths(&root);
        assert!(
            touched.iter().any(|p| p.contains("a[bc].txt")),
            "the worker's own file must be published: {touched:?}"
        );
        assert!(
            !touched.contains(&"ab.txt".to_owned()),
            "a pathspec glob must not sweep an untouched operator file into the \
             worker's commit: {touched:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("ab.txt")).unwrap(),
            "OPERATOR FILE\n",
            "the operator's file must survive byte-identical"
        );
    }

    /// REGRESSION (Defect 2). A no-op turn on a worktree that already differs
    /// from `main` produces nothing — the real-work guard must say so instead
    /// of counting the previous turn's deliverable as this turn's.
    #[test]
    fn real_work_guard_rejects_no_op_turn_on_an_already_diverged_worktree() {
        let (_tmp, root) = init_repo();
        std::fs::write(root.join("previous-turn.txt"), "produced earlier").unwrap();

        let baseline = WorktreeBaseline::capture(&root, "main");
        // The worker does nothing at all.

        assert!(
            !local_worker_produced_real_work(&root, &baseline),
            "a turn that changed nothing is not real work, however dirty the branch already was"
        );
    }

    /// Fail-closed: an unobservable pre-run state attributes NOTHING to this
    /// turn. Without a "before" there is no proof of authorship, and a
    /// publisher that cannot prove authorship must not commit.
    #[test]
    fn unobserved_baseline_publishes_nothing() {
        let (_tmp, root) = init_repo();
        std::fs::write(root.join("result.md"), "deliverable").unwrap();

        let scoped = turn_scoped_deliverables(&root, &WorktreeBaseline::default()).unwrap();

        assert!(
            scoped.is_empty(),
            "an unobserved baseline must attribute nothing: {scoped:?}"
        );
    }

    /// Jesse #4: a file produced only under a cosmon-internal path (`.cosmon/`,
    /// `target/`, `.git/`) is NOT a deliverable — it must not rescue a no-op
    /// from the guard.
    #[test]
    fn real_work_guard_ignores_internal_only_output() {
        let (_tmp, root) = init_repo();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/build-artifact"), "noise").unwrap();
        std::fs::create_dir(root.join(".cosmon")).unwrap();
        std::fs::write(root.join(".cosmon/state"), "internal").unwrap();
        assert!(!local_worker_produced_real_work(
            &root,
            &WorktreeBaseline::pristine()
        ));
    }

    /// Create branch `feat/{id}` off `main`, add a commit dated `unix_ts`,
    /// and return to `main`.
    fn make_blocker_branch(root: &Path, id: &str, unix_ts: i64) {
        // Git accepts a raw unix timestamp only with the `@` prefix.
        let date = format!("@{unix_ts} +0000");
        git_in(root, &[], &["checkout", "-q", "-b", &format!("feat/{id}")]);
        std::fs::write(root.join(format!("{id}.out")), id).unwrap();
        git_in(root, &[], &["add", "-A"]);
        git_in(
            root,
            &[
                ("GIT_COMMITTER_DATE", date.as_str()),
                ("GIT_AUTHOR_DATE", date.as_str()),
            ],
            &["commit", "-q", "-m", id],
        );
        git_in(root, &[], &["checkout", "-q", "main"]);
    }

    /// A molecule blocked by the given ids, in the given `blocked_by()` order.
    fn blocked_by_mol(id: &str, blockers: &[&str]) -> MoleculeData {
        let mut mol = sample_molecule(id, MoleculeStatus::Pending);
        mol.typed_links = blockers
            .iter()
            .map(|b| cosmon_core::interaction::MoleculeLink::BlockedBy {
                source: MoleculeId::new(*b).unwrap(),
            })
            .collect();
        mol
    }

    // Valid `PREFIX-YYYYMMDD-XXXX` molecule IDs (the `MoleculeId` constructor
    // rejects free-form strings). B1/B2 are the two blockers, D the dependent.
    const B1: &str = "task-20260712-b001";
    const B2: &str = "task-20260712-b002";
    const D: &str = "task-20260712-d001";

    // ── Molecule-owned integration base (`--base`, task-20260725-61fa) ──

    /// `--base <existing-branch>` is accepted and becomes the molecule's base.
    #[test]
    fn tackle_base_flag_selects_an_existing_branch() {
        let (_tmp, root) = init_repo();
        git_in(&root, &[], &["branch", "release/2.0"]);

        assert_eq!(
            resolve_tackle_base(&root, Some("release/2.0"), None).unwrap(),
            Some("release/2.0".to_owned())
        );
    }

    /// `--base` naming a branch that does not exist is refused up front —
    /// the alternative is cutting from the ambient HEAD while recording a
    /// base the work can never merge into.
    #[test]
    fn tackle_base_flag_refuses_a_missing_branch() {
        let (_tmp, root) = init_repo();

        let err = resolve_tackle_base(&root, Some("release/nope"), None)
            .expect_err("a missing base must be refused");
        assert!(
            err.to_string().contains("release/nope"),
            "the refusal must name the branch: {err}"
        );
    }

    /// Without `--base`, a re-tackle keeps the base a previous tackle
    /// persisted — the operator does not have to retype it.
    #[test]
    fn tackle_without_base_flag_keeps_the_persisted_base() {
        let (_tmp, root) = init_repo();

        assert_eq!(
            resolve_tackle_base(&root, None, Some("release/2.0".to_owned())).unwrap(),
            Some("release/2.0".to_owned())
        );
    }

    /// A molecule that never had a base stays base-less: the branch is cut
    /// from the ambient HEAD and `cs done` uses the historical chain.
    #[test]
    fn tackle_without_base_and_without_history_is_none() {
        let (_tmp, root) = init_repo();
        assert_eq!(resolve_tackle_base(&root, None, None).unwrap(), None);
    }

    /// The cut itself: with a base, the worker's branch descends from *that*
    /// branch, not from whatever the main checkout had checked out.
    #[test]
    fn worktree_branch_is_cut_from_the_requested_base() {
        let (tmp, root) = init_repo();
        // A base branch that diverges from main by one commit.
        git_in(&root, &[], &["checkout", "-q", "-b", "release/2.0"]);
        std::fs::write(root.join("release-only.txt"), "release").unwrap();
        git_in(&root, &[], &["add", "-A"]);
        git_in(&root, &[], &["commit", "-q", "-m", "release-only"]);
        // Main is where the ambient HEAD sits — the wrong parent for this cut.
        git_in(&root, &[], &["checkout", "-q", "main"]);

        let wt = tmp.path().join("wt");
        create_worktree(&root, &wt, "feat/based", Some("release/2.0")).unwrap();

        let ancestor = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["merge-base", "--is-ancestor", "release/2.0", "feat/based"])
            .status()
            .expect("git merge-base");
        assert!(
            ancestor.success(),
            "the worker's branch must descend from the requested base"
        );
        assert!(
            wt.join("release-only.txt").exists(),
            "the worktree must contain the base's content, not main's"
        );
    }

    /// No blockers → branch from HEAD/main (`None`).
    #[test]
    fn branch_start_point_no_blockers_is_none() {
        let (_tmp, root) = init_repo();
        let mol = sample_molecule("task-20260712-5010", MoleculeStatus::Pending);
        assert_eq!(resolve_branch_start_point(&root, &mol), None);
    }

    /// A single existing blocker branch is selected.
    #[test]
    fn branch_start_point_single_blocker_selected() {
        let (_tmp, root) = init_repo();
        make_blocker_branch(&root, B1, 1_000_000);
        let mol = blocked_by_mol(D, &[B1]);
        assert_eq!(
            resolve_branch_start_point(&root, &mol),
            Some(format!("feat/{B1}"))
        );
    }

    /// A blocker whose branch does not exist locally is skipped, falling
    /// back to `None` (branch from main — its output is already merged).
    #[test]
    fn branch_start_point_missing_branch_is_none() {
        let (_tmp, root) = init_repo();
        let mol = blocked_by_mol(D, &["task-20260712-9999"]);
        assert_eq!(resolve_branch_start_point(&root, &mol), None);
    }

    /// The core C6-2 pin: with **two live blocker branches**, selection is by
    /// most-recent tip commit — NOT `blocked_by()` iteration order. B1 is
    /// listed first but B2 has the newer commit, so `feat/{B2}` must win.
    /// Reverting to first-existing selection reddens this test.
    #[test]
    fn branch_start_point_multi_blocker_picks_most_recent_not_first() {
        let (_tmp, root) = init_repo();
        // B1 is older; B2 is newer. B1 is declared first in blocked_by order.
        make_blocker_branch(&root, B1, 1_000_000);
        make_blocker_branch(&root, B2, 2_000_000);
        let mol = blocked_by_mol(D, &[B1, B2]);
        assert_eq!(
            resolve_branch_start_point(&root, &mol),
            Some(format!("feat/{B2}")),
            "most-recent tip (B2) must win over first-in-blocked_by (B1)"
        );
    }

    /// The order of `blocked_by()` must not change the result — same two
    /// branches, reversed declaration order, still selects the newer tip.
    #[test]
    fn branch_start_point_multi_blocker_order_independent() {
        let (_tmp, root) = init_repo();
        make_blocker_branch(&root, B1, 1_000_000);
        make_blocker_branch(&root, B2, 2_000_000);
        // Reversed: newer branch declared first this time.
        let mol = blocked_by_mol(D, &[B2, B1]);
        assert_eq!(
            resolve_branch_start_point(&root, &mol),
            Some(format!("feat/{B2}")),
        );
    }

    /// Exact-timestamp tie → deterministic: the first-declared blocker wins
    /// (we only replace on a strictly-greater tip). Pins the tie-break so a
    /// future refactor can't silently make it order-dependent-but-unspecified.
    #[test]
    fn branch_start_point_tie_breaks_to_first_declared() {
        let (_tmp, root) = init_repo();
        make_blocker_branch(&root, B1, 1_500_000);
        make_blocker_branch(&root, B2, 1_500_000);
        let mol = blocked_by_mol(D, &[B1, B2]);
        assert_eq!(
            resolve_branch_start_point(&root, &mol),
            Some(format!("feat/{B1}")),
            "equal timestamps break to the first-declared blocker"
        );
    }

    // -- Q5a: six-level adapter resolution chain (task-20260530-c089,
    //    extended by task-20260531-c99e: env + global tiers) ----------------

    /// Build an [`AdaptersConfig`] whose `[adapters.default]` is `name`.
    fn cfg_with_default(name: &str) -> cosmon_core::config::AdaptersConfig {
        cosmon_core::config::AdaptersConfig {
            default: Some(name.to_owned()),
            entries: std::collections::BTreeMap::new(),
        }
    }

    /// Per-galaxy config path used by the resolution-chain tests.
    fn galaxy_cfg_path() -> &'static Path {
        Path::new("/tmp/.cosmon/config.toml")
    }

    /// Global config path used by the resolution-chain tests.
    fn global_cfg_path() -> &'static Path {
        Path::new("/tmp/.config/cosmon/config.toml")
    }

    #[test]
    fn adapter_chain_flag_beats_everything() {
        // --adapter is rank 1: it wins over a step pin, env, and both configs.
        let cfg = cfg_with_default("openai");
        let global = cfg_with_default("anthropic");
        let (name, source) = resolve_adapter_selection(
            Some("aider"),
            Some(("claude", "deep-think", "panel")),
            Some("openai"),
            Some(&cfg),
            galaxy_cfg_path(),
            Some(&global),
            global_cfg_path(),
        );
        assert_eq!(name, "aider");
        assert!(matches!(source, AdapterSelectionSource::Cli { flag } if flag == "aider"));
    }

    #[test]
    fn adapter_chain_formula_step_beats_env_config_and_floor() {
        // No flag → the formula-step pin (rank 2) wins over env AND both
        // configs: a correctness need outranks a blanket preference.
        let cfg = cfg_with_default("local");
        let (name, source) = resolve_adapter_selection(
            None,
            Some(("claude", "deep-think", "panel")),
            Some("openai"),
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(name, "claude");
        assert!(matches!(
            source,
            AdapterSelectionSource::FormulaStep { formula, step_id }
                if formula == "deep-think" && step_id == "panel"
        ));
    }

    #[test]
    fn adapter_chain_env_beats_both_configs() {
        // No flag, no step pin → $COSMON_DEFAULT_ADAPTER (rank 3) wins over
        // both the per-galaxy and the global config.
        let cfg = cfg_with_default("claude");
        let global = cfg_with_default("anthropic");
        let (name, source) = resolve_adapter_selection(
            None,
            None,
            Some("openai"),
            Some(&cfg),
            galaxy_cfg_path(),
            Some(&global),
            global_cfg_path(),
        );
        assert_eq!(name, "openai");
        assert!(matches!(
            source,
            AdapterSelectionSource::EnvVar { var } if var == "COSMON_DEFAULT_ADAPTER"
        ));
    }

    #[test]
    fn adapter_chain_env_empty_string_is_unset() {
        // An empty env value is treated as unset: it falls through to the
        // per-galaxy config rather than pinning an empty adapter name.
        let cfg = cfg_with_default("claude");
        let (name, source) = resolve_adapter_selection(
            None,
            None,
            Some(""),
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(name, "claude");
        assert!(matches!(
            source,
            AdapterSelectionSource::Config { key, .. } if key == "adapters.default"
        ));
    }

    #[test]
    fn adapter_chain_per_galaxy_beats_global() {
        // No flag, no step pin, no env, per-galaxy default present → it wins
        // (rank 4) and the global config is ignored: a committed per-galaxy
        // choice outranks the uncommitted machine preference.
        let cfg = cfg_with_default("claude");
        let global = cfg_with_default("anthropic");
        let (name, source) = resolve_adapter_selection(
            None,
            None,
            None,
            Some(&cfg),
            galaxy_cfg_path(),
            Some(&global),
            global_cfg_path(),
        );
        assert_eq!(name, "claude");
        assert!(matches!(
            source,
            AdapterSelectionSource::Config { key, .. } if key == "adapters.default"
        ));
    }

    #[test]
    fn adapter_chain_global_config_when_per_galaxy_silent() {
        // No flag, no step pin, no env, per-galaxy silent, global present →
        // the global config (rank 5) resolves, with honest provenance.
        let global = cfg_with_default("anthropic");
        for galaxy in [None, Some(cosmon_core::config::AdaptersConfig::default())] {
            let (name, source) = resolve_adapter_selection(
                None,
                None,
                None,
                galaxy.as_ref(),
                galaxy_cfg_path(),
                Some(&global),
                global_cfg_path(),
            );
            assert_eq!(name, "anthropic");
            assert!(matches!(
                source,
                AdapterSelectionSource::GlobalConfig { ref path }
                    if path == "/tmp/.config/cosmon/config.toml"
            ));
        }
    }

    #[test]
    fn adapter_chain_floor_is_local_and_config_undeletable() {
        // Nothing set anywhere — no flag, no step pin, no env, no per-galaxy
        // default, no global default → the built-in "local" floor (rank 6).
        // This is the load-bearing invariant: deleting every config row and
        // unsetting the env can never reach Claude.
        for galaxy in [None, Some(cosmon_core::config::AdaptersConfig::default())] {
            for global in [None, Some(cosmon_core::config::AdaptersConfig::default())] {
                let (name, source) = resolve_adapter_selection(
                    None,
                    None,
                    None,
                    galaxy.as_ref(),
                    galaxy_cfg_path(),
                    global.as_ref(),
                    global_cfg_path(),
                );
                assert_eq!(name, "local", "the code floor is local, never claude");
                assert!(matches!(source, AdapterSelectionSource::Default { .. }));
            }
        }
    }

    #[test]
    fn adapter_chain_flag_beats_config_when_no_step_pin() {
        let cfg = cfg_with_default("local");
        let (name, source) = resolve_adapter_selection(
            Some("claude"),
            None,
            None,
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(name, "claude");
        assert!(matches!(source, AdapterSelectionSource::Cli { .. }));
    }

    // -- C1: six-level MODEL resolution chain (delib-20260704-b476) --------
    //    The model sibling of the adapter chain, floor `None` not a
    //    constant, config tiers scoped per adapter.

    /// Build an [`AdaptersConfig`] with `[adapters.<adapter>].default_model`
    /// set to `model`, so the config-tier model lookups have something to
    /// resolve. `default` (the adapter-name tier) is left `None`.
    fn cfg_with_model(adapter: &str, model: &str) -> cosmon_core::config::AdaptersConfig {
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            adapter.to_owned(),
            cosmon_core::config::AdapterEntry {
                default_model: Some(model.to_owned()),
                ..cosmon_core::config::AdapterEntry::default()
            },
        );
        cosmon_core::config::AdaptersConfig {
            default: None,
            entries,
        }
    }

    #[test]
    fn model_chain_flag_beats_everything() {
        // --model is rank 1: it wins over a step pin, env, and both configs.
        let cfg = cfg_with_model("claude", "cfg-model");
        let global = cfg_with_model("claude", "global-model");
        let (model, source) = resolve_model_selection(
            Some("flag-model"),
            Some(("pin-model", "deep-think", "panel")),
            Some(("env-model", "COSMON_DEFAULT_MODEL")),
            "claude",
            Some(&cfg),
            galaxy_cfg_path(),
            Some(&global),
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("flag-model"));
        assert!(matches!(source, ModelSelectionSource::Flag { flag } if flag == "flag-model"));
    }

    #[test]
    fn model_chain_formula_pin_beats_env_and_config() {
        // No flag → the formula-step model pin (rank 2) wins over env AND
        // both configs: a correctness need outranks a blanket preference.
        let cfg = cfg_with_model("claude", "cfg-model");
        let (model, source) = resolve_model_selection(
            None,
            Some(("pin-model", "deep-think", "panel")),
            Some(("env-model", "COSMON_DEFAULT_MODEL")),
            "claude",
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("pin-model"));
        assert!(matches!(
            source,
            ModelSelectionSource::FormulaPin { formula, step_id }
                if formula == "deep-think" && step_id == "panel"
        ));
    }

    #[test]
    fn model_chain_env_beats_both_configs_and_records_var_name() {
        // No flag, no pin → the env tier (rank 3) wins over both configs,
        // and the recorded var name is the one that actually fired (the
        // legacy $ANTHROPIC_MODEL carrier here, not the canonical name).
        let cfg = cfg_with_model("claude", "cfg-model");
        let global = cfg_with_model("claude", "global-model");
        let (model, source) = resolve_model_selection(
            None,
            None,
            Some(("env-model", "ANTHROPIC_MODEL")),
            "claude",
            Some(&cfg),
            galaxy_cfg_path(),
            Some(&global),
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("env-model"));
        assert!(matches!(
            source,
            ModelSelectionSource::EnvVar { var } if var == "ANTHROPIC_MODEL"
        ));
    }

    #[test]
    fn model_chain_config_is_scoped_to_the_resolved_adapter() {
        // No flag, no pin, no env → the per-galaxy config (rank 4) resolves,
        // scoped to the adapter: the same config carries no default_model for
        // a *different* adapter, so a mismatched adapter falls through.
        let cfg = cfg_with_model("claude", "cfg-model");
        let (model, source) = resolve_model_selection(
            None,
            None,
            None,
            "claude",
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("cfg-model"));
        assert!(matches!(
            source,
            ModelSelectionSource::Config { key, .. }
                if key == "adapters.claude.default_model"
        ));
        // Same config, different adapter → the claude row is invisible, so
        // the chain hits the floor (`None`), never leaking claude's model.
        let (other, other_source) = resolve_model_selection(
            None,
            None,
            None,
            "openai",
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(other, None);
        assert!(matches!(other_source, ModelSelectionSource::Default { .. }));
    }

    #[test]
    fn cosmon_default_model_env_is_never_scoped_away() {
        // The explicit, adapter-agnostic `$COSMON_DEFAULT_MODEL` hammer is an
        // operator's deliberate act: it names a model for whatever adapter is
        // dispatched, so it must resolve on every one of them. Pinned here
        // because the env tier is where a namespace-scoping guard would most
        // plausibly be added, and this hammer is the one env carrier such a
        // guard must never touch.
        let env = Some(("mistral-large-latest", "COSMON_DEFAULT_MODEL"));
        let (model, source) = resolve_model_selection(
            None,
            None,
            env,
            "openai",
            None,
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("mistral-large-latest"));
        assert!(matches!(
            source,
            ModelSelectionSource::EnvVar { ref var } if var == "COSMON_DEFAULT_MODEL"
        ));
    }

    #[test]
    fn model_chain_per_galaxy_beats_global() {
        // Both configs carry a claude default_model → the per-galaxy one wins.
        let cfg = cfg_with_model("claude", "cfg-model");
        let global = cfg_with_model("claude", "global-model");
        let (model, source) = resolve_model_selection(
            None,
            None,
            None,
            "claude",
            Some(&cfg),
            galaxy_cfg_path(),
            Some(&global),
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("cfg-model"));
        assert!(matches!(source, ModelSelectionSource::Config { .. }));
    }

    #[test]
    fn model_chain_global_config_when_per_galaxy_silent() {
        // Per-galaxy silent, global present → the global config (rank 5) wins.
        let global = cfg_with_model("claude", "global-model");
        for galaxy in [None, Some(cosmon_core::config::AdaptersConfig::default())] {
            let (model, source) = resolve_model_selection(
                None,
                None,
                None,
                "claude",
                galaxy.as_ref(),
                galaxy_cfg_path(),
                Some(&global),
                global_cfg_path(),
            );
            assert_eq!(model.as_deref(), Some("global-model"));
            assert!(matches!(
                source,
                ModelSelectionSource::GlobalConfig { ref path }
                    if path == "/tmp/.config/cosmon/config.toml"
            ));
        }
    }

    #[test]
    fn model_chain_floor_is_none_not_a_strong_constant() {
        // Nothing set anywhere → the floor is `None`: cosmon pins no model
        // and the adapter's own default applies. This is von-neumann's
        // minimax floor — silence NEVER resolves to a named (strong) model.
        for galaxy in [None, Some(cosmon_core::config::AdaptersConfig::default())] {
            for global in [None, Some(cosmon_core::config::AdaptersConfig::default())] {
                let (model, source) = resolve_model_selection(
                    None,
                    None,
                    None,
                    "claude",
                    galaxy.as_ref(),
                    galaxy_cfg_path(),
                    global.as_ref(),
                    global_cfg_path(),
                );
                assert_eq!(model, None, "the model floor is None, never a strong id");
                assert!(matches!(source, ModelSelectionSource::Default { .. }));
            }
        }
    }

    /// Serve exactly one canned HTTP response on an ephemeral port, then
    /// exit. Returns the base URL. Enough to drive the preflight without
    /// pulling a test-server dependency into the CLI.
    fn one_shot_http(body: &'static str, status_line: &'static str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0_u8; 1024];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    fn preflight_timeout() -> std::time::Duration {
        std::time::Duration::from_secs(PREFLIGHT_TIMEOUT_SECS)
    }

    #[test]
    fn preflight_refuses_the_empty_ollama_that_collapsed_two_molecules() {
        // THE regression test (task-20260719-f45b). On 2026-07-19 an Ollama
        // was running and answering, but had nothing pulled — it replies
        // `{"object":"list","data":null}`. Two molecules were dispatched to
        // it, spawned workers that died in ~30 s, and were auto-collapsed by
        // the patrol into a TERMINAL state, losing the work.
        //
        // Reachable-but-empty must refuse, and must say so as
        // `ModelNotServed` (pull a model) — not `Unreachable` (start the
        // daemon), which would send the operator to the wrong repair.
        let base = one_shot_http(r#"{"object":"list","data":null}"#, "200 OK");
        let err = preflight_local_adapter_model(&base, "qwen3:8b", "ollama", preflight_timeout())
            .expect_err("an Ollama serving no models must refuse the dispatch");
        match err {
            LocalPreflightError::ModelNotServed {
                model, available, ..
            } => {
                assert_eq!(model, "qwen3:8b");
                assert!(
                    available.is_empty(),
                    "a null `data` means no models served, not a parse failure"
                );
            }
            unreachable @ LocalPreflightError::Unreachable { .. } => {
                panic!("expected ModelNotServed, got {unreachable:?}")
            }
            unauthorized @ LocalPreflightError::Unauthorized { .. } => {
                panic!("expected ModelNotServed, got {unauthorized:?}")
            }
        }
    }

    #[test]
    fn preflight_admits_a_model_the_backend_actually_serves() {
        // The healthy path must NOT refuse — a preflight that blocks good
        // dispatches is worse than none.
        let base = one_shot_http(
            r#"{"object":"list","data":[{"id":"qwen3:8b"},{"id":"llama3:8b"}]}"#,
            "200 OK",
        );
        assert!(
            preflight_local_adapter_model(&base, "qwen3:8b", "ollama", preflight_timeout()).is_ok()
        );
    }

    #[test]
    fn preflight_refuses_an_explicitly_pinned_but_unpulled_model() {
        // Why the guard is on "can the backend serve it", not on "was a
        // model selected": here a model IS pinned, so a None-check would
        // wave this through — and the worker would die exactly as the two
        // collapsed molecules did. The served-model check catches it.
        let base = one_shot_http(r#"{"object":"list","data":[{"id":"llama3:8b"}]}"#, "200 OK");
        let err = preflight_local_adapter_model(&base, "qwen3:8b", "ollama", preflight_timeout())
            .expect_err("a pinned-but-unpulled model must refuse");
        match err {
            LocalPreflightError::ModelNotServed { available, .. } => {
                assert_eq!(available, vec!["llama3:8b".to_owned()]);
            }
            unreachable @ LocalPreflightError::Unreachable { .. } => {
                panic!("expected ModelNotServed, got {unreachable:?}")
            }
            unauthorized @ LocalPreflightError::Unauthorized { .. } => {
                panic!("expected ModelNotServed, got {unauthorized:?}")
            }
        }
    }

    #[test]
    fn preflight_refuses_when_the_backend_is_unreachable() {
        // Nothing listening: bind a port, drop the listener, reuse the addr.
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("addr")
        };
        let err = preflight_local_adapter_model(
            &format!("http://{addr}"),
            "qwen3:8b",
            "ollama",
            std::time::Duration::from_millis(500),
        )
        .expect_err("a dead backend must refuse the dispatch");
        assert!(
            matches!(err, LocalPreflightError::Unreachable { .. }),
            "a dead backend is Unreachable (start it), not ModelNotServed (pull a model); got {err:?}"
        );
    }

    /// An OpenAI-compatible server commonly publishes its endpoint as
    /// `…/v1`.  The local resolver owns stripping that suffix, so both the
    /// preflight and the worker use the same host root rather than producing
    /// a `…/v1/v1/models` probe.
    #[test]
    fn local_base_url_normalizes_a_trailing_v1_before_any_probe() {
        let entry = AdapterEntry {
            base_url: Some("http://inference-box:8000/v1/".to_owned()),
            ..AdapterEntry::default()
        };
        assert_eq!(
            resolve_local_base_url(Some(&entry)),
            "http://inference-box:8000"
        );
    }

    /// Authentication failures are actionable configuration errors, not an
    /// indication that the configured server cannot be reached.
    #[test]
    fn preflight_classifies_unauthorized_responses_separately() {
        let base = one_shot_http(r#"{"error":"missing bearer token"}"#, "401 Unauthorized");
        let err =
            preflight_local_adapter_model(&base, "model", "configured-key", preflight_timeout())
                .expect_err("an authenticated endpoint must reject an absent key");
        assert!(
            matches!(err, LocalPreflightError::Unauthorized { .. }),
            "401 must be Unauthorized, got {err:?}"
        );
    }

    #[test]
    fn preflight_diagnostics_put_existing_servers_before_destructive_repairs() {
        // The refusal text is the whole operator-facing payload: it must
        // name the fix and state that the molecule survived, because the
        // failure mode being replaced is a SILENT terminal collapse.
        let empty = LocalPreflightError::ModelNotServed {
            base_url: "http://localhost:11434".to_owned(),
            model: "qwen3:8b".to_owned(),
            available: Vec::new(),
        }
        .to_string();
        assert!(
            empty.contains("ask the user before starting a server or downloading a model"),
            "{empty}"
        );
        assert!(
            empty.contains("docs/guides/local-model-selection.md"),
            "{empty}"
        );
        assert!(empty.contains("ollama pull qwen3:8b`"), "{empty}");
        assert!(empty.contains("no models at all"), "{empty}");
        assert!(empty.contains("still tacklable"), "{empty}");

        let dead = LocalPreflightError::Unreachable {
            base_url: "http://localhost:11434".to_owned(),
            detail: "connection refused".to_owned(),
        }
        .to_string();
        assert!(
            dead.contains("ask the user before starting a server or downloading a model"),
            "{dead}"
        );
        assert!(dead.contains("[adapters.local].base_url"), "{dead}");
        assert!(
            dead.contains("docs/guides/local-model-selection.md"),
            "{dead}"
        );
        assert!(dead.contains("still tacklable"), "{dead}");

        let custom = LocalPreflightError::ModelNotServed {
            base_url: "http://inference-box:8000".to_owned(),
            model: "served-elsewhere".to_owned(),
            available: vec!["served-here".to_owned()],
        }
        .to_string();
        assert!(
            custom.contains("COSMON_LOCAL_MODEL=served-here"),
            "{custom}"
        );
        assert!(!custom.contains("ollama"), "{custom}");
    }

    #[test]
    fn local_api_key_keeps_the_ollama_sentinel_without_a_configured_binding() {
        assert_eq!(local_api_key(None), "ollama");
    }

    #[test]
    fn local_api_key_reads_the_configured_binding() {
        let entry = AdapterEntry {
            api_key_env: Some("LOCAL_INFERENCE_TOKEN".to_owned()),
            ..AdapterEntry::default()
        };
        assert_eq!(
            local_api_key_from(Some(&entry), |name| {
                (name == "LOCAL_INFERENCE_TOKEN").then(|| "test-token".to_owned())
            }),
            "test-token"
        );
    }

    #[test]
    fn preflight_and_worker_resolve_the_same_model() {
        // The preflight is only meaningful if it checks the model the
        // worker will actually run. Both call `resolve_local_model`; this
        // pins the two top tiers, which short-circuit above the env tier
        // and so are safe under test parallelism.
        let cfg = cosmon_core::config::AdapterEntry {
            default_model: Some("llama3:8b".to_owned()),
            ..Default::default()
        };

        assert_eq!(
            resolve_local_model(Some("qwen3:8b"), Some(&cfg)),
            "qwen3:8b",
            "an explicit pin outranks config"
        );
        assert_eq!(
            resolve_local_model(None, Some(&cfg)),
            "llama3:8b",
            "config default applies when nothing is pinned"
        );
        assert_eq!(
            resolve_local_model(Some(""), Some(&cfg)),
            "llama3:8b",
            "an empty pin is unset, not an empty model id"
        );
    }

    #[test]
    fn local_model_origin_tracks_the_mechanism_that_answered() {
        // COSMON #23 — the model alone is not actionable. A user who reads
        // `qwen3:8b` cannot tell whether their config row lost or was never
        // consulted; the origin is what turns the notice into a repair.
        // Only the two top tiers are exercised: they short-circuit above the
        // env tier and so are safe under test parallelism.
        let cfg = cosmon_core::config::AdapterEntry {
            default_model: Some("llama3:8b".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            resolve_local_model_with_origin(Some("qwen2.5:32b"), Some(&cfg)),
            ("qwen2.5:32b".to_owned(), LocalModelOrigin::Pin)
        );
        assert_eq!(
            resolve_local_model_with_origin(None, Some(&cfg)),
            ("llama3:8b".to_owned(), LocalModelOrigin::ConfigRow)
        );
    }

    #[test]
    fn local_model_notice_names_every_override() {
        // This one line is the whole discoverability surface: the reported
        // defect was a user concluding the model was hardcoded because
        // nothing ever named a knob. Each mechanism must appear verbatim,
        // spelled exactly as it is typed.
        let notice = local_model_notice(
            "qwen3:8b",
            LocalModelOrigin::BuiltinDefault,
            "http://localhost:11434",
        );
        for needle in [
            "qwen3:8b",
            "--model",
            "[adapters.local].default_model",
            "COSMON_LOCAL_MODEL",
            "built-in default",
            "http://localhost:11434",
        ] {
            assert!(notice.contains(needle), "missing `{needle}` in: {notice}");
        }
    }

    #[test]
    fn model_chain_empty_flag_and_env_are_unset() {
        // An empty `--model ""` and an empty env value are both treated as
        // unset: they fall through rather than pinning an empty model id.
        let cfg = cfg_with_model("claude", "cfg-model");
        let (model, source) = resolve_model_selection(
            Some(""),
            None,
            Some(("", "COSMON_DEFAULT_MODEL")),
            "claude",
            Some(&cfg),
            galaxy_cfg_path(),
            None,
            global_cfg_path(),
        );
        assert_eq!(model.as_deref(), Some("cfg-model"));
        assert!(matches!(source, ModelSelectionSource::Config { .. }));
    }

    /// The C1 output criterion: two sibling dispatches pinning *different*
    /// models resolve to independent pins with no cross-contamination, and
    /// each flows through the claude `ANTHROPIC_MODEL` closure-shadow as its
    /// own byte string — the isolation the whole feature exists to provide
    /// (strong is never inherited; resolution is a pure per-dispatch fn).
    #[test]
    fn two_sibling_model_pins_produce_independent_command_env() {
        let build_env = |pin: Option<&str>| {
            let (preferred, _src) = resolve_model_selection(
                pin,
                None,
                None,
                "claude",
                None,
                galaxy_cfg_path(),
                None,
                global_cfg_path(),
            );
            // Mirror the spawn-time closure-shadow at tackle.rs: the resolved
            // pin is what `build_claude_command` reads for `ANTHROPIC_MODEL`.
            preferred
        };
        let worker_a = build_env(Some("claude-fable-5"));
        let worker_b = build_env(Some("claude-opus-4-8"));
        assert_eq!(worker_a.as_deref(), Some("claude-fable-5"));
        assert_eq!(worker_b.as_deref(), Some("claude-opus-4-8"));
        // No shared mutable state: resolving A did not alter B's resolution.
        assert_ne!(worker_a, worker_b);
        // A third sibling with no pin resolves to the floor `None` — it does
        // NOT inherit either sibling's strong model.
        let worker_c = build_env(None);
        assert_eq!(worker_c, None);
    }

    // -- C4: strong cost-class + fail-closed ceiling (delib-20260704-b476) --
    //    The pure decision logic lives in `cosmon_core::model_budget` (tested
    //    there); these exercise the `cs tackle`-side helpers that feed it —
    //    the per-adapter strong-set union and the `events.jsonl` fold — plus
    //    their composition through the gate at the cap.

    #[test]
    fn strong_set_unions_per_galaxy_and_global() {
        let mut galaxy_entries = std::collections::BTreeMap::new();
        galaxy_entries.insert(
            "claude".to_owned(),
            cosmon_core::config::AdapterEntry {
                strong: vec!["claude-fable-5".to_owned()],
                ..Default::default()
            },
        );
        let galaxy = cosmon_core::config::AdaptersConfig {
            default: None,
            entries: galaxy_entries,
        };
        let mut global_entries = std::collections::BTreeMap::new();
        global_entries.insert(
            "claude".to_owned(),
            cosmon_core::config::AdapterEntry {
                // Overlap on fable-5 (must dedup) + a new id (must union in).
                strong: vec!["claude-fable-5".to_owned(), "claude-opus-4-8".to_owned()],
                ..Default::default()
            },
        );
        let global = cosmon_core::config::AdaptersConfig {
            default: None,
            entries: global_entries,
        };
        let set = adapter_strong_set(Some(&galaxy), Some(&global), "claude");
        assert_eq!(set.len(), 2, "fable-5 deduped, opus unioned in");
        assert!(set.iter().any(|s| s == "claude-fable-5"));
        assert!(set.iter().any(|s| s == "claude-opus-4-8"));
        // An adapter with no rows anywhere → empty (fail-open: nothing strong).
        assert!(adapter_strong_set(Some(&galaxy), Some(&global), "aider").is_empty());
    }

    #[test]
    fn dispatch_fold_reads_model_selected_and_skips_the_floor() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path();
        let mol = MoleculeId::new("task-20260705-aaaa").unwrap();
        // Two concrete pins + one floor (`None`, must be skipped by the fold).
        emit_model_selected(
            state_dir,
            &mol,
            "claude",
            Some("claude-fable-5"),
            ModelSelectionSource::Flag {
                flag: "claude-fable-5".to_owned(),
            },
        );
        emit_model_selected(
            state_dir,
            &mol,
            "openai",
            Some("gpt-strong"),
            ModelSelectionSource::Flag {
                flag: "gpt-strong".to_owned(),
            },
        );
        emit_model_selected(
            state_dir,
            &mol,
            "local",
            None,
            ModelSelectionSource::Default {
                fallback_reason: "floor".to_owned(),
            },
        );
        let records = load_strong_dispatch_records(state_dir).expect("log is readable");
        assert_eq!(records.len(), 2, "the None floor is not a record");
        assert!(records.iter().any(|r| r.model == "claude-fable-5"));
        assert!(records.iter().any(|r| r.model == "gpt-strong"));
    }

    /// A never-created log is a *trustworthy zero* (`Ok(empty)`), NOT an
    /// unreadable one (`Err`). Only a genuinely unreadable log fails closed;
    /// a fresh galaxy with no dispatch history must route normally.
    #[test]
    fn absent_event_log_is_trustworthy_zero_not_unavailable() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path();
        let records = load_strong_dispatch_records(state_dir)
            .expect("an absent log is a genuine empty, not an unreadable error");
        assert!(records.is_empty());
    }

    /// End-to-end of the C4 output criterion: with `K` strong dispatches
    /// already on the log, the (K+1)th strong pin fails closed. The fold
    /// (`load_strong_dispatch_records` + `count_strong_in_window`) feeds the
    /// gate; the gate refuses / downgrades per policy.
    #[test]
    fn kth_plus_one_strong_dispatch_fails_closed() {
        use cosmon_core::model_budget::{
            count_strong_in_window, is_strong_model, strong_gate, OverflowPolicy, StrongGate,
        };
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path();
        let mol = MoleculeId::new("task-20260705-bbbb").unwrap();
        let strong = vec!["claude-fable-5".to_owned()];
        // Cap K = 2. Land exactly 2 strong dispatches on the log.
        for _ in 0..2 {
            emit_model_selected(
                state_dir,
                &mol,
                "claude",
                Some("claude-fable-5"),
                ModelSelectionSource::Flag {
                    flag: "claude-fable-5".to_owned(),
                },
            );
        }
        let records = load_strong_dispatch_records(state_dir).expect("log is readable");
        let now = chrono::Utc::now();
        let count = count_strong_in_window(&records, now, chrono::Duration::hours(24), |_a, m| {
            is_strong_model(&strong, m)
        });
        assert_eq!(count, 2, "two strong dispatches counted in the window");
        // The 3rd (positive-act) strong pin is at the cap → fails closed.
        let flag = ModelSelectionSource::Flag {
            flag: "claude-fable-5".to_owned(),
        };
        assert_eq!(
            strong_gate(true, &flag, count, Some(2), OverflowPolicy::Abort),
            StrongGate::Abort {
                strong_count: 2,
                cap: 2
            }
        );
        assert!(matches!(
            strong_gate(true, &flag, count, Some(2), OverflowPolicy::Downgrade),
            StrongGate::Downgrade { .. }
        ));
        // A widened cap (K=3) still admits the 3rd dispatch.
        assert_eq!(
            strong_gate(true, &flag, count, Some(3), OverflowPolicy::Abort),
            StrongGate::AllowStrong
        );
    }

    #[test]
    fn test_resolve_exact_match() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        let resolved = resolve_molecule(&store, "idea-20260407-abcd").unwrap();
        assert_eq!(resolved.id.as_str(), "idea-20260407-abcd");
    }

    #[test]
    fn test_resolve_prefix_match() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        let resolved = resolve_molecule(&store, "idea-20260407-ab").unwrap();
        assert_eq!(resolved.id.as_str(), "idea-20260407-abcd");
    }

    #[test]
    fn test_resolve_substring_match() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        let resolved = resolve_molecule(&store, "abcd").unwrap();
        assert_eq!(resolved.id.as_str(), "idea-20260407-abcd");
    }

    #[test]
    fn test_resolve_topic_match() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mut mol = sample_molecule("task-20260407-42a8", MoleculeStatus::Pending);
        mol.variables
            .insert("topic".to_owned(), "fix send-keys escaping".to_owned());
        store.save_molecule(&mol.id, &mol).unwrap();

        let resolved = resolve_molecule(&store, "fix send-keys").unwrap();
        assert_eq!(resolved.id.as_str(), "task-20260407-42a8");
    }

    #[test]
    fn test_resolve_topic_case_insensitive() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mut mol = sample_molecule("task-20260407-42a8", MoleculeStatus::Pending);
        mol.variables
            .insert("topic".to_owned(), "Fix Send-Keys".to_owned());
        store.save_molecule(&mol.id, &mol).unwrap();

        let resolved = resolve_molecule(&store, "fix send-keys").unwrap();
        assert_eq!(resolved.id.as_str(), "task-20260407-42a8");
    }

    #[test]
    fn test_resolve_formula_id_match() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("task-20260407-abcd", MoleculeStatus::Pending);
        // formula_id is "idea-to-plan" from sample_molecule
        store.save_molecule(&mol.id, &mol).unwrap();

        let resolved = resolve_molecule(&store, "idea-to-plan").unwrap();
        assert_eq!(resolved.id.as_str(), "task-20260407-abcd");
    }

    // -----------------------------------------------------------------
    // Unresolvable formula id (task-20260725-eb3b)
    // -----------------------------------------------------------------

    /// The sentence an operator acts on: which id, and where cosmon looked.
    #[test]
    fn absence_reason_names_the_id_and_the_searched_path() {
        let resolution = FormulaResolution::NotFound {
            path: PathBuf::from("/g/.cosmon/formulas/task-work-reasoning.formula.toml"),
        };
        let reason = resolution
            .absence_reason("task-work-reasoning")
            .expect("a not-found id must carry a reason");
        assert!(reason.contains("task-work-reasoning"), "{reason}");
        assert!(reason.contains("/g/.cosmon/formulas"), "{reason}");
        assert!(reason.contains("not found in the registry"), "{reason}");
    }

    /// A parse failure is a third case, and it is not "no pin" either.
    #[test]
    fn absence_reason_distinguishes_unparseable_from_missing() {
        let reason = FormulaResolution::Unparseable {
            path: PathBuf::from("/g/.cosmon/formulas/x.formula.toml"),
            error: "expected `formula`".to_owned(),
        }
        .absence_reason("x")
        .expect("an unparseable recipe must carry a reason");
        assert!(reason.contains("failed to parse"), "{reason}");
        assert!(reason.contains("expected `formula`"), "{reason}");
    }

    /// The sharpening is *conditional*: with no absence, the recorded reason
    /// must come through byte-identical. A deliberate absence of pins is not
    /// a broken reference and must not read like one.
    #[test]
    fn sharpen_is_a_no_op_without_an_absence() {
        let source = ModelSelectionSource::Default {
            fallback_reason: "no --model flag, no formula-step model pin".to_owned(),
        };
        let sharpened = sharpen_model_fallback(source.clone(), None);
        assert_eq!(sharpened, source);
    }

    /// And it prefixes the real cause when there is one, keeping the original
    /// chain description behind it — the operator wants both "why the floor
    /// fired" and "what was actually broken".
    #[test]
    fn sharpen_prefixes_the_absence_onto_the_default_reason() {
        let sharpened = sharpen_model_fallback(
            ModelSelectionSource::Default {
                fallback_reason: "no --model flag, no formula-step model pin".to_owned(),
            },
            Some("formula `t` not found in the registry"),
        );
        let ModelSelectionSource::Default { fallback_reason } = sharpened else {
            panic!("must stay a Default");
        };
        assert!(fallback_reason.starts_with("formula `t` not found"));
        assert!(fallback_reason.contains("no formula-step model pin"));
    }

    /// A pin that *did* fire is never rewritten — the absence only ever
    /// explains a floor, and a `FormulaPin` source means the formula resolved.
    #[test]
    fn sharpen_leaves_a_real_pin_alone() {
        let source = ModelSelectionSource::FormulaPin {
            formula: "t".to_owned(),
            step_id: "s".to_owned(),
        };
        assert_eq!(
            sharpen_model_fallback(source.clone(), Some("formula `t` not found")),
            source
        );
    }

    /// The adapter axis carries the same rule.
    #[test]
    fn sharpen_adapter_prefixes_the_absence_onto_the_default_reason() {
        let sharpened = sharpen_adapter_fallback(
            AdapterSelectionSource::Default {
                fallback_reason: "no --adapter flag".to_owned(),
            },
            Some("formula `t` not found in the registry"),
        );
        let AdapterSelectionSource::Default { fallback_reason } = sharpened else {
            panic!("must stay a Default");
        };
        assert!(fallback_reason.contains("not found in the registry"));
        assert!(fallback_reason.contains("no --adapter flag"));
    }

    #[test]
    fn test_resolve_ambiguous_shows_topic() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let mut m1 = sample_molecule("task-20260407-aaaa", MoleculeStatus::Pending);
        m1.variables
            .insert("topic".to_owned(), "fix send-keys escaping".to_owned());
        let mut m2 = sample_molecule("task-20260407-bbbb", MoleculeStatus::Pending);
        m2.variables
            .insert("topic".to_owned(), "fix send-keys quoting".to_owned());
        store.save_molecule(&m1.id, &m1).unwrap();
        store.save_molecule(&m2.id, &m2).unwrap();

        let err = resolve_molecule(&store, "fix send-keys").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ambiguous"));
        assert!(msg.contains("fix send-keys escaping"));
        assert!(msg.contains("fix send-keys quoting"));
    }

    #[test]
    fn test_resolve_no_match() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let err = resolve_molecule(&store, "nonexistent").unwrap_err();
        assert!(err.to_string().contains("no molecule"));
    }

    #[test]
    fn test_resolve_ambiguous() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let m1 = sample_molecule("idea-20260407-aaaa", MoleculeStatus::Pending);
        let m2 = sample_molecule("idea-20260407-aabb", MoleculeStatus::Pending);
        store.save_molecule(&m1.id, &m1).unwrap();
        store.save_molecule(&m2.id, &m2).unwrap();

        let err = resolve_molecule(&store, "idea-20260407-aa").unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
    }

    #[test]
    fn test_build_prompt_basic() {
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &ProjectConfig::default(),
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("idea-20260407-abcd"));
        assert!(prompt.contains("idea-to-plan"));
        assert!(prompt.contains("Step 1/3"));
        // Must have the autonomous work mode header.
        //
        // These three strings changed deliberately in task-20260727-bbaf —
        // the header, the anti-stall list and the closing block were
        // rewritten out of the grammar of a prompt injection and into
        // explanation. The expectation is updated because the text is
        // different on purpose, NOT because the assertion was in the way:
        // the behaviour each one guarded is asserted, by property rather
        // than by sentence, in
        // `test_build_prompt_states_completion_contract_and_blocked_path`
        // and `test_build_prompt_keeps_anti_stall_property`.
        assert!(prompt.contains("Autonomous work mode"));
        // Must name the stall failure modes.
        assert!(prompt.contains("What stalls the fleet"));
        assert!(prompt.contains("Pausing between steps"));
        // Must have terminal action.
        assert!(prompt.contains("cs complete"));
        // Must end by pointing at the current step.
        assert!(prompt.contains("Start here: step 1"));
        // Must carry the canonical-text guideline (task-20260623-80f9):
        // workers FETCH standard licence/legal texts, never LLM-generate
        // them (long canonical text trips the OUTPUT content-filter).
        assert!(prompt.contains("Canonical texts — fetch, never generate"));
        assert!(prompt.contains("trips the model's OUTPUT content-filter"));
        // Must carry the diagnosis-discipline THIN POINTER (delib-20260711-f62a
        // Q8 / C7 = task-20260711-7173): the root-cause/perf class points at the
        // guide, the six clauses stay OUT of the brief (Transport ≠ Cognition).
        assert!(prompt.contains("Diagnosis discipline (root-cause & perf molecules)"));
        assert!(prompt.contains("docs/guides/diagnosis-discipline.md"));
        // The pointer must NOT inline the clause bodies — cognition rots the DNA.
        assert!(!prompt.contains("Instrument the seam before you trust"));
    }

    /// The briefing must state BOTH halves of the completion contract:
    /// the transition that ends the molecule, and the sanctioned path for
    /// a worker whose real state does not support that transition.
    ///
    /// This is the property, not the wording. The old brief said the
    /// completion transition was the only valid way to end and gave no
    /// third door; on 2026-07-27 `task-20260727-1765` finished its work,
    /// found the state genuinely did not support completing, refused to
    /// fabricate the call — correctly — and was left `running`. A worker
    /// making that discovery must be able to record it, so the brief has
    /// to name a terminal, recorded alternative. Asserted structurally so
    /// that rewording the prose does not have to fight the suite.
    #[test]
    fn test_build_prompt_states_completion_contract_and_blocked_path() {
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);

        for on_complete in [
            OnComplete::Commit,
            OnComplete::CommitPush,
            OnComplete::CommitPushPr,
        ] {
            let mut config = ProjectConfig::default();
            config.worker.on_complete = on_complete;
            let prompt = build_prompt(
                &mol,
                None,
                None,
                &config,
                Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
                "claude",
                None,
            );

            // Half one: the ordinary exit, naming this molecule.
            assert!(
                prompt.contains(&format!("cs complete {}", mol.id)),
                "{on_complete:?}: brief must name the completing transition"
            );

            // Half two: a sanctioned, RECORDED path for a state that does
            // not support completing. It must offer a terminal verb (not
            // merely advice to stop), and a way to write the finding down.
            assert!(
                prompt.contains(&format!("cs collapse {}", mol.id)),
                "{on_complete:?}: brief must offer a terminal exit for a \
                 state that does not support completion"
            );
            assert!(
                prompt.contains(&format!("cs note {}", mol.id)),
                "{on_complete:?}: brief must offer a way to record the finding"
            );

            // And it must be legible as a sanctioned branch rather than as
            // a violation: the brief has to say, in some words, both that
            // this situation exists and that faking the completion is the
            // wrong answer to it.
            assert!(
                prompt.contains("does not support completing")
                    || prompt.contains("does not support completion"),
                "{on_complete:?}: the not-completable case must be named"
            );
            assert!(
                prompt.contains("do NOT call `cs complete` to satisfy this protocol"),
                "{on_complete:?}: brief must forbid fabricating the transition"
            );
        }
    }

    /// The rewrite out of coercive grammar must not cost the anti-stall
    /// property, which is load-bearing: a worker that pauses to ask in an
    /// unattended pane holds a molecule slot while still looking healthy
    /// (the mute-hang family). The brief must therefore still name the
    /// specific observed failure modes AND supply their reason — the
    /// reason is what replaces the former blanket prohibition, so its
    /// absence would be the regression.
    #[test]
    fn test_build_prompt_keeps_anti_stall_property() {
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &ProjectConfig::default(),
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        // The three observed stall shapes must each still be addressed.
        assert!(prompt.contains("shall I continue?"));
        assert!(prompt.contains("would you like me to proceed?"));
        assert!(prompt.contains("❯ prompt"));

        // …and the cost must be stated, because explanation is now what
        // carries the property. A worker has to learn from the brief that
        // the pane is unattended, that a stalled worker is indistinguishable
        // from a healthy one, and that the slot stays held.
        assert!(
            prompt.contains("Nobody is reading this pane"),
            "brief must state that the session is unattended"
        );
        assert!(
            prompt.contains("indistinguishable"),
            "brief must state that a stalled worker looks healthy"
        );
        assert!(
            prompt.contains("holds a molecule slot"),
            "brief must state the cost of the stall"
        );

        // The property is kept by explanation, so the coercive framing
        // that made an operator mistake the brief for an injected prompt
        // must be gone. Guards against a well-meaning revert.
        assert!(!prompt.contains("NON-NEGOTIABLE"));
        assert!(!prompt.contains("These are violations"));
        assert!(!prompt.contains("NO other valid way to end"));
    }

    /// The local-worker twin must be consistent in EFFECT with the coding
    /// agent's briefing, even though its wording differs: it owns no
    /// lifecycle verb, so both halves of the contract have to be carried
    /// by the one channel it has — the file it writes.
    ///
    /// Consistency here means the same three properties: it must keep the
    /// anti-stall reason, it must offer a real move for the case where the
    /// mission cannot be satisfied, and that move must be neither a
    /// fabricated deliverable nor a silent wait.
    #[test]
    fn test_local_briefing_keeps_contract_without_lifecycle_verbs() {
        let mol = sample_molecule("task-20260721-loc1", MoleculeStatus::Pending);
        let mol_dir = Path::new("/abs/state/fleets/default/molecules/task-20260721-loc1");

        for adapter in ["local", "ollama", "llama-cpp", "llama"] {
            let prompt = build_prompt(
                &mol,
                None,
                None,
                &ProjectConfig::default(),
                mol_dir,
                adapter,
                None,
            );

            // Anti-stall reason, not a bare prohibition.
            assert!(
                prompt.contains("Nobody is reading this pane"),
                "{adapter}: local brief must state the session is unattended"
            );
            assert!(
                prompt.contains("indistinguishable from working"),
                "{adapter}: local brief must state that waiting looks like working"
            );

            // The not-satisfiable branch exists, and names both wrong answers.
            assert!(
                prompt.contains("When you cannot produce what was asked"),
                "{adapter}: local brief must offer a not-satisfiable branch"
            );
            assert!(
                prompt.contains("do not invent a deliverable"),
                "{adapter}: local brief must rule out a fabricated artifact"
            );
            assert!(
                prompt.contains("Do not stop and wait either"),
                "{adapter}: local brief must rule out the silent wait"
            );

            // And the coercive framing is gone here too.
            assert!(!prompt.contains("These are violations"), "{adapter}");
            assert!(!prompt.contains("NON-NEGOTIABLE"), "{adapter}");
        }
    }

    /// Jesse #4 clause 2 (task-20260721-676d): the worker briefing must be
    /// adapter/capability-aware. A `local` adapter is the in-process /
    /// detached Direct-API loop (ADR-100) — a small model with no shell, no
    /// git and no `cs` command. It must NOT receive the coding-agent contract
    /// (run the gate toolchain, commit, `cs evolve` / `cs complete`), because
    /// it cannot satisfy it — that is exactly "worker briefing assumes a full
    /// coding agent". The `claude` (coding-agent) briefing keeps every one of
    /// those directives, unchanged.
    #[test]
    fn test_build_prompt_local_adapter_drops_coding_agent_directives() {
        let mol = sample_molecule("task-20260721-loc1", MoleculeStatus::Pending);
        // Configured gates + default `Commit` on_complete so the coding-agent
        // path genuinely emits `cargo`, `cs evolve`, and `cs complete`.
        let mut config = ProjectConfig::default();
        config.gates.build_command = Some("cargo check --workspace".to_owned());
        config.gates.test_command = Some("cargo test --workspace".to_owned());
        let mol_dir = Path::new("/abs/state/fleets/default/molecules/task-20260721-loc1");

        // Every local-inference adapter (egress::adapter_is_local) drops the
        // coding-agent directives.
        for adapter in ["local", "ollama", "llama-cpp", "llama"] {
            let prompt = build_prompt(&mol, None, None, &config, mol_dir, adapter, None);
            assert!(
                !prompt.contains("cargo"),
                "{adapter}: local briefing must not tell the worker to run cargo"
            );
            assert!(
                !prompt.contains("git commit"),
                "{adapter}: local briefing must not ask for a git commit"
            );
            assert!(
                !prompt.contains("cs evolve"),
                "{adapter}: local briefing must not ask for `cs evolve`"
            );
            assert!(
                !prompt.contains("cs complete"),
                "{adapter}: local briefing must not ask for `cs complete`"
            );
            assert!(
                !prompt.contains("run all gates") && !prompt.contains("Run all gates"),
                "{adapter}: local briefing must not ask to run all gates"
            );
            // It still asks for the actual deliverable.
            assert!(
                prompt.contains("Execution Protocol (local worker)"),
                "{adapter}: local briefing must carry the local-worker protocol"
            );
            assert!(
                prompt.contains("PRODUCE THE DELIVERABLE"),
                "{adapter}: local briefing must ask for the deliverable directly"
            );
        }

        // The `claude` coding-agent briefing keeps the full contract.
        let claude = build_prompt(&mol, None, None, &config, mol_dir, "claude", None);
        assert!(
            claude.contains("cargo check --workspace"),
            "claude briefing must still run the gate toolchain"
        );
        assert!(
            claude.contains("cs evolve"),
            "claude briefing must still walk the `cs evolve` lifecycle verb"
        );
        assert!(
            claude.contains("cs complete"),
            "claude briefing must still walk the `cs complete` lifecycle verb"
        );
        assert!(
            !claude.contains("Execution Protocol (local worker)"),
            "claude briefing must NOT get the local-worker protocol"
        );
    }

    /// noogram/cosmon #24, unit half. A local worker's brief must name the
    /// directory its tools actually write into — never the molecule state
    /// directory, which its confined registry refuses. The molecule dir is what
    /// the tester's model echoed back as the (false) location of its output.
    #[test]
    fn local_brief_names_the_sandbox_root_not_the_molecule_dir() {
        let mol = sample_molecule("task-20260724-2cdb", MoleculeStatus::Pending);
        let mol_dir = Path::new("/abs/state/fleets/default/molecules/task-20260724-2cdb");
        let sandbox = Path::new("/abs/repo/.worktrees/task-20260724-2cdb");
        let config = ProjectConfig::default();

        for adapter in ["local", "ollama", "llama-cpp", "llama"] {
            let prompt = build_prompt(&mol, None, None, &config, mol_dir, adapter, Some(sandbox));
            assert!(
                prompt.contains(&sandbox.display().to_string()),
                "{adapter}: the brief must name the sandbox root the worker writes into"
            );
            assert!(
                !prompt.contains(&mol_dir.display().to_string()),
                "{adapter}: the brief must NOT point a sandboxed worker at the molecule \
                 directory — it cannot write there, and reporting it is a false claim \
                 (noogram/cosmon #24)"
            );
            assert!(
                prompt.contains("Where your output goes"),
                "{adapter}: the brief must carry the output-location section"
            );
        }

        // The coding-agent brief is untouched: it *can* write to the molecule
        // dir, and durable artifacts belong there.
        let claude = build_prompt(&mol, None, None, &config, mol_dir, "claude", Some(sandbox));
        assert!(
            claude.contains("## Artifact paths — write durable output HERE"),
            "the coding-agent brief must keep the canonical molecule-dir section"
        );
        assert!(claude.contains(&mol_dir.display().to_string()));
    }

    /// With no resolvable repository the local brief degrades to
    /// relative-paths-only wording rather than inventing an absolute path.
    #[test]
    fn local_brief_without_a_sandbox_root_states_no_absolute_path() {
        let mol = sample_molecule("task-20260724-2cdb", MoleculeStatus::Pending);
        let mol_dir = Path::new("/abs/state/fleets/default/molecules/task-20260724-2cdb");
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &ProjectConfig::default(),
            mol_dir,
            "local",
            None,
        );
        assert!(prompt.contains("Where your output goes"));
        assert!(prompt.contains("RELATIVE to your working directory"));
        assert!(!prompt.contains(&mol_dir.display().to_string()));
    }

    /// The predicted sandbox root must reproduce the dispatch expression for
    /// each of its three shapes; drift between them re-opens #24.
    #[test]
    fn predicted_sandbox_root_mirrors_the_dispatch_expression() {
        let repo = Path::new("/abs/repo");
        assert_eq!(
            predicted_sandbox_root(None, false, "task-1", Some(repo)),
            Some(repo.join(".worktrees").join("task-1")),
        );
        assert_eq!(
            predicted_sandbox_root(None, true, "task-1", Some(repo)),
            Some(repo.to_owned()),
        );
        assert_eq!(
            predicted_sandbox_root(Some("/elsewhere"), false, "task-1", Some(repo)),
            Some(PathBuf::from("/elsewhere")),
        );
        // No repository, no worktree override → no absolute claim at all.
        assert_eq!(predicted_sandbox_root(None, false, "task-1", None), None);
    }

    /// noogram/cosmon #24 + #25. cosmon's own artifact report names the file
    /// where it actually is, plus where teardown will leave it — and says
    /// plainly when the output is not yet committed.
    #[test]
    fn local_artifact_report_names_real_paths_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "test@cosmon.test"],
            vec!["config", "user.name", "cosmon-test"],
        ] {
            let out = std::process::Command::new("git")
                .args(&args)
                .current_dir(repo)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?} failed");
        }
        fs::write(repo.join("README.md"), "# seed\n").expect("seed");
        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "seed"]] {
            let out = std::process::Command::new("git")
                .args(&args)
                .current_dir(repo)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?} failed");
        }
        fs::write(repo.join("main.rs"), "fn main() {}\n").expect("deliverable");

        let report = local_artifact_report(
            repo,
            &LocalPublishOutcome::default(),
            &WorktreeBaseline::pristine(),
        )
        .expect("report");
        let claimed = repo.join("main.rs");
        assert!(
            report.contains(&claimed.display().to_string()),
            "the report must name the deliverable's real absolute path.\n{report}"
        );
        assert!(
            report.contains("NOT committed"),
            "an uncommitted deliverable must be reported as such.\n{report}"
        );

        // Every absolute path the report claims exists on disk — the point of
        // the section is that it is verified, not narrated.
        for line in report.lines().filter(|l| l.trim_start().starts_with("- ")) {
            let Some(path) = line.split('`').nth(1) else {
                continue;
            };
            if !path.starts_with('/') {
                continue;
            }
            assert!(
                Path::new(path).exists(),
                "report claims `{path}`, which does not exist"
            );
        }
    }

    #[test]
    fn test_build_prompt_no_attribution_block_is_byte_identical() {
        // Passive-helper discipline (ADR-128, mirrors CLAUDE_CONFIG_DIR):
        // with no `[attribution]` block the prompt must NOT gain an
        // attribution section — byte-identical to a pre-attribution cosmon.
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let mol_dir = Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd");
        let baseline = build_prompt(
            &mol,
            None,
            None,
            &ProjectConfig::default(),
            mol_dir,
            "claude",
            None,
        );
        assert!(!baseline.contains("## External attribution"));
        assert!(!baseline.contains("External attribution for this fleet"));
    }

    #[test]
    fn test_build_prompt_injects_attribution_directive_when_configured() {
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let mol_dir = Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd");
        let mut config = ProjectConfig::default();
        config.attribution.public_name = "Noogram".to_owned();
        config.attribution.public_url = "noogram.org".to_owned();
        let prompt = build_prompt(&mol, None, None, &config, mol_dir, "claude", None);

        assert!(prompt.contains("## External attribution"));
        assert!(prompt.contains("External attribution for this fleet is `Noogram` (noogram.org)."));
        // The directive closes the attribution slot positively. It must NOT
        // announce that something is being withheld — that announcement is
        // itself a disclosure, and this prompt reaches every worker.
        assert!(prompt.contains("use `Noogram` and no other name"));
        assert!(!prompt.to_lowercase().contains("affiliation"));

        // The directive must sit ABOVE the mission so the worker reads the
        // right name before reaching any artifact slot.
        let attr_pos = prompt.find("## External attribution").unwrap();
        let mission_pos = prompt.find("## Mission").unwrap();
        assert!(
            attr_pos < mission_pos,
            "attribution must precede the mission"
        );
    }

    #[test]
    fn test_build_prompt_with_formula() {
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let formula_toml = r#"
            formula = "idea-to-plan"
            version = 1
            description = "Test"
            id_prefix = "idea"

            [[steps]]
            id = "capture"
            title = "Capture the idea"
            description = "Document the idea."
            acceptance = "Idea documented"
        "#;
        let formula = cosmon_core::formula::Formula::parse(formula_toml).unwrap();
        let prompt = build_prompt(
            &mol,
            Some(&formula),
            None,
            &ProjectConfig::default(),
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        // Step checklist rendered inline.
        assert!(prompt.contains("Step Checklist"));
        assert!(prompt.contains("Capture the idea"));
        assert!(prompt.contains("Document the idea."));
        assert!(prompt.contains("CURRENT"));
    }

    #[test]
    fn test_build_prompt_with_briefing() {
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let prompt = build_prompt(
            &mol,
            None,
            Some("## Task\n\n### topic\n\nDo something great."),
            &ProjectConfig::default(),
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("`briefing.md`"));
        assert!(prompt.contains("source of truth"));
        assert!(!prompt.contains("Do something great."));
    }

    #[test]
    fn test_build_prompt_injects_canonical_molecule_dir() {
        // Lever A (idea-20260531-107d): the bootstrap prompt must hand the
        // worker the EXACT absolute canonical molecule_dir so durable
        // artifacts never land in the throwaway worktree. Guards against the
        // delib-20260410-b79f / delib-20260531-bcc7 data-loss class.
        let mol = sample_molecule("idea-20260407-abcd", MoleculeStatus::Pending);
        let mol_dir = Path::new(
            "~/galaxies/example/.cosmon/state/fleets/default/molecules/idea-example-abcd",
        );
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &ProjectConfig::default(),
            mol_dir,
            "claude",
            None,
        );

        // The block header and its imperative are present.
        assert!(prompt.contains("## Artifact paths — write durable output HERE"));
        assert!(prompt.contains("Canonical molecule directory (resolved):"));
        // The exact absolute path appears verbatim.
        assert!(prompt.contains(
            "~/galaxies/example/.cosmon/state/fleets/default/molecules/idea-example-abcd"
        ));
        // The worktree-is-destroyed warning is present and names the molecule.
        assert!(prompt.contains("NEVER write them to"));
        assert!(prompt.contains(".worktrees/idea-20260407-abcd/"));
        assert!(prompt.contains("DESTROYED when `cs done`"));
    }

    #[test]
    fn test_tackle_rejects_completed_molecule() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("idea-20260407-done", MoleculeStatus::Completed);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        let args = Args {
            molecule: "idea-20260407-done".to_owned(),
            fleet: None,
            workdir: None,
            base: None,
            no_worktree: true,
            dry_run: true,
            permission_mode: None,
            force: false,
            if_needed: false,
            resume: false,
            name: None,
            leaf: false,
            force_runtime: false,
            bypass_seal: false,
            bypass_reason: None,
            adapter: None,
            model: None,
            role_hint: None,
            reclaim_derived: false,
            fallback_from_local: None,
            by: "human".to_owned(),
            harness: Vec::new(),
        };
        let err = run(&ctx, &args).unwrap_err();
        assert!(err
            .to_string()
            .contains("cannot tackle a terminal molecule"));
    }

    #[test]
    fn tackle_refuses_dependent_of_collapsed_or_frozen_blocker() {
        for status in [MoleculeStatus::Collapsed, MoleculeStatus::Frozen] {
            let (_tmp, state_dir) = make_store();
            let store = FileStore::new(&state_dir);
            let blocker = sample_molecule("task-20260928-aaaa", status);
            let mut dependent = sample_molecule("task-20260928-bbbb", MoleculeStatus::Pending);
            dependent
                .typed_links
                .push(cosmon_core::interaction::MoleculeLink::BlockedBy {
                    source: blocker.id.clone(),
                });
            store.save_molecule(&blocker.id, &blocker).unwrap();
            store.save_molecule(&dependent.id, &dependent).unwrap();
            let ctx = Context {
                verbose: false,
                json: false,
                config: Some(state_dir),
            };
            let args = Args {
                molecule: dependent.id.to_string(),
                fleet: None,
                workdir: None,
                base: None,
                no_worktree: true,
                dry_run: true,
                permission_mode: None,
                force: false,
                if_needed: false,
                resume: false,
                name: None,
                leaf: false,
                force_runtime: false,
                bypass_seal: false,
                bypass_reason: None,
                adapter: None,
                model: None,
                role_hint: None,
                reclaim_derived: false,
                fallback_from_local: None,
                by: "human".to_owned(),
                harness: Vec::new(),
            };
            let error = run(&ctx, &args).unwrap_err().to_string();
            assert!(error.contains(&blocker.id.to_string()), "{error}");
            assert!(error.contains("--blocked-by"), "{error}");
            assert_eq!(
                store.load_molecule(&dependent.id).unwrap().status,
                MoleculeStatus::Pending
            );
        }
    }

    #[test]
    fn tackle_dry_run_admits_child_of_delivered_frozen_planner() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let planner = sample_molecule("mission-20261001-aaaa", MoleculeStatus::Frozen);
        let mut child = sample_molecule("task-20261001-bbbb", MoleculeStatus::Pending);
        child
            .typed_links
            .push(cosmon_core::interaction::MoleculeLink::DecayedFrom {
                id: planner.id.clone(),
            });
        store.save_molecule(&planner.id, &planner).unwrap();
        store.save_molecule(&child.id, &child).unwrap();
        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        let args = Args {
            molecule: child.id.to_string(),
            fleet: None,
            workdir: None,
            base: None,
            no_worktree: true,
            dry_run: true,
            permission_mode: None,
            force: false,
            if_needed: false,
            resume: false,
            name: None,
            leaf: false,
            force_runtime: false,
            bypass_seal: false,
            bypass_reason: None,
            adapter: None,
            model: None,
            role_hint: None,
            reclaim_derived: false,
            fallback_from_local: None,
            by: "human".to_owned(),
            harness: Vec::new(),
        };
        run(&ctx, &args).expect("lineage-linked child is admissible after planner freezes");
        assert_eq!(
            store.load_molecule(&child.id).unwrap().status,
            MoleculeStatus::Pending
        );
    }

    #[test]
    fn test_dry_run_outputs_prompt() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("idea-20260407-test", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        let args = Args {
            molecule: "idea-20260407-test".to_owned(),
            fleet: None,
            workdir: None,
            base: None,
            no_worktree: true,
            dry_run: true,
            permission_mode: None,
            force: false,
            if_needed: false,
            resume: false,
            name: None,
            leaf: false,
            force_runtime: false,
            bypass_seal: false,
            bypass_reason: None,
            adapter: None,
            model: None,
            role_hint: None,
            reclaim_derived: false,
            fallback_from_local: None,
            by: "human".to_owned(),
            harness: Vec::new(),
        };
        // dry_run should succeed without tmux.
        let result = run(&ctx, &args);
        assert!(result.is_ok());
    }

    #[test]
    fn test_register_tackle_worker_stores_relative_path() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let wid = WorkerId::new("cosmon-test-mol").unwrap();
        let mol = sample_molecule("task-20260409-wwww", MoleculeStatus::Running);
        let repo_root = std::path::PathBuf::from("/projects/cosmon");
        let worktree = repo_root.join(".worktrees/task-20260409-wwww");

        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("claude"),
            LoopOwnership::External,
        )
        .unwrap();

        let fleet = store.load_fleet().unwrap();
        assert!(fleet.workers.contains_key(&wid));
        let worker = &fleet.workers[&wid];
        assert_eq!(worker.desired, DesiredState::Running);
        // Path is stored relative to the project root.
        assert_eq!(
            worker.repo.as_deref(),
            Some(".worktrees/task-20260409-wwww")
        );
        assert_eq!(worker.current_molecule, Some(mol.id));
    }

    #[test]
    fn test_register_tackle_worker_external_workdir_stays_absolute() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let wid = WorkerId::new("cosmon-test-ext").unwrap();
        let mol = sample_molecule("task-20260409-ext1", MoleculeStatus::Running);
        let repo_root = std::path::PathBuf::from("/projects/cosmon");
        // workdir outside the repo root — cannot be made relative
        let worktree = std::path::PathBuf::from("/other/place");

        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("claude"),
            LoopOwnership::External,
        )
        .unwrap();

        let fleet = store.load_fleet().unwrap();
        let worker = &fleet.workers[&wid];
        assert_eq!(worker.repo.as_deref(), Some("/other/place"));
    }

    #[test]
    fn test_register_tackle_worker_is_idempotent() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let wid = WorkerId::new("cosmon-test-mol").unwrap();
        let mol = sample_molecule("task-20260409-iiii", MoleculeStatus::Running);
        let repo_root = std::path::PathBuf::from("/projects/cosmon");
        let worktree = repo_root.join(".worktrees/task-20260409-iiii");

        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("claude"),
            LoopOwnership::External,
        )
        .unwrap();
        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("claude"),
            LoopOwnership::External,
        )
        .unwrap();

        let fleet = store.load_fleet().unwrap();
        assert_eq!(fleet.workers.len(), 1);
    }

    #[test]
    fn test_register_tackle_worker_uses_assigned_role() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let wid = WorkerId::new("cosmon-test-role").unwrap();
        let mut mol = sample_molecule("task-20260409-role", MoleculeStatus::Running);
        mol.assigned_role = Some(AgentRole::Research);
        let repo_root = std::path::PathBuf::from("/projects/cosmon");
        let worktree = repo_root.join(".worktrees/task-20260409-role");

        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("claude"),
            LoopOwnership::External,
        )
        .unwrap();

        let fleet = store.load_fleet().unwrap();
        let worker = &fleet.workers[&wid];
        assert_eq!(worker.role, AgentRole::Research);
    }

    #[test]
    fn test_register_tackle_worker_defaults_to_implementation() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let wid = WorkerId::new("cosmon-test-def").unwrap();
        let mol = sample_molecule("task-20260409-deft", MoleculeStatus::Running);
        assert!(mol.assigned_role.is_none());
        let repo_root = std::path::PathBuf::from("/projects/cosmon");
        let worktree = repo_root.join(".worktrees/task-20260409-deft");

        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("claude"),
            LoopOwnership::External,
        )
        .unwrap();

        let fleet = store.load_fleet().unwrap();
        let worker = &fleet.workers[&wid];
        assert_eq!(worker.role, AgentRole::Implementation);
    }

    /// ADR-097 / C8 + ADR-099 / TS-0 — `spawn_and_prompt` cannot be
    /// reached with an unknown adapter from in-tree code because its
    /// `adapter: &ValidatedAdapterName` parameter has no `&str`
    /// constructor. The validation gate is the only producer of that
    /// type; this test pins the gate's rejection contract. The C8
    /// runtime catch-all inside `spawn_and_prompt` survives as a
    /// registry-completeness guard (a new adapter added to the
    /// registry but not wired in the match), which is a distinct
    /// invariant — covered structurally rather than at runtime by
    /// TS-0 (`spawn_and_prompt` would need an additional `&str` path
    /// to regress, and that path no longer exists).
    /// Tactical GAP #1 from an internal chronicle. The
    /// post-spawn pipeline calls `install_harvest_hook` and the tmux
    /// liveness re-check only when this predicate returns true; the
    /// inverse — both calls fire for Direct-API adapters — was the
    /// failure mode academy smoke
    /// `2026-05-18-grok-direct-api-smoke-result.md` surfaced. The dette
    /// restante (GAP #3) is to promote this decision to a typed
    /// `SupervisionMode` field on `ValidatedAdapterName`; until then,
    /// this string `match` IS the structural divergence and a test
    /// pins each adapter's verdict.
    /// Formula-bound acceptance publishes an explicitly declared final-text
    /// result before advancing, and advances one step only. A later failing
    /// gate therefore remains pending and cannot be skipped by the first
    /// provider response. Repeating the same acceptance is idempotent.
    #[test]
    fn worker_acceptance_advances_only_the_dispatched_step() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let mut mol = sample_molecule("task-20260518-gap6", MoleculeStatus::Running);
        mol.total_steps = 2;
        // Match the state cs tackle step 9 leaves us in: Running, with
        // a bound process. The completion-emit must survive that
        // shape on disk.
        mol.bind_process(cosmon_core::process::MoleculeProcess::new(
            WorkerId::new("cosmon-test-gap6").unwrap(),
            "openai-inprocess-gap6".to_owned(),
        ));
        store.save_molecule(&mol.id, &mol).unwrap();
        let formula = Formula::parse(
            r#"
formula = "worker-acceptance-test"
version = 1

[[steps]]
id = "answer"
title = "Answer"
description = "Produce text."
response_artifact = "result.md"

[[steps]]
id = "verify"
title = "Verify"
description = "Run the gate."
command = "false"
needs = ["answer"]
"#,
        )
        .unwrap();

        let molecule_dir = store.molecule_dir(&mol.id);
        std::fs::write(molecule_dir.join("briefing.md"), "Original render.\n").unwrap();
        cosmon_state::briefing_render::record_rendered_briefing(&molecule_dir).unwrap();
        let hand_edit = b"Pilot's edit before direct-worker acceptance.\n";
        std::fs::write(molecule_dir.join("briefing.md"), hand_edit).unwrap();

        accept_worker_turn(
            &store,
            &state_dir,
            &mol.id,
            &formula,
            0,
            "declared answer",
            true,
            false,
            std::time::SystemTime::now(),
            _tmp.path(),
            "direct",
        )
        .expect("declared text must advance its current step");

        assert_eq!(
            std::fs::read(molecule_dir.join("briefing.md.edited-1")).unwrap(),
            hand_edit,
        );
        assert!(
            std::fs::read_to_string(molecule_dir.join("briefing.md"))
                .unwrap()
                .contains("Run the gate."),
            "direct-worker acceptance must render the next step as well as preserve the old bytes",
        );
        let reloaded = store.load_molecule(&mol.id).unwrap();
        assert_eq!(
            reloaded.status,
            MoleculeStatus::Running,
            "the later gate remains authoritative"
        );
        assert_eq!(reloaded.current_step, 1);
        assert_eq!(
            std::fs::read_to_string(store.molecule_dir(&mol.id).join("result.md")).unwrap(),
            "declared answer"
        );

        let events_raw =
            std::fs::read_to_string(state_dir.join("events.jsonl")).unwrap_or_default();
        let has_completed = events_raw
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|row| {
                row.get("type").and_then(|t| t.as_str()) == Some("molecule_completed")
                    && row.get("molecule_id").and_then(|id| id.as_str()) == Some(mol.id.as_str())
            });
        assert!(
            !has_completed,
            "the first response must not complete the tail"
        );

        // Idempotency: a second call (e.g. retry, double-tap) must
        // not error — `complete_one` short-circuits on already-completed.
        accept_worker_turn(
            &store,
            &state_dir,
            &mol.id,
            &formula,
            0,
            "declared answer",
            true,
            false,
            std::time::SystemTime::now(),
            _tmp.path(),
            "direct",
        )
        .expect("duplicate acceptance must be idempotent");
        assert_eq!(store.load_molecule(&mol.id).unwrap().current_step, 1);
    }

    /// ADR-103: the validator-and-toml resolver assigns the per-Adapter
    /// `LoopOwnership` axis. Built-in names take the validator's
    /// verdict; TOML-only adapters consult the row's `ownership`
    /// field; unknown strings degrade to the validator's verdict.
    #[test]
    fn resolve_loop_ownership_built_in_names_take_validator_verdict() {
        // Built-in `openai` is `Cosmon` regardless of TOML override —
        // the validator's table is authoritative for in-tree names so
        // an out-of-date TOML row cannot mis-route an in-tree adapter.
        let entry = AdapterEntry {
            ownership: Some("external".to_owned()),
            ..AdapterEntry::default()
        };
        let resolved = resolve_loop_ownership("openai", LoopOwnership::Cosmon, Some(&entry));
        assert_eq!(resolved, LoopOwnership::Cosmon);

        // Built-in `claude` is `External`.
        let resolved = resolve_loop_ownership("claude", LoopOwnership::External, None);
        assert_eq!(resolved, LoopOwnership::External);
    }

    #[test]
    fn resolve_loop_ownership_toml_only_adapter_reads_ownership_field() {
        let cosmon_entry = AdapterEntry {
            ownership: Some("cosmon".to_owned()),
            ..AdapterEntry::default()
        };
        let resolved = resolve_loop_ownership(
            "custom-toml-only",
            LoopOwnership::External,
            Some(&cosmon_entry),
        );
        assert_eq!(resolved, LoopOwnership::Cosmon);

        let external_entry = AdapterEntry {
            ownership: Some("external".to_owned()),
            ..AdapterEntry::default()
        };
        let resolved = resolve_loop_ownership(
            "custom-toml-only",
            LoopOwnership::External,
            Some(&external_entry),
        );
        assert_eq!(resolved, LoopOwnership::External);
    }

    #[test]
    fn resolve_loop_ownership_toml_only_adapter_absent_row_defaults_external() {
        // No row at all → validator default (External for caller-supplied names).
        let resolved = resolve_loop_ownership("custom-toml-only", LoopOwnership::External, None);
        assert_eq!(resolved, LoopOwnership::External);

        // Row present but no `ownership` field → same default.
        let entry = AdapterEntry::default();
        let resolved =
            resolve_loop_ownership("custom-toml-only", LoopOwnership::External, Some(&entry));
        assert_eq!(resolved, LoopOwnership::External);
    }

    #[test]
    fn resolve_loop_ownership_unknown_string_falls_back_to_validator() {
        let entry = AdapterEntry {
            ownership: Some("nonsense".to_owned()),
            ..AdapterEntry::default()
        };
        let resolved =
            resolve_loop_ownership("custom-toml-only", LoopOwnership::External, Some(&entry));
        assert_eq!(resolved, LoopOwnership::External);
    }

    #[test]
    fn adapter_uses_tmux_is_true_only_for_tmux_adapters() {
        let registry: Vec<String> = vec![
            "claude".into(),
            "aider".into(),
            "codex".into(),
            "dsh".into(),
            "openai".into(),
            "anthropic".into(),
        ];
        let v = |name: &str| {
            let (n, _supervision, _ownership) =
                validate_adapter_name(name, &registry).expect("name must be in test registry");
            n
        };

        assert!(adapter_uses_tmux(&v("claude")), "claude is tmux-backed");
        assert!(adapter_uses_tmux(&v("aider")), "aider is tmux-backed");
        assert!(
            adapter_uses_tmux(&v("codex")),
            "codex is tmux-backed per delib-20260518-5178 §D4"
        );
        assert!(
            adapter_uses_tmux(&v("dsh")),
            "dsh runs in a pane under cs dsh-pane (#244)"
        );
        assert!(
            !adapter_uses_tmux(&v("openai")),
            "openai is Direct-API (ADR-100 R2 wave 2) — no tmux session"
        );
        assert!(
            !adapter_uses_tmux(&v("anthropic")),
            "anthropic is Direct-API (ADR-100 R2 wave 3) — no tmux session"
        );
    }

    /// Issue #5, item 6: `OLLAMA_HOST` is normalized into a full base URL the
    /// HTTP client can dial, mirroring Ollama's own scheme/port defaults.
    #[test]
    fn normalize_ollama_host_fills_scheme_and_port() {
        // Bare host → http:// + default port.
        assert_eq!(normalize_ollama_host("gpu-box"), "http://gpu-box:11434");
        // Host:port keeps the explicit port.
        assert_eq!(
            normalize_ollama_host("127.0.0.1:11434"),
            "http://127.0.0.1:11434"
        );
        // Non-default port is preserved.
        assert_eq!(normalize_ollama_host("gpu-box:9000"), "http://gpu-box:9000");
        // Explicit scheme is respected; missing port still filled.
        assert_eq!(
            normalize_ollama_host("http://gpu-box"),
            "http://gpu-box:11434"
        );
        assert_eq!(
            normalize_ollama_host("https://ollama.internal:443"),
            "https://ollama.internal:443"
        );
        // Trailing slash trimmed; a path is preserved.
        assert_eq!(normalize_ollama_host("http://host/"), "http://host:11434");
        // IPv6 literal without a port gets the default port after the bracket.
        assert_eq!(normalize_ollama_host("http://[::1]"), "http://[::1]:11434");
        assert_eq!(
            normalize_ollama_host("http://[::1]:11434"),
            "http://[::1]:11434"
        );
    }

    /// **One inventory, not two.** The dispatch registry `run` composes and
    /// the list `RosterSpec::resolved` measures a committee seat against are
    /// the SAME list, because both read `built_in_adapter_names`.
    ///
    /// `run` used to re-type the ten names as a literal `vec![…]`. It agreed
    /// with the canonical list at the time, and nothing kept it agreeing: a
    /// name in the literal only would dispatch and be unrosterable, a name in
    /// the canonical list only would be rosterable and undispatchable. The
    /// second shape is the F1 defect exactly — a gate whose inventory is not
    /// the dispatch inventory — so this pins that there is one list to add to.
    #[test]
    fn the_dispatch_registry_is_the_canonical_built_in_list() {
        let canonical = cosmon_core::spawn_seam::built_in_adapter_names();
        // Every name the spawn seam knows must validate with no TOML row...
        for name in canonical {
            let registry: Vec<String> = canonical.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                validate_adapter_name(name, &registry).is_ok(),
                "{name} is a built-in and must validate against the registry \
                 `run` composes"
            );
        }
        // ...and the four names the committee gate can resolve from the name
        // alone must be among them, since a seat may sit on one with no
        // `[adapters.<name>]` section at all.
        for cli in ["claude", "aider", "codex", "opencode"] {
            assert!(
                canonical.contains(&cli),
                "{cli} is a CLI adapter cosmon dispatches; dropping it from the \
                 canonical list would silently un-roster every seat on it"
            );
        }
    }

    /// task-20260707-7d27 (hole #1): `ollama` is a built-in floor alias —
    /// it validates without a TOML row, resolves to the in-process floor
    /// axes (NOT the tmux/external legacy fallback), and is not tmux-backed.
    /// Before the fix `--adapter ollama` only validated via an
    /// `[adapters.ollama]` row and then died on the `spawn_and_prompt`
    /// catch-all.
    #[test]
    fn ollama_is_a_builtin_floor_alias() {
        // The built-in registry the real `tackle` composes must carry it.
        let registry: Vec<String> = cosmon_core::spawn_seam::built_in_adapter_names()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert!(
            registry.iter().any(|n| n == "ollama"),
            "ollama must be a built-in adapter name"
        );
        let (name, supervision, ownership) = validate_adapter_name("ollama", &registry)
            .expect("ollama validates against the built-in registry with no TOML row");
        assert!(
            !adapter_uses_tmux(&name),
            "ollama is an in-process floor alias, not tmux-backed"
        );
        assert!(
            !adapter_completes_inline(&name),
            "ollama's loop is detached; the parent tackle must return Running"
        );
        assert_eq!(
            supervision,
            cosmon_core::spawn_seam::SupervisionMode::InProcess,
            "ollama shares the local floor's in-process supervision"
        );
        assert_eq!(
            ownership,
            LoopOwnership::Cosmon,
            "ollama's loop is cosmon-owned like the local floor"
        );
    }

    /// task-20260707-7d27 (hole #3): the floor timeout precedence is
    /// config → env → 10-minute default, with zero/garbage inputs ignored
    /// so the timeout is never silently disabled (0 = no timeout on reqwest).
    #[test]
    fn resolve_local_timeout_secs_precedence() {
        // Config wins outright.
        assert_eq!(resolve_local_timeout_secs(Some(900), Some("120")), 900);
        // No config → env is honoured.
        assert_eq!(resolve_local_timeout_secs(None, Some("120")), 120);
        assert_eq!(resolve_local_timeout_secs(None, Some("  45  ")), 45);
        // Neither → the generous default (not the provider's 60 s).
        assert_eq!(
            resolve_local_timeout_secs(None, None),
            DEFAULT_LOCAL_TIMEOUT_SECS
        );
        assert!(
            DEFAULT_LOCAL_TIMEOUT_SECS > 60,
            "the whole point of hole #3 is a floor above the 60 s provider default"
        );
        // A zero or non-numeric value must NOT disable the timeout.
        assert_eq!(
            resolve_local_timeout_secs(Some(0), None),
            DEFAULT_LOCAL_TIMEOUT_SECS
        );
        assert_eq!(
            resolve_local_timeout_secs(None, Some("0")),
            DEFAULT_LOCAL_TIMEOUT_SECS
        );
        assert_eq!(
            resolve_local_timeout_secs(None, Some("nonsense")),
            DEFAULT_LOCAL_TIMEOUT_SECS
        );
        // Config zero falls through to env, then default.
        assert_eq!(resolve_local_timeout_secs(Some(0), Some("77")), 77);
    }

    #[test]
    fn test_validate_adapter_name_rejects_ghost() {
        let registry = vec!["claude".to_owned(), "aider".to_owned()];
        let err =
            validate_adapter_name("ghost-adapter", &registry).expect_err("ghost must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("ghost-adapter") && msg.contains("not declared"),
            "error must name the bad adapter and the verdict: {msg}",
        );
        assert!(err.available.iter().any(|n| n == "claude"));
        assert!(err.available.iter().any(|n| n == "aider"));
    }

    /// ADR-097 / C8 / WS-1 — `register_tackle_worker` threads the
    /// `adapter_name` argument into the `WorkerSpawned` event row it
    /// writes to fleet.json's sibling worker entry. The field appears
    /// on the inserted `WorkerData` (we cannot easily read
    /// `events.jsonl` here because the emit path walks up from
    /// `cwd`); the assertion below documents the contract that
    /// `register_tackle_worker` is the single writer that names the
    /// adapter on the fleet surface.
    #[test]
    fn test_register_tackle_worker_accepts_aider_adapter_name() {
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        let wid = WorkerId::new("cosmon-aider-c8").unwrap();
        let mol = sample_molecule("task-20260518-c8c8", MoleculeStatus::Running);
        let repo_root = std::path::PathBuf::from("/projects/cosmon");
        let worktree = repo_root.join(".worktrees/task-20260518-c8c8");

        // Both adapter names round-trip without panicking; the
        // `WorkerSpawned` emission is best-effort and silent on
        // missing events.jsonl, so the function must succeed.
        register_tackle_worker(
            &store,
            &wid,
            &worktree,
            &repo_root,
            &mol,
            &validated("aider"),
            LoopOwnership::External,
        )
        .unwrap();
        let fleet = store.load_fleet().unwrap();
        assert!(fleet.workers.contains_key(&wid));
    }

    // ── Aider model resolution (task-20260615-f169) ───────────────────

    /// `[adapters.aider].default_model` is authoritative: when the config
    /// row carries a model, `aider_model` returns it verbatim — the whole
    /// point of the chip, so the terminal-REPL aider co-pilot can be aimed
    /// at Mistral (or any model) without recompiling. Config wins over both
    /// the env tier and the compile-time `kimi-k2.6`.
    /// Issue #72 falsifier 1: the opencode dispatch arm's config carries the
    /// resolved pin, and the command it realizes contains `--model <pin>`.
    /// Asserted on the argv, not on `ModelSelected` — that event was emitted
    /// before the fix too.
    #[test]
    fn opencode_arm_realizes_the_model_pin_on_the_command_line() {
        let config = opencode_session_config(
            "cosmon",
            "polecat-opencode",
            std::path::Path::new("/tmp/wt"),
            "go",
            Vec::new(),
            Some("openai/gpt-5.2"),
        );
        let cmd = cosmon_transport::opencode::build_opencode_command(&config);
        assert!(
            cmd.contains(" --model openai/gpt-5.2 "),
            "the pin must reach opencode's argv: {cmd}"
        );
    }

    /// Issue #72 falsifier 2: no pin, no model flag — cosmon mints nothing.
    #[test]
    fn opencode_arm_without_a_pin_emits_no_model_flag() {
        let config = opencode_session_config(
            "cosmon",
            "polecat-opencode",
            std::path::Path::new("/tmp/wt"),
            "go",
            Vec::new(),
            None,
        );
        let cmd = cosmon_transport::opencode::build_opencode_command(&config);
        assert!(!cmd.contains("--model"), "no pin must add no flag: {cmd}");
        assert!(!cmd.contains(" -m "), "no pin must add no flag: {cmd}");
    }

    /// Issue #168 RED: an external harness gateway row must become native
    /// per-process configuration rather than depending on either harness's
    /// machine-wide settings.
    #[test]
    fn external_harness_gateway_rows_build_isolated_launches() {
        let entry = AdapterEntry {
            base_url: Some("http://127.0.0.1:43123/v1".to_owned()),
            api_key_env: Some("PERSON_GATEWAY_KEY".to_owned()),
            default_model: Some("publisher/model-a".to_owned()),
            ..AdapterEntry::default()
        };
        let lookup = |name: &str| (name == "PERSON_GATEWAY_KEY").then(|| "fixture-key".to_owned());

        let codex = external_gateway_launch_from("codex", Some(&entry), None, lookup)
            .expect("configured codex gateway")
            .expect("gateway launch");
        assert_eq!(codex.model, "publisher/model-a");
        assert!(codex
            .harness_args
            .iter()
            .any(|arg| arg == "model_provider=cosmon_gateway"));
        assert!(codex
            .harness_args
            .iter()
            .any(|arg| arg == "model_providers.cosmon_gateway.base_url=http://127.0.0.1:43123/v1"));
        assert_eq!(
            codex.environment,
            vec![("PERSON_GATEWAY_KEY".to_owned(), "fixture-key".to_owned())]
        );

        let opencode = external_gateway_launch_from("opencode", Some(&entry), None, lookup)
            .expect("configured opencode gateway")
            .expect("gateway launch");
        assert_eq!(opencode.model, "cosmon-gateway/publisher/model-a");
        let inline = opencode
            .environment
            .iter()
            .find(|(name, _)| name == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, value)| value.as_str())
            .expect("inline opencode config");
        assert!(inline.contains("http://127.0.0.1:43123/v1"));
        assert!(inline.contains("{env:PERSON_GATEWAY_KEY}"));
        assert!(!inline.contains("fixture-key"));
    }

    #[test]
    fn aider_model_prefers_config_default_model() {
        let entry = AdapterEntry {
            default_model: Some("mistral/mistral-large-latest".to_owned()),
            ..AdapterEntry::default()
        };
        assert_eq!(
            aider_model(Some(&entry), None),
            "mistral/mistral-large-latest".to_owned()
        );
    }

    /// A `--model` / formula pin tops the aider chain, above the config
    /// `default_model` (adapter-uniform with the claude carrier;
    /// delib-20260704-b476 C1).
    #[test]
    fn aider_model_prefers_explicit_pin_over_config() {
        let entry = AdapterEntry {
            default_model: Some("mistral/mistral-large-latest".to_owned()),
            ..AdapterEntry::default()
        };
        assert_eq!(
            aider_model(Some(&entry), Some("anthropic/claude-fable-5")),
            "anthropic/claude-fable-5".to_owned()
        );
        // An empty pin is treated as unset and falls through to config.
        assert_eq!(
            aider_model(Some(&entry), Some("")),
            "mistral/mistral-large-latest".to_owned()
        );
    }

    /// With no config row carrying a model and no `AIDER_MODEL` in scope,
    /// `aider_model` falls back to the compile-time default. We construct
    /// the absent-config case (`None`) and a present-but-empty case to pin
    /// the `.clone()`-then-`or_else` chain; the env tier is process-global
    /// and left untested here to keep the suite parallel-safe.
    #[test]
    fn aider_model_falls_back_to_compile_time_default() {
        // Absent row → default (unless AIDER_MODEL is set in the ambient
        // env; guard the assertion on that so the test is deterministic in
        // a shell that exports AIDER_MODEL).
        if std::env::var("AIDER_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
            .is_none()
        {
            assert_eq!(aider_model(None, None), aider_default_model().to_owned());
        }
        // Row present but no model field → same fallback, independent of env
        // only when AIDER_MODEL is unset (same guard).
        let entry = AdapterEntry {
            default_model: None,
            ..AdapterEntry::default()
        };
        if std::env::var("AIDER_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
            .is_none()
        {
            assert_eq!(
                aider_model(Some(&entry), None),
                aider_default_model().to_owned()
            );
        }
    }

    /// The compile-time default stays pinned to the historical
    /// `AiderAdapter::default_for_dispatch` choice.
    #[test]
    fn aider_default_model_is_kimi() {
        assert_eq!(aider_default_model(), "kimi-k2.6");
    }

    #[test]
    fn test_build_prompt_commit_only_forbids_push() {
        let mol = sample_molecule("task-20260407-cfg1", MoleculeStatus::Pending);
        let config = ProjectConfig::default(); // on_complete = Commit
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("Do NOT push to remote"));
        assert!(prompt.contains("Do NOT create GitHub PRs"));
        assert!(!prompt.contains("git push"));
    }

    #[test]
    fn test_build_prompt_commit_push_includes_push() {
        let mol = sample_molecule("task-20260407-cfg2", MoleculeStatus::Pending);
        let mut config = ProjectConfig::default();
        config.worker.on_complete = OnComplete::CommitPush;
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("git push -u origin HEAD"));
        assert!(prompt.contains("Do NOT create GitHub PRs"));
        assert!(!prompt.contains("Do NOT push to remote"));
    }

    #[test]
    fn test_build_prompt_empty_gates_renders_neutral_instruction() {
        let mol = sample_molecule("task-20260411-gates1", MoleculeStatus::Pending);
        let config = ProjectConfig::default();
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(!prompt.contains("cargo check"));
        assert!(!prompt.contains("cargo test"));
        assert!(prompt.contains("[gates]"));
        assert!(prompt.contains("verification gates"));
    }

    #[test]
    fn test_build_prompt_configured_gates_rendered_as_list() {
        let mol = sample_molecule("task-20260411-gates2", MoleculeStatus::Pending);
        let mut config = ProjectConfig::default();
        config.gates.build_command = Some("cargo check --workspace".to_owned());
        config.gates.test_command = Some("cargo test --workspace".to_owned());
        config.gates.lint_command = Some("cargo clippy --workspace -- -D warnings".to_owned());
        config.gates.format_command = Some("cargo fmt --all -- --check".to_owned());
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("cargo check --workspace"));
        assert!(prompt.contains("cargo test --workspace"));
        assert!(prompt.contains("cargo clippy --workspace -- -D warnings"));
        assert!(prompt.contains("cargo fmt --all -- --check"));
        // Ordering: build before test before lint before format.
        let idx_build = prompt.find("cargo check --workspace").unwrap();
        let idx_test = prompt.find("cargo test --workspace").unwrap();
        let idx_lint = prompt.find("cargo clippy").unwrap();
        let idx_fmt = prompt.find("cargo fmt").unwrap();
        assert!(idx_build < idx_test);
        assert!(idx_test < idx_lint);
        assert!(idx_lint < idx_fmt);
    }

    /// A declared `doc_command` reaches the worker's gate list. This is the
    /// whole point of the slot: a broken intra-doc link compiles, lints and
    /// tests green, so unless the doc build is named in the prompt the worker
    /// has no way to know it is owed one, and CI on main finds it instead.
    #[test]
    fn test_build_prompt_renders_doc_gate_after_format() {
        let mol = sample_molecule("task-20260719-gates4", MoleculeStatus::Pending);
        let mut config = ProjectConfig::default();
        config.gates.format_command = Some("cargo fmt --all -- --check".to_owned());
        config.gates.doc_command =
            Some("RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps".to_owned());
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("cargo doc --workspace --no-deps"));
        assert!(
            prompt.contains("RUSTDOCFLAGS='-D warnings'"),
            "the warnings-as-errors prefix is what makes the gate bite"
        );
        assert!(prompt.find("cargo fmt").unwrap() < prompt.find("cargo doc").unwrap());
    }

    /// `doc_command` alone is enough to render a concrete gate list — the slot
    /// counts toward `GatesConfig::is_empty`, so a galaxy that declares only a
    /// doc build does not fall through to the neutral "see CLAUDE.md" prompt.
    #[test]
    fn test_build_prompt_doc_gate_alone_is_not_empty_gates() {
        let mol = sample_molecule("task-20260719-gates5", MoleculeStatus::Pending);
        let mut config = ProjectConfig::default();
        config.gates.doc_command = Some("sphinx-build -W docs docs/_build".to_owned());
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("sphinx-build -W docs docs/_build"));
        assert!(!prompt.contains("or the project's CLAUDE.md"));
    }

    #[test]
    fn test_build_prompt_python_gates() {
        let mol = sample_molecule("task-20260411-gates3", MoleculeStatus::Pending);
        let mut config = ProjectConfig::default();
        config.gates.setup_command = Some("uv sync".to_owned());
        config.gates.test_command = Some("pytest".to_owned());
        config.gates.typecheck_command = Some("mypy .".to_owned());
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("uv sync"));
        assert!(prompt.contains("pytest"));
        assert!(prompt.contains("mypy ."));
        assert!(!prompt.contains("cargo"));
    }

    #[test]
    fn test_cargo_test_gate_carries_anti_stall_guidance() {
        let mut config = ProjectConfig::default();
        config.gates.test_command = Some("cargo test --workspace".to_owned());
        let out = render_gates_instruction(&config.gates);

        // The anti-stall note travels with the test gate.
        assert!(out.contains("anti-stall"));
        assert!(out.contains("timeout 600 cargo test --workspace"));
        // Cargo command → cargo-specific scoping hint.
        assert!(out.contains("cargo test -p <crate>"));
        // The merge contract is preserved, not weakened.
        assert!(out.contains("merge contract"));
    }

    #[test]
    fn test_non_cargo_test_gate_uses_generic_scoping_hint() {
        let mut config = ProjectConfig::default();
        config.gates.test_command = Some("pytest".to_owned());
        let out = render_gates_instruction(&config.gates);

        assert!(out.contains("anti-stall"));
        assert!(out.contains("timeout 600 pytest"));
        // No cargo-specific hint leaks into a non-cargo toolchain.
        assert!(!out.contains("cargo test -p"));
        assert!(out.contains("package / module you touched"));
    }

    #[test]
    fn test_no_test_gate_emits_no_stall_guidance() {
        let mut config = ProjectConfig::default();
        config.gates.build_command = Some("cargo check --workspace".to_owned());
        // No test_command configured.
        let out = render_gates_instruction(&config.gates);

        assert!(out.contains("cargo check --workspace"));
        assert!(!out.contains("anti-stall"));
    }

    #[test]
    fn test_build_prompt_commit_push_pr_includes_pr() {
        let mol = sample_molecule("task-20260407-cfg3", MoleculeStatus::Pending);
        let mut config = ProjectConfig::default();
        config.worker.on_complete = OnComplete::CommitPushPr;
        let prompt = build_prompt(
            &mol,
            None,
            None,
            &config,
            Path::new("/abs/state/fleets/default/molecules/idea-20260407-abcd"),
            "claude",
            None,
        );

        assert!(prompt.contains("git push -u origin HEAD"));
        assert!(prompt.contains("gh pr create"));
        assert!(!prompt.contains("Do NOT push to remote"));
        assert!(!prompt.contains("Do NOT create GitHub PRs"));
    }

    #[test]
    fn test_auto_inject_fleet_briefing_writes_briefing_md() {
        let tmp = TempDir::new().unwrap();
        // state_dir is .cosmon/state/ — create that structure.
        let cosmon_dir = tmp.path().join(".cosmon");
        let state_dir = cosmon_dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();

        // Write a fleet.toml with an agent whose name matches formula_id.
        let fleet_toml = r#"
fleet = "test"
version = 1

[[agents]]
name = "idea-to-plan"
role = "implementation"
clearance = "write"
prompt = "You are a planner. Turn ideas into plans."
"#;
        fs::write(cosmon_dir.join("fleet.toml"), fleet_toml).unwrap();

        // Molecule with formula_id = "idea-to-plan" (matches the agent name).
        let mol = sample_molecule("idea-20260407-fleet", MoleculeStatus::Pending);

        // Molecule dir where briefing.md would be written.
        let mol_dir = state_dir
            .join("ops")
            .join("molecules")
            .join(mol.id.as_str());
        fs::create_dir_all(&mol_dir).unwrap();
        let briefing_path = mol_dir.join("briefing.md");

        let result = try_inject_fleet_briefing(&state_dir, &mol, &briefing_path);

        assert!(result.is_some(), "should auto-inject briefing");
        let briefing = result.unwrap();
        assert!(briefing.contains("# Molecule: idea-20260407-fleet"));
        assert!(briefing.contains("## Role"));
        assert!(briefing.contains("You are a planner. Turn ideas into plans."));

        // File should exist on disk.
        let on_disk = fs::read_to_string(&briefing_path).unwrap();
        assert_eq!(on_disk, briefing);
    }

    #[test]
    fn test_auto_inject_fleet_briefing_no_match_returns_none() {
        let tmp = TempDir::new().unwrap();
        let cosmon_dir = tmp.path().join(".cosmon");
        let state_dir = cosmon_dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();

        // Fleet with an agent name that does NOT match formula_id.
        let fleet_toml = r#"
fleet = "test"
version = 1

[[agents]]
name = "reviewer"
role = "advisory"
clearance = "read"
prompt = "You review code."
"#;
        fs::write(cosmon_dir.join("fleet.toml"), fleet_toml).unwrap();

        let mol = sample_molecule("idea-20260407-nomatch", MoleculeStatus::Pending);
        let mol_dir = state_dir
            .join("ops")
            .join("molecules")
            .join(mol.id.as_str());
        fs::create_dir_all(&mol_dir).unwrap();
        let briefing_path = mol_dir.join("briefing.md");

        let result = try_inject_fleet_briefing(&state_dir, &mol, &briefing_path);
        assert!(result.is_none(), "no matching agent — should return None");
        assert!(!briefing_path.exists(), "briefing.md should not be created");
    }

    #[test]
    fn test_auto_inject_fleet_briefing_no_fleet_toml_returns_none() {
        let tmp = TempDir::new().unwrap();
        let cosmon_dir = tmp.path().join(".cosmon");
        let state_dir = cosmon_dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        // No fleet.toml written.

        let mol = sample_molecule("idea-20260407-nofile", MoleculeStatus::Pending);
        let briefing_path = state_dir.join("ops").join("molecules").join("briefing.md");

        let result = try_inject_fleet_briefing(&state_dir, &mol, &briefing_path);
        assert!(result.is_none());
    }

    #[test]
    fn test_auto_inject_fleet_briefing_variable_override_path() {
        let tmp = TempDir::new().unwrap();
        let cosmon_dir = tmp.path().join(".cosmon");
        let state_dir = cosmon_dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();

        // Write fleet.toml at a custom path.
        let custom_fleet = tmp.path().join("custom.fleet.toml");
        let fleet_toml = r#"
fleet = "custom"
version = 1

[[agents]]
name = "idea-to-plan"
role = "implementation"
clearance = "write"
prompt = "Custom fleet prompt."
"#;
        fs::write(&custom_fleet, fleet_toml).unwrap();

        let mut mol = sample_molecule("idea-20260407-cust", MoleculeStatus::Pending);
        mol.variables.insert(
            "fleet_template".to_owned(),
            custom_fleet.to_string_lossy().into_owned(),
        );

        let mol_dir = state_dir
            .join("ops")
            .join("molecules")
            .join(mol.id.as_str());
        fs::create_dir_all(&mol_dir).unwrap();
        let briefing_path = mol_dir.join("briefing.md");

        let result = try_inject_fleet_briefing(&state_dir, &mol, &briefing_path);
        assert!(result.is_some());
        assert!(result.unwrap().contains("Custom fleet prompt."));
    }

    #[test]
    fn test_force_runtime_flag_emits_deprecation_no_op() {
        // `--force-runtime` on `cs tackle` is now meaningless: tackle
        // never routes to runtime mode. The flag is accepted (one-month
        // grace window) but emits a deprecation warning. Verify the
        // dispatch still completes the leaf path normally.
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("task-20260426-fdep", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        let args = Args {
            molecule: "task-20260426-fdep".to_owned(),
            fleet: None,
            workdir: None,
            base: None,
            no_worktree: true,
            dry_run: true,
            permission_mode: None,
            force: false,
            if_needed: false,
            resume: false,
            name: None,
            leaf: false,
            force_runtime: true,
            bypass_seal: false,
            bypass_reason: None,
            adapter: None,
            model: None,
            role_hint: None,
            reclaim_derived: false,
            fallback_from_local: None,
            by: "human".to_owned(),
            harness: Vec::new(),
        };
        // Dry-run completes successfully even with the deprecated flag.
        let result = run(&ctx, &args);
        assert!(
            result.is_ok(),
            "tackle must accept --force-runtime as no-op"
        );
    }

    #[test]
    fn test_leaf_flag_silent_no_op() {
        // `--leaf` is the silent grace-window alias: `cs tackle` is now
        // always leaf, so the flag is a no-op kept for muscle memory.
        // Unlike --force-runtime, no warning is emitted (it would fire
        // on every runtime tick that still passes --leaf via the
        // SubprocessExecutor — see crates/cosmon-runtime/src/lib.rs).
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);
        let mol = sample_molecule("task-20260426-leaf", MoleculeStatus::Pending);
        store.save_molecule(&mol.id, &mol).unwrap();

        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        let args = Args {
            molecule: "task-20260426-leaf".to_owned(),
            fleet: None,
            workdir: None,
            base: None,
            no_worktree: true,
            dry_run: true,
            permission_mode: None,
            force: false,
            if_needed: false,
            resume: false,
            name: None,
            leaf: true,
            force_runtime: false,
            bypass_seal: false,
            bypass_reason: None,
            adapter: None,
            model: None,
            role_hint: None,
            reclaim_derived: false,
            fallback_from_local: None,
            by: "human".to_owned(),
            harness: Vec::new(),
        };
        let result = run(&ctx, &args);
        assert!(result.is_ok(), "tackle must accept --leaf silently");
    }

    #[test]
    fn test_tackle_with_active_blocks_edges_stays_leaf() {
        // Critical regression check for delib-20260426-1bcd #2:
        // a molecule with outgoing Blocks edges to live targets must
        // NOT auto-route to runtime mode. `cs tackle` is always leaf.
        // Walking a DAG of N≥1 nodes is exclusively `cs run`'s job.
        let (_tmp, state_dir) = make_store();
        let store = FileStore::new(&state_dir);

        // Build a DAG: parent --Blocks--> child (both pending).
        let child = sample_molecule("task-20260426-d2ch", MoleculeStatus::Pending);
        store.save_molecule(&child.id, &child).unwrap();

        let mut parent = sample_molecule("task-20260426-d2pa", MoleculeStatus::Pending);
        parent
            .typed_links
            .push(cosmon_core::interaction::MoleculeLink::Blocks {
                target: child.id.clone(),
            });
        store.save_molecule(&parent.id, &parent).unwrap();

        // Tackling the parent must NOT spawn a runtime — dry-run goes
        // straight to the leaf prompt printer.
        let ctx = Context {
            verbose: false,
            json: false,
            config: Some(state_dir),
        };
        let args = Args {
            molecule: "task-20260426-d2pa".to_owned(),
            fleet: None,
            workdir: None,
            base: None,
            no_worktree: true,
            dry_run: true,
            permission_mode: None,
            force: false,
            if_needed: false,
            resume: false,
            name: None,
            leaf: false,
            force_runtime: false,
            bypass_seal: false,
            bypass_reason: None,
            adapter: None,
            model: None,
            role_hint: None,
            reclaim_derived: false,
            fallback_from_local: None,
            by: "human".to_owned(),
            harness: Vec::new(),
        };
        let result = run(&ctx, &args);
        assert!(
            result.is_ok(),
            "tackle on DAG-root molecule must succeed as leaf, not runtime"
        );
    }

    /// GAP #2 — `SF6SupervisionSetupFailed` is emitted to events.jsonl
    /// when the post-spawn supervision step fails, preserving the
    /// worktree and branch on disk. Pins three properties of the new
    /// preserve-on-success contract chronicled in
    /// `2026-05-18-cleanup-preserve-on-success.md`:
    ///
    /// 1. The event lands in events.jsonl with the `snake_case`
    ///    discriminator the audit query depends on.
    /// 2. The forensic fields (`adapter_name`, `hook_name`, `error`)
    ///    survive the round-trip and are recoverable by an operator
    ///    audit.
    /// 3. A simulated worktree path passed in as a sibling check
    ///    *still exists* after the helper returns — i.e. the new code
    ///    path does **not** invoke `cleanup_partial_tackle`. This is
    ///    the structural counter-measure for the academy-smoke regression
    ///    where a successful Direct-API
    ///    spawn had its haiku wiped by the old `?`-propagating
    ///    supervision-mandatory contract.
    #[test]
    fn sf6_supervision_failure_preserves_worktree_and_emits_event() {
        let tmp = tempfile::TempDir::new().unwrap();
        let events_path = tmp.path().join("events.jsonl");
        // Simulate a worktree the spawn already created. The new
        // helper must NOT delete it; the only legitimate eraser is
        // `cleanup_partial_tackle`, which we explicitly do not call.
        let worktree = tmp.path().join("worktrees/task-test");
        std::fs::create_dir_all(&worktree).unwrap();
        let haiku = worktree.join("haiku.md");
        std::fs::write(&haiku, "agent's first artefact").unwrap();

        let mol_id = MoleculeId::new("task-20260518-aec3").unwrap();
        let wid = WorkerId::new("cosmon-anthropic-test").unwrap();

        emit_supervision_setup_failed_event_to(
            &events_path,
            &mol_id,
            &wid,
            "anthropic",
            "pane_died",
            "tmux: no server running on socket",
        );

        // (a) worktree + the agent's artefact still exist on disk.
        assert!(worktree.exists(), "worktree must be preserved");
        assert!(haiku.exists(), "agent's artefact must be preserved");
        assert_eq!(
            std::fs::read_to_string(&haiku).unwrap(),
            "agent's first artefact"
        );

        // (b) the SF-6 event landed in events.jsonl with all forensic
        //     fields recoverable by an audit query.
        let log = std::fs::read_to_string(&events_path).expect("events.jsonl must exist");
        assert!(
            log.contains("\"type\":\"sf6_supervision_setup_failed\""),
            "expected snake_case discriminator on the wire: {log}"
        );
        for field in ["anthropic", "pane_died", "no server running"] {
            assert!(
                log.contains(field),
                "forensic field `{field}` must survive serialisation: {log}"
            );
        }
        assert!(
            log.contains(mol_id.as_str()),
            "event must carry mol_id for audit attribution"
        );
    }

    /// GAP #2 sibling — over-long error strings are truncated at a
    /// UTF-8 boundary so the events.jsonl row size stays bounded and
    /// the JSON remains valid even when the underlying tmux error
    /// embeds large multibyte payloads (Unicode quote marks, error
    /// classes with non-ASCII separators). The truncation marker `…`
    /// is preserved so an audit can tell at a glance the field was
    /// clipped.
    #[test]
    fn truncate_at_utf8_boundary_preserves_validity_and_marks_clip() {
        // ASCII under the cap — no truncation, no marker.
        let small = "short error";
        assert_eq!(truncate_at_utf8_boundary(small, 500), "short error");

        // Over the cap — truncated, marker appended.
        let big: String = "x".repeat(600);
        let out = truncate_at_utf8_boundary(&big, 500);
        assert!(out.len() <= 500 + '…'.len_utf8());
        assert!(out.ends_with('…'));
        assert!(out.starts_with("xxxx"));

        // A multibyte codepoint straddling the cut would otherwise
        // panic the slice — verify the boundary walk-back.
        let mut mixed = "a".repeat(499);
        mixed.push('é'); // 2 bytes — straddles 499..501
        mixed.push_str("trailing");
        let out = truncate_at_utf8_boundary(&mixed, 500);
        assert!(
            out.is_char_boundary(out.len()),
            "result must end on a valid UTF-8 boundary"
        );
        assert!(out.ends_with('…'));
    }

    // -- Spawn proof-of-life window + no-teardown affordance --
    // (task-20260602-ef26: cold-container 503 root cause)

    /// Owns a private real tmux server, including on assertion failure.
    struct FailedSpawnTmux {
        _directory: tempfile::TempDir,
        socket: String,
        backend: TmuxBackend,
        worker: WorkerId,
    }

    impl FailedSpawnTmux {
        fn dead_pane() -> anyhow::Result<Self> {
            let directory = tempfile::tempdir()?;
            let socket = directory
                .path()
                .join("tmux.sock")
                .to_string_lossy()
                .into_owned();
            let fixture = Self {
                backend: TmuxBackend::new(&socket),
                socket,
                _directory: directory,
                worker: WorkerId::new("failed-spawn")?,
            };
            fixture.tmux(&[
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                "failed-spawn-neighbor",
                "sleep 60",
            ])?;
            fixture.tmux(&["set-option", "-g", "remain-on-exit", "on"])?;
            fixture
                .backend
                .spawn_worker(fixture.worker.as_str(), ".", "exit 0")?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while fixture
                .tmux(&["list-panes", "-t", "=failed-spawn", "-F", "#{pane_dead}"])?
                .trim()
                != "1"
            {
                anyhow::ensure!(std::time::Instant::now() < deadline, "pane never exited");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(!fixture.backend.is_alive(&fixture.worker)?);
            assert!(fixture.backend.session_exists(fixture.worker.as_str())?);
            eprintln!("real tmux seam: pane_dead=1, is_alive=false, session_exists=true");
            Ok(fixture)
        }

        fn tmux(&self, args: &[&str]) -> anyhow::Result<String> {
            let output = ProcessCommand::new("tmux")
                .args(["-S", &self.socket])
                .args(args)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "tmux failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8(output.stdout)?)
        }
    }

    impl Drop for FailedSpawnTmux {
        fn drop(&mut self) {
            let _ = ProcessCommand::new("tmux")
                .args(["-S", &self.socket, "kill-server"])
                .status();
        }
    }

    #[test]
    fn failed_spawn_cleanup_reclaims_a_real_dead_pane() -> anyhow::Result<()> {
        let fixture = FailedSpawnTmux::dead_pane()?;
        maybe_terminate(&fixture.backend, &fixture.worker);
        assert!(
            !fixture.backend.session_exists(fixture.worker.as_str())?,
            "startup cleanup left the dead session behind"
        );
        // With the exact target absent, a prefix lookup would hit this neighbor.
        maybe_terminate(&fixture.backend, &fixture.worker);
        assert!(fixture.backend.session_exists("failed-spawn-neighbor")?);
        eprintln!("startup cleanup: target absent after two calls, prefixed neighbor preserved");
        Ok(())
    }

    #[test]
    fn partial_tackle_cleanup_reclaims_a_real_dead_pane() -> anyhow::Result<()> {
        let fixture = FailedSpawnTmux::dead_pane()?;
        cleanup_partial_tackle(
            &fixture.backend,
            &fixture.worker,
            Path::new("."),
            Path::new("."),
            "unused",
            true,
        );
        assert!(
            !fixture.backend.session_exists(fixture.worker.as_str())?,
            "transaction rollback left the dead session behind"
        );
        cleanup_partial_tackle(
            &fixture.backend,
            &fixture.worker,
            Path::new("."),
            Path::new("."),
            "unused",
            true,
        );
        assert!(fixture.backend.session_exists("failed-spawn-neighbor")?);
        eprintln!(
            "transaction cleanup: target absent after two calls, prefixed neighbor preserved"
        );
        Ok(())
    }

    #[test]
    fn failed_spawn_debug_opt_out_keeps_a_real_dead_pane() -> anyhow::Result<()> {
        // Isolate the environment override in a child, never in the parallel
        // test runner. Both cleanup seams must honor the same debug contract.
        if std::env::var("COSMON_SPAWN_NO_TEARDOWN").as_deref() == Ok("1") {
            let fixture = FailedSpawnTmux::dead_pane()?;
            maybe_terminate(&fixture.backend, &fixture.worker);
            assert!(fixture.backend.session_exists(fixture.worker.as_str())?);
            cleanup_partial_tackle(
                &fixture.backend,
                &fixture.worker,
                Path::new("."),
                Path::new("."),
                "unused",
                true,
            );
            assert!(
                fixture.backend.session_exists(fixture.worker.as_str())?,
                "rollback ignored the debug opt-out"
            );
            assert!(fixture.backend.session_exists("failed-spawn-neighbor")?);
            eprintln!("debug opt-out: both cleanup seams retain the dead pane");
            return Ok(());
        }
        let output = ProcessCommand::new(std::env::current_exe()?)
            .args([
                "--exact",
                "cmd::tackle::tests::failed_spawn_debug_opt_out_keeps_a_real_dead_pane",
                "--nocapture",
            ])
            .env("COSMON_SPAWN_NO_TEARDOWN", "1")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "debug opt-out child failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn spawn_window_defaults_to_twelve_seconds() {
        // No override → the widened default (was 2 s, see
        // DEFAULT_SPAWN_POSTCONDITION_SECS).
        let w = spawn_postcondition_window(|_| None);
        assert_eq!(w, std::time::Duration::from_secs(12));
        assert_eq!(w.as_secs(), DEFAULT_SPAWN_POSTCONDITION_SECS);
    }

    #[test]
    fn spawn_window_honours_env_override() {
        let w = spawn_postcondition_window(|k| {
            (k == "COSMON_SPAWN_POSTCONDITION_SECS").then(|| "30".to_owned())
        });
        assert_eq!(w, std::time::Duration::from_secs(30));
    }

    #[test]
    fn spawn_window_ignores_zero_and_garbage() {
        // Zero would disable the gate — refuse it and keep the default.
        let zero = spawn_postcondition_window(|k| {
            (k == "COSMON_SPAWN_POSTCONDITION_SECS").then(|| "0".to_owned())
        });
        assert_eq!(zero.as_secs(), DEFAULT_SPAWN_POSTCONDITION_SECS);
        // Unparseable → default.
        let garbage = spawn_postcondition_window(|k| {
            (k == "COSMON_SPAWN_POSTCONDITION_SECS").then(|| "soon".to_owned())
        });
        assert_eq!(garbage.as_secs(), DEFAULT_SPAWN_POSTCONDITION_SECS);
        // Whitespace is trimmed.
        let padded = spawn_postcondition_window(|k| {
            (k == "COSMON_SPAWN_POSTCONDITION_SECS").then(|| "  15 ".to_owned())
        });
        assert_eq!(padded.as_secs(), 15);
    }

    #[test]
    fn no_teardown_off_by_default() {
        assert!(!spawn_no_teardown(|_| None));
    }

    #[test]
    fn no_teardown_accepts_one_and_true() {
        assert!(spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(|| "1".to_owned())
        ));
        assert!(spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(|| "true".to_owned())
        ));
        assert!(spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(|| "TRUE".to_owned())
        ));
        assert!(spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(|| "  1 ".to_owned())
        ));
    }

    #[test]
    fn no_teardown_rejects_other_values() {
        assert!(!spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(|| "0".to_owned())
        ));
        assert!(!spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(|| "yes".to_owned())
        ));
        assert!(!spawn_no_teardown(
            |k| (k == "COSMON_SPAWN_NO_TEARDOWN").then(String::new)
        ));
    }
    // ── task-20260802-a197: the receipt overlay must not fail silently ──
    //
    // Before this, `mint_briefing_receipt_overlay` returned a bare `Option` and
    // wrote nothing anywhere when it returned `None`. The consequence was not
    // the missing hook — that is a deliberate, measured degradation — but that
    // the missing hook left no trace at all. Downstream, "no receipt arrived"
    // then had two indistinguishable causes: the prompt was never accepted, or
    // the hook was never installed to acknowledge it. These tests hold the
    // distinction: the mint journals which of the two happened, and it still
    // never fails the dispatch.

    /// Run `f` with a thread-local subscriber and return its rendered output.
    ///
    /// Thread-local (`with_default`), not global: the test binary runs these
    /// concurrently with everything else in this module, and a global
    /// subscriber is process-wide state that the other tests would inherit.
    fn capture_trace<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .map_err(|_| std::io::Error::other("trace sink poisoned"))?
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Sink(std::sync::Arc::clone(&buf)))
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
        (out, text)
    }

    /// A receipt root the mint cannot possibly use: the station's parent is a
    /// regular file, so `create_dir_all` fails for a reason that is identical
    /// on every host and needs neither root nor a permission trick.
    fn unusable_receipt_root(tmp: &TempDir) -> std::path::PathBuf {
        let occupied = tmp.path().join("root-is-a-file");
        std::fs::write(&occupied, b"not a directory").unwrap();
        occupied
    }

    #[test]
    fn dispatch_overlay_keeps_receipt_hooks_and_original_status_command() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("config");
        let worktree = temp.path().join("worktree");
        let mol = temp.path().join("molecule");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(worktree.join(".claude")).unwrap();
        fs::create_dir_all(&mol).unwrap();
        fs::write(
            config.join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"printf user"}}"#,
        )
        .unwrap();
        fs::write(
            worktree.join(".claude/settings.local.json"),
            r#"{"statusLine":{"type":"command","command":"printf local","padding":2}}"#,
        )
        .unwrap();
        let worker = WorkerId::new("quartz").unwrap();
        let mint = mint_briefing_receipt_overlay_in(&temp.path().join("receipts"), &worker, false);
        let overlay = mint.path().unwrap();
        let effective = resolved_status_line_settings(config.to_str(), &worktree, &[]);
        assert!(install_plan_observation_overlay(
            overlay,
            &mol,
            &worker,
            effective.as_ref(),
            None,
            None
        )
        .unwrap());
        let value: serde_json::Value = serde_json::from_slice(&fs::read(overlay).unwrap()).unwrap();
        assert!(value["hooks"]["UserPromptSubmit"].is_array());
        assert_eq!(value["statusLine"]["padding"], 2);
        let command = value["statusLine"]["command"].as_str().unwrap();
        assert!(command.contains("plan-observation-hook"));
        assert!(command.contains("plan-observations"));
        assert!(command.contains("printf local"));
        assert!(!command.contains("printf user"));

        let before = fs::read(overlay).unwrap();
        assert!(
            !install_plan_observation_overlay(overlay, &mol, &worker, None, None, None).unwrap()
        );
        assert_eq!(fs::read(overlay).unwrap(), before);
        let machine_home = temp.path().join("machine-home");
        // A missing resolved config must not create even the machine secret.
        assert!(install_plan_observation_overlay(
            overlay,
            &mol,
            &worker,
            effective.as_ref(),
            None,
            Some(&machine_home),
        )
        .unwrap());
        assert!(!machine_home.exists());
        assert!(install_plan_observation_overlay(
            overlay,
            &mol,
            &worker,
            effective.as_ref(),
            Some("synthetic-config"),
            Some(&machine_home),
        )
        .unwrap());
        let keyed: serde_json::Value = serde_json::from_slice(&fs::read(overlay).unwrap()).unwrap();
        let keyed_command = keyed["statusLine"]["command"].as_str().unwrap();
        let key = cosmon_state::plan_observation::AccountKey::for_claude_config(
            &machine_home,
            "synthetic-config",
        )
        .unwrap();
        assert!(keyed_command.contains(key.as_str()));
        assert!(!keyed_command.contains("synthetic-config"));
        assert!(resolved_status_line_settings(
            config.to_str(),
            &worktree,
            &["--settings".to_owned(), "opaque".to_owned()],
        )
        .is_none());
    }

    /// The red test. With the overlay unavailable, the dispatch must continue
    /// *and* say so — on the same target as every other dispatch stage, at a
    /// level the CLI's default `warn` floor lets through without `RUST_LOG`.
    #[test]
    fn unavailable_overlay_is_journalled_and_never_fails_the_dispatch() {
        let tmp = TempDir::new().unwrap();
        let root = unusable_receipt_root(&tmp);
        let wid = WorkerId::new("receipt-overlay-unavailable").unwrap();

        let (outcome, trace) =
            capture_trace(|| mint_briefing_receipt_overlay_in(&root, &wid, false));

        assert_eq!(
            outcome.status(),
            "unavailable",
            "an unwritable receipt root must be reported as unavailable"
        );
        assert!(
            outcome.path().is_none(),
            "the spawn must proceed with no overlay, exactly as before receipts existed"
        );
        assert!(
            trace.contains("receipt_overlay=\"unavailable\""),
            "the failed mint must be journalled as receipt_overlay=unavailable; \
             a silent failure is the defect this test exists for.\ntrace:\n{trace}"
        );
        assert!(
            trace.contains("WARN"),
            "unavailable must clear the CLI's default warn floor, or it is \
             invisible to the operator who needs it.\ntrace:\n{trace}"
        );
    }

    /// The other half of the pair: a mint that succeeds is also on the record,
    /// so a trace with no `receipt.overlay` line at all means the code never
    /// ran — not that the hook is fine.
    #[test]
    fn installed_overlay_is_journalled_with_its_path() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("receipts");
        let wid = WorkerId::new("receipt-overlay-installed").unwrap();

        let (outcome, trace) =
            capture_trace(|| mint_briefing_receipt_overlay_in(&root, &wid, false));

        assert_eq!(outcome.status(), "installed");
        let overlay = outcome.path().expect("installed carries its overlay path");
        assert!(overlay.is_file(), "the overlay must exist on disk");
        assert!(
            trace.contains("receipt_overlay=\"installed\""),
            "the successful mint must be journalled too.\ntrace:\n{trace}"
        );
    }

    /// Both branches must sit on `cosmon::dispatch`, which is what makes them
    /// readable next to the latency stages with one `RUST_LOG` selector rather
    /// than a second one nobody knows to set.
    #[test]
    fn both_outcomes_share_the_dispatch_target() {
        let tmp = TempDir::new().unwrap();
        let wid = WorkerId::new("receipt-overlay-target").unwrap();

        let bad = unusable_receipt_root(&tmp);
        let (_, failed) = capture_trace(|| mint_briefing_receipt_overlay_in(&bad, &wid, false));
        let (_, ok) = capture_trace(|| {
            mint_briefing_receipt_overlay_in(&tmp.path().join("receipts"), &wid, false)
        });

        for trace in [&failed, &ok] {
            assert!(
                trace.contains("cosmon::dispatch"),
                "receipt journalling belongs on the dispatch target.\ntrace:\n{trace}"
            );
            assert!(
                trace.contains("phase=\"receipt.overlay\""),
                "the stage must be named like every other dispatch phase.\ntrace:\n{trace}"
            );
        }
    }

    // -- Codex-worker API-key strip (observed 2026-09-26) --

    /// Guards the three tests below, which mutate the same two process-wide
    /// env vars: `cargo test` runs them concurrently in this binary, and an
    /// unguarded race would let one test's `set_var` leak into another's
    /// assertion. Mirrors `codex::tests::_path_lock`.
    fn api_key_env_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// No `[adapters.codex]` row and no API-key var in the dispatch env: the
    /// default posture is `false` (strip) and nothing is warned about.
    #[test]
    fn pass_api_key_defaults_to_false_and_warns_only_when_a_key_is_present() {
        let _guard = api_key_env_lock();
        std::env::remove_var("OPENAI_API_KEY");
        std::env::remove_var("CODEX_API_KEY");
        let warned = std::cell::RefCell::new(Vec::<String>::new());
        let pass = resolve_codex_pass_api_key(None, |var| warned.borrow_mut().push(var.to_owned()));
        assert!(!pass);
        assert!(warned.borrow().is_empty());
    }

    /// A present `OPENAI_API_KEY` is stripped (default posture) and warned
    /// about by name.
    #[test]
    fn pass_api_key_false_warns_when_openai_api_key_is_present() {
        let _guard = api_key_env_lock();
        std::env::set_var("OPENAI_API_KEY", "sk-svcacct-test");
        std::env::remove_var("CODEX_API_KEY");
        let warned = std::cell::RefCell::new(Vec::<String>::new());
        let pass = resolve_codex_pass_api_key(None, |var| warned.borrow_mut().push(var.to_owned()));
        std::env::remove_var("OPENAI_API_KEY");
        assert!(!pass);
        assert_eq!(warned.into_inner(), vec!["OPENAI_API_KEY".to_owned()]);
    }

    /// `[adapters.codex].pass_api_key = true` opts back into pass-through
    /// and suppresses the warning even when a key is present.
    #[test]
    fn pass_api_key_true_opts_in_and_suppresses_the_warning() {
        let _guard = api_key_env_lock();
        std::env::set_var("OPENAI_API_KEY", "sk-svcacct-test");
        let entry = AdapterEntry {
            pass_api_key: Some(true),
            ..Default::default()
        };
        let warned = std::cell::RefCell::new(Vec::<String>::new());
        let pass = resolve_codex_pass_api_key(Some(&entry), |var| {
            warned.borrow_mut().push(var.to_owned())
        });
        std::env::remove_var("OPENAI_API_KEY");
        assert!(pass);
        assert!(warned.borrow().is_empty());
    }

    // -- Missing-credential refusal names the configured variable (#99) --

    /// RED before the fix: a security-jury seat declared with
    /// `[adapters.openai].api_key_env = "OPENROUTER_API_KEY"` and no such
    /// key set got a refusal that only ever mentioned `OPENAI_API_KEY` /
    /// `XAI_API_KEY` / `MOONSHOT_API_KEY` — none of which is the variable
    /// that would actually unblock it. The pilot reading the refusal has no
    /// way to tell which var to export.
    #[test]
    fn missing_credential_message_names_the_configured_var() {
        let entry = AdapterEntry {
            api_key_env: Some("OPENROUTER_API_KEY".to_owned()),
            base_url: Some("https://openrouter.ai/api/v1".to_owned()),
            ..Default::default()
        };
        let msg = missing_openai_credentials_message(Some(&entry));
        assert!(
            msg.contains("OPENROUTER_API_KEY"),
            "refusal must name the configured variable, got: {msg}"
        );
        assert!(
            !msg.contains("XAI_API_KEY") && !msg.contains("MOONSHOT_API_KEY"),
            "refusal must not paper over the configured var with the generic \
             vendor scan list, got: {msg}"
        );
    }

    /// With no `api_key_env` declared, the historical generic scan message is
    /// still the honest answer — there is nothing more specific on record.
    #[test]
    fn missing_credential_message_falls_back_to_the_generic_scan_when_undeclared() {
        let msg = missing_openai_credentials_message(None);
        assert!(msg.contains("OPENAI_API_KEY"));
        assert!(msg.contains("XAI_API_KEY"));
        assert!(msg.contains("MOONSHOT_API_KEY"));
    }
}

#[cfg(test)]
mod inprocess_budget_wiring_tests {
    use super::resolve_inprocess_budget;
    use cosmon_core::config::ProjectConfig;

    /// The budget `cs tackle` hands to the in-process harness is the one the
    /// galaxy configured, not the harness default (issue #151 W5).
    #[test]
    fn configured_turn_budget_reaches_the_harness_loop() {
        let cfg: ProjectConfig = toml::from_str(
            "[adapters.openai]\nmax_turns = 80\n\n[adapters.openai.models.\"m-exact\"]\nmax_turns = 120\n",
        )
        .unwrap_or_else(|e| panic!("config parses: {e}"));
        let entry = cfg
            .adapters
            .as_ref()
            .and_then(|a| a.entries.get("openai"))
            .unwrap_or_else(|| panic!("openai entry"));
        let (budget, _) = resolve_inprocess_budget(Some(entry), "other-model")
            .unwrap_or_else(|e| panic!("budget resolves: {e}"));
        assert_eq!(budget.turns.max_turns, 80);
        let (budget, _) = resolve_inprocess_budget(Some(entry), "m-exact")
            .unwrap_or_else(|e| panic!("budget resolves: {e}"));
        assert_eq!(budget.turns.max_turns, 120);
    }
}

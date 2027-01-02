// SPDX-License-Identifier: AGPL-3.0-only

//! Cosmon CLI — the single-binary entry point for agent fleet management.
//!
//! Routes subcommands to their handlers, threading global flags through
//! a shared [`cmd::Context`].

use clap::{CommandFactory, Parser, Subcommand};
use std::path::PathBuf;

mod cmd;
mod dotpath;
// Binary unit tests use the module's fixture helpers; normal builds share the
// library implementation with the MCP completion surface.
#[cfg(test)]
#[path = "../../cosmon-realized/src/energy_probe.rs"]
mod energy_probe;
#[cfg(not(test))]
use cosmon_cli::energy_probe;
mod event_log;
mod llm;
mod mindguard;
mod native;
mod neurion_hint;
mod operator_event;
mod pow;
mod root_help;
mod text;
mod visual;

// Sensorium loader (vital strip) lives in the lib crate so external
// integration tests can compute the strip without invoking the
// binary; the binary re-uses it via the lib.
use cosmon_cli::sensorium;

/// Cosmon — compose, pilot and audit long-haul AI missions where the trace matters.
#[derive(Parser)]
#[command(
    name = "cs",
    // Full build identity, not just the crate version: two repos can
    // (and do) install the same `cs` at the same crate version into
    // `~/.local/bin`; the SHA/dirty/date stamp makes `--version` enough
    // to tell them apart without the hidden `__build-sha` plumbing.
    version = cosmon_cli::long_version(),
    about = root_help::about(),
    long_about = root_help::long_about(),
    after_long_help = root_help::AFTER_LONG_HELP,
    disable_help_subcommand = true
)]
struct Cli {
    /// Path to the state directory (default: the galaxy's .cosmon/state/)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Enable verbose output
    #[arg(long, short, global = true)]
    verbose: bool,

    /// Output in JSON format
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Display ensemble status — observe the fleet at a glance
    #[command(after_help = cmd::examples::ENSEMBLE)]
    Ensemble(cmd::ensemble::Args),

    /// Nucleate a new molecule from a formula template
    #[command(after_help = cmd::examples::NUCLEATE)]
    Nucleate(Box<cmd::nucleate::Args>),

    /// Observe a molecule's current state and history
    #[command(after_help = cmd::examples::OBSERVE)]
    Observe(cmd::observe::Args),

    /// Observe or attach an exact worker terminal (read-only by default)
    Terminal(cmd::terminal::Args),

    /// Inspect and query the `EventV2` event log
    #[command(after_help = cmd::examples::EVENTS, hide = true)]
    Events(cmd::events::Args),

    /// Errors — aggregate molecule-collapse events into one failure overview: what is breaking the fleet, and which molecules are hit
    Errors(cmd::errors::Args),

    /// Evolve a molecule to its next lifecycle state
    #[command(after_help = cmd::examples::EVOLVE)]
    Evolve(cmd::evolve::Args),

    /// Collapse a molecule — terminate with final state recording
    #[command(after_help = cmd::examples::COLLAPSE)]
    Collapse(cmd::collapse::Args),

    /// Read back what happened to a `cs collapse --key` request — committed, reserved, inconsistent or unknown
    #[command(name = "collapse-receipt")]
    CollapseReceipt(cmd::collapse_receipt::Args),

    /// Complete a molecule — idempotent Active→Completed transition (worker-callable)
    #[command(after_help = cmd::examples::COMPLETE)]
    Complete(cmd::complete::Args),

    /// Decay a molecule into child molecules (1 → N)
    #[command(after_help = cmd::examples::DECAY)]
    Decay(cmd::interaction::DecayArgs),

    /// Merge molecules into a synthesis (N → 1)
    #[command(after_help = cmd::examples::MERGE)]
    Merge(cmd::interaction::MergeArgs),

    /// Transform a molecule's kind (idea → task, etc.)
    #[command(after_help = cmd::examples::TRANSFORM)]
    Transform(cmd::interaction::TransformArgs),

    /// Bootstrap a project-local .cosmon/ directory (creates the target dir if missing)
    #[command(after_help = cmd::examples::INIT)]
    Init(cmd::init::Args),

    /// Inbox — vertical pile of atomic actions awaiting operator decision (cs inbox)
    #[command(after_help = cmd::examples::INBOX)]
    Inbox(cmd::inbox::Args),

    /// Work — separate molecules (e.g. an implementer and a reviewer, same or another provider) exchange findings, recorded and bounded (ADR-182)
    #[command(long_about = cmd::work::LONG_ABOUT, after_help = cmd::examples::WORK)]
    Work(cmd::work::Args),

    /// Collaboration — bind a remote identity to one work seat or mission attachment on this host; inspect and revoke
    #[command(long_about = cmd::collaboration::LONG_ABOUT, after_help = cmd::examples::COLLABORATION)]
    Collaboration(cmd::collaboration::Args),

    /// Spark — capture a one-line operator intent into the Inbox (ADR-061)
    #[command(after_help = cmd::examples::SPARK)]
    Spark(cmd::spark::Args),

    /// Drop — universal Inbox gesture (hotkey / zsh widget / menubar) → `cs spark`
    #[command(after_help = cmd::examples::DROP)]
    Drop(cmd::drop::Args),

    /// Listen — voice → whisper.cpp → `cs nucleate spark` (MVP)
    #[command(after_help = cmd::examples::LISTEN)]
    Listen(cmd::listen::Args),

    /// Ask — conversational ingress: free-text → resolved molecule (MVP, --experimental)
    #[command(hide = true)]
    Ask(cmd::ask::Args),

    /// Pilot — interactive cognitive pilot REPL over a client-side model (--experimental). --remote pilots an avatar over the §8p wire (ADR-115)
    Pilot(cmd::pilot::Args),

    /// Kill a worker — immediate termination (no state flush)
    #[command(after_help = cmd::examples::KILL)]
    Kill(cmd::kill::Args),

    /// Quench a worker — graceful shutdown with state preservation
    #[command(after_help = cmd::examples::QUENCH)]
    Quench(cmd::quench::Args),

    /// Fleet template discovery and initialization
    #[command(after_help = cmd::examples::FLEET)]
    Fleet(cmd::fleet::Args),

    /// Galaxies — inspect the four-family taxonomy
    #[command(after_help = cmd::examples::GALAXIES)]
    Galaxies(cmd::galaxies::Args),

    /// Mur du Matin — morning fresque of the galaxy cluster
    #[command(after_help = cmd::examples::MUR, hide = true)]
    Mur(cmd::mur::Args),

    /// Motion — live view of "molécules en mouvement" across the cluster
    #[command(after_help = cmd::examples::MOTION, hide = true)]
    Motion(cmd::motion::Args),

    /// Freeze a worker — suspend with state preservation (preemption)
    #[command(after_help = cmd::examples::FREEZE)]
    Freeze(cmd::freeze::Args),

    /// Thaw a worker — resume a frozen worker's Claude session
    #[command(after_help = cmd::examples::THAW)]
    Thaw(cmd::thaw::Args),

    /// Gates — run a heavy command under a bounded slot pool (`cs gates slot`)
    #[command(after_help = cmd::examples::GATES)]
    Gates(cmd::gates::Args),

    /// Trust — grant this repository permission to run its own formulas/hooks
    /// (the `direnv allow` of cosmon; refuses repo-supplied shell until granted)
    #[command(after_help = cmd::examples::TRUST)]
    Trust(cmd::trust::Args),

    /// Prime — re-inject the current step context of a running molecule
    #[command(after_help = cmd::examples::PRIME)]
    Prime(cmd::prime::Args),

    /// Resume — convenience alias for `cs patrol --propel --molecule <id>`
    #[command(after_help = cmd::examples::RESUME)]
    Resume(cmd::resume::Args),

    /// Resurrect — revive a wrecked (stuck) molecule with a fresh worker
    #[command(hide = true)]
    Resurrect(cmd::resurrect::Args),

    /// Teardown a fleet — gracefully stop all fleet workers
    #[command(after_help = cmd::examples::TEARDOWN)]
    Teardown(cmd::teardown::Args),

    /// Purge dead workers from fleet state without changing molecule status
    #[command(after_help = cmd::examples::PURGE)]
    Purge(cmd::purge::Args),

    /// Migrate the galaxy's memory — legacy flat→fleet, or residence-to-residence
    #[command(after_help = cmd::examples::MIGRATE)]
    Migrate(cmd::migrate::Args),

    /// Patrol the fleet — health checks and anomaly detection
    #[command(after_help = cmd::examples::PATROL)]
    Patrol(cmd::patrol::Args),

    /// Health — read-only molecule-health anomaly catalog, federation-wide (ADR-137 §7)
    #[command(after_help = cmd::examples::HEALTH)]
    Health(cmd::health::Args),

    /// Pulse — runtime-vitality reading: RPM tachometer, six-voyant strip (ADR-138 P1)
    #[command(after_help = cmd::examples::PULSE)]
    Pulse(cmd::pulse::Args),

    /// Project — materialize views from the ledger (STATUS.md, ISSUES.md, GitHub Issues)
    #[command(after_help = cmd::examples::PROJECT)]
    Project(cmd::reconcile::Args),

    /// Reconcile — **deprecated** alias for `cs project` (ADR-052 §D3)
    #[command(after_help = cmd::examples::RECONCILE)]
    Reconcile(cmd::reconcile::Args),

    /// Scheduler — read-only view onto `cosmon-scheduler`'s state (patrols, last fires, log)
    #[command(after_help = cmd::examples::SCHEDULER)]
    Scheduler(cmd::scheduler::Args),

    /// Security — operator-only binary posture toggle (prepared ↔ active)
    #[command(after_help = cmd::examples::SECURITY, hide = true)]
    Security(cmd::security::Args),

    /// Sensorium — read the five-organ aggregate behind `cs peek --snapshot`'s vital strip
    #[command(hide = true)]
    Sensorium(cmd::sensorium::Args),

    /// Write down what you notice while you work; anything worth doing becomes a task without you stopping to file it
    #[command(after_help = cmd::examples::JOURNAL)]
    Journal(cmd::journal::Args),

    /// Deprecated alias for `cs journal` — hidden, kept only for the installed mac-pilot app
    #[command(hide = true)]
    Session(cmd::journal::Args),

    /// Sessions — two agent sessions on one mission: one drives, the other watches and advises; only a human signs the relay
    #[command(long_about = cmd::sessions::LONG_ABOUT, after_help = cmd::examples::SESSIONS)]
    Sessions(cmd::sessions::Args),

    /// Daemons — operator view over `cosmon-daemon-supervisor` (list/status/reload/logs)
    #[command(after_help = cmd::examples::DAEMONS)]
    Daemons(cmd::daemons::Args),

    /// Project pulse — quick DAG overview like git status; with a molecule id, that one molecule's status
    #[command(after_help = cmd::examples::STATUS)]
    Status(cmd::status::Args),

    /// Tackle a molecule — claim before model selection and spawn ONE worker (for DAG walks use `cs run`)
    #[command(after_help = cmd::examples::TACKLE)]
    Tackle(cmd::tackle::Args),

    /// Execute a detached Ollama-backed local worker (internal transport command).
    #[command(hide = true)]
    LocalWorker(cmd::tackle::LocalWorkerArgs),
    /// Wait for a direct child and publish launch-bound OS evidence (internal transport).
    #[command(hide = true)]
    WorkerSupervise(cmd::worker_supervise::Args),
    /// Drive an agy worker's pane: forward typed lines, keep the receipt (internal transport).
    #[command(hide = true)]
    AgyPane(cmd::agy_pane::Args),
    /// Drive a dsh worker's pane: one dsh run per turn, keep the receipt (internal transport).
    #[command(hide = true)]
    DshPane(cmd::dsh_pane::Args),

    /// Claim a molecule for the pilot; the runtime defers until it is released
    #[command(after_help = cmd::examples::CLAIM)]
    Claim(cmd::claim::Args),

    /// Release a pilot claim and return the molecule to the runtime frontier
    #[command(after_help = cmd::examples::RELEASE)]
    Release(cmd::claim::Args),

    /// Tag — add or remove typed labels on a molecule
    #[command(after_help = cmd::examples::TAG)]
    Tag(cmd::tag::Args),

    /// Tail — live `notify`-driven reader over `events.jsonl` (fleet or `--all-galaxies`)
    #[command(after_help = cmd::examples::TAIL)]
    Tail(cmd::tail::Args),

    /// Tokens — read-only aggregator over the token-meter NDJSON sink (per-worker token usage from the recorded event trail)
    #[command(hide = true)]
    Tokens(cmd::tokens::Args),

    /// Note — append an audit-trail note to a molecule
    #[command(after_help = cmd::examples::NOTE, hide = true)]
    Note(cmd::note::Args),

    /// Paths — project the write-path taxonomy (`--writes`), a pure derived view
    Paths(cmd::paths::Args),

    /// Done — terminal teardown for a molecule (merge + cleanup, human-callable)
    ///
    /// A failed merge reports the merge error and any dirty checkout paths.
    /// `[project] merge_subject` may set the merge commit subject per galaxy;
    /// its template must include `{mol_id}`. Unset, the subject is unchanged.
    /// Tracked harvest state, including archive and event files, is committed
    /// before the next sibling merge; ignored molecule directories are skipped.
    #[command(after_help = cmd::examples::DONE)]
    Done(cmd::done::Args),

    /// Harvest — close a completed-but-unmerged molecule by invoking `cs done`
    #[command(after_help = cmd::examples::HARVEST)]
    Harvest(cmd::harvest::Args),

    /// Configure and inspect remote harvest authority; reset a lost root only on the host.
    HarvestAuthority(cmd::harvest_authority::Args),

    /// Land-train — land a gated train and close its members, or run `--check` before gating
    ///
    /// The train is built off-trunk by the operator: one `git merge --no-ff`
    /// per member, each with the message `cs done --print-merge-message`
    /// prints, merging the member's pinned head. Use `--check` to validate
    /// those pins and the train before gating. Under the trunk lock the base
    /// moves by a compare-and-swap fast-forward to the train tip, after every
    /// check passed; the lock is released, then each member is closed by
    /// `cs done <id> --expect-head <head>`. A rerun after a kill skips the
    /// landing and closes only the members still open or left half closed.
    ///
    /// The checks include the guards `cs done` runs before its merge, for each
    /// member over its own commits. `[hooks] pre_done` is not one of them: it
    /// runs when each member is closed, after the base has moved.
    #[command(after_help = cmd::examples::LAND_TRAIN)]
    LandTrain(cmd::land_train::Args),

    /// Stitch — fleet-locked sequential merge of a mission DAG into base (Phase 1 Commit 2)
    #[command(after_help = cmd::examples::STITCH, hide = true)]
    Stitch(cmd::stitch::Args),

    /// Stuck — freeze a molecule and record the blocker
    #[command(after_help = cmd::examples::STUCK)]
    Stuck(cmd::stuck::Args),

    /// Await-operator — the only sanctioned way to block on an operator
    /// decision at an irreversibility boundary (ADR-123). Routes on the
    /// molecule's `op-block:*` capability: block-and-emit, or
    /// surface-and-continue.
    #[command(name = "await-operator", after_help = cmd::examples::AWAIT_OPERATOR)]
    AwaitOperator(cmd::await_operator::Args),

    /// Heartbeat — emit a worker liveness signal (thinking/waiting/idle/unknown)
    #[command(after_help = cmd::examples::HEARTBEAT, hide = true)]
    Heartbeat(cmd::heartbeat::Args),

    /// Topology — structural maps of the workspace (wraps the `topon` CLI)
    #[command(after_help = cmd::examples::TOPOLOGY)]
    Topology(cmd::topology::Args),

    /// Deps — show blocking, lineage, and citation links for a molecule
    #[command(after_help = cmd::examples::DEPS)]
    Deps(cmd::deps::Args),

    /// Mission — read-only DAG view joining ledger edges to completion merge commits
    Mission(cmd::mission::Args),

    /// Sync — base-sync the current worktree from main, stamping a Base-Sync trailer
    Sync(cmd::sync::Args),

    /// Diverge — structural agreement check between two sessions on a molecule (turing §5)
    #[command(after_help = cmd::examples::DIVERGE)]
    Diverge(cmd::diverge::Args),

    /// Peek — canonical fleet observation command (TUI default; `--no-tui` for plaintext stream)
    ///
    /// The context gauge uses the latest reported turn's input over the model
    /// window. Unknown occupancy has no percentage; token columns stay cumulative.
    #[command(after_help = cmd::examples::PEEK)]
    Peek(cmd::peek::Args),

    /// Wait — block until a molecule reaches a terminal (or requested) status
    #[command(after_help = cmd::examples::WAIT)]
    Wait(cmd::wait::Args),

    /// Internal — first-turn realized-model watcher, spawned detached by
    /// `cs tackle` for session-log adapters (claude/codex). Emits
    /// `ModelObserved` at the first model-bearing assistant turn (D4),
    /// pane-independent so a crashed worker's durable session log still
    /// yields its observation.
    #[command(name = "realized-watch", hide = true)]
    RealizedWatch(cmd::realized_watch::Args),

    /// Internal — durable briefing-submit backstop, spawned detached by
    /// `cs tackle` when its in-band window closes on a composer that still
    /// holds the unsubmitted briefing. Keeps pressing submit for twenty
    /// minutes after the dispatcher is gone (COSMON #26-B), and removes the
    /// molecule's `briefing-pending.json` only on a delivery receipt.
    #[command(name = "briefing-backstop", hide = true)]
    BriefingBackstop(cmd::briefing_backstop::Args),

    /// Run — walk a molecule DAG of N≥1 nodes via the resident runtime (ADR-016 Layer B)
    #[command(after_help = cmd::examples::RUN)]
    Run(cmd::run::Args),

    /// Spore germinates a whole polymer from a shareable `spore.toml` template (validate / run / export, ADR-140)
    #[command(after_help = cmd::examples::SPORE)]
    Spore(cmd::spore::Args),

    /// Show help — all commands grouped, or detailed help for one command
    #[command(after_help = cmd::examples::HELP)]
    Help(cmd::help::Args),

    /// Replay — interactive D3 timeline of the fleet run
    #[command(after_help = cmd::examples::REPLAY, hide = true)]
    Replay(cmd::replay::Args),

    /// Verify — walk a molecule's event hash chain (plumbing v2)
    #[command(after_help = cmd::examples::VERIFY)]
    Verify(cmd::verify::Args),

    /// Validate — deliberate heavyweight project-milestone gate
    Validate(cmd::validate::Args),

    /// `verify-trace` — replay `events.jsonl` against the scheduler spec (Phase 3 CI gate)
    #[command(name = "verify-trace")]
    VerifyTrace(cmd::verify_trace::Args),

    /// `verify-graph` — Tarjan SCC check on the subgraph induced by a typed relation (substrate, ADR-016)
    #[command(name = "verify-graph", after_help = cmd::examples::VERIFY_GRAPH)]
    VerifyGraph(cmd::verify_graph::Args),

    /// `spec-audit` — ledger audit against the TLA+ spec (catches c1cb `bypass_merge`)
    #[command(name = "spec-audit", after_help = cmd::examples::SPEC_AUDIT)]
    SpecAudit(cmd::spec_audit::Args),

    /// `release-audit` — dry-run drift detector for the public distribution (analogue of `reconcile --check`)
    #[command(name = "release-audit", after_help = cmd::examples::RELEASE_AUDIT)]
    ReleaseAudit(cmd::release_audit::Args),

    /// Test — spec-suite entry point (binding audits; NOT a `cargo test` wrapper)
    #[command(after_help = cmd::examples::TEST, hide = true)]
    Test(cmd::test::Args),

    /// Doctor — diagnostic probes (whisper channel, …)
    Doctor(cmd::doctor::Args),

    /// Demo — one-command end-to-end chatbot surface (first-contact experience)
    #[command(after_help = cmd::examples::DEMO)]
    Demo(cmd::demo::Args),

    /// Whisper — advise a live worker; refuse unsafe pane dialogues
    #[command(
        long_about = "Whisper — inject a perturbation payload into a live worker's tmux pane (v0)\n\nMolecule delivery refuses on money-stake markers and recognised unknown confirmation/menu widgets in the active pane tail. The latest idle input field supersedes earlier scrollback. Confirmations such as [y/n] and risky prompts without a permission marker remain blocking. Ordinary output and routine permission prompts remain deliverable. A dialogue refusal reports the rule and matched pane tail lines.",
        after_help = cmd::examples::WHISPER
    )]
    Whisper(cmd::whisper::Args),

    /// Presence — live-session registry (ping / ls / gc / detach / poll / send / inbox)
    #[command(after_help = cmd::examples::PRESENCE, hide = true)]
    Presence(cmd::presence::Args),

    /// Archive — operator view over durable terminal snapshots (list/show/verify/prune, ADR-030)
    #[command(after_help = cmd::examples::ARCHIVE)]
    Archive(cmd::archive::Args),

    /// Opt-in-share — first-run consent prompt for encrypted developer bundles
    #[command(name = "opt-in-share", after_help = cmd::examples::OPT_IN_SHARE)]
    OptInShare(cmd::opt_in_share::Args),

    /// Notarize — issue or verify an operator-signed attestation for a molecule (ADR-056)
    Notarize(cmd::notarize::Args),

    /// Panel — convene a hash-pinned supermajority panel to gate a constitutional amendment
    #[command(after_help = cmd::examples::PANEL)]
    Panel(cmd::panel::Args),

    /// Witness — Layer-2 witness-quorum seal for stress-test molecules (ADR-085 §3)
    #[command(after_help = cmd::examples::WITNESS)]
    Witness(cmd::witness::Args),

    /// Notify — push a one-line message to every configured operator channel
    #[command(after_help = cmd::examples::NOTIFY)]
    Notify(cmd::notify::Args),

    /// Key — manage the operator's Ed25519 notary key (generate, show)
    #[command(after_help = cmd::examples::KEY)]
    Key(cmd::key::Args),

    /// Inspect — classify a path into its genre (ADR-057)
    #[command(after_help = cmd::examples::INSPECT, hide = true)]
    Inspect(cmd::inspect::Args),

    /// Artifacts — operator view over the artifact map (audit subcommand, ADR-057)
    #[command(after_help = cmd::examples::ARTIFACTS, hide = true)]
    Artifacts(cmd::artifacts::Args),

    /// Cluster — read/edit/bootstrap the machine-level cluster topology (ADR-066)
    #[command(after_help = cmd::examples::CLUSTER, hide = true)]
    Cluster(cmd::cluster::Args),

    /// Apps — operator view over the cluster's HTTP-on-Tailscale daemons
    #[command(hide = true)]
    Apps(cmd::apps::Args),

    /// Config — inspect `.cosmon/config.toml` (`show adapters`, `adapters`)
    Config(cmd::config::Args),

    /// vllm-mlx — pre-flight + diagnostics for the local-inference sidecar
    #[command(name = "vllm-mlx", hide = true)]
    VllmMlx(cmd::vllm_mlx::Args),

    /// Introspection — print a newline-separated list of every command
    /// path in the clap tree (e.g. `migrate`, `migrate to`, …). Hidden
    /// plumbing used by the `help_goldens` integration test to walk the
    /// full surface without a hand-written list.
    #[command(name = "__help-tree", hide = true)]
    HelpTree {
        /// Include `hide = true` subcommands too. Default output (no
        /// `--all`) lists only visible verbs — that is what the
        /// `help_goldens` walker snapshots. `--all` is for the
        /// UX-CLI parity audit, which tracks every real verb (hidden
        /// or not) since API exposure is orthogonal to book visibility.
        #[arg(long)]
        all: bool,
    },

    /// Introspection — render the man page from the live clap tree and
    /// emit it on stdout. Hidden plumbing used by the `help_goldens`
    /// integration test to catch drift between the derive tree and the
    /// committed `man/cs.1`.
    #[command(name = "__man-page", hide = true)]
    ManPage,

    /// Introspection — render the mdBook Reference pages
    /// (`docs/book/src/reference/*.md`) from the live clap tree, one file
    /// per `command_group_layout()` group. Hidden plumbing: the markdown
    /// twin of `__man-page`. `--out <DIR>` writes the pages; with no
    /// `--out` the manifest of generated filenames is printed. The
    /// `help_goldens` integration test regenerates into a temp dir and
    /// diffs against the committed pages so the Reference cannot drift
    /// from the CLI signature surface (ADR-B1′ §5.5).
    #[command(name = "__markdown-help", hide = true)]
    MarkdownHelp(cmd::markdown_help::Args),

    /// Introspection — print the git commit SHA this binary was built
    /// from (the `COSMON_BUILD_SHA` stamp). Hidden plumbing: a provenance
    /// breadcrumb answering "which commit, in which repo, produced this
    /// binary". Deploy verification uses `__build-tree` instead, because a
    /// commit SHA does not survive the history rewrites a public
    /// projection performs. Prints the full SHA (or `unknown`) on stdout,
    /// one line, no newline noise.
    #[command(name = "__build-sha", hide = true)]
    BuildSha,

    /// Introspection — print the git tree OID this binary was built from
    /// (the `COSMON_BUILD_TREE` stamp). Hidden plumbing used by the
    /// `cs done` deploy-verification step to assert the freshly-installed
    /// binary was built from the same *content* as the just-merged HEAD.
    /// Prints the full tree OID (or `unknown`) on stdout, one line, no
    /// newline noise.
    #[command(name = "__build-tree", hide = true)]
    BuildTree,
}

/// Whether a command is allowed to add an operator-presence event.
///
/// Presence is itself a state write, so observation commands must never gain a
/// side effect merely by being dispatched. The list is intentionally a narrow
/// allow-list of lifecycle commands that already mutate their resolved store;
/// new commands are silent until their own write contract explicitly admits
/// presence telemetry.
fn records_operator_presence(command: &Command) -> bool {
    matches!(
        command,
        Command::Nucleate(_)
            | Command::Evolve(_)
            | Command::Collapse(_)
            | Command::Complete(_)
            | Command::Decay(_)
            | Command::Merge(_)
            | Command::Transform(_)
            | Command::Init(_)
            | Command::Spark(_)
            | Command::Drop(_)
            | Command::Kill(_)
            | Command::Quench(_)
            | Command::Freeze(_)
            | Command::Thaw(_)
            | Command::Resume(_)
            | Command::Resurrect(_)
            | Command::Teardown(_)
            | Command::Purge(_)
            | Command::Migrate(_)
            | Command::Tackle(_)
            | Command::LocalWorker(_)
            | Command::Claim(_)
            | Command::Release(_)
            | Command::Tag(_)
            | Command::Note(_)
            | Command::Done(_)
            | Command::Harvest(_)
            | Command::Stitch(_)
            | Command::Stuck(_)
            | Command::AwaitOperator(_)
            | Command::Heartbeat(_)
            | Command::Sync(_)
            | Command::Run(_)
            | Command::Archive(_)
            | Command::Notarize(_)
            | Command::Notify(_)
    ) || matches!(command, Command::Project(args) | Command::Reconcile(args) if !args.is_check())
        // `presence detach` withdraws a session; stamping "operator present"
        // after it would contradict the verb, and a repeat must write nothing.
        || matches!(command, Command::Presence(args) if !args.is_detach())
}

/// Install the process-wide `tracing` subscriber that carries `cs`'s own
/// warnings to the operator (COSMON #26).
///
/// Until this existed, every `tracing::warn!` in this crate was emitted into a
/// process with no subscriber installed, which drops the event on the floor at
/// *any* `RUST_LOG` level. That silence was not cosmetic: the loudest of those
/// warnings is the briefing-submit `ProceedStillPending` line, which names the
/// tmux socket, the session, and the exact bare-submit command that recovers a
/// worker whose briefing never left the composer. It is the entire mitigation
/// for a known gap — nothing in this process presses submit after the in-band
/// window closes — and the operator was getting a dispatch that exits 0, a
/// worker that never started, and nothing to read.
///
/// The three choices here each have a wrong answer that looks right:
///
/// * **`warn` by default, not `info`.** A CLI that prints info-level chatter on
///   every invocation trains its operator to ignore its output, which is
///   precisely how a loud warning stops being loud. The default floor is
///   therefore `warn`: on a healthy run `cs` stays exactly as quiet as it is
///   today, and the only new bytes are the ones that were being discarded.
/// * **`RUST_LOG` overrides, it does not merely add.** It is what an operator
///   reaches for and what the external report measured, so a set `RUST_LOG`
///   wins outright — including when it asks for *less* than `warn`.
/// * **stderr, never stdout.** `cs` has `--json` on every command and its stdout
///   is parsed by orchestrators. A subscriber on stdout would corrupt
///   machine-readable output, which is a worse defect than the silence it fixes.
///
/// `--verbose` raises the floor to `info`, so the flag means one thing across
/// both output channels: the hand-rolled `println!`s the subcommands gate on
/// [`cmd::Context::verbose`], and the instrumented events. An explicit
/// `RUST_LOG` still wins over `--verbose`, because naming a filter is the more
/// specific gesture.
///
/// Failure to install is deliberately swallowed: a subscriber already set by a
/// library, or a malformed filter, must not stop the command the operator
/// actually asked for.
fn install_tracing(verbose: bool) {
    use std::io::IsTerminal;
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(if verbose { "info" } else { "warn" }));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        // ANSI is a courtesy to a human at a terminal and pure noise inside a
        // captured `worker.stderr`, which is where these lines are most often
        // read — hours later, by a pilot reconstructing a stuck dispatch.
        .with_ansi(std::io::stderr().is_terminal())
        .try_init();
}

#[allow(clippy::too_many_lines)]
fn main() {
    // FIRST STATEMENT, and it has to be. This process may be a Claude Code
    // `UserPromptSubmit` hook rather than an operator running `cs`, in which
    // case two things must happen before anything else does: file descriptor 1
    // is replaced with `/dev/null` (a hook's stdout is injected into the model's
    // context — a stray line is an unattributed instruction in every briefing
    // the fleet dispatches), and the ordinary `cs` startup below is skipped
    // entirely. The hook fires on every prompt a worker submits; it must not
    // install tracing, walk up to a galaxy, or write an `operator.present`
    // event on the operator's behalf.
    if let Some(code) = cosmon_cli::plan_observation_hook::intercept() {
        std::process::exit(code);
    }
    if let Some(code) = cosmon_cli::briefing_receipt_hook::intercept() {
        std::process::exit(code);
    }
    if let Some(code) = cosmon_cli::work_hook::intercept() {
        std::process::exit(code);
    }

    // Parse through `ArgMatches` rather than `Cli::parse()` so the verb the
    // §3.5 gate below refuses is the name **clap** resolved, not a name a
    // hand-written `match` arm claims. A renamed or newly-added operator-only
    // verb therefore cannot fall out of the gate silently; the only way to
    // leave the closed list is to leave `OPERATOR_ONLY_VERBS`.
    let matches = build_cli().get_matches();
    let cli = match <Cli as clap::FromArgMatches>::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(err) => err.exit(),
    };

    // User-level provider callbacks outside a configured galaxy are a no-op,
    // even if the parent exported another galaxy's state path.
    if matches!(&cli.command, Command::Sessions(args)
        if matches!(&args.command, cmd::sessions::Sub::Hook(hook)
            if matches!(&hook.command, cmd::sessions_hook::Sub::Run(_))))
        && std::env::current_dir()
            .ok()
            .and_then(|cwd| cosmon_filestore::walk_up_find_cosmon_dir_from(&cwd))
            .is_none()
    {
        return;
    }

    // ADR-080 §3.5, the second lock. The adapter refuses to *route* to an
    // operator-only verb (`cosmon_rpp_adapter::admission`); this refuses to
    // *run* one, so a single mis-wired route no longer traverses the whole
    // defence. It fires here — after parsing, before the presence event, the
    // store walk-up and every handler — because §3.5 says "at parse time,
    // before any state mutation", and because `cs done` is irreversible by
    // the time a handler could think about it.
    //
    // Off the RPP path this is dead weight by construction: no envelope, no
    // refusal, byte-identical behaviour for a local operator.
    if let Some(verb) = matches.subcommand_name() {
        if let Err(refusal) =
            cosmon_core::api_envelope::refuse_operator_only_verb(verb, |k| std::env::var(k).ok())
        {
            if cli.json {
                let err = serde_json::json!({"error": refusal.to_string()});
                eprintln!("{err}");
            } else {
                eprintln!("cs: {refusal}");
            }
            // Through the guard registry, not the core constant directly, so
            // this refusal's code sits in the same table every other typed CLI
            // refusal is reserved in and nobody re-uses 17.
            std::process::exit(cmd::guard::exit_code::OPERATOR_ONLY_VERB_IN_API);
        }
    }

    // Before any dispatch: from here on a `tracing::warn!` reaches the operator
    // instead of the floor.
    install_tracing(cli.verbose);

    let (resolved_state_dir, state_dir_origin) =
        cosmon_filestore::resolve_state_dir_with_origin(cli.config.as_deref());
    // Before any I/O: a state path that exists as a file would otherwise be
    // read as an empty fleet and projected over tracked surfaces.
    if let Err(e) = cmd::reject_non_directory_state_dir(&resolved_state_dir, state_dir_origin) {
        if cli.json {
            eprintln!("{}", serde_json::json!({"error": format!("{e:#}")}));
        } else {
            eprintln!("cs: {e:#}");
        }
        std::process::exit(1);
    }
    let ctx = cmd::Context {
        verbose: cli.verbose,
        json: cli.json,
        config: Some(resolved_state_dir),
    };
    let record_operator_presence = records_operator_presence(&cli.command);

    // Operator-signature telemetry is intentionally recorded before dispatch:
    // unlike presence, it captures an attempted destructive gesture.
    {
        // Honour the same state dir the command itself will act on. This
        // used to hard-code `None`, which ignored `--config` and sent the
        // presence event to whatever galaxy the cwd walked up to — so a
        // caller who had named its store explicitly still touched the
        // ambient one, and could not opt out of its cost
        // (task-20260727-0510).
        let state_dir = ctx.state_dir();
        // OperatorSigned — record destructive verbs *before* dispatch
        // so the trace captures the gesture even if the action errors
        // out. V0 records the gesture; gating is deferred until the
        // 2-week Mach test has run.
        let signed_action = match &cli.command {
            Command::Done(_) => Some("cs done"),
            Command::Collapse(_) => Some("cs collapse"),
            Command::Purge(_) => Some("cs purge"),
            Command::Kill(_) => Some("cs kill"),
            Command::Teardown(_) => Some("cs teardown"),
            Command::Stuck(_) => Some("cs stuck"),
            _ => None,
        };
        if let Some(action) = signed_action {
            operator_event::emit_operator_signed(&state_dir, action, None, "shell");
        }
    }

    let result = match cli.command {
        Command::Work(args) => cmd::work::run(&ctx, &args),
        Command::Collaboration(args) => cmd::collaboration::run(&ctx, &args),
        Command::Ensemble(args) => cmd::ensemble::run(&ctx, &args),
        Command::Nucleate(args) => cmd::nucleate::run(&ctx, &args),
        Command::Observe(args) => cmd::observe::run(&ctx, &args),
        Command::Terminal(args) => cmd::terminal::run(&ctx, &args),
        Command::Events(args) => cmd::events::run(&ctx, &args),
        Command::Errors(args) => cmd::errors::run(&ctx, &args),
        Command::Evolve(args) => cmd::evolve::run(&ctx, &args),
        Command::Collapse(args) => cmd::collapse::run(&ctx, &args),
        Command::CollapseReceipt(args) => cmd::collapse_receipt::run(&ctx, &args),
        Command::Complete(args) => cmd::complete::run(&ctx, &args),
        Command::Decay(args) => cmd::interaction::run_decay(&ctx, &args),
        Command::Merge(args) => cmd::interaction::run_merge(&ctx, &args),
        Command::Transform(args) => cmd::interaction::run_transform(&ctx, &args),
        Command::Init(args) => cmd::init::run(&ctx, &args),
        Command::Inbox(args) => cmd::inbox::run(&ctx, &args),
        Command::Spark(args) => cmd::spark::run(&ctx, &args),
        Command::Drop(args) => cmd::drop::run(&ctx, &args),
        Command::Listen(args) => cmd::listen::run(&ctx, &args),
        Command::Ask(args) => cmd::ask::run(&ctx, &args),
        Command::Pilot(args) => cmd::pilot::run(&ctx, &args),
        Command::Kill(args) => cmd::kill::run(&ctx, &args),
        Command::Quench(args) => cmd::quench::run(&ctx, &args),
        Command::Fleet(args) => cmd::fleet::run(&ctx, &args),
        Command::Galaxies(args) => cmd::galaxies::run(&ctx, &args),
        Command::Mur(args) => cmd::mur::run(&ctx, &args),
        Command::Motion(args) => cmd::motion::run(&ctx, &args),
        Command::Freeze(args) => cmd::freeze::run(&ctx, &args),
        Command::Thaw(args) => cmd::thaw::run(&ctx, &args),
        Command::Trust(args) => cmd::trust::run(&ctx, &args),
        Command::Gates(args) => cmd::gates::run(&ctx, &args),
        Command::Resume(args) => cmd::resume::run(&ctx, &args),
        Command::Resurrect(args) => cmd::resurrect::run(&ctx, &args),
        Command::Teardown(args) => cmd::teardown::run(&ctx, &args),
        Command::Purge(args) => cmd::purge::run(&ctx, &args),
        Command::Prime(args) => cmd::prime::run(&ctx, &args),
        Command::Migrate(args) => cmd::migrate::run(&ctx, &args),
        Command::Patrol(args) => cmd::patrol::run(&ctx, &args),
        Command::Health(args) => cmd::health::run(&ctx, &args),
        Command::Pulse(args) => cmd::pulse::run(&ctx, &args),
        Command::Project(args) => cmd::reconcile::run(&ctx, &args),
        Command::Reconcile(args) => cmd::reconcile::run_reconcile_alias(&ctx, &args),
        Command::Scheduler(args) => cmd::scheduler::run(&ctx, &args),
        Command::Security(args) => cmd::security::run(&ctx, &args),
        Command::Sensorium(args) => cmd::sensorium::run(&ctx, &args),
        Command::Journal(args) => cmd::journal::run(&ctx, &args),
        Command::Session(args) => cmd::journal::run_session_alias(&ctx, &args),
        Command::Sessions(args) => cmd::sessions::run(&ctx, &args),
        Command::Daemons(args) => cmd::daemons::run(&ctx, &args),
        Command::Status(args) => cmd::status::run(&ctx, &args),
        Command::Tackle(args) => cmd::tackle::run(&ctx, &args),
        Command::LocalWorker(args) => cmd::tackle::run_local_worker(&args),
        Command::WorkerSupervise(args) => cmd::worker_supervise::run(&args),
        Command::AgyPane(args) => cmd::agy_pane::run(&args),
        Command::DshPane(args) => cmd::dsh_pane::run(&args),
        Command::Claim(args) => cmd::claim::claim(&ctx, &args),
        Command::Release(args) => cmd::claim::release(&ctx, &args),
        Command::Tag(args) => cmd::tag::run(&ctx, &args),
        Command::Tail(args) => cmd::tail::run(&ctx, &args),
        Command::Tokens(args) => cmd::tokens::run(&ctx, &args),
        Command::Note(args) => cmd::note::run(&ctx, &args),
        Command::Paths(args) => cmd::paths::run(&ctx, &args),
        Command::Done(args) => cmd::done::run(&ctx, &args),
        Command::Harvest(args) => cmd::harvest::run(&ctx, &args),
        Command::HarvestAuthority(args) => cmd::harvest_authority::run(&ctx, &args),
        Command::LandTrain(args) => cmd::land_train::run(&ctx, &args),
        Command::Stitch(args) => cmd::stitch::run(&ctx, &args),
        Command::Stuck(args) => cmd::stuck::run(&ctx, &args),
        Command::AwaitOperator(args) => cmd::await_operator::run(&ctx, &args),
        Command::Heartbeat(args) => cmd::heartbeat::run(&ctx, &args),
        Command::Topology(args) => cmd::topology::run(&ctx, &args),
        Command::Deps(args) => cmd::deps::run(&ctx, &args),
        Command::Mission(args) => cmd::mission::run(&ctx, &args),
        Command::Sync(args) => cmd::sync::run(&ctx, &args),
        Command::Diverge(args) => cmd::diverge::run(&ctx, &args),
        Command::Peek(args) => cmd::peek::run(&ctx, &args),
        Command::Wait(args) => cmd::wait::run(&ctx, &args),
        Command::RealizedWatch(args) => cmd::realized_watch::run(&ctx, &args),
        Command::BriefingBackstop(args) => cmd::briefing_backstop::run(&ctx, &args),
        Command::Run(args) => cmd::run::run(&ctx, &args),
        Command::Spore(args) => cmd::spore::run(&ctx, &args),
        Command::Help(args) => cmd::help::run(&args),
        Command::Replay(args) => cmd::replay::run(&ctx, &args),
        Command::Verify(args) => cmd::verify::run(&ctx, &args),
        Command::Validate(args) => cmd::validate::run(&ctx, &args),
        Command::VerifyTrace(args) => cmd::verify_trace::run(&ctx, &args),
        Command::VerifyGraph(args) => cmd::verify_graph::run(&ctx, &args),
        Command::SpecAudit(args) => cmd::spec_audit::run(&ctx, &args),
        Command::ReleaseAudit(args) => cmd::release_audit::run(&ctx, &args),
        Command::Test(args) => cmd::test::run(&ctx, &args),
        Command::Doctor(args) => cmd::doctor::run(&ctx, &args),
        Command::Whisper(args) => cmd::whisper::run(&ctx, &args),
        Command::Presence(args) => cmd::presence::run(&ctx, &args),
        Command::Demo(args) => cmd::demo::run(&ctx, &args),
        Command::Archive(args) => cmd::archive::run(&ctx, &args),
        Command::OptInShare(args) => cmd::opt_in_share::run(&ctx, &args),
        Command::Notarize(args) => cmd::notarize::run(&ctx, &args),
        Command::Panel(args) => cmd::panel::run(&ctx, &args),
        Command::Witness(args) => cmd::witness::run(&ctx, &args),
        Command::Notify(args) => cmd::notify::run(&ctx, &args),
        Command::Key(args) => cmd::key::run(&ctx, &args),
        Command::Inspect(args) => cmd::inspect::run(&ctx, &args),
        Command::Artifacts(args) => cmd::artifacts::run(&ctx, &args),
        Command::Cluster(args) => cmd::cluster::run(&ctx, &args),
        Command::Apps(args) => cmd::apps::run(&ctx, &args),
        Command::Config(args) => cmd::config::run(&ctx, &args),
        Command::VllmMlx(args) => cmd::vllm_mlx::run(&ctx, &args),
        Command::HelpTree { all } => {
            print_help_tree(all);
            Ok(())
        }
        Command::ManPage => print_man_page(),
        Command::MarkdownHelp(args) => cmd::markdown_help::run(&build_cli(), &args),
        Command::BuildSha => {
            println!("{}", cosmon_cli::BUILD_SHA);
            Ok(())
        }
        Command::BuildTree => {
            println!("{}", cosmon_cli::BUILD_TREE);
            Ok(())
        }
    };

    // `operator_present` is a write in its own right. Emit it only after a
    // command on the writer allow-list has completed successfully, which
    // establishes that the resolved state directory loaded successfully.
    if result.is_ok() && record_operator_presence {
        let state_dir = ctx.state_dir();
        let sid = operator_event::current_session_id();
        let nucleon_id = operator_event::current_nucleon_id();
        let orbitale_id = operator_event::current_orbitale_id();
        operator_event::emit_operator_present(
            &state_dir,
            &sid,
            nucleon_id.as_deref(),
            orbitale_id.as_deref(),
            cosmon_core::presence_sensor::PresenceSource::Internal,
        );
    }

    if let Err(e) = result {
        if ctx.json {
            let err = serde_json::json!({"error": format!("{e:#}")});
            eprintln!("{err}");
        } else {
            eprintln!("cs: {e:#}");
        }
        // Typed CLI guard refusals carry their own exit codes so
        // scripts can branch on the specific rule that fired. Any
        // other error falls through to the generic exit-1 path.
        if let Some(code) = cmd::journal::extract_exit_code(&e) {
            std::process::exit(code);
        }
        // A harvest-door refusal carries the stable code the §8p route reads
        // back to pick its label (ADR-176 D7). Placed before the generic
        // exit-1 path so a named refusal never reaches a script as "failed".
        if let Some(code) = cmd::done::refusal_exit_code(&e) {
            std::process::exit(code);
        }
        // A refused keyed collapse names its decision-table row (issue #207).
        if let Some(code) = cmd::collapse::refusal_exit_code(&e) {
            std::process::exit(code);
        }
        if e.downcast_ref::<cmd::work::WorkRefusal>().is_some() {
            std::process::exit(2);
        }
        let code: i32 = e
            .downcast_ref::<cmd::guard::GuardError>()
            .map_or(1, cmd::guard::GuardError::exit_code);
        std::process::exit(code);
    }
}

/// Expose the fully-assembled clap tree for introspection and tests.
///
/// The derive macros on [`Cli`] produce the canonical tree; everything
/// else (the help renderer, the committed man page, the goldens) reads
/// from here. This is the "one source, two readers" spine for the CLI
/// documentation surface.
#[must_use]
pub fn build_cli() -> clap::Command {
    <Cli as CommandFactory>::command()
}

/// Implementation of the hidden `__help-tree` subcommand.
///
/// Emits one line per (sub)command path, breadth-first, so integration
/// tests can iterate the whole help surface without a hand-written
/// list. The root command is emitted as a blank line so the caller
/// sees the full depth structure uniformly.
fn print_help_tree(all: bool) {
    fn walk(parent_path: &[&str], cmd: &clap::Command, all: bool, out: &mut Vec<String>) {
        for sub in cmd.get_subcommands() {
            // The `__*` plumbing verbs are never emitted (they are not
            // part of the documented surface at all); `--all` only lifts
            // the visibility filter on ordinary hidden verbs.
            if sub.get_name().starts_with("__") {
                continue;
            }
            if sub.is_hide_set() && !all {
                continue;
            }
            let name = sub.get_name();
            let mut path: Vec<&str> = parent_path.to_vec();
            path.push(name);
            out.push(path.join(" "));
            walk(&path, sub, all, out);
        }
    }

    let root = build_cli();
    let mut paths = Vec::new();
    walk(&[], &root, all, &mut paths);
    for p in paths {
        println!("{p}");
    }
}

/// Implementation of the hidden `__man-page` subcommand.
///
/// Renders the man page from the live clap tree and writes it to
/// stdout. The [`help_goldens`](../tests/help_goldens.rs) integration
/// test compares this output to the committed `man/cs.1` so any drift
/// between the derive tree and the on-disk man page fails CI.
fn print_man_page() -> anyhow::Result<()> {
    use std::io::Write;

    // The committed man page is a golden artifact: rendering it with
    // the full build stamp (SHA, dirty, date) would make it drift on
    // every commit. Pin the documented surface to the plain crate
    // version; the stamp belongs to `--version` only.
    let cmd = build_cli().version(env!("CARGO_PKG_VERSION"));
    let man = clap_mangen::Man::new(cmd);
    let mut buf: Vec<u8> = Vec::new();
    man.render(&mut buf)
        .map_err(|e| anyhow::anyhow!("render man page: {e}"))?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    out.write_all(&buf)
        .map_err(|e| anyhow::anyhow!("write man page: {e}"))?;
    Ok(())
}

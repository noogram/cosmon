// SPDX-License-Identifier: AGPL-3.0-only

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate
)]

//! `cosmon-remote` — the ONE tenant CLI for the cosmon-rpp v1 surface.
//!
//! No subcommand catalogue here: route-backed verbs project their
//! `about` strings and their HTTP tuples from [`cosmon_remote::canon`]
//! (the §8p surface canon folded at build time). `--help` is the
//! reference; a prose copy would be the drift channel the fusion
//! removed. Commands without a route (`config`, `auth login`) are
//! local/composed product features, legitimately outside the canon.
//!
//! The binary stays free of any TUI; output is plain text or `--json`
//! depending on the global flag.

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use cosmon_remote::canon;
use cosmon_remote::client::{
    Client, CollapseRequest, KeyedCollapseRequest, ListFilters, Liveness, NucleateRequest,
    ReactiveRefresh, ReasonRequest, ResultEnvelope, TagRequest,
};
use cosmon_remote::config::{Profile, ProfileStore, ENV_TOKEN};
use cosmon_remote::error::{Error, Result};
use cosmon_remote::oidc::BearerIdentity;
use cosmon_remote::{doctor, hints, phone_home, pkce};
use tracing_subscriber::EnvFilter;

mod harvest;
mod pilot_cli;
mod root_help;
mod work_cli;

#[derive(Debug, Parser)]
#[command(
    name = "cosmon-remote",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("COSMON_REMOTE_BUILD_ID"), ")"),
    about = "Thin CLI for the cosmon-rpp v1 API",
    after_help = root_help::after_help("cosmon-remote"),
    after_long_help = root_help::after_long_help("cosmon-remote")
)]
struct Cli {
    /// Profile name (default: `default_profile` from config.toml, or
    /// `$COSMON_REMOTE_PROFILE`).
    #[arg(long, global = true)]
    profile: Option<String>,

    /// Render machine-readable JSON instead of human text where applicable.
    #[arg(long, global = true)]
    json: bool,

    /// Bearer JWT (overrides `$COSMON_REMOTE_TOKEN`). When unset and an
    /// authenticated call is made, the CLI uses the OIDC credential recorded
    /// by `login`, refreshing it silently; run `login` if none is stored.
    #[arg(long, global = true)]
    token: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

/// Subcommand list — `display_order` separates the golden path (the
/// verbs of the first hour, ranks 1–5) from the diagnostic verbs
/// (ranks 20+). Diagnostic ≠ parcours: healthz/quota/noyaux/
/// workers stay fully available but sink to the bottom of `--help`.
#[derive(Debug, Subcommand)]
enum Cmd {
    #[command(display_order = 1, about = format!("One gesture: nucleate + tackle + follow until the result is ready (composition of {} and {}; zero new routes). Shows the credit guard before the first spend — once, remembered. `molecule nucleate` stays available as the advanced path", canon::POST_V1_MOLECULES.label(), canon::POST_V1_MOLECULES_ID_TACKLE.label()))]
    Do {
        /// What you want done — becomes the molecule's `topic` variable.
        topic: String,
        /// Formula to nucleate (the standard one-shot work unit).
        #[arg(long, default_value = "task-work")]
        formula: String,
        #[arg(long)]
        kind: Option<String>,
        /// Free-form variables `--var k=v`, repeat as needed.
        #[arg(long = "var", value_name = "KEY=VALUE")]
        vars: Vec<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Skip the credit guard for this run (scripts/CI). Does NOT
        /// persist consent — a script's yes is not the operator's.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Give-up deadline (seconds) for the follow phase. The worker
        /// keeps running server-side past it; `result <id>` later.
        #[arg(long = "follow-timeout", default_value_t = 1800)]
        follow_timeout: u64,
        /// Poll cadence (seconds) of the follow phase.
        #[arg(long = "poll-interval", default_value_t = 5)]
        poll_interval: u64,
        /// Disable the live events tail (the observe poll still runs).
        #[arg(long = "no-events")]
        no_events: bool,
        /// Leave the molecule open instead of closing it once it completes.
        ///
        /// `do` closes what it opened: a completed molecule whose branch
        /// never reaches the trunk is the pile-up issue #51 reports. Pass
        /// this when you harvest on your own schedule.
        #[arg(long = "no-close")]
        no_close: bool,
        /// Reason traced on the molecule when `do` closes it.
        #[arg(long = "close-reason")]
        close_reason: Option<String>,
    },
    #[command(display_order = 1, about = format!("Like `do`, then price it: brackets the same nucleate + tackle + follow flow with two {} reads and reports the quota delta THIS run charged against your bucket. Zero new routes; the leak caveat is printed honestly", canon::GET_V1_QUOTA.label()))]
    Run {
        /// What you want done — becomes the molecule's `topic` variable.
        topic: String,
        /// Formula to nucleate (the standard one-shot work unit).
        #[arg(long, default_value = "task-work")]
        formula: String,
        #[arg(long)]
        kind: Option<String>,
        /// Free-form variables `--var k=v`, repeat as needed.
        #[arg(long = "var", value_name = "KEY=VALUE")]
        vars: Vec<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Skip the credit guard for this run (scripts/CI). Does NOT
        /// persist consent — a script's yes is not the operator's.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Give-up deadline (seconds) for the follow phase. The worker
        /// keeps running server-side past it; `result <id>` later.
        #[arg(long = "follow-timeout", default_value_t = 1800)]
        follow_timeout: u64,
        /// Poll cadence (seconds) of the follow phase.
        #[arg(long = "poll-interval", default_value_t = 5)]
        poll_interval: u64,
        /// Disable the live events tail (the observe poll still runs).
        #[arg(long = "no-events")]
        no_events: bool,
    },
    #[command(display_order = 1, about = format!("Block until a molecule reaches a status, by polling {} — client-side, so nothing on the server waits for you. Exit 0 when a requested status is reached, {EXIT_WAIT_TIMEOUT} on timeout, {EXIT_WAIT_OTHER_TERMINAL} when it ended some OTHER terminal way (a collapse is not a timeout, and a script must not retry it)", canon::GET_V1_MOLECULES_ID_STATUS.label()))]
    Wait {
        /// Molecule ID to wait on. An exact id, never a prefix: resolving
        /// one would cost a full listing to start a loop built to be
        /// cheap, and a wait that silently follows the wrong molecule is
        /// worse than one that refuses an ambiguous name.
        id: String,
        /// Statuses to wait for, comma-separated. Defaults to the terminal
        /// set, so `wait <id>` means "until it is over".
        #[arg(long, default_value = "completed,collapsed", value_delimiter = ',')]
        r#for: Vec<String>,
        /// Maximum seconds to wait before giving up. An absolute deadline:
        /// it bounds the request in flight, not only the sleep between two
        /// of them, so an answer that arrives late is a timeout even when
        /// it would have been a success. The contract is your clock.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Seconds between polls. Clamped to the remaining budget, so a
        /// value larger than `--timeout` still terminates on time.
        #[arg(long = "poll-interval", default_value_t = 5)]
        poll_interval: u64,
        /// Suppress the per-transition progress lines. Implied by `--json`.
        #[arg(long)]
        quiet: bool,
    },
    /// Molecule lifecycle (the §8p frozen surface).
    #[command(display_order = 1)]
    Molecule {
        #[command(subcommand)]
        sub: MoleculeCmd,
    },
    /// D-AVATAR instance lifecycle (drained from cs-thin by the fusion).
    Avatar {
        #[command(subcommand)]
        sub: AvatarCmd,
    },
    /// Explicit advisory work messages; no lifecycle authority.
    Work {
        #[command(subcommand)]
        sub: work_cli::WorkCmd,
    },
    /// Pilot presence, messages, checkpoints and evidence of the bound attachment; no lease or lifecycle authority.
    Pilot {
        #[command(subcommand)]
        sub: pilot_cli::PilotCmd,
    },
    /// Artifact endpoints.
    #[command(display_order = 2)]
    Artifact {
        #[command(subcommand)]
        sub: ArtifactCmd,
    },
    /// Auth-claude PKCE flow.
    #[command(display_order = 3)]
    Auth {
        #[command(subcommand)]
        sub: AuthCmd,
    },
    /// Sign in to cosmon via the real OAuth 2.0 PKCE browser flow against the
    /// deployment's Forgejo identity provider, then persist the access and
    /// refresh tokens in the OS keyring (or a 0600 file on a headless box).
    /// Distinct from the Claude/Anthropic device flow reached by "auth login".
    /// After this, every command refreshes the 15-minute access token silently
    /// — no re-auth until the roughly monthly refresh token lapses.
    #[command(display_order = 3, after_long_help = root_help::LOGIN_AFTER_LONG_HELP)]
    #[allow(clippy::doc_markdown)] // prose is shown verbatim in --help; no backticks
    Login {
        /// Interface the OAuth redirect catcher listens on (default 127.0.0.1,
        /// right whenever the browser runs on this machine). Use 0.0.0.0 when
        /// cosmon-remote runs inside a container or VM and the browser is
        /// outside it: the browser still dials the registered
        /// http://127.0.0.1:<port>/callback, so pair this with a port-forward
        /// into the container (ssh -L, or a published port). The advertised
        /// redirect URI never changes; a non-loopback value is announced on
        /// stderr before the browser opens
        #[arg(long, value_name = "IP")]
        bind: Option<std::net::IpAddr>,
    },
    /// Forget the persisted cosmon credential for the active profile (the
    /// reverse of "login"). Idempotent — logging out when already signed out is
    /// a no-op. Does not touch the Claude/Anthropic session.
    #[command(display_order = 3)]
    #[allow(clippy::doc_markdown)] // prose is shown verbatim in --help; no backticks
    Logout,
    /// Print a current access token from the credential saved by `login`.
    ///
    /// This writes a bearer to standard output for a program that reads it
    /// directly. It deliberately ignores `--token` and `$COSMON_REMOTE_TOKEN`:
    /// the saved credential is the one protected by the single-writer refresh
    /// path. Pass `--confirm` to acknowledge that stdout may be captured.
    #[command(display_order = 3)]
    Token {
        /// Acknowledge that the bearer will be written to standard output.
        #[arg(long)]
        confirm: bool,
    },
    #[command(display_order = 4, about = format!("Server-Sent Events stream of molecule lifecycle events ({}){}", canon::GET_V1_EVENTS.label(), canon::GET_V1_EVENTS.effect_suffix()))]
    Events {
        #[command(subcommand)]
        sub: EventsCmd,
    },
    /// Profile and deployment config.
    #[command(display_order = 5)]
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
    /// Operator-side harvest authority, signed root rotation and grants.
    #[command(display_order = 6)]
    Harvest {
        #[command(subcommand)]
        sub: harvest::HarvestCmd,
    },
    /// Onboarding checks, named and falsifiable: réseau, oidc-url,
    /// badge tenant, lunettes du worker. Vert/rouge par check, la
    /// commande de réparation sur chaque ligne rouge. Run by
    /// install.sh and whenever something breaks.
    #[command(display_order = 20)]
    Doctor,
    /// Adapter liveness probe (diagnostic).
    #[command(display_order = 21)]
    Healthz,
    #[command(display_order = 22, about = format!("{} — read the current rate-limit snapshot. Table by default, JSON with `--json`. (diagnostic){}", canon::GET_V1_QUOTA.label(), canon::GET_V1_QUOTA.effect_suffix()))]
    Quota,
    #[command(display_order = 23, about = format!("Worker observability ({}). (diagnostic){}", canon::GET_V1_WORKERS.label(), canon::GET_V1_WORKERS.effect_suffix()))]
    Workers {
        #[command(subcommand)]
        sub: WorkersCmd,
    },
    #[command(display_order = 24, about = format!("{} — discovery endpoint for multi-noyau operators. (diagnostic){}", canon::GET_V1_NOYAUX.label(), canon::GET_V1_NOYAUX.effect_suffix()))]
    Noyaux {
        #[command(subcommand)]
        sub: NoyauxCmd,
    },
    /// Introspection — render the man page from the live clap tree and
    /// emit it on stdout. Hidden plumbing transposed from the proven
    /// `cs __man-page` pattern: the committed
    /// `man/cosmon-remote.1` is regenerated from here and
    /// golden-checked by `tests/help_goldens.rs`, so the man page is
    /// ALWAYS a projection of the clap tree, never written beside it.
    #[command(name = "__man-page", hide = true)]
    ManPage,
    // Deliberately LAST: converse is off the golden path
    // (delib-20260610-9a0c T3) — a top-level verb, never an `avatar`
    // subcommand (« avatar est un mot de doctrine, jamais un nom
    // d'API », tenant guide §12.2).
    #[command(display_order = 99, about = format!("{} — {}", canon::POST_V1_AVATAR_CONVERSE.label(), canon::POST_V1_AVATAR_CONVERSE.blurb))]
    Converse {
        /// Target avatar identifier within the caller's noyau. The
        /// server accepts the message only when an explicit operator
        /// binding exists for this avatar (refused `no_binding`
        /// otherwise).
        avatar_id: String,
        /// Message payload, sent as a JSON string. Pass
        /// `--message-json` to send structured JSON instead.
        message: String,
        /// Parse MESSAGE as JSON and send the structured value.
        #[arg(long)]
        message_json: bool,
        /// Message kind. `request` expects a response and is
        /// hop-bounded server-side (L3 anti-cycle); `announce` is
        /// fire-and-forget and exempt.
        #[arg(long, value_enum, default_value_t = ConverseKindArg::Request)]
        kind: ConverseKindArg,
        /// Relay depth in a `request` chain. Originating messages send
        /// 0; relays increment. The server refuses the chain with
        /// `max_hops_exceeded` beyond the binding's bound.
        #[arg(long, default_value_t = 0)]
        hop: u32,
    },
}

/// Wire values of the canal (b) message kind (`kind` body field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ConverseKindArg {
    /// Synchronous conversation — expects a response, hop-bounded.
    Request,
    /// Fire-and-forget notification — no response, no hop bound.
    Announce,
}

impl ConverseKindArg {
    fn as_wire(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Announce => "announce",
        }
    }
}

#[derive(Debug, Subcommand)]
enum NoyauxCmd {
    /// List the noyaux visible to the JWT's `sub`. Table by default,
    /// JSON with `--json`.
    List,
}

#[derive(Debug, Subcommand)]
enum ConfigCmd {
    /// Initialise a profile with a host URL if absent. An existing profile,
    /// including its login and operator settings, is preserved.
    Init {
        /// Profile name (e.g. `tenant-demo-aws`, `local`).
        name: String,
        /// Base URL — preserve scheme as-is (`http://…` for loopback,
        /// `https://…` for Tailscale-served deployments).
        host: String,
        /// Print only `created` or `preserved` for an installer that applies
        /// deployment defaults solely to a newly created profile.
        #[arg(long, conflicts_with = "json")]
        report_created: bool,
    },
    /// Set a single config key.
    Set {
        /// One of `host`, `sub`, `aud`, `oidc-url`, `noyau`, `timeout`,
        /// `artifacts-dir`.
        key: String,
        value: String,
    },
    /// Show the resolved profile (the values used for API calls).
    Show,
    /// Switch the default profile.
    Use { name: String },
    /// List every known profile name.
    List,
}

#[derive(Debug, Subcommand)]
enum AuthCmd {
    /// Run the PKCE manual-paste flow: `start → email → confirm`.
    #[command(after_long_help = root_help::AUTH_LOGIN_AFTER_LONG_HELP)]
    Login {
        #[arg(long)]
        email: String,
        /// Pre-supply the authorization code instead of prompting
        /// (smoke-test / non-interactive harness).
        #[arg(long = "code")]
        code: Option<String>,
    },
    /// Inspect a session by id.
    Status { session_id: String },
    /// Delete a session (cleanup).
    Logout { session_id: String },
    #[command(about = format!("{} — whoami: decode the bearer JWT and echo back what the server sees (`sub`, `aud`, `scopes`, `noyau`, `expires_at`, `issuer`){}", canon::GET_V1_AUTH_ME.label(), canon::GET_V1_AUTH_ME.effect_suffix()))]
    Me,
}

#[derive(Debug, Subcommand)]
enum MoleculeCmd {
    #[command(
        about = format!("{} — create a molecule{}", canon::POST_V1_MOLECULES.label(), canon::POST_V1_MOLECULES.effect_suffix()),
        after_long_help = root_help::NUCLEATE_AFTER_LONG_HELP
    )]
    Nucleate {
        formula: String,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Free-form variables `--var k=v`, repeat as needed.
        #[arg(long = "var", value_name = "KEY=VALUE")]
        vars: Vec<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    #[command(about = format!("{} — ensemble list with optional filters{}", canon::GET_V1_MOLECULES.label(), canon::GET_V1_MOLECULES.effect_suffix()))]
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        fleet: Option<String>,
    },
    #[command(about = format!("{}{}", canon::GET_V1_MOLECULES_ID.label(), canon::GET_V1_MOLECULES_ID.effect_suffix()))]
    Get { id: String },
    #[command(about = format!("{} — fetch the canonical deliverable (synthesis.md / result.md / the lone artifact). Prints the body to stdout (text) or a metadata line (binary); `--json` for the full envelope{}", canon::GET_V1_MOLECULES_ID_RESULT.label(), canon::GET_V1_MOLECULES_ID_RESULT.effect_suffix()))]
    Result { id: String },
    #[command(about = format!("{} — status, phase, `updated_at` and whether it is terminal, and nothing else: the cheap read a poller repeats. `wait` is this in a loop. Sends a conditional request when it can, so an unmoved molecule costs a 304 and no body{}", canon::GET_V1_MOLECULES_ID_STATUS.label(), canon::GET_V1_MOLECULES_ID_STATUS.effect_suffix()))]
    Status { id: String },
    #[command(about = format!("{} — read the worker's message thread: who said what, in order, with a `waiting` verdict when it looks stuck on an unanswered prompt. Survives the worker, unlike the live `/logs` tail. Read-only — nothing is written into the session{}", canon::GET_V1_MOLECULES_ID_SESSION.label(), canon::GET_V1_MOLECULES_ID_SESSION.effect_suffix()))]
    Session {
        id: String,
        /// Show only the last N entries.
        #[arg(long)]
        tail: Option<usize>,
    },
    #[command(about = format!("{}{}", canon::POST_V1_MOLECULES_ID_TACKLE.label(), canon::POST_V1_MOLECULES_ID_TACKLE.effect_suffix()))]
    Tackle { id: String },
    #[command(about = format!("{} — request the resident drain of the DAG rooted at this molecule. The server decides what to tackle, under the binding's bounds (read them via `quota`); 202 on spawn, lifecycle on the events stream", canon::POST_V1_MOLECULES_ID_RUN.label()))]
    Run { id: String },
    #[command(about = format!("{} — the harvest door (ADR-176 as amended by issue #51): close this molecule and integrate it where that second authority arises. Carries the full parameter set of `cs done` — `--strategy`, `--force`, the hook waivers — because the requester merging into their own trunk is the operator. `--reason` is mandatory and is never fabricated. Refused unless an operator-sealed grant covers it; 200 with the outcome, never 202", canon::POST_V1_MOLECULES_ID_DONE.label()))]
    Done {
        id: String,
        /// Why this molecule is being closed. Traced trunk-side; the door
        /// refuses rather than inventing one.
        #[arg(long)]
        reason: String,
        /// Merge strategy: `merge` (default) or `ff-only`.
        #[arg(long)]
        strategy: Option<String>,
        /// Proceed even if the molecule is not in a terminal state.
        #[arg(long)]
        force: bool,
        /// Silent no-op when the molecule is not `Completed` or already merged.
        #[arg(long)]
        if_completed: bool,
        /// Skip merging the worker's branch into the base branch.
        #[arg(long)]
        no_merge: bool,
        /// Skip removing the git worktree.
        #[arg(long)]
        no_worktree_remove: bool,
        /// Skip deleting the worker's branch after the merge.
        #[arg(long)]
        no_branch_delete: bool,
        /// Skip killing the worker's session.
        #[arg(long)]
        no_kill: bool,
        /// Disable auto-propel escalation on merge conflict.
        #[arg(long)]
        no_auto_propel: bool,
        /// Custom message sent to the worker during auto-propel escalation.
        #[arg(long)]
        propel_message: Option<String>,
        /// Maximum number of auto-propel escalation retries.
        #[arg(long)]
        max_retries: Option<u32>,
        /// Skip the blocking `[hooks] pre_done` gate for this invocation.
        #[arg(long)]
        skip_pre_done_hook: bool,
        /// Run the `[hooks] post_merge` deploy hook off the reference trunk.
        #[arg(long)]
        deploy_off_trunk: bool,
    },
    #[command(about = format!("{}; with --key: {} (no fallback){}", canon::POST_V1_MOLECULES_ID_COLLAPSE.label(), canon::PUT_V1_MOLECULES_ID_COLLAPSE_RECEIPTS_KEY.label(), canon::POST_V1_MOLECULES_ID_COLLAPSE.effect_suffix()))]
    Collapse {
        /// Molecule to collapse.
        id: String,
        /// Exact approved reason.
        #[arg(long)]
        reason: String,
        /// Structured collapse cause.
        #[arg(long)]
        cause: Option<String>,
        /// Caller-generated idempotency key; uses PUT and never falls back to POST.
        #[arg(long, requires_all = ["expect_status", "expect_revision"])]
        key: Option<String>,
        /// Nonterminal status confirmed by the operator.
        #[arg(long, requires = "key", value_parser = ["pending", "queued", "running", "frozen", "starved"])]
        expect_status: Option<String>,
        /// Revision returned by molecule get.
        #[arg(long, requires = "key")]
        expect_revision: Option<String>,
        /// Opaque approval digest (keyed mode only).
        #[arg(long, requires = "key")]
        approval_digest: Option<String>,
        /// RFC3339 approval deadline (keyed mode only).
        #[arg(long, requires = "key")]
        not_after: Option<String>,
        /// Rate-limit account (keyed mode only).
        #[arg(long, requires = "key")]
        account: Option<String>,
        /// Rate-limit currency (keyed mode only).
        #[arg(long, requires = "key")]
        kind: Option<String>,
        /// Operator-facing classification (keyed mode only).
        #[arg(long, requires = "key")]
        reason_kind: Option<String>,
    },
    #[command(about = format!("{} — look up a durable collapse receipt", canon::GET_V1_MOLECULES_ID_COLLAPSE_RECEIPTS_KEY.label()))]
    CollapseReceipt {
        /// Molecule the key was sent for.
        id: String,
        /// Caller-generated collapse key.
        key: String,
    },
    #[command(about = format!("{}{}", canon::POST_V1_MOLECULES_ID_FREEZE.label(), canon::POST_V1_MOLECULES_ID_FREEZE.effect_suffix()))]
    Freeze {
        id: String,
        #[arg(long)]
        reason: String,
    },
    // Help-text correction, consciously re-blessed (CHANGELOG 0.2.0):
    // the pre-fusion about advertised `POST …/thaw`, a route the
    // adapter removed in v1.0.0-rc (410 Gone). Thaw rides the fused
    // freeze route with `state: "active"`.
    #[command(about = format!("{} with `state: \"active\"` — resume a frozen molecule (the legacy `/thaw` route is 410 Gone){}", canon::POST_V1_MOLECULES_ID_FREEZE.label(), canon::POST_V1_MOLECULES_ID_FREEZE.effect_suffix()))]
    Thaw {
        id: String,
        #[arg(long)]
        reason: String,
    },
    #[command(about = format!("{}{}", canon::POST_V1_MOLECULES_ID_STUCK.label(), canon::POST_V1_MOLECULES_ID_STUCK.effect_suffix()))]
    Stuck {
        id: String,
        #[arg(long)]
        reason: String,
    },
    #[command(about = format!("{} — advance the molecule past its current formula step. The formula is the one the tenant's project holds for it. A step that declares a shell verification command is refused (501), never passed silently{}", canon::POST_V1_MOLECULES_ID_EVOLVE.label(), canon::POST_V1_MOLECULES_ID_EVOLVE.effect_suffix()))]
    Evolve {
        id: String,
        /// Evidence documenting why the current step is complete.
        #[arg(long)]
        evidence: String,
    },
    #[command(about = format!("{} — revive a wrecked (frozen) molecule with a fresh worker. Spawns, so it needs the spawn scope and counts against the same live-worker ceiling as `tackle`{}", canon::POST_V1_MOLECULES_ID_RESURRECT.label(), canon::POST_V1_MOLECULES_ID_RESURRECT.effect_suffix()))]
    Resurrect {
        id: String,
        /// Compose and print the bootstrap prompt without spawning.
        #[arg(long)]
        dry_run: bool,
    },
    #[command(about = format!("{} — blocking, lineage and citation links of a molecule. Cross-galaxy links are listed, not resolved{}", canon::GET_V1_MOLECULES_ID_DEPS.label(), canon::GET_V1_MOLECULES_ID_DEPS.effect_suffix()))]
    Deps {
        id: String,
        /// Walk the full transitive closure instead of only direct edges.
        #[arg(long)]
        transitive: bool,
    },
    #[command(about = format!("{} — the current step context of a live molecule (what `cs prime` prints). Read-only; a terminal molecule answers `terminal: true` and nothing to prime{}", canon::GET_V1_MOLECULES_ID_PRIME.label(), canon::GET_V1_MOLECULES_ID_PRIME.effect_suffix()))]
    Prime { id: String },
    #[command(about = format!("{} — decay the molecule (idea, issue or deliberation) into one product molecule and complete it. The product copies the source's variables, so there is exactly one{}", canon::POST_V1_MOLECULES_ID_DECAY.label(), canon::POST_V1_MOLECULES_ID_DECAY.effect_suffix()))]
    Decay {
        id: String,
        /// Formula the product molecule is nucleated from.
        #[arg(long)]
        formula: String,
        /// Why the molecule decays.
        #[arg(long)]
        reason: String,
        /// Kind of the product molecule (server default: task).
        #[arg(long)]
        product_kind: Option<String>,
        /// A molecule the product blocks. Repeatable.
        #[arg(long)]
        blocks: Vec<String>,
    },
    #[command(about = format!("{} — merge two or more molecules into one synthesis molecule and complete the sources. Every source is checked first: one the tenant cannot reach refuses the whole merge, as `not_found`, and nothing is written{}", canon::POST_V1_MOLECULES_MERGE.label(), canon::POST_V1_MOLECULES_MERGE.effect_suffix()))]
    Merge {
        /// The molecules to merge (at least two).
        #[arg(required = true, num_args = 1..)]
        sources: Vec<String>,
        /// Formula the synthesis molecule is nucleated from.
        #[arg(long)]
        formula: String,
        /// Why the molecules merge.
        #[arg(long)]
        reason: String,
        /// Kind of the synthesis molecule (server default: decision).
        #[arg(long)]
        product_kind: Option<String>,
    },
    #[command(about = format!("{} — change the molecule's kind along an edge of the kind graph (idea → task, task → issue, …); it keeps its identity{}", canon::POST_V1_MOLECULES_ID_TRANSFORM.label(), canon::POST_V1_MOLECULES_ID_TRANSFORM.effect_suffix()))]
    Transform {
        id: String,
        /// Target kind.
        #[arg(long)]
        to: String,
        /// Why the kind changes.
        #[arg(long)]
        reason: String,
    },
    #[command(about = format!("{}{}", canon::POST_V1_MOLECULES_ID_TAGS.label(), canon::POST_V1_MOLECULES_ID_TAGS.effect_suffix()))]
    Tag {
        id: String,
        #[arg(long = "add")]
        add: Vec<String>,
        #[arg(long = "remove")]
        remove: Vec<String>,
    },
}

/// D-AVATAR instance lifecycle sub-verbs (§8p tenant verbs, drained
/// from cs-thin by the A2 fusion). Output is the full response
/// envelope as JSON — these verbs are wire-mirrors, not renderers.
#[derive(Debug, Subcommand)]
enum AvatarCmd {
    #[command(about = format!("{} — mould or avatar state{}", canon::GET_V1_AVATAR_INSTANCE_ID_STATUS.label(), canon::GET_V1_AVATAR_INSTANCE_ID_STATUS.effect_suffix()))]
    Status { instance_id: String },
    #[command(about = format!("{} — bind moule→avatar{}", canon::POST_V1_AVATAR_INSTANCE_ID_INCARNATE.label(), canon::POST_V1_AVATAR_INSTANCE_ID_INCARNATE.effect_suffix()))]
    Incarnate {
        instance_id: String,
        /// Pilote DID (e.g. `did:key:z6Mk...`).
        #[arg(long)]
        pilote: String,
        /// Tenant identifier.
        #[arg(long)]
        tenant: String,
        /// ISO 3166-1 alpha-2 jurisdiction (e.g. `FR`).
        #[arg(long)]
        juridiction: String,
    },
    #[command(about = format!("{} — bind a canal{}", canon::POST_V1_AVATAR_INSTANCE_ID_GRANT.label(), canon::POST_V1_AVATAR_INSTANCE_ID_GRANT.effect_suffix()))]
    Grant {
        instance_id: String,
        /// Canal to grant (`b`, `c`, or `d`).
        #[arg(long)]
        canal: String,
        /// Target identity to bind the canal to.
        #[arg(long)]
        target: String,
    },
    #[command(about = format!("{} — cicatrice + events{}", canon::GET_V1_AVATAR_INSTANCE_ID_AUDIT.label(), canon::GET_V1_AVATAR_INSTANCE_ID_AUDIT.effect_suffix()))]
    Audit { instance_id: String },
    #[command(about = format!("{} — pre-incarnation info{}", canon::GET_V1_AVATAR_INSTANCE_ID_MOULD_INFO.label(), canon::GET_V1_AVATAR_INSTANCE_ID_MOULD_INFO.effect_suffix()))]
    MouldInfo { instance_id: String },
}

#[derive(Debug, Subcommand)]
enum WorkersCmd {
    /// `GET /v1/workers` — list active workers in the caller's noyau.
    /// Table by default, JSON with `--json`.
    List,
}

#[derive(Debug, Subcommand)]
enum EventsCmd {
    #[command(about = format!("{} — connect to the SSE stream and print each event to stdout. The stream runs until killed (Ctrl-C){}", canon::GET_V1_EVENTS.label(), canon::GET_V1_EVENTS.effect_suffix()))]
    Stream {
        /// Filter to a single molecule id (server-side query filter).
        /// When omitted, every event for the tenant noyau is streamed.
        #[arg(long = "molecule-id")]
        molecule_id: Option<String>,
        /// Resume from a known last-seen event id (HTTP
        /// `Last-Event-ID` header).
        #[arg(long = "last-event-id")]
        last_event_id: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum ArtifactCmd {
    // {mol_id}→{id}: the canon names the placeholders; consciously
    // re-blessed help text (CHANGELOG 0.2.0). Args are unchanged.
    #[command(about = format!("{}{}", canon::GET_V1_MOLECULES_ID_ARTIFACTS.label(), canon::GET_V1_MOLECULES_ID_ARTIFACTS.effect_suffix()))]
    List { mol_id: String },
    #[command(about = format!("{}{}", canon::GET_V1_MOLECULES_ID_ARTIFACTS_TOKEN.label(), canon::GET_V1_MOLECULES_ID_ARTIFACTS_TOKEN.effect_suffix()))]
    Get {
        mol_id: String,
        /// Artifact token (the `{token}` path segment). The clap id must
        /// differ from the global `--token` (JWT override): with a shared
        /// id, clap propagates the positional value into the global slot
        /// and the artifact token gets sent as the bearer.
        /// `value_name` keeps the help surface.
        #[arg(value_name = "TOKEN")]
        artifact_token: String,
        /// Destination path. Default: `<artifacts_dir>/<mol_id>/<token>`.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    #[command(about = format!("{}{}", canon::PUT_V1_MOLECULES_ID_ARTIFACTS_TOKEN.label(), canon::PUT_V1_MOLECULES_ID_ARTIFACTS_TOKEN.effect_suffix()))]
    Push {
        mol_id: String,
        name: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long = "content-type")]
        content_type: Option<String>,
        /// Previous `ETag` for overwrite — omit on first push.
        #[arg(long = "if-match")]
        if_match: Option<String>,
    },
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let json_requested = std::env::args_os().any(|arg| arg == "--json");
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("COSMON_REMOTE_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    if let Err(err) = run().await {
        let exit_code = exit_code_for(&err);
        // `NoDeliverable` (C4) already rendered its actionable next
        // gesture at the call site — it is not a transport failure.
        // Carry only the exit code; do not re-print a terse "error:".
        if json_requested {
            if let Error::Api { body, .. } = &err {
                println!("{body}");
            } else if !matches!(err, Error::NoDeliverable { .. }) {
                eprintln!("error: {err}");
            }
        } else if !matches!(err, Error::NoDeliverable { .. }) {
            eprintln!("error: {err}");
            // Actionable hint (smithy C1): when the wire label is one
            // the binary understands, say the probable cause and THE
            // repair command under the raw error — never instead of it.
            if let Error::Api { status, body, .. } = &err {
                if let Some((reason, gesture)) = hints::for_harvest_authorization(body) {
                    let request_id = body.get("request_id").and_then(|v| v.as_str());
                    eprintln!("  ↳ {reason}: {gesture}");
                    if let Some(id) = request_id {
                        eprintln!("  ↳ request_id: {id}");
                    }
                } else if let Some(hint) =
                    hints::label_of(body).and_then(|l| hints::for_api_error(*status, l))
                {
                    for line in hint.lines() {
                        eprintln!("  ↳ {}", line.trim_start());
                    }
                }
            }
        }
        std::process::exit(exit_code);
    }
}

/// Exit code when `wait` gives up on the clock.
///
/// 124, the same code `timeout(1)` uses on GNU coreutils and BSD, and the
/// same one `cs wait` returns — a shell composing the two must not have to
/// learn which one it is talking to.
pub const EXIT_WAIT_TIMEOUT: i32 = 124;

/// Exit code when the molecule ended terminally but NOT in a status the
/// caller asked for — a collapse under `--for completed`.
///
/// Distinct from the timeout by decision: the two failures call for
/// opposite reactions. A timeout means *keep waiting, or look at why it is
/// slow*; this means *stop, it will never move again*. A script that reads
/// one code for both retries a dead molecule forever. 125 is the next free
/// code above the timeout and is used by nothing else in this binary.
pub const EXIT_WAIT_OTHER_TERMINAL: i32 = 125;

fn exit_code_for(err: &Error) -> i32 {
    match err {
        Error::Config(_) => 2,
        // The OIDC login / silent-refresh flow shares the auth exit code: a
        // `RefreshExpired` or a state mismatch is an auth failure the operator
        // resolves with `login`, exactly like the Claude flow's `Error::Auth`.
        Error::Auth(_) | Error::Oidc(_) => 3,
        Error::Api { status, .. } if *status == 401 || *status == 403 => 4,
        Error::Api { status, .. } if *status == 404 => 5,
        // "Nothing to hand you" — the slot the bare 404 used to occupy;
        // keep the exit code so scripts behave unchanged.
        Error::NoDeliverable { .. } => 5,
        _ => 1,
    }
}

/// What the human-facing (`non-json`) `result` rendering decided to emit
/// — factored out of the [`MoleculeCmd::Result`] arm so it can be tested
/// without a server. Pure: it reads the envelope and the
/// clock, decides; the arm does the I/O.
#[derive(Debug, PartialEq, Eq)]
enum ResultRender {
    /// A utf8 deliverable body — print verbatim to stdout, exit 0.
    ///
    /// `caveat` is a stderr line printed *alongside* the body when the
    /// deliverable is readable but its work never reached the trunk. It
    /// does not change the exit code: the bytes are real and the tenant
    /// asked for them. It exists because a body printed alone is exactly
    /// how a failed integration stayed silent — `ready` was true, and
    /// unhelpful.
    Body {
        body: String,
        caveat: Option<String>,
    },
    /// A binary deliverable — a one-line metadata note, exit 0.
    BinaryNote {
        note: String,
        caveat: Option<String>,
    },
    /// No deliverable: the derived `status` plus the actionable next
    /// gesture (`None` only for a status this binary doesn't recognise),
    /// and a non-zero exit. The cut that kills the bare 404.
    NotReady {
        status: String,
        hint: Option<String>,
    },
}

/// Seconds elapsed since the molecule's last relevant timestamp, for the
/// "Xs ago" / "for Xs" in the hint. `stalled` measures from the last
/// sign of life (`heartbeat_at`, falling back to `tackled_at`); the
/// in-flight states measure from `tackled_at`. A missing or unparseable
/// timestamp — or a negative delta from clock skew — yields `None`, and
/// the hint simply omits the age rather than printing a bogus number.
fn result_age_secs(
    status: &str,
    liveness: Option<&Liveness>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<u64> {
    let lv = liveness?;
    let reference = match status {
        "stalled" => lv.heartbeat_at.as_deref().or(lv.tackled_at.as_deref()),
        _ => lv.tackled_at.as_deref(),
    }?;
    let ts = chrono::DateTime::parse_from_rfc3339(reference)
        .ok()?
        .with_timezone(&chrono::Utc);
    u64::try_from((now - ts).num_seconds()).ok()
}

/// The stderr caveat for a deliverable that is readable but off-trunk.
///
/// `None` for every other case — including a pre-C6 server that sends no
/// `integration` block, and a molecule that simply has not been harvested
/// yet (no reason recorded). Silence beats a wrong claim about the trunk,
/// the same discipline the API-error hints follow.
fn integration_caveat(env: &ResultEnvelope) -> Option<String> {
    if env.result_status.as_deref() != Some("not-integrated") {
        return None;
    }
    let integration = env.integration.as_ref()?;
    let reason = integration.reason.as_deref()?;
    let base = integration
        .base_branch
        .as_deref()
        .map_or_else(String::new, |b| format!(" onto `{b}`"));
    let detail = integration
        .detail
        .as_deref()
        .map_or_else(String::new, |d| format!(" — {d}"));
    Some(format!(
        "⚠ this deliverable is NOT integrated{base} (reason: {reason}){detail}"
    ))
}

/// Render a session thread as a table for a human.
///
/// The header comes first and always: `source` and `live` are what tell a
/// reader whether they are looking at the whole conversation, a snapshot of a
/// screen, or nothing at all — and an empty thread is ambiguous without them.
/// A `waiting` verdict is printed only when it fires, so the common case (a
/// worker that is simply working) stays quiet.
fn render_session(env: &cosmon_remote::client::SessionEnvelope) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "molecule: {}  status: {}  source: {}  live: {}",
        env.molecule_id, env.status, env.source, env.live
    );
    let _ = writeln!(
        out,
        "entries:  {} of {} (from #{})",
        env.returned,
        env.total,
        env.offset.saturating_add(1)
    );
    if let Some(w) = &env.waiting {
        if w.waiting {
            let _ = writeln!(
                out,
                "WAITING:  class={} evidence_source={} awaiting_operator={}{}",
                w.class,
                w.evidence_source.as_deref().unwrap_or("none"),
                w.awaiting_operator,
                w.evidence
                    .as_deref()
                    .map(|e| format!("  — {e}"))
                    .unwrap_or_default()
            );
        }
    }
    if env.truncated {
        let _ = writeln!(
            out,
            "(the transcript exceeded the read ceiling: the oldest entries \
are not shown, and ordinals count the retrieved window)"
        );
    }
    if env.entries.is_empty() && env.source == "none" {
        let _ = writeln!(
            out,
            "(no thread was retrievable: no agent transcript for this worker \
and no live pane)"
        );
    }
    for e in &env.entries {
        let at = e.at.as_deref().unwrap_or("—");
        let _ = writeln!(
            out,
            "{:>6}  {:<19}  {:<8}  {}",
            e.ordinal, at, e.origin, e.text
        );
    }
    out
}

/// Decide what `result` should print for a human. When a deliverable is
/// present, hand it over; otherwise consume `result_status` (falling back
/// to the raw lifecycle `status` for a pre-C1 server) and pose the next
/// gesture. NEVER a bare 404, never silence.
fn render_result(
    env: &ResultEnvelope,
    name: &str,
    id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> ResultRender {
    if let Some(result) = &env.result {
        let caveat = integration_caveat(env);
        return if result.encoding == "utf8" {
            ResultRender::Body {
                body: result.content.clone(),
                caveat,
            }
        } else {
            ResultRender::BinaryNote {
                note: format!(
                    "binary result: source={} content_type={} size={} (use --json for base64 body)",
                    result.source, result.content_type, result.size_bytes
                ),
                caveat,
            }
        };
    }
    let status = env.result_status.as_deref().unwrap_or(&env.status);
    let age = result_age_secs(status, env.liveness.as_ref(), now);
    let hint = hints::for_result_status(status, name, id, age);
    ResultRender::NotReady {
        status: status.to_owned(),
        hint,
    }
}

/// The basename the operator actually typed (`cosmon-remote`, or the
/// `cosmon` alias the installer poses). Help and usage render under
/// the invoked name: the long name is the
/// contract, the short one is the product face; both are the same
/// binary.
fn invoked_name() -> String {
    std::env::args_os()
        .next()
        .as_deref()
        .map(std::path::Path::new)
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map_or_else(|| "cosmon-remote".to_owned(), str::to_owned)
}

/// The fully-assembled canonical clap tree (name `cosmon-remote`, no
/// invoked-name override). Single spine for parsing, `--help`, and the
/// committed man page — the "one source, two readers" pattern of
/// `cosmon-cli::build_cli`.
#[must_use]
fn build_cli() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

/// Implementation of the hidden `__man-page` subcommand: render the
/// man page from the live clap tree via [`clap_mangen`] and write it
/// to stdout. `tests/help_goldens.rs::man_page_matches_committed`
/// compares this output byte-for-byte to the committed
/// `man/cosmon-remote.1` — the man page can never drift from the tree.
/// Always rendered under the canonical name: the committed artifact
/// must not depend on whether the operator typed `cosmon` or
/// `cosmon-remote`.
fn print_man_page() -> Result<()> {
    use std::io::Write as _;

    // The build commit changes with every release, while this checked-in
    // reference documents the stable command surface.
    let man = clap_mangen::Man::new(build_cli().version(env!("CARGO_PKG_VERSION")));
    let mut buf: Vec<u8> = Vec::new();
    man.render(&mut buf)
        .map_err(|e| Error::Config(format!("render man page: {e}")))?;
    std::io::stdout()
        .lock()
        .write_all(&buf)
        .map_err(|e| Error::Config(format!("write man page: {e}")))?;
    Ok(())
}

async fn run() -> Result<()> {
    let name = invoked_name();
    // Render usage, help and the golden-path epilogue under the invoked
    // name (P4 — one name, sourced from `invoked_name()`). `build_cli`
    // and the man page keep the canonical `cosmon-remote`.
    let matches = build_cli()
        .name(name.clone())
        .bin_name(name.clone())
        .after_help(root_help::after_help(&name))
        .after_long_help(root_help::after_long_help(&name))
        .get_matches();
    let cli = match <Cli as clap::FromArgMatches>::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(err) => err.exit(),
    };

    // Introspection plumbing — no profile, no network, no state.
    if matches!(cli.cmd, Cmd::ManPage) {
        return print_man_page();
    }

    let store = ProfileStore::default_location()?;

    let profile_flag = cli.profile.clone();
    let result = dispatch(cli, &store).await.map_err(|error| match error {
        Error::MissingLogin {
            expected_location,
            missing_key_fields,
        } => {
            let name = store
                .resolve_name(profile_flag.as_deref())
                .unwrap_or_else(|_| "<unknown>".to_owned());
            missing_login_error(&name, expected_location.as_deref(), missing_key_fields)
        }
        other => other,
    });

    // Passive opt-out remontée (delib-20260610-9a0c C3): when the
    // failure predicts abandonment, queue `request_id + error code`
    // for the next successful request and say so in ONE line. The
    // engaged client cuts with `config set phone-home off`; the
    // abandoning client does nothing — and that inaction is exactly
    // the signal the patrouille-abandon needs.
    if let Err(err) = &result {
        let enabled_for = store
            .resolve(profile_flag.as_deref())
            .map(|(_, p)| (p.phone_home, p.host.trim_end_matches('/').to_owned()))
            .ok();
        if let (Some((enabled, host)), Some(dir)) = (enabled_for, phone_home::dir()) {
            if let Some(line) = phone_home::on_failure(
                &dir,
                &host,
                enabled,
                &invoked_name(),
                err,
                chrono::Utc::now(),
            ) {
                eprintln!("{line}");
            }
        }
    }
    result
}

#[allow(clippy::too_many_lines)] // exhaustive match on every Cmd variant
async fn dispatch(cli: Cli, store: &ProfileStore) -> Result<()> {
    match cli.cmd {
        Cmd::Config { sub } => run_config(store, sub, cli.json),
        Cmd::Harvest { sub } => {
            let (name, profile) = store.resolve(cli.profile.as_deref())?;
            let client = match &sub {
                harvest::HarvestCmd::Grant { sign: Some(_), .. } => {
                    Client::new_unchecked(&profile, None)?
                }
                _ => client_for(&profile, cli.token).await?,
            };
            harvest::run(sub, &name, &profile, &client, cli.json).await
        }
        Cmd::Do {
            topic,
            formula,
            kind,
            vars,
            tags,
            yes,
            follow_timeout,
            poll_interval,
            no_events,
            no_close,
            close_reason,
        } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            let mut variables = parse_vars(&vars)?;
            variables.insert("topic".into(), topic);
            let defaults = cosmon_remote::do_flow::DoOptions::default();
            let opts = cosmon_remote::do_flow::DoOptions {
                formula,
                kind,
                variables,
                tags,
                assume_yes: yes,
                poll_interval: std::time::Duration::from_secs(poll_interval.max(1)),
                poll_timeout: std::time::Duration::from_secs(follow_timeout),
                follow_events: !no_events,
                close: !no_close,
                close_reason: close_reason.unwrap_or(defaults.close_reason),
            };
            // `run_do_cmd` wants the store by value (it remembers the
            // credit-guard answer); the store is cheap to construct.
            run_do_cmd(
                &profile,
                ProfileStore::default_location()?,
                opts,
                cli.token,
                cli.json,
            )
            .await
        }
        Cmd::Run {
            topic,
            formula,
            kind,
            vars,
            tags,
            yes,
            follow_timeout,
            poll_interval,
            no_events,
        } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            let mut variables = parse_vars(&vars)?;
            variables.insert("topic".into(), topic);
            let opts = cosmon_remote::do_flow::DoOptions {
                formula,
                kind,
                variables,
                tags,
                assume_yes: yes,
                poll_interval: std::time::Duration::from_secs(poll_interval.max(1)),
                poll_timeout: std::time::Duration::from_secs(follow_timeout),
                follow_events: !no_events,
                // `run` asks for the resident drain, which closes the
                // molecules it tackles through its own teardown. A second
                // harvest from the client would race that one.
                close: false,
                close_reason: String::new(),
            };
            run_run_cmd(
                &profile,
                ProfileStore::default_location()?,
                opts,
                cli.token,
                cli.json,
            )
            .await
        }
        Cmd::Wait {
            id,
            r#for,
            timeout,
            poll_interval,
            quiet,
        } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_wait_cmd(
                &profile,
                &id,
                &r#for,
                timeout,
                poll_interval,
                quiet,
                cli.token,
                cli.json,
            )
            .await
        }
        Cmd::Doctor => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            let cred_store = cosmon_remote::CredentialStore::detect()?;
            let report = doctor::run(&profile, &cred_store).await;
            if cli.json {
                print_json(true, &serde_json::to_value(&report)?);
            } else {
                render_doctor(&report);
            }
            if !report.healthy() {
                // Red checks → non-zero exit so install.sh and harnesses
                // can read the verdict without parsing the rendering.
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Healthz => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            let client = Client::new_unchecked(&profile, None)?;
            let body = client.healthz().await?;
            print_json(cli.json, &body);
            Ok(())
        }
        Cmd::Auth { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_auth(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Login { bind } => {
            let (name, profile) = store.resolve(cli.profile.as_deref())?;
            run_login(store, &name, &profile, bind, cli.json).await
        }
        Cmd::Logout => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_logout(&profile, cli.json)
        }
        Cmd::Token { confirm } => {
            if !confirm {
                return Err(Error::Config(
                    "refusing to write a bearer to stdout without --confirm".into(),
                ));
            }
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            let (token, _) = ensure_persisted_token(&profile).await?;
            println!("{token}");
            Ok(())
        }
        Cmd::Molecule { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_molecule(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Avatar { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_avatar(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Work { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            work_cli::run(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Pilot { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            pilot_cli::run(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Artifact { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_artifact(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Events { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_events(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Quota => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_quota(&profile, cli.token, cli.json).await
        }
        Cmd::Noyaux { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_noyaux(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Workers { sub } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_workers(&profile, sub, cli.token, cli.json).await
        }
        Cmd::Converse {
            avatar_id,
            message,
            message_json,
            kind,
            hop,
        } => {
            let (_, profile) = store.resolve(cli.profile.as_deref())?;
            run_converse(
                &profile,
                &avatar_id,
                &message,
                message_json,
                kind,
                hop,
                cli.token,
                cli.json,
            )
            .await
        }
        // Handled before profile resolution above.
        Cmd::ManPage => unreachable!("__man-page short-circuits before the store"),
    }
}

/// Top-level `converse` dispatch (the conversational channel). Output
/// is the full response envelope as JSON — a wire-mirror, not a
/// renderer, like the instance-lifecycle verbs.
#[allow(clippy::too_many_arguments)]
async fn run_converse(
    profile: &Profile,
    avatar_id: &str,
    message: &str,
    message_json: bool,
    kind: ConverseKindArg,
    hop: u32,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let message_value = if message_json {
        serde_json::from_str(message)?
    } else {
        serde_json::Value::String(message.to_owned())
    };
    let client = client_for(profile, token).await?;
    let env = client
        .converse(avatar_id, &message_value, kind.as_wire(), hop)
        .await?;
    print_json(json, &env);
    Ok(())
}

/// `cosmon-remote noyaux list` — renders the typed
/// [`cosmon_remote::client::NoyauxResponse`] either as JSON (when
/// `--json` is set) or as a small human table.
async fn run_noyaux(
    profile: &Profile,
    sub: NoyauxCmd,
    token_override: Option<String>,
    json: bool,
) -> Result<()> {
    // `/v1/noyaux` is a discovery surface (no scope check).
    let client = client_for(profile, token_override).await?;
    match sub {
        NoyauxCmd::List => {
            let resp = client.noyaux().await?;
            if json {
                print_json(true, &serde_json::to_value(&resp)?);
                return Ok(());
            }
            render_noyaux_table(&resp);
        }
    }
    Ok(())
}

/// Render the noyaux list as a 3-column aligned table on stdout.
/// ASCII-only — same convention as [`render_quota_table`].
fn render_noyaux_table(resp: &cosmon_remote::client::NoyauxResponse) {
    if resp.noyaux.is_empty() {
        println!("no noyaux bound to this principal");
        return;
    }
    let id_width = resp
        .noyaux
        .iter()
        .map(|e| e.id.len())
        .max()
        .unwrap_or(0)
        .max(7);
    let count_width = resp
        .noyaux
        .iter()
        .map(|e| e.binding_count.to_string().len())
        .max()
        .unwrap_or(0)
        .max(8);
    println!(
        "{noyau:<id$}  {bindings:>count$}  galaxies_root",
        noyau = "noyau",
        bindings = "bindings",
        id = id_width,
        count = count_width,
    );
    for entry in &resp.noyaux {
        println!(
            "{:<id$}  {:>count$}  {}",
            entry.id,
            entry.binding_count,
            entry.galaxies_root,
            id = id_width,
            count = count_width,
        );
    }
}

/// `cosmon-remote quota` — renders the typed
/// [`cosmon_remote::client::QuotaResponse`] either as JSON (when
/// `--json` is set) or as a small human table.
async fn run_quota(profile: &Profile, token_override: Option<String>, json: bool) -> Result<()> {
    let client = client_for(profile, token_override).await?;
    let snap = client.quota().await?;
    if json {
        print_json(true, &serde_json::to_value(&snap)?);
        return Ok(());
    }
    render_quota_table(&snap);
    Ok(())
}

/// `cosmon-remote workers list` — renders the typed
/// [`cosmon_remote::client::WorkersResponse`] either as JSON (with
/// `--json`) or as a one-row-per-worker table.
async fn run_workers(
    profile: &Profile,
    sub: WorkersCmd,
    token_override: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token_override).await?;
    match sub {
        WorkersCmd::List => {
            let resp = client.workers().await?;
            if json {
                print_json(true, &serde_json::to_value(&resp)?);
                return Ok(());
            }
            render_workers_table(&resp);
            Ok(())
        }
    }
}

/// Render the workers list as an ASCII table. Kept deliberately
/// minimal — one line of header, one line per worker.
fn render_workers_table(resp: &cosmon_remote::client::WorkersResponse) {
    println!(
        "workers (count: {}, request_id: {})",
        resp.count, resp.request_id
    );
    if resp.workers.is_empty() {
        println!("  (no active workers in this noyau)");
        return;
    }
    println!(
        "  {:<24} {:<20} {:<20} {:<8} tmux_session",
        "molecule_id", "session_name", "started_at", "pid",
    );
    for w in &resp.workers {
        let pid = w.pid.map_or_else(|| "-".to_owned(), |p| p.to_string());
        println!(
            "  {:<24} {:<20} {:<20} {:<8} {}",
            w.molecule_id, w.session_name, w.started_at, pid, w.tmux_session,
        );
    }
}

/// Render the rate-limit snapshot as a 4-row aligned table on stdout.
/// Kept deliberately ASCII-only so `> table.txt | column -t` works
/// across the operator's shells.
fn render_quota_table(snap: &cosmon_remote::client::QuotaResponse) {
    println!("rate-limit snapshot (request_id: {})", snap.request_id);
    println!("  burst capacity     : {:>6}", snap.limits.burst_capacity);
    println!(
        "  leak per minute    : {:>6.1}",
        snap.limits.leak_per_minute
    );
    println!("  leak per hour      : {:>6.1}", snap.limits.leak_per_hour);
    println!("  current level      : {:>6.2}", snap.current.bucket_level);
    println!("  remaining (floor)  : {:>6}", snap.remaining);
    println!("  reset at           : {}", snap.reset_at);
}

/// Render the doctor report: one line per named check, green ✓ / red ✗
/// / grey ∅ (skipped) / yellow ? (unknown), the repair command indented
/// under every line that carries one.
fn render_doctor(report: &doctor::DoctorReport) {
    for check in &report.checks {
        let (mark, color) = match check.outcome {
            doctor::Outcome::Pass => ("✓", "\x1b[1;32m"),
            doctor::Outcome::Fail => ("✗", "\x1b[1;31m"),
            doctor::Outcome::Skipped => ("∅", "\x1b[2m"),
            doctor::Outcome::Unknown => ("?", "\x1b[1;33m"),
        };
        println!("{color}{mark}\x1b[0m {:<20} {}", check.name, check.detail);
        if let Some(fix) = &check.fix {
            println!("  {:<20} fix: {fix}", "");
        }
    }
    if report.healthy() {
        println!("\nall green — ready to work.");
    }
}

fn run_config(store: &ProfileStore, sub: ConfigCmd, json: bool) -> Result<()> {
    // The remediation lines below are copy-paste commands; they must
    // name the binary the operator actually invoked (P4 — sourced from
    // `invoked_name()`, never hand-pinned).
    let bin = invoked_name();
    match sub {
        ConfigCmd::Init {
            name,
            host,
            report_created,
        } => {
            let path = store.profile_path(&name);
            let existing = match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    // A reinstall must not erase the issuer/client ID that
                    // address the saved login, or any operator-edited knob.
                    store.read_profile(&name)?;
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if !existing {
                store.write_profile(&name, &Profile::from_host(host))?;
            }
            // First profile created → also become the default.
            let mut top = store.read_top()?;
            if top.default_profile.is_none() {
                top.default_profile = Some(name.clone());
                store.write_top(&top)?;
            }
            if report_created {
                println!("{}", if existing { "preserved" } else { "created" });
            } else if json {
                print_json(true, &serde_json::json!({"profile": name}));
            } else if existing {
                println!(
                    "profile {name:?} already exists at {} — preserved",
                    path.display()
                );
            } else {
                println!(
                    "profile {name:?} initialised → {}",
                    store.profile_path(&name).display()
                );
                println!("Next: {bin} config set sub <X>");
                println!("      {bin} config set aud <Y>");
                println!("      {bin} config set oidc-url <Z>");
            }
        }
        ConfigCmd::Set { key, value } => {
            let name = store.resolve_name(None)?;
            let mut profile = store.read_profile(&name)?;
            profile.set(&key, value)?;
            store.write_profile(&name, &profile)?;
            if json {
                print_json(true, &serde_json::to_value(&profile)?);
            } else {
                println!("profile {name:?} updated ({key})");
            }
        }
        ConfigCmd::Show => {
            let (name, profile) = store.resolve(None)?;
            if json {
                print_json(
                    true,
                    &serde_json::json!({"profile": name, "config": profile}),
                );
            } else {
                render_profile(&name, &profile);
            }
        }
        ConfigCmd::Use { name } => {
            // Make sure the named profile exists before flipping the
            // default. Mutate the existing top config so unrelated
            // fields (credit_guard_acknowledged) survive the switch.
            let _ = store.read_profile(&name)?;
            let mut top = store.read_top()?;
            top.default_profile = Some(name.clone());
            store.write_top(&top)?;
            if json {
                print_json(true, &serde_json::json!({"default_profile": name}));
            } else {
                println!("default profile is now {name:?}");
            }
        }
        ConfigCmd::List => {
            let names = store.list_profiles()?;
            let current = store.read_top()?.default_profile;
            if json {
                print_json(
                    true,
                    &serde_json::json!({"profiles": names, "default": current}),
                );
            } else if names.is_empty() {
                println!("no profiles yet — run `{bin} config init <name> <host>`");
            } else {
                for n in names {
                    let marker = if Some(&n) == current.as_ref() {
                        "*"
                    } else {
                        " "
                    };
                    println!("{marker} {n}");
                }
            }
        }
    }
    Ok(())
}

async fn run_auth(
    profile: &Profile,
    sub: AuthCmd,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token).await?;
    match sub {
        AuthCmd::Login { email, code } => {
            let start = client.auth_start().await?;
            if !json {
                println!("session_id: {}", start.session_id);
            }
            let email_resp = client.auth_email(&start.session_id, &email).await?;
            let code = match code {
                Some(c) => pkce::validate_code(&c)?,
                None => pkce::prompt_for_code(&email_resp.verification_url)?,
            };
            let confirm = client.auth_confirm(&start.session_id, &code).await?;
            if json {
                print_json(
                    true,
                    &serde_json::json!({
                        "session_id": start.session_id,
                        "confirm": confirm,
                    }),
                );
            } else {
                println!("login OK ({confirm})");
            }
        }
        AuthCmd::Status { session_id } => {
            let status = client.auth_status(&session_id).await?;
            if json {
                print_json(true, &serde_json::to_value(&status)?);
            } else {
                println!(
                    "state: {}{}",
                    status.state,
                    status
                        .account_email
                        .as_ref()
                        .map(|e| format!("  ({e})"))
                        .unwrap_or_default()
                );
            }
        }
        AuthCmd::Logout { session_id } => {
            let resp = client.auth_delete(&session_id).await?;
            print_json(json, &resp);
        }
        AuthCmd::Me => {
            let me = client.auth_me().await?;
            if json {
                print_json(true, &serde_json::to_value(&me)?);
            } else {
                println!("sub:        {}", me.sub);
                println!("aud:        {}", me.aud.join(", "));
                println!("issuer:     {}", me.issuer);
                println!("noyau:      {}", me.noyau.as_deref().unwrap_or("<unbound>"));
                println!("expires_at: {}", me.expires_at);
                if me.scopes.is_empty() {
                    println!("scopes:     <none>");
                } else {
                    println!("scopes:     {}", me.scopes.join(" "));
                }
                // The two badges (smithy C1): this command shows the
                // tenant badge — also surface the worker's, when the
                // server publishes it.
                match me.claude_credentials_present {
                    Some(true) => println!("worker:     claude connected"),
                    // The status (issue #48) names which precondition
                    // failed; without it the server is an older
                    // adapter and only the bare boolean exists.
                    Some(false) => match me.claude_credentials_status.as_deref() {
                        Some("unreadable") => println!(
                            "worker:     claude NOT connected — credentials file \
                             unreadable on the container (operator-side fix)"
                        ),
                        status => println!(
                            "worker:     claude NOT connected ({}) — `{} auth login` \
                             required before any tackle",
                            status.unwrap_or("no credentials"),
                            invoked_name()
                        ),
                    },
                    None => {}
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn run_molecule(
    profile: &Profile,
    sub: MoleculeCmd,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token).await?;
    match sub {
        MoleculeCmd::Nucleate {
            formula,
            topic,
            description,
            vars,
            kind,
            tags,
        } => {
            let mut variables = parse_vars(&vars)?;
            if let Some(t) = topic {
                variables.insert("topic".into(), t);
            }
            if let Some(d) = description {
                variables.insert("description".into(), d);
            }
            let body = NucleateRequest {
                formula,
                kind,
                variables,
                tags,
            };
            let env = client.nucleate(&body).await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                print_nucleate_truth(&env.molecule);
            }
        }
        MoleculeCmd::List {
            status,
            kind,
            tag,
            fleet,
        } => {
            let filters = ListFilters {
                status,
                kind,
                tag,
                fleet,
            };
            let env = client.list_molecules(&filters).await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                for m in env.molecules() {
                    println!("{:<32}  {:<14}  {}", m.id, m.status, m.kind_label());
                }
            }
        }
        MoleculeCmd::Get { id } => {
            let env = client.get_molecule(&id).await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                println!("id:     {}", env.molecule.id);
                println!("kind:   {}", env.molecule.kind_label());
                println!("status: {}", env.molecule.status);
            }
        }
        MoleculeCmd::Status { id } => {
            // One unconditional read: a single-shot verb has no previous
            // answer to be conditional against.
            let poll = client.get_status(&id, None).await?;
            let env = match poll {
                cosmon_remote::client::StatusPoll::Fresh { envelope, .. } => envelope,
                // Unreachable without an `If-None-Match`; a server that
                // answers 304 anyway gets said so rather than rendered as
                // an empty status.
                cosmon_remote::client::StatusPoll::NotModified { .. } => {
                    return Err(Error::Api {
                        status: 304,
                        retry_after_seconds: None,
                        body: serde_json::json!({
                            "error": "unexpected_not_modified",
                            "detail": "the server answered 304 to an unconditional request",
                        }),
                    })
                }
            };
            if json {
                print_json(true, &serde_json::to_value(&*env)?);
            } else {
                println!("id:         {}", env.molecule_id);
                println!("status:     {}", env.status);
                println!("phase:      {}", env.phase);
                println!("updated_at: {}", env.updated_at);
                println!("terminal:   {}", env.terminal);
            }
        }
        MoleculeCmd::Session { id, tail } => {
            let env = client.get_session(&id, tail).await?;
            if json {
                // `--json` hands the whole envelope through — source, waiting
                // verdict, pagination and all. The JSON IS the answer.
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                print!("{}", render_session(&env));
            }
        }
        MoleculeCmd::Result { id } => {
            let env = client.get_result(&id).await?;
            if json {
                // `--json` hands the whole envelope (status, result_status,
                // liveness, result) straight through — the consumer
                // decides. Exit 0: the JSON IS the answer.
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                match render_result(&env, &invoked_name(), &id, chrono::Utc::now()) {
                    // The whole point of the route: hand the tenant their
                    // deliverable, verbatim to stdout.
                    // The caveat goes to stderr so a redirected stdout
                    // still captures the deliverable byte-for-byte, while
                    // an interactive tenant cannot miss that it never
                    // reached the trunk.
                    ResultRender::Body { body, caveat } => {
                        if let Some(line) = caveat {
                            eprintln!("{line}");
                        }
                        print!("{body}");
                    }
                    // Binary deliverable — don't spray bytes at the
                    // terminal; report what is there, let them use --json.
                    ResultRender::BinaryNote { note, caveat } => {
                        if let Some(line) = caveat {
                            eprintln!("{line}");
                        }
                        println!("{note}");
                    }
                    // No deliverable. The cut (C4): never a bare 404,
                    // never silence — name the status and pose the next
                    // gesture in the same breath, then exit non-zero.
                    ResultRender::NotReady { status, hint } => {
                        eprintln!("no deliverable yet (status: {status})");
                        if let Some(line) = hint {
                            for l in line.lines() {
                                eprintln!("  ↳ {}", l.trim_start());
                            }
                        }
                        return Err(Error::NoDeliverable { status });
                    }
                }
            }
        }
        MoleculeCmd::Tackle { id } => {
            let env = client.tackle(&id).await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                println!(
                    "tackled: {}  worker={}",
                    env.tackle.molecule_id,
                    env.tackle.worker_session.as_deref().unwrap_or("-")
                );
            }
        }
        MoleculeCmd::Done {
            id,
            reason,
            strategy,
            force,
            if_completed,
            no_merge,
            no_worktree_remove,
            no_branch_delete,
            no_kill,
            no_auto_propel,
            propel_message,
            max_retries,
            skip_pre_done_hook,
            deploy_off_trunk,
        } => {
            // Only non-default flags reach the wire, so a bare
            // `molecule done <id> --reason "..."` sends the reason alone and
            // the server applies `cs done`'s own defaults. A `false` on the
            // wire and an absent field mean the same thing; sending the
            // first would make every request look like an override.
            let some_if = |on: bool| on.then_some(true);
            let body = cosmon_remote::client::DoneRequest {
                reason,
                strategy,
                force: some_if(force),
                if_completed: some_if(if_completed),
                no_merge: some_if(no_merge),
                no_worktree_remove: some_if(no_worktree_remove),
                no_branch_delete: some_if(no_branch_delete),
                no_kill: some_if(no_kill),
                no_auto_propel: some_if(no_auto_propel),
                propel_message,
                max_retries,
                skip_pre_done_hook: some_if(skip_pre_done_hook),
                deploy_off_trunk: some_if(deploy_off_trunk),
            };
            let env = client.done(&id, &body).await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                // Name the trunk-side fact, not only the label: a
                // `closed_without_merge` success left the branch where it
                // was, and an operator reading one line should not have to
                // fetch the result route to learn why.
                match env.harvest.non_integration.as_deref() {
                    Some(reason) => println!(
                        "{} — {} (not integrated: {reason})",
                        env.harvest.molecule, env.harvest.outcome,
                    ),
                    None => println!("{} — {}", env.harvest.molecule, env.harvest.outcome),
                }
            }
        }
        MoleculeCmd::Run { id } => {
            let env = client.run(&id).await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                println!(
                    "drain started on {} (budget={}, max_depth={}, max_molecules={}, timeout={}s)",
                    env.drain.root,
                    env.drain.bounds.budget,
                    env.drain.bounds.max_depth,
                    env.drain.bounds.max_molecules,
                    env.drain.timeout_secs,
                );
                println!(
                    "follow: events stream --molecule-id {}  (drain.terminated names the exit)",
                    env.drain.root,
                );
            }
        }
        MoleculeCmd::Collapse {
            id,
            reason,
            cause,
            key,
            expect_status,
            expect_revision,
            approval_digest,
            not_after,
            account,
            kind,
            reason_kind,
        } => {
            let body = if let Some(key) = key {
                let body = KeyedCollapseRequest {
                    reason,
                    cause,
                    account,
                    kind,
                    reason_kind,
                    approval_digest,
                    not_after,
                    expect_status: expect_status.ok_or_else(|| {
                        Error::Config("--expect-status required with --key".into())
                    })?,
                    expect_revision: expect_revision.ok_or_else(|| {
                        Error::Config("--expect-revision required with --key".into())
                    })?,
                };
                client.keyed_collapse(&id, &key, &body).await?
            } else {
                client
                    .collapse(&id, &CollapseRequest { reason, cause })
                    .await?
            };
            print_json(json, &body);
        }
        MoleculeCmd::CollapseReceipt { id, key } => {
            let body = client.collapse_receipt(&id, &key).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Freeze { id, reason } => {
            let body = client.freeze(&id, Some(&reason)).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Thaw { id, reason } => {
            let body = client.thaw(&id, Some(&reason)).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Stuck { id, reason } => {
            let body = client.stuck(&id, &ReasonRequest { reason }).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Evolve { id, evidence } => {
            let body = client.evolve(&id, &evidence).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Resurrect { id, dry_run } => {
            let body = client.resurrect(&id, dry_run).await?;
            if !json && dry_run {
                // The prompt is the point of a dry run: print it as `cs
                // resurrect --dry-run` does.
                if let Some(prompt) = body["resurrect"]["prompt"].as_str() {
                    println!("{prompt}");
                    return Ok(());
                }
            }
            print_json(json, &body);
        }
        MoleculeCmd::Deps { id, transitive } => {
            let body = client.deps(&id, transitive).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Prime { id } => {
            let body = client.prime(&id).await?;
            // The reminder is the same text `cs prime` prints; a terminal
            // molecule has none, and `cs prime` prints nothing for it.
            match body["prime"]["reminder"].as_str() {
                Some(reminder) if !json => print!("{reminder}"),
                _ if !json && body["prime"]["terminal"] == true => {}
                _ => print_json(json, &body),
            }
        }
        MoleculeCmd::Decay {
            id,
            formula,
            reason,
            product_kind,
            blocks,
        } => {
            let body = client
                .decay(&id, &formula, &reason, product_kind.as_deref(), &blocks)
                .await?;
            print_json(json, &body);
        }
        MoleculeCmd::Merge {
            sources,
            formula,
            reason,
            product_kind,
        } => {
            let body = client
                .merge(&sources, &formula, &reason, product_kind.as_deref())
                .await?;
            print_json(json, &body);
        }
        MoleculeCmd::Transform { id, to, reason } => {
            let body = client.transform(&id, &to, &reason).await?;
            print_json(json, &body);
        }
        MoleculeCmd::Tag { id, add, remove } => {
            if add.is_empty() && remove.is_empty() {
                return Err(Error::Config(
                    "tag requires at least one --add or --remove".into(),
                ));
            }
            let body = client.tag(&id, &TagRequest { add, remove }).await?;
            print_json(json, &body);
        }
    }
    Ok(())
}

/// D-AVATAR lifecycle dispatch. Each arm dials one canon route; the
/// server enforces the route's scope against the caller's bearer.
async fn run_avatar(
    profile: &Profile,
    sub: AvatarCmd,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let env = match &sub {
        AvatarCmd::Status { instance_id } => {
            let client = client_for(profile, token).await?;
            client.avatar_status(instance_id).await?
        }
        AvatarCmd::Incarnate {
            instance_id,
            pilote,
            tenant,
            juridiction,
        } => {
            let client = client_for(profile, token).await?;
            client
                .avatar_incarnate(instance_id, pilote, tenant, juridiction)
                .await?
        }
        AvatarCmd::Grant {
            instance_id,
            canal,
            target,
        } => {
            let client = client_for(profile, token).await?;
            client.avatar_grant(instance_id, canal, target).await?
        }
        AvatarCmd::Audit { instance_id } => {
            let client = client_for(profile, token).await?;
            client.avatar_audit(instance_id).await?
        }
        AvatarCmd::MouldInfo { instance_id } => {
            let client = client_for(profile, token).await?;
            client.avatar_mould_info(instance_id).await?
        }
    };
    print_json(json, &env);
    Ok(())
}

async fn run_artifact(
    profile: &Profile,
    sub: ArtifactCmd,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token).await?;
    match sub {
        ArtifactCmd::List { mol_id } => {
            let m = client.list_artifacts(&mol_id).await?;
            if json {
                print_json(true, &serde_json::to_value(&m)?);
            } else if m.artifacts.is_empty() {
                println!("no artifacts for {mol_id}");
            } else {
                println!("molecule: {}", m.molecule_id);
                for a in &m.artifacts {
                    println!(
                        "  {:<32} {:>10} B  {}  {}",
                        a.name, a.size_bytes, a.content_type, a.token
                    );
                }
            }
        }
        ArtifactCmd::Get {
            mol_id,
            artifact_token: art_token,
            out,
        } => {
            let dest = out.unwrap_or_else(|| {
                let base = profile
                    .artifacts_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("cosmon-artifacts"));
                base.join(&mol_id).join(&art_token)
            });
            let fetched = client.fetch_artifact(&mol_id, &art_token, &dest).await?;
            if json {
                print_json(
                    true,
                    &serde_json::json!({
                        "dest": fetched.dest,
                        "bytes": fetched.bytes,
                        "content_type": fetched.content_type,
                        "etag": fetched.etag,
                    }),
                );
            } else {
                println!(
                    "wrote {} ({} B, content-type: {})",
                    fetched.dest.display(),
                    fetched.bytes,
                    fetched.content_type.as_deref().unwrap_or("?"),
                );
            }
        }
        ArtifactCmd::Push {
            mol_id,
            name,
            file,
            content_type,
            if_match,
        } => {
            let env = client
                .push_artifact(
                    &mol_id,
                    &name,
                    &file,
                    content_type.as_deref(),
                    if_match.as_deref(),
                )
                .await?;
            if json {
                print_json(true, &serde_json::to_value(&env)?);
            } else {
                println!(
                    "pushed: {}  {} B  digest={}",
                    env.artifact.name, env.artifact.size_bytes, env.artifact.integrity.hex
                );
            }
        }
    }
    Ok(())
}

/// Drive `GET /v1/events`. Connects, streams chunks to stdout (one
/// SSE event per pretty-printed JSON line in `--json` mode, or a
/// compact human shape otherwise), and exits when the connection
/// closes (server kicks us off, network error, or operator Ctrl-C).
async fn run_events(
    profile: &Profile,
    sub: EventsCmd,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token).await?;
    match sub {
        EventsCmd::Stream {
            molecule_id,
            last_event_id,
        } => {
            client
                .events_stream(molecule_id.as_deref(), last_event_id, |evt| {
                    if json {
                        // One JSON object per line — easy to pipe
                        // through `jq`.
                        match serde_json::to_string(&evt) {
                            Ok(s) => println!("{s}"),
                            Err(e) => eprintln!("warn: failed to render event: {e}"),
                        }
                    } else {
                        let molecule = evt
                            .data_obj()
                            .as_ref()
                            .and_then(|v| v.get("molecule_id"))
                            .and_then(|v| v.as_str())
                            .map_or_else(|| "-".to_owned(), ToOwned::to_owned);
                        println!(
                            "[{}] {} molecule={} data={}",
                            evt.id.as_deref().unwrap_or("-"),
                            evt.event,
                            molecule,
                            evt.data,
                        );
                    }
                })
                .await?;
        }
    }
    Ok(())
}

/// `cosmon do "<topic>"` — drive the client-side composition of
/// [`cosmon_remote::do_flow::run_do`] with the real interactive edges:
/// `wait` — block on a molecule, client-side.
///
/// The whole verb is [`cosmon_remote::wait::poll_until`] plus a rendering
/// and an exit code. Nothing here talks to the server that the poller does
/// not, and nothing on the server knows a wait is in progress.
///
/// The three outcomes map to three exit codes, and the *reason* they are
/// three is that they call for three different reactions from a script:
/// carry on, wait longer, or stop. Only the reached case returns `Ok(())`
/// — the other two exit the process directly, the way `cs wait` does, so a
/// timeout is not rendered as a transport error.
#[allow(clippy::too_many_arguments)]
async fn run_wait_cmd(
    profile: &Profile,
    id: &str,
    targets: &[String],
    timeout: u64,
    poll_interval: u64,
    quiet: bool,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let targets: Vec<String> = targets
        .iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    if targets.is_empty() {
        return Err(Error::Config("--for must list at least one status".into()));
    }
    let opts = cosmon_remote::wait::WaitOptions {
        targets,
        timeout: std::time::Duration::from_secs(timeout),
        poll_interval: std::time::Duration::from_secs(poll_interval.max(1)),
    };
    let client = client_for(profile, token).await?;

    let loud = !quiet && !json;
    if loud {
        println!(
            "waiting on {id} for {} (timeout {timeout}s, poll {}s)",
            opts.targets.join("|"),
            poll_interval.max(1),
        );
    }
    let outcome = cosmon_remote::wait::poll_until(&client, id, &opts, |from, to| {
        if loud {
            println!("status: {from} → {to}");
        }
    })
    .await?;

    let report = outcome.report();
    if json {
        print_json(
            true,
            &serde_json::json!({
                "outcome": outcome.slug(),
                "molecule_id": report.molecule_id,
                "status": report.status,
                "phase": report.phase,
                "terminal": report.terminal,
                "polls": report.polls,
                "unchanged_polls": report.unchanged_polls,
                "transitions": report.transitions,
                "elapsed_seconds": report.elapsed.as_secs_f64(),
            }),
        );
    }

    match &outcome {
        cosmon_remote::wait::WaitOutcome::Reached(r) => {
            if loud {
                println!(
                    "{} reached {} in {:.1}s ({} polls, {} unchanged, {} transitions)",
                    r.molecule_id,
                    r.status,
                    r.elapsed.as_secs_f64(),
                    r.polls,
                    r.unchanged_polls,
                    r.transitions,
                );
            }
            Ok(())
        }
        cosmon_remote::wait::WaitOutcome::OtherTerminal(r) => {
            if !json {
                eprintln!(
                    "{}: {} ended {} — a terminal status you did not ask for; \
it will not move again",
                    invoked_name(),
                    r.molecule_id,
                    r.status,
                );
            }
            std::process::exit(EXIT_WAIT_OTHER_TERMINAL);
        }
        cosmon_remote::wait::WaitOutcome::TimedOut(r) => {
            if !json {
                eprintln!(
                    "{}: wait timed out after {:.1}s — {} is still {}",
                    invoked_name(),
                    r.elapsed.as_secs_f64(),
                    r.molecule_id,
                    r.status,
                );
            }
            std::process::exit(EXIT_WAIT_TIMEOUT);
        }
    }
}

/// stdin for the credit guard, the profile store for the one-time
/// acknowledgment, stdout for progress.
async fn run_do_cmd(
    profile: &Profile,
    mut store: ProfileStore,
    opts: cosmon_remote::do_flow::DoOptions,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token).await?;

    let confirm = |prompt: &str| -> std::io::Result<bool> {
        use std::io::Write as _;
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        let a = answer.trim().to_ascii_lowercase();
        Ok(a == "y" || a == "yes")
    };

    let outcome = cosmon_remote::do_flow::run_do(&client, opts, &mut store, confirm, |line| {
        println!("{line}");
    })
    .await?;

    if json {
        print_json(
            true,
            &serde_json::json!({
                "molecule_id": outcome.molecule_id,
                "terminal_status": outcome.terminal_status,
                "guard_shown": outcome.guard_shown,
            }),
        );
        return Ok(());
    }
    match outcome.terminal_status.as_deref() {
        Some("completed") => println!(
            "done — fetch the deliverable: molecule result {}",
            outcome.molecule_id
        ),
        Some(status) => println!(
            "terminal status `{status}` — inspect: molecule get {}",
            outcome.molecule_id
        ),
        None => println!(
            "still running — pick it up later: molecule result {}",
            outcome.molecule_id
        ),
    }
    Ok(())
}

/// `cosmon-remote run` — the `do` composition bracketed by two
/// `GET /v1/quota` reads, so the operator sees the cost THIS run charged
/// against their bucket. Shares `do`'s scope union, credit guard, and
/// progress edges; the quota bracket is best-effort and never fails the
/// run (see [`cosmon_remote::cost`]).
async fn run_run_cmd(
    profile: &Profile,
    mut store: ProfileStore,
    opts: cosmon_remote::do_flow::DoOptions,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let client = client_for(profile, token).await?;

    let confirm = |prompt: &str| -> std::io::Result<bool> {
        use std::io::Write as _;
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        let a = answer.trim().to_ascii_lowercase();
        Ok(a == "y" || a == "yes")
    };

    let outcome = cosmon_remote::cost::run_with_cost(&client, opts, &mut store, confirm, |line| {
        println!("{line}");
    })
    .await?;

    let do_outcome = &outcome.do_outcome;
    if json {
        print_json(
            true,
            &serde_json::json!({
                "molecule_id": do_outcome.molecule_id,
                "terminal_status": do_outcome.terminal_status,
                "guard_shown": do_outcome.guard_shown,
                "cost_delta": outcome.cost,
            }),
        );
        return Ok(());
    }
    match do_outcome.terminal_status.as_deref() {
        Some("completed") => println!(
            "done — fetch the deliverable: molecule result {}",
            do_outcome.molecule_id
        ),
        Some(status) => println!(
            "terminal status `{status}` — inspect: molecule get {}",
            do_outcome.molecule_id
        ),
        None => println!(
            "still running — pick it up later: molecule result {}",
            do_outcome.molecule_id
        ),
    }
    match &outcome.cost {
        Some(delta) => println!("{}", delta.render()),
        None => println!(
            "attributed cost: unavailable (quota snapshot failed — the work still ran; \
             read it manually with `quota`)"
        ),
    }
    Ok(())
}

/// Tell the truth about what `nucleate` just created: a 201 is NOT
/// work in motion. Nothing descends until a
/// `tackle` — and when the formula wired pending children behind the
/// root, name them instead of staying silent (the current lie is the
/// silence).
fn print_nucleate_truth(molecule: &cosmon_remote::client::MoleculeView) {
    // The tackle lines are copy-paste commands — name the invoked
    // binary, never a hand-pinned long name (P4).
    let bin = invoked_name();
    println!("nucleated: {}  (status: {})", molecule.id, molecule.status);
    let children = pending_children(molecule);
    if children.is_empty() {
        println!("nothing starts on its own — the molecule awaits your gesture:");
        println!(
            "  {bin} molecule tackle {}   (launches a worker — costs credit)",
            molecule.id
        );
    } else {
        println!(
            "{} pending child(ren) created behind this molecule: {}",
            children.len(),
            children.join(", ")
        );
        println!("nothing starts on its own — tackle the root, then each unblocked child:");
        println!(
            "  {bin} molecule tackle {}   (each tackle launches a worker — costs credit)",
            molecule.id
        );
        println!("  (automatic polymerisation does not exist avatar-side yet)");
    }
}

/// Children wired behind a molecule at nucleation: the wire's
/// `typed_links` entries with `rel == "blocks"` (this molecule blocks
/// the target ⇒ the target is a pending child waiting on it). Reads
/// the signal the server already emits — never inferred client-side.
fn pending_children(molecule: &cosmon_remote::client::MoleculeView) -> Vec<String> {
    molecule
        .extra
        .get("typed_links")
        .and_then(|v| v.as_array())
        .map(|links| {
            links
                .iter()
                .filter(|l| l.get("rel").and_then(|r| r.as_str()) == Some("blocks"))
                .filter_map(|l| l.get("target").and_then(|t| t.as_str()))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_vars(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for pair in pairs {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| Error::Config(format!("--var expects KEY=VALUE, got {pair:?}")))?;
        out.insert(k.to_owned(), v.to_owned());
    }
    Ok(out)
}

fn render_profile(name: &str, p: &Profile) {
    println!("profile:      {name}");
    println!("host:         {}", p.host);
    println!("sub:          {}", p.sub);
    println!("aud:          {}", p.aud);
    println!("oidc_url:     {}", p.oidc_url);
    println!("noyau:        {}", p.noyau.as_deref().unwrap_or("-"));
    if let Some(attachment) = &p.attachment {
        println!("attachment:   {attachment}");
    }
    println!("timeout_secs: {}", p.timeout_secs);
    println!("scopes:");
    for s in &p.scopes {
        println!("  - {s}");
    }
    if let Some(a) = &p.artifacts_dir {
        println!("artifacts_dir: {}", a.display());
    }
    if let Err(e) = p.check_ready() {
        eprintln!("\n⚠️  {e}");
    }
}

fn print_json(json: bool, body: &serde_json::Value) {
    if json {
        match serde_json::to_string_pretty(body) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("failed to render JSON: {e}"),
        }
    } else {
        // No human-friendly form for opaque envelopes — just pretty-print.
        match serde_json::to_string_pretty(body) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("failed to render: {e}"),
        }
    }
}

/// Construct a [`Client`] for an authenticated call. Token-resolution precedence
/// (delib-20260710-33b7 C2 — the "chaque commande lit le trousseau" seam):
///
/// 1. explicit `--token` flag,
/// 2. `$COSMON_REMOTE_TOKEN` (CI / smoke harness),
/// 3. **the persisted credential + silent refresh** — for a profile `login` has
///    provisioned (`issuer` + `client_id` recorded): read the keyring, use the
///    access token directly when valid (zero network), refresh it silently when
///    expiring, and tell the operator to `login` when the refresh is exhausted.
///
/// A profile that has never logged in (and carries no `--token` / env token)
/// cannot authenticate: there is no mint fallback, so it fails with a precise
/// `login` instruction rather than a null response.
async fn client_for(profile: &Profile, flag_token: Option<String>) -> Result<Client> {
    if let Some(t) = flag_token {
        return Client::new(profile, Some(t));
    }
    if let Ok(t) = std::env::var(ENV_TOKEN) {
        if !t.is_empty() {
            return Client::new(profile, Some(t));
        }
    }

    // Reach for the persisted credential and refresh silently. Proactive refresh
    // happens here (on the 15-min boundary); the returned reactive binding lets a
    // command recover from a residual server `401` (clock drift past the leeway)
    // with a single silent refresh + retry.
    if profile.is_real_oidc() {
        let (token, reauth) = ensure_persisted_token(profile).await?;
        return Ok(Client::new(profile, Some(token))?.with_reauth(reauth));
    }

    Err(Error::MissingLogin {
        expected_location: None,
        missing_key_fields: true,
    })
}

fn missing_login_error(
    name: &str,
    expected_location: Option<&str>,
    missing_key_fields: bool,
) -> Error {
    if missing_key_fields {
        return Error::Config(format!(
            "profile {name:?} has no recorded issuer or client ID, so its saved \
             credential path cannot be derived — run `cosmon-remote login` to \
             reconnect this profile"
        ));
    }
    let location = expected_location.map_or_else(String::new, |value| {
        format!("; expected credential at {value}")
    });
    Error::Config(format!(
        "profile {name:?} has not logged in{location} — run `cosmon-remote login` \
         (or pass --token / set $COSMON_REMOTE_TOKEN)"
    ))
}

/// Read the persisted credential for a real-OIDC `profile`, refreshing silently
/// when the 15-minute access token is expiring, and return `(bearer, reauth)` —
/// a valid bearer plus a [`ReactiveRefresh`] binding the [`Client`] uses to
/// recover from a residual server `401` (clock drift past the leeway) with one
/// more silent refresh. When the store is cold or the refresh token is
/// exhausted, abort with a precise "run `login`" message rather than silently
/// falling through to the mock mint.
async fn ensure_persisted_token(profile: &Profile) -> Result<(String, ReactiveRefresh)> {
    use cosmon_remote::credential::CredentialStore;
    use cosmon_remote::oidc::{self, TokenState};

    let key = profile.credential_key()?;
    let client_id = profile.effective_client_id().to_owned();
    let store = CredentialStore::detect()?;
    // One HTTP client, reused for the (rare) proactive discovery+refresh and
    // handed to the reactive binding.
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(profile.timeout_secs))
        .build()?;

    let leeway = chrono::Duration::seconds(oidc::REFRESH_LEEWAY_SECS);
    let now = chrono::Utc::now();

    // Fast path first — a valid cached access token needs no network at all.
    let state = match oidc::cached_access(&store, &key, now, leeway)? {
        oidc::CacheState::Fresh(token) => TokenState::Valid(token),
        oidc::CacheState::Cold => TokenState::NeedsLogin,
        oidc::CacheState::Stale(_) => {
            // A refresh is needed: discover the token endpoint (network, only on
            // the 15-minute boundary), then use the shared refresh seam.
            let cfg = oidc::RefreshConfig {
                token_endpoint: oidc::ProviderMetadata::fetch(&http, &profile.oidc_url)
                    .await?
                    .token_endpoint,
                client_id: client_id.clone(),
                // Forgejo single-uses refresh tokens (InvalidateRefreshTokens=true),
                // so an omitted refresh_token in a grant response means the
                // presented one is already spent — never reuse it.
                rotation: oidc::RefreshRotation::Rotating,
            };
            oidc::ensure_token(&http, &store, &key, &cfg, now, leeway).await?
        }
    };

    let bearer = match state {
        TokenState::Valid(token) => token.expose().to_owned(),
        TokenState::NeedsLogin => {
            return Err(Error::MissingLogin {
                expected_location: store.expected_location(&key),
                missing_key_fields: false,
            });
        }
    };
    // The store/key/http move into the reactive binding, which resolves the
    // token endpoint lazily (only on an actual 401) so the fast path stays
    // network-free.
    let reauth = ReactiveRefresh::new(http, store, key, profile.oidc_url.clone(), client_id);
    Ok((bearer, reauth))
}

/// `login` — run the real OAuth2-PKCE browser flow, persist the credential, and
/// record the resolved `issuer` + `client_id` back into the profile so
/// subsequent commands refresh silently offline.
async fn run_login(
    store: &ProfileStore,
    name: &str,
    profile: &Profile,
    bind: Option<std::net::IpAddr>,
    json: bool,
) -> Result<()> {
    use cosmon_remote::credential::CredentialStore;
    use cosmon_remote::oidc;

    profile.check_ready()?;

    // Resolve the opener BEFORE any network or listener: a malformed
    // $COSMON_REMOTE_BROWSER must fail here, not at the moment the browser
    // should have appeared — by then the callback listener is bound and the
    // only remaining event is the five-minute timeout.
    let opener = oidc::Opener::from_env()?;

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(profile.timeout_secs))
        .build()?;

    // Discover the provider endpoints (standard OIDC) and the provisioned
    // client_id for this profile's audience (cosmon reverse-discovery).
    let endpoints = oidc::discover(
        &http,
        &profile.oidc_url,
        &profile.host,
        &profile.aud,
        profile.scopes.clone(),
    )
    .await?;

    // `--bind` moves the *listener*, never the advertised redirect_uri. A
    // non-loopback interface is an opt-in the operator sees stated once, before
    // the browser opens — the notice names the exposure and its bound, and
    // carries no secret (no state, no code, no token).
    let endpoints = match bind {
        Some(addr) => endpoints.with_bind_addr(addr),
        None => endpoints,
    };
    let callback_addr = endpoints.callback_addr();
    if !callback_addr.ip().is_loopback() {
        eprintln!("{}", non_loopback_bind_notice(callback_addr));
    }

    let cred_store = CredentialStore::detect()?;
    let timeout = std::time::Duration::from_secs(oidc::LOGIN_TIMEOUT_SECS);
    let outcome = oidc::login(
        &http,
        &cred_store,
        &endpoints,
        &profile.sub,
        timeout,
        |url| opener.open(url),
    )
    .await?;

    // Record issuer + client_id so `client_for` rebuilds the key offline. A
    // changed client_id here is a re-provision — the new value simply wins.
    let mut updated = profile.clone();
    updated.issuer = Some(endpoints.issuer.clone());
    updated.client_id = Some(endpoints.client_id.clone());
    store.write_profile(name, &updated)?;

    // Who we are now is what the *token* says, never what the profile assumed:
    // a profile whose `sub` disagrees with the issued one is precisely when an
    // operator reads this line as proof of identity. Echoing `profile.sub` would
    // send them hunting the entitlement bug in the wrong place.
    let identity = outcome.identity.as_ref();
    if json {
        print_json(
            true,
            &serde_json::json!({
                "ok": true,
                "profile": name,
                "issuer": endpoints.issuer,
                "client_id": endpoints.client_id,
                "backend": outcome.backend.as_str(),
                "expires_at": outcome.expires_at.to_rfc3339(),
                // Identity as carried by the retained bearer. `null` (not the
                // profile's value) when the token carries none.
                "token_sub": identity.map(|i| i.sub.clone()),
                "token_iss": identity.map(|i| i.iss.clone()),
                "profile_sub": profile.sub,
            }),
        );
    } else {
        println!(
            "{}",
            login_report(
                &profile.host,
                name,
                &profile.sub,
                identity,
                outcome.backend.as_str(),
                &outcome.expires_at.to_rfc3339(),
            )
        );
    }
    Ok(())
}

/// The one-line stderr notice printed when `login --bind` moves the redirect
/// catcher off loopback. Pure, so the exact wording is testable.
///
/// It states the widened exposure and the bound on it: for the length of one
/// login anyone able to reach that interface can *connect* to the catcher, but
/// only a request echoing the per-flow high-entropy `state` can end the flow
/// (`classify_request` in `oidc::callback`), and a captured code is unusable
/// without the PKCE verifier that never leaves this process. It carries no
/// secret — no `state`, no code, no token.
fn non_loopback_bind_notice(bind: std::net::SocketAddr) -> String {
    format!(
        "note: the OAuth redirect catcher is listening on {bind} (not loopback) for this login. \
         The authorization code will transit that interface; only a redirect echoing this \
         flow's state can complete it, and the code is unusable without the PKCE verifier \
         held in this process. The advertised redirect URI is unchanged: {}",
        cosmon_remote::oidc::redirect_uri(bind.port()),
    )
}

/// Render the human `login` report — pure, so what the operator reads is
/// exactly what a test can assert.
///
/// The identity shown is the one the retained bearer *carries*
/// ([`oidc::BearerIdentity`]), never `profile_sub`, which is only what the local
/// profile asked for. When the two disagree — a profile recording `sub = "1"`
/// against a provider that issued `sub = "2"` — the line states the token's
/// answer and names the disagreement, so an operator debugging an entitlement
/// error looks where the truth is rather than at a local assumption.
/// `identity` is `None` when the retained bearer carries no identity claim (the
/// `access_token` fallback of a mock or non-OIDC token endpoint): the report
/// then says so instead of falling back on the profile.
fn login_report(
    host: &str,
    profile_name: &str,
    profile_sub: &str,
    identity: Option<&BearerIdentity>,
    backend: &str,
    expires_at: &str,
) -> String {
    let Some(id) = identity else {
        return format!(
            "✓ Signed in to {host} — the stored bearer carries no identity claim, so no \
             identity can be shown (credential stored in {backend}; access token expires \
             {expires_at})"
        );
    };
    let line = format!(
        "✓ Signed in to {host} as {} (issued by {}; credential stored in {backend}; \
         access token expires {expires_at})",
        id.sub, id.iss,
    );
    if id.sub == profile_sub {
        return line;
    }
    format!(
        "{line}\n  note: profile {profile_name:?} records sub {profile_sub:?}; the token was \
         issued for {:?} — the token wins.",
        id.sub,
    )
}

/// `logout` — forget the persisted cosmon credential for the active profile.
fn run_logout(profile: &Profile, json: bool) -> Result<()> {
    use cosmon_remote::credential::{CredentialKey, CredentialStore};
    use cosmon_remote::oidc;

    let store = CredentialStore::detect()?;
    let client_id = profile.effective_client_id();
    // Delete the recorded issuer's slot when present; otherwise best-effort on
    // the mock label (a no-op if nothing was stored — logout is idempotent).
    let issuer = profile.issuer.as_deref().unwrap_or(&profile.oidc_url);
    let key = CredentialKey::new(issuer, &profile.sub, client_id);
    oidc::logout(&store, &key)?;

    if json {
        print_json(true, &serde_json::json!({"ok": true, "signed_out": true}));
    } else {
        println!("✓ Signed out — the persisted cosmon credential was removed.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Parse the actual clap command and run its dispatch against an older server.
    // A POST would perform the irreversible effect; this test forbids every POST.
    #[tokio::test]
    async fn keyed_cli_against_old_server_never_posts() -> anyhow::Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for status in [404, 405] {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .and(path(
                    "/v1/molecules/task-20261017-aaaa/collapse-receipts/broker-request-0001",
                ))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(serde_json::json!({"error": "old_server"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"collapse": {"status": "collapsed"}})),
                )
                .expect(0)
                .mount(&server)
                .await;
            let profile: Profile = serde_json::from_value(serde_json::json!({
                "host": server.uri(), "sub": "operator", "aud": "cosmon-rpp-a",
                "oidc_url": server.uri(), "phone_home": false
            }))?;
            let rev = format!("b3:{}", "0".repeat(64));
            let cli = Cli::try_parse_from([
                "cosmon-remote",
                "molecule",
                "collapse",
                "task-20261017-aaaa",
                "--reason",
                "approved",
                "--key",
                "broker-request-0001",
                "--expect-status",
                "pending",
                "--expect-revision",
                &rev,
            ])?;
            let Cmd::Molecule { sub } = cli.cmd else {
                anyhow::bail!("molecule command");
            };
            let result = run_molecule(&profile, sub, Some("fake".into()), true).await;
            assert!(matches!(result, Err(Error::Api { status: actual, .. }) if actual == status));
            server.verify().await;
        }
        Ok(())
    }

    #[test]
    fn collapse_preconditions_require_the_key_and_each_other() {
        let base = [
            "cosmon-remote",
            "molecule",
            "collapse",
            "task-20261017-aaaa",
            "--reason",
            "approved",
        ];
        for flags in [
            vec!["--key", "broker-request-0001"],
            vec!["--expect-status", "pending"],
            vec!["--expect-revision", "revision"],
            vec!["--not-after", "2030-01-01T00:00:00Z"],
        ] {
            assert!(Cli::try_parse_from(base.into_iter().chain(flags)).is_err());
        }
        assert!(
            Cli::try_parse_from(base).is_ok(),
            "legacy unconditional mode remains available"
        );
    }

    #[tokio::test]
    async fn token_refuses_stdout_without_confirmation_before_profile_lookup() {
        let home = tempfile::tempdir().unwrap();
        let profiles = ProfileStore::at(home.path());
        let err = dispatch(
            Cli {
                profile: None,
                json: false,
                token: None,
                cmd: Cmd::Token { confirm: false },
            },
            &profiles,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "config error: refusing to write a bearer to stdout without --confirm"
        );
    }

    #[test]
    fn reinstall_keeps_an_existing_login_and_every_profile_field() {
        use cosmon_remote::credential::{CredentialStore, SecretToken, StoredCredential};
        use cosmon_remote::oidc::{cached_access, CacheState};

        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("config").join("cosmon-remote");
        let profiles = ProfileStore::at(&root);
        let mut original = Profile::from_host("https://example.invalid");
        original.sub = "subject-1".into();
        original.aud = "audience-1".into();
        original.oidc_url = "https://example.invalid/oidc".into();
        original.issuer = Some("https://issuer.invalid".into());
        original.client_id = Some("client-1".into());
        original.noyau = Some("my-noyau".into());
        original.timeout_secs = 300;
        original.phone_home = false;
        original.artifacts_dir = Some(home.path().join("downloads"));
        profiles.write_profile("my-profile", &original).unwrap();

        let credentials = CredentialStore::file_at(&root);
        let old_key = original.credential_key().unwrap();
        let expires = chrono::Utc::now() + chrono::Duration::hours(1);
        credentials
            .store(
                &old_key,
                &StoredCredential::new(
                    SecretToken::new("saved-access"),
                    SecretToken::new("saved-refresh"),
                    expires,
                ),
            )
            .unwrap();

        run_config(
            &profiles,
            ConfigCmd::Init {
                name: "my-profile".into(),
                host: "https://example.invalid".into(),
                report_created: false,
            },
            false,
        )
        .unwrap();

        let after = profiles.read_profile("my-profile").unwrap();
        assert_eq!(after.timeout_secs, 300);
        assert!(!after.phone_home);
        assert_eq!(after.artifacts_dir, original.artifacts_dir);
        assert_eq!(after.noyau, original.noyau);
        assert_eq!(after.issuer, original.issuer);
        assert_eq!(after.client_id, original.client_id);
        let new_key = after.credential_key().unwrap();
        assert_eq!(new_key.storage_id(), old_key.storage_id());
        match cached_access(
            &credentials,
            &new_key,
            chrono::Utc::now(),
            chrono::Duration::minutes(15),
        )
        .unwrap()
        {
            CacheState::Fresh(token) => assert_eq!(token.expose(), "saved-access"),
            _ => panic!("reinstall lost the saved login"),
        }
    }

    #[test]
    fn missing_login_names_the_profile_and_expected_file() {
        let home = tempfile::tempdir().unwrap();
        let credentials = cosmon_remote::CredentialStore::file_at(home.path());
        let key =
            cosmon_remote::CredentialKey::new("https://issuer.invalid", "subject-1", "client-1");
        let location = credentials.expected_location(&key).unwrap();
        let message = missing_login_error("work-profile", Some(&location), false).to_string();
        assert!(message.contains("profile \"work-profile\""), "{message}");
        assert!(
            message.contains(&home.path().display().to_string()),
            "{message}"
        );
        assert!(message.contains(&key.storage_id()), "{message}");
        assert!(!message.contains("profile \"subject-1\""), "{message}");
    }

    fn view(json: serde_json::Value) -> cosmon_remote::client::MoleculeView {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn non_loopback_notice_names_the_interface_and_keeps_the_redirect_uri() {
        let notice = non_loopback_bind_notice(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            7777,
        ));
        // The exposure is named, with its bound...
        assert!(notice.contains("0.0.0.0:7777"), "{notice}");
        assert!(notice.contains("not loopback"), "{notice}");
        assert!(notice.contains("state"), "{notice}");
        assert!(notice.contains("PKCE"), "{notice}");
        // ...and the advertised URI is restated as unchanged.
        assert!(
            notice.contains("http://127.0.0.1:7777/callback"),
            "{notice}"
        );
    }

    fn identity(sub: &str) -> BearerIdentity {
        BearerIdentity {
            sub: sub.to_owned(),
            iss: "https://forge.example".to_owned(),
        }
    }

    /// The 2026-07-25 replay: the profile recorded `sub = "1"`, the provider
    /// issued `sub = "2"`. The login line must name the token's subject — an
    /// operator reads it as proof of identity, so it may not replay a local
    /// assumption. The disagreement is named rather than hidden.
    #[test]
    fn login_report_shows_the_token_subject_when_the_profile_disagrees() {
        let line = login_report(
            "cosmon.example",
            "avatar-julien",
            "1",
            Some(&identity("2")),
            "keyring",
            "2026-07-25T09:00:00+00:00",
        );
        assert!(
            line.contains("as 2 "),
            "the token's sub must be the identity shown, got {line:?}"
        );
        assert!(
            !line.contains("as 1 "),
            "the profile's sub must never be presented as the identity, got {line:?}"
        );
        assert!(
            line.contains("records sub \"1\""),
            "the disagreement must be named, got {line:?}"
        );
    }

    /// Agreement is the quiet case: the same line, no note.
    #[test]
    fn login_report_stays_quiet_when_profile_and_token_agree() {
        let line = login_report(
            "cosmon.example",
            "avatar-julien",
            "2",
            Some(&identity("2")),
            "keyring",
            "2026-07-25T09:00:00+00:00",
        );
        assert!(line.contains("as 2 "));
        assert!(
            !line.contains("note:"),
            "no disagreement to report: {line:?}"
        );
    }

    /// A bearer carrying no identity claim (mock / non-OIDC `access_token`
    /// fallback): say that no identity is carried, never silently substitute
    /// the profile's `sub`.
    #[test]
    fn login_report_admits_when_the_bearer_carries_no_identity() {
        let line = login_report(
            "cosmon.example",
            "avatar-julien",
            "1",
            None,
            "file",
            "2026-07-25T09:00:00+00:00",
        );
        assert!(line.contains("carries no identity claim"), "got {line:?}");
        assert!(
            !line.contains(" as "),
            "no identity may be claimed at all, got {line:?}"
        );
    }

    /// No `typed_links` on the wire → no children claimed. The truth
    /// line then says "tackle it", never invents a DAG.
    #[test]
    fn pending_children_empty_without_links() {
        let m = view(serde_json::json!({"id": "task-1", "status": "pending"}));
        assert!(pending_children(&m).is_empty());
    }

    /// `rel: blocks` entries are the children pending behind the root —
    /// exactly what the nucleate output must name (the current lie is
    /// the silence).
    #[test]
    fn pending_children_reads_blocks_links() {
        let m = view(serde_json::json!({
            "id": "task-root",
            "status": "pending",
            "typed_links": [
                {"rel": "blocks", "target": "task-child-1"},
                {"rel": "blocks", "target": "task-child-2"},
                {"rel": "blocked_by", "source": "task-up"},
                {"rel": "refines", "target": "idea-9"}
            ]
        }));
        assert_eq!(pending_children(&m), vec!["task-child-1", "task-child-2"]);
    }

    fn artifact_get_parts(cli: Cli) -> (Option<String>, String, String) {
        match cli.cmd {
            Cmd::Artifact {
                sub:
                    ArtifactCmd::Get {
                        mol_id,
                        artifact_token,
                        ..
                    },
            } => (cli.token, mol_id, artifact_token),
            other => panic!("expected artifact get, parsed {other:?}"),
        }
    }

    /// The `artifact get`
    /// positional must never leak into the global `--token` slot —
    /// with no `--token` given, the CLI must mint a JWT (token=None),
    /// not send the artifact token as the bearer.
    #[test]
    fn artifact_get_positional_stays_out_of_global_token() {
        use clap::Parser as _;
        let cli =
            Cli::try_parse_from(["cosmon-remote", "artifact", "get", "task-X", "tok-Y"]).unwrap();
        let (global_token, mol_id, artifact_token) = artifact_get_parts(cli);
        assert_eq!(global_token, None, "positional leaked into global --token");
        assert_eq!(mol_id, "task-X");
        assert_eq!(artifact_token, "tok-Y");
    }

    /// Replay-Dave D2, evidence/21: an explicit `--token GOOD.JWT.HERE`
    /// was overwritten by the positional. The explicit JWT must win.
    #[test]
    fn artifact_get_explicit_token_flag_is_preserved() {
        use clap::Parser as _;
        let cli = Cli::try_parse_from([
            "cosmon-remote",
            "--token",
            "GOOD.JWT.HERE",
            "artifact",
            "get",
            "task-X",
            "tok-Y",
        ])
        .unwrap();
        let (global_token, _, artifact_token) = artifact_get_parts(cli);
        assert_eq!(global_token.as_deref(), Some("GOOD.JWT.HERE"));
        assert_eq!(artifact_token, "tok-Y");
    }

    // ---- C4: `result` rendering consumes result_status -------------

    fn result_env(json: serde_json::Value) -> ResultEnvelope {
        serde_json::from_value(json).unwrap()
    }

    /// A resolved utf8 deliverable is handed over verbatim.
    #[test]
    fn render_result_hands_over_a_utf8_body() {
        let env = result_env(serde_json::json!({
            "request_id": "r-1", "molecule_id": "task-1",
            "status": "completed", "result_status": "ready",
            "result": {
                "source": "result.md", "content_type": "text/markdown",
                "encoding": "utf8", "content": "the deliverable",
                "size_bytes": 15, "integrity": {"algo": "blake3", "hex": "ab"}
            }
        }));
        assert_eq!(
            render_result(&env, "cosmon", "task-1", chrono::Utc::now()),
            ResultRender::Body {
                body: "the deliverable".into(),
                caveat: None,
            }
        );
    }

    /// THE CUT (C6). A deliverable that is readable but never reached the
    /// trunk is still handed over verbatim — the bytes are real — but the
    /// tenant is TOLD, on stderr, that it is off-trunk and why. Printing
    /// the body alone is precisely how a failed integration stayed silent.
    ///
    /// Negative control: drop the `integration` block from the envelope
    /// and the caveat disappears (see the test below).
    #[test]
    fn render_result_warns_when_the_body_is_not_on_the_trunk() {
        let env = result_env(serde_json::json!({
            "request_id": "r-6", "molecule_id": "task-6",
            "status": "completed", "result_status": "not-integrated",
            "integration": {
                "merged_at": null, "reason": "conflict",
                "base_branch": "main", "detail": "2 conflicted file(s): a.rs, b.rs",
                "retryable": true
            },
            "result": {
                "source": "result.md", "content_type": "text/markdown",
                "encoding": "utf8", "content": "the deliverable",
                "size_bytes": 15, "integrity": {"algo": "blake3", "hex": "ab"}
            }
        }));
        match render_result(&env, "cosmon", "task-6", chrono::Utc::now()) {
            ResultRender::Body { body, caveat } => {
                assert_eq!(body, "the deliverable", "the bytes are still handed over");
                let caveat = caveat.expect("an off-trunk body must carry a caveat");
                assert!(caveat.contains("NOT integrated"), "got: {caveat}");
                assert!(caveat.contains("main"), "must name the trunk: {caveat}");
                assert!(
                    caveat.contains("conflict"),
                    "must name the reason: {caveat}"
                );
            }
            other => panic!("expected a body with a caveat, got {other:?}"),
        }
    }

    /// Silence beats a wrong claim about the trunk: a pre-C6 server sends
    /// no `integration` block, and the body is printed with no caveat
    /// rather than with a guess.
    #[test]
    fn render_result_stays_silent_about_a_trunk_it_cannot_see() {
        let env = result_env(serde_json::json!({
            "request_id": "r-7", "molecule_id": "task-7",
            "status": "completed", "result_status": "ready",
            "result": {
                "source": "result.md", "content_type": "text/markdown",
                "encoding": "utf8", "content": "the deliverable",
                "size_bytes": 15, "integrity": {"algo": "blake3", "hex": "ab"}
            }
        }));
        assert_eq!(
            render_result(&env, "cosmon", "task-7", chrono::Utc::now()),
            ResultRender::Body {
                body: "the deliverable".into(),
                caveat: None,
            }
        );
    }

    /// The gate: a STALLED molecule (200, `result:null`) is NEVER a bare
    /// 404 and NEVER silence — it names the status and the exact relaunch
    /// gesture under the invoked name.
    #[test]
    fn render_result_on_stalled_poses_the_relaunch_gesture() {
        let env = result_env(serde_json::json!({
            "request_id": "r-1", "molecule_id": "task-2f9a",
            "status": "running", "result_status": "stalled",
            "liveness": {
                "process": {"worker_id": "w-1", "status": "active"},
                "heartbeat_at": "2026-06-14T00:00:00Z",
                "tackled_at": "2026-06-14T00:00:00Z",
                "stale_after_s": 900
            },
            "result": null
        }));
        let now = chrono::DateTime::parse_from_rfc3339("2026-06-14T00:15:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        match render_result(&env, "cosmon", "task-2f9a", now) {
            ResultRender::NotReady { status, hint } => {
                assert_eq!(status, "stalled");
                let hint = hint.expect("stalled carries a hint");
                assert!(
                    hint.contains("cosmon molecule tackle task-2f9a"),
                    "must pose the relaunch gesture, got: {hint}"
                );
                // 15 minutes since the last sign of life.
                assert!(hint.contains("900s"), "age from heartbeat, got: {hint}");
            }
            other => panic!("stalled must render NotReady, got {other:?}"),
        }
    }

    /// `done-no-deliverable` points at the REAL artifact-listing command.
    #[test]
    fn render_result_done_no_deliverable_points_at_artifact_list() {
        let env = result_env(serde_json::json!({
            "request_id": "r-1", "molecule_id": "task-3",
            "status": "completed", "result_status": "done-no-deliverable",
            "result": null
        }));
        match render_result(&env, "cosmon-remote", "task-3", chrono::Utc::now()) {
            ResultRender::NotReady { hint, .. } => {
                assert!(hint.unwrap().contains("cosmon-remote artifact list task-3"));
            }
            other => panic!("expected NotReady, got {other:?}"),
        }
    }

    /// A pre-C1 server sends no `result_status`; the rendering falls back
    /// to the raw lifecycle `status` and still poses a gesture (no panic,
    /// no bare 404).
    #[test]
    fn render_result_falls_back_to_lifecycle_status() {
        let env = result_env(serde_json::json!({
            "request_id": "r-1", "molecule_id": "task-4",
            "status": "pending", "result": null
        }));
        match render_result(&env, "cosmon", "task-4", chrono::Utc::now()) {
            ResultRender::NotReady { status, hint } => {
                assert_eq!(status, "pending");
                assert!(hint.unwrap().contains("cosmon molecule result task-4"));
            }
            other => panic!("expected NotReady, got {other:?}"),
        }
    }
}

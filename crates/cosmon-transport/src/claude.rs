// SPDX-License-Identifier: AGPL-3.0-only

//! Claude Code session management — plain functions for spawn/kill/alive.
//!
//! These are standalone functions that manage Claude Code sessions via
//! [`TmuxBackend`]. They map [`Clearance`] to Claude's `--permission-mode`
//! flag and delegate all tmux operations to the backend (no duplicate
//! tmux command execution).
//!
//! # Headless spawn contract (Jesse Thaler / issue #6)
//!
//! This is the *headless* claude spawn path — distinct from the TUI
//! send-keys path in `cosmon-cli`'s `tackle_env`. It is reached by the
//! worker-respawn / re-engage callers (`cs thaw`, patrol restart). Three
//! things that Claude Code v2.x made mandatory and that this module now
//! honours:
//!
//! 1. **`-p`, not `--prompt`.** Claude Code v2.x renamed the headless flag
//!    to `-p` / `--print` (the prompt is now positional or read from
//!    stdin); passing the removed `--prompt` dies with
//!    `error: unknown option '--prompt'` before the model ever runs.
//! 2. **Briefing on stdin, never inline.** A multi-KB multi-line briefing
//!    shell-escaped through `new-session -> sh -c -> claude -p '<blob>'`
//!    leaves claude waiting on stdin forever (the escaping across three
//!    layers desynchronises). We write the briefing to a file and redirect
//!    it onto claude's stdin (`claude -p < <file>`) — zero escaping layers.
//!    The file is created **atomically with an unpredictable name and mode
//!    `0600`** (tempfile crate: `O_CREAT|O_EXCL`, owner-only), never a
//!    guessable `/tmp/…-<pid>.txt`, and the spawn command **self-deletes**
//!    it the instant the worker has it open on stdin — so the briefing
//!    (which routinely carries the operator's private context) never lingers
//!    world-readable in shared temp. See `write_briefing_file` and
//!    `build_headless_command` (issue #6 security follow-up,
//!    task-20260721-7a68 review of `claude.rs:206-227`).
//! 3. **Root demotion, not an escape valve.** Under euid 0 a bypass
//!    permission mode is refused by Claude Code's root guard (many
//!    container deployments run as root). Rather than re-arm the old
//!    `IS_SANDBOX=1` bypass to keep a *root* worker alive, the spawn path
//!    now demotes the cognitive worker to a non-root uid before exec (or
//!    refuses before a live worker exists) — COSMON-DEV #20 / contract-20A,
//!    see [`cosmon_core::root_spawn_policy`]. An out-of-worktree
//!    writable-dir grant (`--add-dir`) rides along so the demoted worker can
//!    still write the molecule state dir (facet B).
//!
//! # ADR-097 Worker-Spawn Port IFBDD trail
//!
//! Each spawn / kill / liveness probe is instrumented with one of the
//! five Worker-Spawn Port `EventV2` variants
//! ([`cosmon_core::event_v2::EventV2::WorkerSpawnAttempted`] /
//! [`AdapterLivenessProbed`](cosmon_core::event_v2::EventV2::AdapterLivenessProbed) /
//! [`AdapterBriefingConsumed`](cosmon_core::event_v2::EventV2::AdapterBriefingConsumed) /
//! [`AdapterHandleReconciled`](cosmon_core::event_v2::EventV2::AdapterHandleReconciled)).
//! The wiring is **opt-in**: a caller without an [`AdapterTelemetry`] context
//! sees today's behaviour (no events emitted), preserving the integration
//! tests and the thaw / patrol respawn paths that have not yet been
//! upgraded.

use std::fmt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::Utc;
use cosmon_core::clearance::Clearance;
use cosmon_core::event_v2::{AdapterHandleState, AdapterProbeKind, AdapterProbeResult};
use cosmon_core::id::WorkerId;
use cosmon_core::root_spawn_policy::{
    demotion_command_prefix, resolve_demote_target, RootSpawnDecision,
};
use cosmon_state::events::worker_spawn::{
    emit_adapter_briefing_consumed, emit_adapter_handle_reconciled, emit_adapter_liveness_probed,
    emit_worker_spawn_attempted, emit_worker_spawn_failed,
};

use crate::spawn::SpawnError;
use crate::TmuxBackend;

// `AdapterTelemetry` was lifted into `crate::spawn` (ADR-097 / PR-4).
// Re-exported here so existing callers (`claude::AdapterTelemetry`)
// keep compiling unchanged — null behavioural move per the briefing.
pub use crate::spawn::AdapterTelemetry;

/// The adapter-name token carried on every Worker-Spawn Port event the
/// claude transport emits.
///
/// The value is a free-form `String` on the wire (ADR-079 §1 — values of
/// the existing `Adapter` primitive, not a new typed enum). For C2 only
/// `"claude"` is populated; future adapters add their own constant.
pub const ADAPTER_NAME: &str = "claude";

/// Claude Code permission modes, mapped from [`Clearance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PermissionMode {
    /// Plan-only mode — Claude can read and plan but not edit.
    Plan,
    /// Accept edits — Claude can read and write files.
    AcceptEdits,
    /// Bypass all permission checks — full autonomous execution.
    BypassPermissions,
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan => f.write_str("plan"),
            Self::AcceptEdits => f.write_str("acceptEdits"),
            Self::BypassPermissions => f.write_str("bypassPermissions"),
        }
    }
}

impl From<Clearance> for PermissionMode {
    fn from(c: Clearance) -> Self {
        match c {
            Clearance::Read => Self::Plan,
            Clearance::Write => Self::AcceptEdits,
            Clearance::Execute => Self::BypassPermissions,
        }
    }
}

/// Error type for Claude session operations.
#[derive(Debug, thiserror::Error)]
pub enum ClaudeError {
    /// Failed to spawn the Claude session.
    #[error("spawn failed: {0}")]
    SpawnFailed(String),

    /// Failed to kill the session.
    #[error("kill failed: {0}")]
    KillFailed(String),

    /// An I/O error occurred.
    #[error("I/O error: {0}")]
    Io(String),

    /// Refused to spawn a cognitive worker as root because demotion to a
    /// non-root uid was disabled (COSMON-DEV #20 / contract-20A outcome 2).
    /// No live worker was created — the typed alternative to the forbidden
    /// root-bypass spawn.
    #[error("root-spawn refused: {0}")]
    RootSpawnRefused(String),

    /// Refused to spawn because Claude Code's startup consent dialogs
    /// (first-run onboarding, folder trust, bypass disclaimer) could not be
    /// pre-granted for the workdir
    /// (issue #20). No live worker was created — the loud alternative to a pane
    /// that renders a question nobody will answer. See [`crate::claude_trust`].
    #[error("startup-consent pre-grant refused: {0}")]
    StartupConsentRefused(String),

    /// Refused to spawn because the uid the worker will run as cannot use a
    /// directory the worker must write (issue #20). `--add-dir` grants Claude
    /// Code authorization, never OS ownership; without this check the worker
    /// starts, is declared live, and fails `EACCES` the first time it writes
    /// molecule state. No live worker was created. See
    /// [`crate::demote_provisioning::as_is_reachability_refusal`].
    #[error(
        "worker uid {uid} cannot use the {resource} it must write: {path} \
         (--add-dir grants Claude authorization, not filesystem ownership)"
    )]
    UnreachableResource {
        /// The uid the worker would have run as.
        uid: u32,
        /// Which resource kind is blocked (config home, worktree, state dir).
        resource: String,
        /// The blocked path.
        path: String,
    },

    /// Refused to spawn an **interactive** worker that has no usable Claude Code
    /// credential (issue #20, the third door). Measured on 2.1.220: such a
    /// worker does not stop on a login dialog — it boots to the composer, reads
    /// `Not logged in · Run /login`, accepts its briefing and produces nothing,
    /// while every liveness signal says healthy. No live worker was created. The
    /// headless `claude -p` path is deliberately exempt (it exits with a status
    /// instead of hanging). See [`crate::claude_login`].
    #[error("interactive worker has no usable Claude Code credential: {refusal}. {remedy}")]
    LoginCredentialsMissing {
        /// The typed refusal, rendered. Carries locators only, never a secret.
        refusal: String,
        /// The operator-facing remedy for that refusal.
        remedy: String,
    },
}

/// Configuration for spawning a Claude session.
#[derive(Debug, Clone)]
pub struct ClaudeSessionConfig {
    /// Carry the galaxy's account policy through respawns and headless delivery.
    pub settings: cosmon_core::worker_argv::WorkerSettings,
    /// Tmux socket name.
    pub socket: String,
    /// Tmux session name.
    pub session_name: String,
    /// Working directory for the Claude session.
    pub work_dir: String,
    /// Permission mode derived from agent clearance.
    pub permission_mode: PermissionMode,
    /// Optional initial prompt (the worker briefing) to hand to Claude.
    ///
    /// When `Some`, it is delivered to a headless `claude -p` via **stdin
    /// from a temp file** — never as an inline `-p '<blob>'` argument (see
    /// the module docs, point 2). When `None`, a bare TUI session is
    /// spawned and the caller is expected to deliver work via send-keys.
    pub prompt: Option<String>,
    /// Optional IFBDD telemetry context (ADR-097). When `Some`, the
    /// spawn path emits [`EventV2::WorkerSpawnAttempted`](cosmon_core::event_v2::EventV2::WorkerSpawnAttempted)
    /// immediately before invoking the backend. When `None`, no event
    /// is emitted — preserves today's behaviour for callers (thaw /
    /// patrol respawn / tests) that have not yet been upgraded.
    pub telemetry: Option<AdapterTelemetry>,
    /// Optional pre-existing worker the spawn path detected under the
    /// target session name. Recorded on
    /// [`EventV2::WorkerSpawnAttempted`](cosmon_core::event_v2::EventV2::WorkerSpawnAttempted)
    /// so a tmux collision becomes auditable. `None` is the normal
    /// path; only set when the caller actively probed for a collision.
    pub pre_existing_worker: Option<WorkerId>,

    /// Extra directories the worker must be allowed to **write** beyond its
    /// working directory (cwd = the worker's worktree).
    ///
    /// # The bug this closes (COSMON-DEV #20 facet B, task-20260723-2aa4)
    ///
    /// This mirrors the codex adapter's fix (commit `dcba4e0`,
    /// [`crate::codex::CodexSessionConfig::writable_roots`]): a cosmon worker's
    /// cwd is its isolated worktree (`<main-repo>/.worktrees/<mol>/`), but the
    /// fleet lock / molecule state / `events.jsonl` it must write on
    /// `cs evolve` / `cs complete` live in the **main** repo's out-of-worktree
    /// `.cosmon/state/` (walk-up discovery redirects a worktree's state host to
    /// the main checkout, see
    /// `cosmon_filestore::walk_up_find_cosmon_dir_from`). That path is a
    /// *sibling-of-an-ancestor* of the worktree — outside the cwd subtree.
    ///
    /// Claude Code's `--permission-mode acceptEdits` only auto-accepts edits
    /// **inside** the working directory, so every out-of-worktree write to the
    /// molecule state dir trips a permission prompt an unattended worker cannot
    /// answer — the interactive spawn hangs in a root container (the exact
    /// failure Jesse Thaler reported, 2026-07-22). Empirically confirmed
    /// 2026-07-23 in a Debian/arm64/CC-2.1.215 root container: from a worktree
    /// cwd, `claude -p '<write outside cwd>' --permission-mode acceptEdits`
    /// hangs on the permission prompt and creates no file (RED); adding
    /// `--add-dir <out-of-worktree dir>` makes the same write auto-accept
    /// (GREEN).
    ///
    /// Each root here is declared writable via Claude Code's first-class
    /// `--add-dir <DIR>` flag ("Additional directories to allow tool access
    /// to", verified against the installed `claude` 2.1.218). It is resolved
    /// from the worker's worktree with the same
    /// `walk_up_find_cosmon_dir_from` redirect `cs evolve` uses, so the two
    /// agree by construction. Emitting the flag also carries a
    /// `--allowedTools Bash Edit Write` grant so the *other* prompt class Jesse
    /// hit (a Bash prompt under `acceptEdits`) never stalls the worker either.
    ///
    /// **Structural, not preferential** — like the `IS_SANDBOX` escape valve,
    /// the grant is emitted regardless of permission mode so a worker demoted
    /// from `bypassPermissions` to a hardened `acceptEdits` posture (the
    /// non-root hardening shipping alongside as task-20260723-d1f4) never
    /// thereby re-breaks its ability to write its own completion lock. Empty
    /// (the absence-default — a bare CI checkout with no `.cosmon/` ancestor)
    /// emits no `--add-dir` and leaves the command byte-identical to the
    /// pre-fix shape.
    pub writable_roots: Vec<PathBuf>,
}

/// Shell-quote a string for safe embedding in the spawn command.
///
/// Mirrors the quoting used on the TUI path (`tackle_env::shell_quote` /
/// `TmuxBackend::shell_quote`): safe characters pass verbatim, anything else
/// is single-quoted with embedded quotes escaped as `'\''`. Used only for
/// the *briefing file path* — the briefing content itself never touches the
/// command string (it travels on stdin), so no multi-KB blob is escaped here.
fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | '@'))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Write the worker briefing to a private temp file and return its path.
///
/// The briefing is delivered to a headless `claude -p` on **stdin** (see
/// [`build_headless_command`]) rather than as an inline `-p '<blob>'`
/// argument — a multi-KB multi-line briefing escaped through
/// `new-session -> sh -c -> claude` desynchronises and leaves claude waiting
/// on stdin forever (issue #6.3). A file redirect has no escaping layers to
/// get wrong.
///
/// # Security (task-20260721-7a68 review of the earlier `claude.rs:206-227`)
///
/// The file is created **atomically** by the `tempfile` crate
/// (`O_CREAT | O_EXCL` with mode `0600`, an unpredictable random name), not
/// written to a guessable `/tmp/cosmon-briefing-<session>-<pid>.txt`. That
/// removes the two defects the earlier version carried:
///
/// - **Predictable path / TOCTOU.** A local attacker could pre-create the
///   guessable path (or plant a symlink) and turn cosmon's `std::fs::write`
///   into an arbitrary-file overwrite. `O_EXCL` refuses a pre-existing name
///   and the random component makes it unguessable.
/// - **World-readable confidentiality leak.** The full briefing routinely
///   carries the operator's private context; the earlier version left it
///   `0644` in shared `/tmp` and deliberately never removed it. Mode `0600`
///   makes it owner-only, and the spawn command (see
///   [`build_headless_command`]) unlinks it the instant the worker has it
///   open on stdin, so it never lingers.
///
/// The handle is `keep()`-ed so the file survives this call: the `claude`
/// that reads it is a detached grand-child, and the spawn command itself is
/// responsible for the delete (with a best-effort Rust fallback in
/// [`spawn_claude_session`] if the spawn never launches the shell).
///
/// # Errors
///
/// Returns [`ClaudeError::Io`] if the file cannot be created or written.
fn write_briefing_file(briefing: &str) -> Result<String, ClaudeError> {
    use std::io::Write as _;

    let mut tmp = tempfile::Builder::new()
        .prefix("cosmon-briefing-")
        .suffix(".txt")
        .tempfile()
        .map_err(|e| ClaudeError::Io(e.to_string()))?;
    tmp.write_all(briefing.as_bytes())
        .map_err(|e| ClaudeError::Io(e.to_string()))?;
    tmp.flush().map_err(|e| ClaudeError::Io(e.to_string()))?;
    // Disable delete-on-drop: the detached worker consumes the file on stdin
    // after this call returns, and the spawn command self-deletes it then.
    let (_file, path) = tmp.keep().map_err(|e| ClaudeError::Io(e.to_string()))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Build the flag fragment that follows the `claude` binary, rendered from
/// the ONE launch builder every cosmon dispatch path shares.
///
/// # Why this delegates rather than writing flags itself (COSMON-DEV #75 R2)
///
/// This used to emit only `--add-dir …/--allowedTools Bash Edit Write`
/// (COSMON-DEV #20 facet B), hand-written here, while `--permission-mode` was
/// interpolated by the caller and the **browser-MCP strip was absent
/// entirely**. That made the tmux path a third argv builder disagreeing with
/// the other two: `cs tackle` and
/// `cosmon_runtime::LibraryExecutor` both
/// render [`cosmon_core::worker_argv::ClaudeLaunch`], which disallows the
/// operator-bound browser MCP servers. A worker spawned through this path kept
/// them, so one tool call into `mcp__claude-in-chrome` blocked it forever
/// waiting on a browser attached to a desktop it cannot see — the mute hang
/// the strip exists to prevent, reachable through `cs thaw`, the patrol
/// respawn backstop and every headless briefing delivery.
///
/// Rendering the shared builder is what makes the three paths agree **by
/// construction**: a flag added to `ClaudeLaunch` lands here with no edit, and
/// there is no longer a local list that can fall behind.
///
/// Returns a leading-space fragment, each token shell-quoted exactly once
/// — a token is one argv entry, and the multi-server `--disallowedTools` value
/// is a single argument that must survive the shell as one word. Empty
/// `roots` emits no `--add-dir`/`--allowedTools` pair, as before.
///
/// Those two flags close the two prompt classes an interactive worker faces
/// under `--permission-mode acceptEdits`: `--add-dir` makes writes to the
/// declared out-of-worktree dir auto-accept (empirically the load-bearing
/// fix — see [`ClaudeSessionConfig::writable_roots`]), and `--allowedTools`
/// pre-grants the Bash/Edit/Write tools so the Bash prompt never stalls the
/// worker either. Both are documented first-class flags on the installed
/// `claude` 2.1.218.
#[must_use]
pub fn claude_flags_fragment(config: &ClaudeSessionConfig) -> String {
    let mode = config.permission_mode.to_string();
    cosmon_core::worker_argv::ClaudeLaunch::new(&mode)
        .with_writable_roots(&config.writable_roots)
        .with_settings(Some(&config.settings))
        .render()
        .iter()
        .fold(String::new(), |mut frag, token| {
            frag.push(' ');
            frag.push_str(&shell_quote(token));
            frag
        })
}

/// Build the shell command string for a headless claude spawn.
///
/// Pure and side-effect-free so the byte shape is unit-testable without
/// tmux, root, or a real `claude`. The three issue-#6 fixes live here:
///
/// - `-p` (not the removed `--prompt`) when a briefing is present;
/// - the briefing delivered via stdin redirect from `briefing_file`, so no
///   escaped blob rides the command string;
/// - the briefing file **self-deleted** the instant the worker has it open
///   on stdin — the redirect opens the fd for the whole brace group, `rm`
///   unlinks the name, and `claude` reads the briefing from the surviving
///   open fd, so the private briefing never lingers in temp (issue #6
///   security follow-up, task-20260721-7a68);
/// - a privilege-drop wrapper before the binary when the root-spawn policy
///   resolves a [`RootSpawnDecision::Demote`] (COSMON-DEV #20 / contract-20A).
///
/// # Root-spawn policy (COSMON-DEV #20)
///
/// The pre-#20 headless path forced `IS_SANDBOX=1` under root so Claude Code's
/// own root guard would let a *root worker* run — the forbidden third outcome
/// (a live cognitive worker with root's blast radius). This replaces that
/// bypass: [`RootSpawnDecision::Demote`] splices [`demotion_command_prefix`]
/// before the binary so the worker `exec`s as a non-root uid (F8: a non-root
/// worker runs cleanly regardless of `IS_SANDBOX`), and
/// [`RootSpawnDecision::Refuse`] is handled by the caller *before* this
/// function is reached (no live worker is created). A non-root dispatcher
/// ([`RootSpawnDecision::SpawnAsIs`]) yields a command byte-identical to
/// pre-#20.
///
/// `writable_roots` declares out-of-worktree directories writable via
/// `--add-dir` (plus a `--allowedTools Bash Edit Write` grant) so an
/// unattended worker never trips a permission prompt on the molecule state
/// dir that sits outside its worktree — COSMON-DEV #20 facet B, mirroring the
/// codex adapter's `--add-dir` fix. Empty leaves the command byte-identical.
///
/// `briefing_file` is `None` for a bare TUI spawn (caller delivers via
/// send-keys) and `Some(path)` for a headless briefing delivery.
fn build_headless_command(
    config: &ClaudeSessionConfig,
    briefing_file: Option<&str>,
    decision: &RootSpawnDecision,
) -> String {
    // Privilege-drop prefix, spliced immediately before the binary. Empty for
    // the non-root path and (defensively) for a `Refuse` the caller should
    // have intercepted; non-empty only for `Demote`.
    let demote = match decision {
        RootSpawnDecision::Demote { to_uid } => demotion_command_prefix(*to_uid),
        RootSpawnDecision::SpawnAsIs | RootSpawnDecision::Refuse { .. } => String::new(),
    };
    let flags = claude_flags_fragment(config);
    match briefing_file {
        // issue #6.1 + #6.3 + security follow-up: `-p` with the briefing on
        // stdin from a file that is unlinked while still open. POSIX applies
        // the group's `< path` redirect before running the list, so `rm`
        // removes only the directory entry — claude keeps reading the open
        // fd. The briefing is gone from temp the moment the worker starts.
        Some(path) => {
            let q = shell_quote(path);
            let mut cmd = String::new();
            let _ = write!(cmd, "{{ rm -f {q}; {demote}claude{flags} -p; }} < {q}");
            cmd
        }
        None => format!("{demote}claude{flags}"),
    }
}

/// Spawn a new Claude Code session in a tmux window.
///
/// Creates a tmux session running `claude` with the appropriate
/// `--permission-mode` flag derived from the agent's [`Clearance`].
/// Delegates all tmux operations to [`TmuxBackend`].
///
/// When [`ClaudeSessionConfig::prompt`] is `Some`, the briefing is written to
/// a temp file and delivered to a headless `claude -p` on **stdin** (issue #6
/// — see the module docs). When `None`, a bare TUI session is spawned.
///
/// When [`ClaudeSessionConfig::telemetry`] is `Some`, an
/// [`EventV2::WorkerSpawnAttempted`](cosmon_core::event_v2::EventV2::WorkerSpawnAttempted)
/// is emitted immediately *before* the backend call. The event lands
/// even if the spawn subsequently fails — the IFBDD trail records the
/// *attempt*, not just the success path.
///
/// # Errors
///
/// Returns [`ClaudeError::Io`] if the briefing temp file cannot be written,
/// or [`ClaudeError::SpawnFailed`] if the tmux session cannot be created.
pub fn spawn_claude_session(config: &ClaudeSessionConfig) -> Result<(), ClaudeError> {
    // The only place the process identity is read. Everything below takes it as
    // a value, so the root branch is reachable from a test on a non-root box
    // (COSMON-DEV #20 defect ND3, iteration 4).
    spawn_claude_session_as(config, nix::unistd::Uid::effective().as_raw())
}

/// The root-spawn decision `spawn_claude_session` takes, as a function of an
/// **injected** uid rather than of the process.
///
/// # Why this is a separate function (COSMON-DEV #20 defect ND3)
///
/// A3 was "two demote call sites, one of them unchecked". The fix routes both
/// through [`crate::demote_provisioning::provision_and_decide_root_spawn`], and
/// the tackle side is pinned by tests because its guard sits inside a function
/// whose uid is a parameter. This side read `Uid::effective()` inline, so no
/// test could reach its root branch: swapping the provisioned port back for the
/// bare `decide_root_spawn` reintroduced A3 with the whole suite green. Taking
/// the uid as a value is what makes the recurrence mode testable.
fn decide_for_config(
    running_uid: u32,
    config: &ClaudeSessionConfig,
    consent_files: Vec<std::path::PathBuf>,
) -> RootSpawnDecision {
    let demote_target = resolve_demote_target(|k| std::env::var(k).ok());
    // A demote is only real if the target can actually use what the worker
    // needs (COSMON-DEV #20 defect A3, iteration 2). This path — `cs thaw` and
    // the patrol respawn backstop — used to call `decide_root_spawn` bare, so a
    // root container demoted to a uid that cannot read root's `/root/.claude`
    // or write the root-owned `.cosmon/state/`, and the worker started, was
    // declared live, and wedged on EACCES. Both demote call sites now route
    // through the one shared port.
    // Issue #20: the same entry point also transfers ownership of the worktree
    // and the state roots to the demote target before judging them. A thaw
    // recreates neither, but a worker paused by a root dispatcher left both
    // root-owned, so the repair is as load-bearing here as on the tackle path.
    crate::demote_provisioning::provision_and_decide_root_spawn(
        running_uid,
        demote_target,
        // Constructed through `for_dispatch`, never as a struct literal: the
        // resource set is enumerated in ONE place so a fourth resource cannot
        // land on one call site and not the other (issue #20, the class). The
        // worktree's git plumbing is derived there — a thaw re-creates neither
        // the worktree nor its gitdir, but a worker paused by a root dispatcher
        // left both root-owned, so the repair is as load-bearing here as on the
        // tackle path.
        &crate::demote_provisioning::DemoteResources::for_dispatch(
            std::path::Path::new(&config.work_dir),
            config.writable_roots.clone(),
            crate::demote_provisioning::demote_config_home(
                std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
                |k| std::env::var(k).ok(),
            ),
            // Written by `pregrant_consent_for_config`, which the caller runs
            // immediately before this — the ordering the repair depends on, and
            // which the caller's comments spell out.
            consent_files,
            // The pane execs a bare `claude` from `PATH`; naming it here is
            // what lets the port ask whether the DEMOTE TARGET can reach it —
            // an installer that put it under a 0700 home is a live-worker
            // failure the tester had to `chmod` around by hand.
            Some("claude"),
        ),
    )
}

/// Refuse a **TUI** respawn that has no usable Claude Code credential, or pass.
///
/// # Why this path gets the check, and which half of it
///
/// [`build_headless_command`] spawns two different things: with
/// [`ClaudeSessionConfig::prompt`] `Some` it is a headless `claude -p`, with
/// `None` a bare **interactive TUI**. `cs thaw` and the patrol respawn backstop
/// both take the `None` arm — they re-create the pane and then paste the resume
/// prompt into it — so both revive workers straight through the third door. A
/// resumed worker is not a lesser worker, exactly as the consent pre-grant
/// argues, and a resumed worker with no credential is the same silent composer.
///
/// The `Some` arm is deliberately **not** checked. A headless `claude -p` with no
/// credential *exits*, non-zero and immediately, which cosmon already classifies
/// through its adapter-exit path. Door 3 is a doctrine about mute hangs; a
/// process that dies with a status is not one, and extending the refusal there
/// would trade a loud failure for another loud failure while adding a new way to
/// wrongly block a working dispatch.
///
/// The uid is the dispatcher's own: this path has no demotion decision of its
/// own to consult at this point (the caller resolves it separately), and reading
/// the credential as the process that will exec is the honest question for a
/// `SpawnAsIs`. On a demote the config home is already probed for **read**
/// access against the target uid by
/// [`crate::demote_provisioning::demote_resource_checks`], which is the same
/// question one directory up.
///
/// The environment and the keychain arrive as **injected ports** for the same
/// reason the uid does (defect ND3): a check that reads the ambient process
/// environment inline cannot be driven from a test, and this machine's own
/// keychain holds a real credential — so the only way to pin "a credential-less
/// TUI respawn refuses" without it silently passing is to hand the decision its
/// world. Production wires
/// [`crate::claude_login::security_keychain_probe`] and `std::env::var`.
fn refuse_tui_without_credentials<E, K>(
    config: &ClaudeSessionConfig,
    running_uid: u32,
    env_lookup: E,
    keychain_present: K,
) -> Result<(), ClaudeError>
where
    E: Fn(&str) -> Option<String>,
    K: Fn(&str, &str) -> bool,
{
    if config.prompt.is_some() {
        return Ok(());
    }
    let config_dir = env_lookup("CLAUDE_CONFIG_DIR");
    crate::claude_login::check_tui_credentials(
        config_dir.as_deref(),
        running_uid,
        &env_lookup,
        keychain_present,
    )
    .map(|_| ())
    .map_err(|refusal| ClaudeError::LoginCredentialsMissing {
        refusal: refusal.to_string(),
        remedy: refusal.remedy(),
    })
}

/// Pre-grant Claude Code's startup consent for `config`'s workdir, or fail,
/// returning the two files it asserted.
///
/// The paths are returned rather than discarded because a root dispatcher wrote
/// them as root and the demote target has to be able to read them: they are the
/// repair list [`decide_for_config`] takes (issue #20, consent ownership). A
/// caller that pre-granted and then judged without them is the exact hole this
/// change closes.
///
/// The config dir is read from `CLAUDE_CONFIG_DIR` here rather than threaded
/// through [`ClaudeSessionConfig`]: this path's callers (`cs thaw`, the patrol
/// respawn) do not resolve an account per worker the way `cs tackle` does, so
/// the process environment *is* the account selection they hand to `claude`.
/// Reading it in the same function that spawns keeps the pre-grant and the
/// worker pointed at one config by construction.
fn pregrant_consent_for_config(
    config: &ClaudeSessionConfig,
) -> Result<crate::claude_trust::ConsentPaths, ClaudeError> {
    crate::claude_trust::pregrant_worker_consent(
        std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
        |k| std::env::var(k).ok(),
        std::path::Path::new(&config.work_dir),
    )
    .map(|(paths, _)| paths)
    .map_err(|e| ClaudeError::StartupConsentRefused(e.to_string()))
}

/// [`spawn_claude_session`] with the dispatcher's uid injected.
///
/// Production passes `Uid::effective()`; tests pass `0` to drive the root
/// branch — the refusal, the briefing reaping, and the "no live worker is
/// created" property are all asserted at *this* call site, not one level below
/// it at the port (defect ND3).
fn spawn_claude_session_as(
    config: &ClaudeSessionConfig,
    running_uid: u32,
) -> Result<(), ClaudeError> {
    spawn_claude_session_with(
        config,
        running_uid,
        |k| std::env::var(k).ok(),
        crate::claude_login::security_keychain_probe,
    )
}

/// [`spawn_claude_session_as`] with the credential world injected too.
///
/// The extra two ports exist for the third door only (issue #20). Its check has
/// to ask "does *this* environment hold a credential, and does *this* host's
/// keychain hold one?", and both answers are ambient — on the machine cosmon is
/// developed on, the real keychain holds a live credential, so a test driving the
/// production ports would pass whatever the code did. Injecting them is the same
/// move as injecting the uid (defect ND3): the property becomes assertable at the
/// call site instead of one level below it at the port.
fn spawn_claude_session_with<E, K>(
    config: &ClaudeSessionConfig,
    running_uid: u32,
    env_lookup: E,
    keychain_present: K,
) -> Result<(), ClaudeError>
where
    E: Fn(&str) -> Option<String>,
    K: Fn(&str, &str) -> bool,
{
    let briefing_file = match config.prompt {
        Some(ref prompt) => Some(write_briefing_file(prompt)?),
        None => None,
    };
    // Root-spawn policy (COSMON-DEV #20 / contract-20A). Production callers
    // read the real effective uid; when root, demote the worker to a non-root
    // uid before exec (or refuse before a live worker exists if demotion is
    // disabled), never re-arm the old `IS_SANDBOX=1` root bypass. The
    // out-of-worktree writable-dir grant (facet B) rides along on the same
    // command regardless of the root decision.
    //
    // ORDER, issue #20 consent-ownership door. The provisioning verdict cannot
    // come first any more: its repair half has to chown the consent files, and
    // those do not exist until the pre-grant below has written them. What CAN
    // come first is everything decidable from the uids alone — so the two
    // refusals that must leave no trace in the operator's config keep coming
    // before the write, and only `UnprovisionedTarget`, which is a fact about
    // paths cosmon must first write and repair, lands after it. See
    // `demote_provisioning::pre_write_verdict`.
    let pre_write = crate::demote_provisioning::pre_write_verdict(
        running_uid,
        resolve_demote_target(|k| std::env::var(k).ok()),
    );
    if let crate::demote_provisioning::PreWriteVerdict::Refuse(ref reason) = pre_write {
        // Outcome 2: refuse before creating a live worker. Reap the briefing
        // temp file (no spawn will consume+unlink it) so the private briefing
        // never lingers, then surface a typed root-refusal.
        if let Some(ref path) = briefing_file {
            let _ = std::fs::remove_file(path);
        }
        return Err(ClaudeError::RootSpawnRefused(reason.to_string()));
    }
    // Grant-reachability parity (issue #20). A `Demote` has its resources
    // verified inside `decide_for_config`; a `SpawnAsIs` verified nothing, so a
    // worker running as an unprivileged container uid was handed `--add-dir` on
    // a root-owned `.cosmon/` and wedged on EACCES mid-run. Same question, same
    // port, both decisions. Refused here, before a live worker exists — and the
    // briefing temp file is reaped, exactly as the root refusal above does.
    //
    // Answerable this early because an as-is spawn repairs nothing: no chown
    // will change the answer between here and the exec.
    if matches!(pre_write, crate::demote_provisioning::PreWriteVerdict::AsIs) {
        if let Some(blocked) = crate::demote_provisioning::as_is_reachability_refusal(
            running_uid,
            crate::demote_provisioning::demote_config_home(
                std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
                |k| std::env::var(k).ok(),
            )
            .as_deref(),
            std::path::Path::new(&config.work_dir),
            &config.writable_roots,
        ) {
            if let Some(ref path) = briefing_file {
                let _ = std::fs::remove_file(path);
            }
            return Err(ClaudeError::UnreachableResource {
                uid: running_uid,
                resource: format!("{:?}", blocked.resource),
                path: blocked.path,
            });
        }
    }
    // The third door (issue #20). A TUI respawn with no credential boots to a
    // composer reading `Not logged in · Run /login` and reports healthy forever;
    // refuse it here, where no live worker exists, and reap the briefing exactly
    // as the two refusals above do. Scope is the TUI arm only — see
    // [`refuse_tui_without_credentials`] for why the headless arm is exempt.
    //
    // Ordered before the consent pre-grant so a refused dispatch leaves no trace
    // in the operator's Claude Code config.
    if let Err(e) =
        refuse_tui_without_credentials(config, running_uid, &env_lookup, keychain_present)
    {
        if let Some(ref path) = briefing_file {
            let _ = std::fs::remove_file(path);
        }
        return Err(e);
    }

    // Pre-grant Claude Code's two startup consent dialogs for this workdir
    // (issue #20). A resumed worker is not a lesser worker: `cs thaw` and the
    // patrol backstop respawn into the same unseen worktrees and would stop on
    // the same folder-trust question the interactive tackle path pre-grants
    // away. Fail-closed — refuse here, where no live worker exists yet, rather
    // than hand the fleet a pane that looks healthy and answers nothing. See
    // [`crate::claude_trust`].
    //
    // Ordered AFTER all three refusals above on purpose: a dispatch cosmon is
    // about to refuse must not leave a trace in the operator's Claude Code
    // config. And ordered BEFORE the provisioning verdict, because the files it
    // writes are part of what that verdict repairs and judges.
    let consent = match pregrant_consent_for_config(config) {
        Ok(paths) => paths,
        Err(e) => {
            if let Some(ref path) = briefing_file {
                let _ = std::fs::remove_file(path);
            }
            return Err(e);
        }
    };

    // The provisioning verdict, now that everything it must hand over exists: a
    // root dispatcher wrote those two consent files AS ROOT, and a worker that
    // cannot read `.claude.json` does not fail — it replaces it and re-opens
    // the onboarding wizard. The repair and the judgement are one call so the
    // two lists cannot drift apart again.
    let decision = decide_for_config(
        running_uid,
        config,
        vec![consent.config_file, consent.settings_file],
    );
    if let RootSpawnDecision::Refuse { reason } = &decision {
        if let Some(ref path) = briefing_file {
            let _ = std::fs::remove_file(path);
        }
        return Err(ClaudeError::RootSpawnRefused(reason.to_string()));
    }

    let claude_cmd = build_headless_command(config, briefing_file.as_deref(), &decision);

    // ADR-097 / WS-1 — record the spawn attempt *before* the backend
    // call so a crash mid-spawn still leaves a trail. The event uses
    // `pid: 0` because the OS-level process id is not knowable until
    // after the spawn returns; the adapter never lies about a value
    // it cannot measure.
    if let Some(t) = &config.telemetry {
        emit_worker_spawn_attempted(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            &config.work_dir,
            &t.invocation_uuid,
            0,
            config.pre_existing_worker.as_ref(),
        );
    }

    let backend = TmuxBackend::new(&config.socket);
    let outcome = backend
        .spawn_worker(&config.session_name, &config.work_dir, &claude_cmd)
        .map_err(|e| ClaudeError::SpawnFailed(e.to_string()));

    // ADR-097 / WS-1' (delib-20260519-e6db W3 / adversary F1.3) —
    // record the terminal partner of WorkerSpawnAttempted when the
    // backend refused the spawn. Without this event, WS-1 with no
    // WS-5 is indistinguishable from "live but unprobed" and the TLA+
    // invariant I1 (ws1_implies_ws5) is falsified.
    if let (Err(err), Some(t)) = (&outcome, &config.telemetry) {
        emit_worker_spawn_failed(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            &err.to_string(),
        );
    }

    // Security follow-up (task-20260721-7a68): the spawn command self-deletes
    // the briefing once the worker opens it on stdin, but a *failed* spawn may
    // never launch that shell — the private briefing would then persist in
    // temp. Reap it best-effort so the confidentiality guarantee holds even on
    // the failure path.
    if outcome.is_err() {
        if let Some(ref path) = briefing_file {
            let _ = std::fs::remove_file(path);
        }
    }

    outcome
}

/// Kill a Claude session by tmux session name.
///
/// When `telemetry` is `Some`, emits an
/// [`EventV2::AdapterHandleReconciled`](cosmon_core::event_v2::EventV2::AdapterHandleReconciled)
/// recording the handle-release outcome. The event lands on both the
/// success and the failure path — a termination error is recorded as
/// [`AdapterHandleState::ReleasedOrphan`] (the underlying process
/// raced the release).
///
/// # Errors
///
/// Returns [`ClaudeError::KillFailed`] if the session cannot be killed.
pub fn kill_session(
    socket: &str,
    session_name: &str,
    telemetry: Option<&AdapterTelemetry>,
) -> Result<(), ClaudeError> {
    use cosmon_core::transport::TransportBackend;

    let backend = TmuxBackend::new(socket);
    let wid = WorkerId::new(session_name).map_err(|e| ClaudeError::KillFailed(e.to_string()))?;
    let outcome = backend
        .terminate(&wid)
        .map_err(|e| ClaudeError::KillFailed(e.to_string()));

    if let Some(t) = telemetry {
        let released_at = Utc::now();
        let handle_state = if outcome.is_ok() {
            AdapterHandleState::ReleasedClean
        } else {
            AdapterHandleState::ReleasedOrphan
        };
        emit_adapter_handle_reconciled(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            handle_state,
            None,
            released_at,
            0,
        );
    }

    outcome
}

/// Check whether a tmux session is alive.
///
/// Returns `true` if a session with the given name exists on the socket.
///
/// When `telemetry` is `Some`, emits an
/// [`EventV2::AdapterLivenessProbed`](cosmon_core::event_v2::EventV2::AdapterLivenessProbed)
/// with `probe_kind = PaneSignature` recording the verdict. A `true`
/// return becomes `AdapterProbeResult::Alive { evidence: "tmux session
/// exists" }`; a `false` return becomes `AdapterProbeResult::Stuck {
/// reason: "tmux session absent" }`.
///
/// # Errors
///
/// Returns [`ClaudeError::Io`] if the tmux command fails unexpectedly.
pub fn check_alive(
    socket: &str,
    session_name: &str,
    telemetry: Option<&AdapterTelemetry>,
) -> Result<bool, ClaudeError> {
    use cosmon_core::transport::TransportBackend;

    let backend = TmuxBackend::new(socket);
    let wid = WorkerId::new(session_name).map_err(|e| ClaudeError::Io(e.to_string()))?;
    let outcome = backend
        .is_alive(&wid)
        .map_err(|e| ClaudeError::Io(e.to_string()));

    if let (Some(t), Ok(alive)) = (telemetry, &outcome) {
        let probe_result = if *alive {
            AdapterProbeResult::Alive {
                evidence: format!("tmux session {session_name} exists on socket {socket}"),
            }
        } else {
            AdapterProbeResult::Stuck {
                reason: format!("tmux session {session_name} absent on socket {socket}"),
            }
        };
        emit_adapter_liveness_probed(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            AdapterProbeKind::PaneSignature,
            probe_result,
            0,
        );
    }

    outcome
}

/// Read a briefing file and emit
/// [`EventV2::AdapterBriefingConsumed`](cosmon_core::event_v2::EventV2::AdapterBriefingConsumed)
/// recording the seal the adapter observed versus the seal previously
/// recorded for the current step (ADR-097 / WS-4).
///
/// The helper is called by the spawn path when the adapter materialises
/// the worker's initial prompt from `briefing.md`. The observed seal is
/// computed over the bytes the adapter *actually* read; the recorded
/// seal is the value the caller looked up from
/// `MoleculeData::briefing_seals`. Disagreement between the two is the
/// silent-failure mode WS-4 names — a post-seal edit to `briefing.md`
/// that silently reshapes the worker's contract.
///
/// Returns the bytes read so the caller can forward them to the
/// adapter's prompt-construction logic. A read failure surfaces as
/// [`ClaudeError::Io`]; no telemetry is emitted in that case (the
/// briefing was never *consumed*, so the WS-4 event would lie).
///
/// # Errors
///
/// Returns [`ClaudeError::Io`] if the briefing cannot be read.
pub fn consume_briefing(
    briefing_path: &Path,
    recorded_seal: &str,
    telemetry: Option<&AdapterTelemetry>,
) -> Result<Vec<u8>, ClaudeError> {
    let bytes = std::fs::read(briefing_path).map_err(|e| ClaudeError::Io(e.to_string()))?;

    if let Some(t) = telemetry {
        let observed_seal = blake3::hash(&bytes).to_hex().to_string();
        let path_str = briefing_path.to_string_lossy().into_owned();
        emit_adapter_briefing_consumed(
            &t.state_dir,
            &t.mol_id,
            &t.worker_id,
            ADAPTER_NAME,
            &path_str,
            &observed_seal,
            recorded_seal,
            bytes.len() as u64,
            Utc::now(),
        );
    }

    Ok(bytes)
}

/// Build a [`ClaudeSessionConfig`] from common parameters.
///
/// Convenience constructor that maps [`Clearance`] to [`PermissionMode`]
/// and leaves the optional IFBDD telemetry context unset. Callers that
/// want the Worker-Spawn Port events emitted should populate
/// [`ClaudeSessionConfig::telemetry`] after construction or use
/// [`session_config_with_telemetry`].
///
/// # `writable_roots` is empty here — fill it for a real worker
///
/// This constructor cannot resolve the out-of-worktree `.cosmon/` a worker
/// writes on `cs evolve` / `cs complete`: it does not know whether the caller
/// is spawning a fleet worker or a one-off session, and the transport crate
/// has no business walking the caller's filesystem. So it leaves
/// [`ClaudeSessionConfig::writable_roots`] empty, and **every caller that
/// spawns a real worker must fill it** — otherwise the command carries no
/// `--add-dir` and the worker hangs on a permission prompt it cannot answer
/// (COSMON-DEV #20 facet B). `cs thaw` and the patrol backstop both shipped
/// with this gap; they now go through `cosmon_cli::cmd::respawn_session_config`,
/// which resolves the root before constructing. An empty value is correct only
/// for a session with genuinely nothing to write outside its cwd.
#[must_use]
pub fn session_config(
    socket: impl Into<String>,
    session_name: impl Into<String>,
    work_dir: impl AsRef<Path>,
    clearance: Clearance,
    prompt: Option<String>,
) -> ClaudeSessionConfig {
    ClaudeSessionConfig {
        socket: socket.into(),
        session_name: session_name.into(),
        work_dir: work_dir.as_ref().to_string_lossy().into_owned(),
        permission_mode: clearance.into(),
        settings: cosmon_core::worker_argv::WorkerSettings::default(),
        prompt,
        telemetry: None,
        pre_existing_worker: None,
        writable_roots: Vec::new(),
    }
}

/// Build a [`ClaudeSessionConfig`] carrying an IFBDD telemetry context.
///
/// Equivalent to [`session_config`] plus an
/// [`AdapterTelemetry`] attached so the spawn path emits
/// [`EventV2::WorkerSpawnAttempted`](cosmon_core::event_v2::EventV2::WorkerSpawnAttempted)
/// when invoked.
#[must_use]
pub fn session_config_with_telemetry(
    socket: impl Into<String>,
    session_name: impl Into<String>,
    work_dir: impl AsRef<Path>,
    clearance: Clearance,
    prompt: Option<String>,
    telemetry: AdapterTelemetry,
) -> ClaudeSessionConfig {
    let mut config = session_config(socket, session_name, work_dir, clearance, prompt);
    config.telemetry = Some(telemetry);
    config
}

impl From<ClaudeError> for SpawnError {
    fn from(e: ClaudeError) -> Self {
        match e {
            // A root-spawn refusal is a spawn that never happened; it shares
            // the generic spawn-error envelope, which carries the typed reason
            // string.
            // A startup-consent refusal is likewise a spawn that never
            // happened, and carries its own reason string.
            ClaudeError::SpawnFailed(m)
            | ClaudeError::RootSpawnRefused(m)
            | ClaudeError::StartupConsentRefused(m) => Self::SpawnFailed(m),
            ClaudeError::KillFailed(m) => Self::KillFailed(m),
            ClaudeError::Io(m) => Self::Io(m),
            // Same envelope, same reason: a spawn that never happened. Rendered
            // through `Display` so the uid and path reach the operator.
            ref other @ (ClaudeError::UnreachableResource { .. }
            | ClaudeError::LoginCredentialsMissing { .. }) => Self::SpawnFailed(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_command(
        mode: PermissionMode,
        briefing: Option<&str>,
        decision: &RootSpawnDecision,
        roots: &[PathBuf],
    ) -> String {
        let mut config = session_config("test", "worker", ".", Clearance::Write, None);
        config.permission_mode = mode;
        config.writable_roots = roots.to_vec();
        build_headless_command(&config, briefing, decision)
    }
    use cosmon_core::event_v2::{Envelope, EventV2};
    use cosmon_core::id::MoleculeId;
    use std::fs;
    use tempfile::tempdir;

    fn mol() -> MoleculeId {
        MoleculeId::new("task-20260517-0b46").unwrap()
    }

    fn wkr() -> WorkerId {
        WorkerId::new("polecat-aaaa").unwrap()
    }

    fn telemetry(state_dir: &Path) -> AdapterTelemetry {
        AdapterTelemetry::new(mol(), wkr(), state_dir.to_owned(), "uuid-test")
    }

    fn read_envelopes(state_dir: &Path) -> Vec<Envelope> {
        let path = state_dir.join("events.jsonl");
        let raw = fs::read_to_string(&path).unwrap_or_default();
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| Envelope::from_line(l).expect("envelope must parse"))
            .collect()
    }

    /// COSMON-DEV #20 defect ND3, iteration 4 — the transport-side A3 guard,
    /// pinned **at its call site** instead of one level below at the port.
    ///
    /// Before the uid became a parameter, `spawn_claude_session` read
    /// `Uid::effective()` inline, so no test on a non-root box could reach its
    /// root branch: replacing
    /// `demote_provisioning::provision_and_decide_root_spawn` with the bare
    /// `decide_root_spawn` reintroduced A3 with the entire suite green. This
    /// drives uid 0 through the seam against a worktree the demote target
    /// (uid 10001, never the test user) cannot write, and asserts the refusal —
    /// so the recurrence mode A3 is named after cannot come back silently.
    #[test]
    fn transport_root_spawn_refuses_when_the_demote_target_cannot_use_the_worktree() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempdir().unwrap();
        let work_dir = tmp.path().join("worktree");
        fs::create_dir_all(&work_dir).unwrap();
        // Owner-only: uid 10001 is neither owner nor group, so `other` decides
        // and `other` has nothing. The demote is therefore unusable.
        fs::set_permissions(&work_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let config = session_config(
            "cosmon-test-nd3",
            "nd3-never-spawned",
            &work_dir,
            Clearance::Write,
            Some("private briefing that must not reach a wedged worker".to_owned()),
        );

        let err = spawn_claude_session_as(&config, 0)
            .expect_err("a root dispatch whose demote target cannot use the worktree must refuse");
        assert!(
            matches!(err, ClaudeError::RootSpawnRefused(_)),
            "expected a typed root refusal before any live worker, got {err:?}"
        );
    }

    /// Issue #20, the THIRD door — a TUI respawn with no usable credential must
    /// be refused **before** anything is spawned.
    ///
    /// This is the test that fails for the right reason before the fix: with no
    /// credential check on the path, `spawn_claude_session_with` reached
    /// `build_headless_command` and created a live pane that would boot to a
    /// composer reading `Not logged in · Run /login` and report healthy forever.
    /// `prompt: None` is what makes this the TUI arm (`cs thaw` and the patrol
    /// respawn both take it); the env and keychain ports are empty so the verdict
    /// is deterministic on a developer machine whose real keychain *does* hold a
    /// credential.
    #[test]
    fn tui_respawn_without_any_credential_refuses_before_spawning() {
        let tmp = tempdir().unwrap();
        let work_dir = tmp.path().join("worktree");
        fs::create_dir_all(&work_dir).unwrap();
        let socket = "cosmon-test-door3-never-spawned";

        let config = session_config(
            socket,
            "polecat-dddd",
            &work_dir,
            Clearance::Write,
            // TUI: no briefing on stdin, the prompt is pasted afterwards.
            None,
        );

        let err = spawn_claude_session_with(
            &config,
            // The dispatcher's real uid: the two earlier refusals (root policy,
            // grant reachability) read the ambient environment and would fire
            // first on a synthetic uid, masking the door this test is about.
            nix::unistd::Uid::effective().as_raw(),
            // An environment holding neither token nor config dir, but a HOME
            // pointing into the tempdir so the credentials path resolves to
            // somewhere that genuinely has no credentials file.
            |k| (k == "HOME").then(|| tmp.path().to_string_lossy().into_owned()),
            crate::claude_login::no_keychain,
        )
        .expect_err("a credential-less TUI respawn must refuse");

        assert!(
            matches!(err, ClaudeError::LoginCredentialsMissing { .. }),
            "expected a typed login refusal before any live worker, got {err:?}"
        );
        // The remedy has to reach the operator through the error, and must name
        // the belief that cost the reporter time.
        let rendered = err.to_string();
        assert!(rendered.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{rendered}");
        assert!(rendered.contains("ANTHROPIC_API_KEY"), "{rendered}");
        // And no live worker: nothing ever asked tmux for that session.
        assert_eq!(
            check_alive(socket, "polecat-dddd", None).ok(),
            Some(false),
            "the refusal must precede the spawn, not follow it"
        );
    }

    /// The scope half of the third door: a **headless** dispatch is NOT blocked
    /// by the credential check, even with the same empty credential world.
    ///
    /// A `claude -p` with no credential exits with a status, which cosmon already
    /// classifies — it is not a mute hang, and refusing it here would trade one
    /// loud failure for another while adding a way to wrongly block a working
    /// dispatch. Asserted by *cause*: whatever else goes wrong downstream in a
    /// test environment, it must not be the login refusal.
    #[test]
    fn headless_dispatch_is_not_blocked_by_the_credential_check() {
        let tmp = tempdir().unwrap();
        let work_dir = tmp.path().join("worktree");
        fs::create_dir_all(&work_dir).unwrap();

        let config = session_config(
            "cosmon-test-door3-headless",
            "polecat-eeee",
            &work_dir,
            Clearance::Write,
            // Headless: the briefing goes to `claude -p` on stdin.
            Some("a briefing".to_owned()),
        );

        let outcome = spawn_claude_session_with(
            &config,
            nix::unistd::Uid::effective().as_raw(),
            |k| (k == "HOME").then(|| tmp.path().to_string_lossy().into_owned()),
            crate::claude_login::no_keychain,
        );

        assert!(
            !matches!(outcome, Err(ClaudeError::LoginCredentialsMissing { .. })),
            "the headless path must not be refused by the TUI credential check, got {outcome:?}"
        );
        // Whatever pane this may have created in a host with tmux, take it down.
        let _ = kill_session("cosmon-test-door3-headless", "polecat-eeee", None);
    }

    /// Issue #20 point 2 — the grant-reachability parity hole, frozen.
    ///
    /// The tester read the asymmetry as "the non-root path does not pass the
    /// `--add-dir` the demotion path passes". The flag itself has no hole (see
    /// `grant_is_structural_across_permission_modes`); the *question behind it*
    /// did. `--add-dir` grants Claude Code authorization, never OS ownership, so
    /// a worker running as a container's unprivileged uid was handed a
    /// root-owned `.cosmon/`, started, was declared live, and failed EACCES on
    /// its first `cs evolve`. A demote had exactly that verified and refused; a
    /// non-root spawn verified nothing.
    ///
    /// Deterministic without root: the uid is a parameter, so a uid that owns
    /// nothing on any host makes `other` bits decide, and `other` has nothing on
    /// a 0700 dir. Before the fix this call reached `spawn_worker` and returned
    /// `Ok`/`SpawnFailed` from tmux — never a reachability refusal.
    #[test]
    fn transport_non_root_spawn_refuses_an_unreachable_state_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        /// A uid that owns nothing on any test host, so `other` bits decide.
        const FOREIGN: u32 = 4_294_967_000;

        let tmp = tempdir().unwrap();
        let work_dir = tmp.path().join("worktree");
        let state_dir = tmp.path().join("main").join(".cosmon");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        // World-open worktree, owner-only state dir: isolates the assertion to
        // the out-of-worktree grant the worker needs for `cs evolve`.
        fs::set_permissions(&work_dir, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let mut config = session_config(
            "cosmon-test-20",
            "issue20-never-spawned",
            &work_dir,
            Clearance::Write,
            None,
        );
        config.writable_roots = vec![state_dir.clone()];

        let err = spawn_claude_session_as(&config, FOREIGN).expect_err(
            "a worker whose uid cannot write the granted state dir must be refused, not spawned",
        );
        // The *uid* is pinned, the *path* is not: this seam reads the config home
        // from the ambient `CLAUDE_CONFIG_DIR`, which on a developer box is the
        // operator's own 0700 account dir and is therefore itself unreachable by
        // `FOREIGN` — a second true refusal that would race the assertion. Which
        // resource is named is pinned env-free in
        // `demote_provisioning::as_is_refusal_names_the_unreachable_state_dir`.
        match err {
            ClaudeError::UnreachableResource { uid, .. } => assert_eq!(uid, FOREIGN),
            other => {
                panic!("expected a reachability refusal before any live worker, got {other:?}")
            }
        }
    }

    /// The same seam on the ordinary non-root path is byte-identical to
    /// pre-#20: the decision is `SpawnAsIs`, so no provisioning check runs and
    /// no refusal is manufactured for the fleet's normal dispatch.
    #[test]
    fn transport_non_root_spawn_decides_as_is() {
        let tmp = tempdir().unwrap();
        let config = session_config(
            "cosmon-test-nd3",
            "nd3-non-root",
            tmp.path(),
            Clearance::Write,
            None,
        );
        assert_eq!(
            decide_for_config(1000, &config, Vec::new()),
            RootSpawnDecision::SpawnAsIs
        );
    }

    #[test]
    fn test_clearance_to_permission_mode() {
        assert_eq!(PermissionMode::from(Clearance::Read), PermissionMode::Plan);
        assert_eq!(
            PermissionMode::from(Clearance::Write),
            PermissionMode::AcceptEdits
        );
        assert_eq!(
            PermissionMode::from(Clearance::Execute),
            PermissionMode::BypassPermissions
        );
    }

    #[test]
    fn test_permission_mode_display() {
        assert_eq!(PermissionMode::Plan.to_string(), "plan");
        assert_eq!(PermissionMode::AcceptEdits.to_string(), "acceptEdits");
        assert_eq!(
            PermissionMode::BypassPermissions.to_string(),
            "bypassPermissions"
        );
    }

    // -- issue #6 headless spawn: command shape (Jesse Thaler) --

    /// #6.1: the headless command uses `-p` with the briefing on stdin, and
    /// NEVER the removed `--prompt` flag (which dies with
    /// `error: unknown option '--prompt'` on Claude Code v2.x).
    #[test]
    fn headless_command_uses_dash_p_stdin_not_prompt() {
        let cmd = render_command(
            PermissionMode::BypassPermissions,
            Some("/tmp/cosmon-briefing-polecat-42.txt"),
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert_eq!(
            cmd,
            "{ rm -f /tmp/cosmon-briefing-polecat-42.txt; \
             claude --permission-mode bypassPermissions \
             --settings '{\"disableClaudeAiConnectors\":true}' --disallowedTools 'mcp__playwright-extension mcp__claude-in-chrome' -p; } \
             < /tmp/cosmon-briefing-polecat-42.txt"
        );
        assert!(
            !cmd.contains("--prompt"),
            "the removed --prompt flag must never appear: {cmd}"
        );
    }

    /// Security follow-up (task-20260721-7a68): the briefing is self-deleted
    /// while the worker holds it open on stdin. The generated command must
    /// `rm` the briefing path *before* claude and wrap both in a brace group
    /// whose stdin redirect opens the fd first, so the unlink is race-free.
    #[test]
    fn headless_command_self_deletes_briefing_after_open() {
        let cmd = render_command(
            PermissionMode::BypassPermissions,
            Some("/tmp/cosmon-briefing-xyz.txt"),
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert!(
            cmd.starts_with("{ rm -f /tmp/cosmon-briefing-xyz.txt;"),
            "must unlink the briefing inside the group: {cmd}"
        );
        assert!(
            cmd.ends_with("} < /tmp/cosmon-briefing-xyz.txt"),
            "the group's stdin must redirect from the briefing so the fd is \
             opened before the rm: {cmd}"
        );
        // The rm must precede the claude invocation in source order.
        let rm_at = cmd.find("rm -f").expect("rm present");
        let claude_at = cmd.find("claude").expect("claude present");
        assert!(rm_at < claude_at, "rm must come before claude: {cmd}");
    }

    /// A bare TUI spawn (no briefing) omits `-p` entirely — the caller
    /// delivers work via send-keys. This is the current live shape for the
    /// thaw / patrol respawn callers, which pass `prompt: None`.
    #[test]
    fn headless_command_without_briefing_is_bare_tui() {
        let cmd = render_command(
            PermissionMode::AcceptEdits,
            None,
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert_eq!(
            cmd,
            "claude --permission-mode acceptEdits --settings '{\"disableClaudeAiConnectors\":true}' --disallowedTools 'mcp__playwright-extension mcp__claude-in-chrome'"
        );
        assert!(!cmd.contains(" -p"), "no briefing → no -p: {cmd}");
    }

    /// COSMON-DEV #75 residual R2: the tmux path carries the browser-MCP
    /// strip, in **both** arms.
    ///
    /// Not a shape assertion for its own sake. `mcp__claude-in-chrome` and
    /// `mcp__playwright-extension` drive a browser attached to the operator's
    /// desktop; a detached worker that calls into either blocks forever on a
    /// browser that will never answer, which is the mute hang the fleet cannot
    /// tell from healthy work. `cs tackle` and the library executor both strip
    /// them through `cosmon_core::worker_argv`; this path hand-wrote its flags
    /// and stripped nothing, so `cs thaw`, the patrol respawn backstop (the
    /// `None` arm) and every headless briefing delivery (the `Some` arm)
    /// spawned workers holding the deadlock.
    ///
    /// Asserted against the shared constant rather than a literal, so a server
    /// added to the list is covered here with no edit.
    #[test]
    fn both_headless_arms_strip_the_operator_bound_browser_mcps() {
        for briefing in [None, Some("/tmp/cosmon-briefing-badger-7.txt")] {
            let cmd = render_command(
                PermissionMode::BypassPermissions,
                briefing,
                &RootSpawnDecision::SpawnAsIs,
                &[],
            );
            assert!(
                cmd.contains("--disallowedTools"),
                "the strip must be emitted (briefing: {briefing:?}): {cmd}"
            );
            for server in cosmon_core::worker_argv::OPERATOR_BOUND_BROWSER_MCPS {
                assert!(
                    cmd.contains(server),
                    "{server} must be disallowed (briefing: {briefing:?}): {cmd}"
                );
            }
        }
    }

    /// The strip is ONE argv token, so the shell must see one word.
    ///
    /// The value is space-joined (`mcp__a mcp__b`) because Claude Code matches
    /// a bare `mcp__<server>` prefix against every tool that server exposes.
    /// Spliced unquoted into the command string, the shell would split it and
    /// `claude` would read the second server as a positional argument — the
    /// strip half-applied, with no error to notice.
    #[test]
    fn the_browser_strip_survives_the_shell_as_one_word() {
        let cmd = render_command(
            PermissionMode::BypassPermissions,
            None,
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        let joined = cosmon_core::worker_argv::OPERATOR_BOUND_BROWSER_MCPS.join(" ");
        assert!(
            cmd.contains(&format!("--disallowedTools '{joined}'")),
            "a multi-server strip must be quoted as one argument: {cmd}"
        );
    }

    // -- COSMON-DEV #20 facet B: out-of-worktree writable-dir grant --

    /// The deterministic repro that fails for the RIGHT reason before the fix.
    /// A cosmon worker's cwd is its worktree, but the molecule state dir it
    /// must write on `cs evolve` / `cs complete` sits OUTSIDE the worktree in
    /// the main repo's `.cosmon/state/`. Claude Code's `acceptEdits` only
    /// auto-accepts edits inside the cwd, so that write prompts and an
    /// unattended worker hangs. The launched command MUST declare the resolved
    /// dir writable via `--add-dir` (empirically confirmed 2026-07-23 as the
    /// load-bearing fix) — before the fix `writable_roots` was absent from the
    /// struct entirely and no `--add-dir` could be emitted, so a headless
    /// worker could never write out of its worktree.
    #[test]
    fn writable_root_declares_out_of_worktree_state_dir_via_add_dir() {
        let state = PathBuf::from("/Users/op/galaxies/cosmon/.cosmon");
        // Both a bare TUI spawn and a briefing spawn must carry the grant.
        let bare = render_command(
            PermissionMode::AcceptEdits,
            None,
            &RootSpawnDecision::SpawnAsIs,
            std::slice::from_ref(&state),
        );
        assert!(
            bare.contains("--add-dir /Users/op/galaxies/cosmon/.cosmon"),
            "state dir not declared writable in bare spawn: {bare}"
        );
        let briefed = render_command(
            PermissionMode::AcceptEdits,
            Some("/tmp/b.txt"),
            &RootSpawnDecision::SpawnAsIs,
            std::slice::from_ref(&state),
        );
        assert!(
            briefed.contains("--add-dir /Users/op/galaxies/cosmon/.cosmon"),
            "state dir not declared writable in briefing spawn: {briefed}"
        );
    }

    /// The grant also pre-allows the Bash/Edit/Write tools so the *other*
    /// prompt class Jesse Thaler hit (a Bash prompt under `acceptEdits`) never
    /// stalls an unattended worker either.
    #[test]
    fn writable_root_grants_bash_edit_write_tools() {
        let state = PathBuf::from("/main/.cosmon");
        let cmd = render_command(
            PermissionMode::AcceptEdits,
            None,
            &RootSpawnDecision::SpawnAsIs,
            std::slice::from_ref(&state),
        );
        assert!(
            cmd.contains("--allowedTools Bash Edit Write"),
            "Bash/Edit/Write grant missing: {cmd}"
        );
    }

    /// The `--add-dir` grant is emitted **regardless of permission mode** —
    /// like the `IS_SANDBOX` valve it is structural, so a worker demoted from
    /// `bypassPermissions` to a hardened `acceptEdits` posture (task-20260723-
    /// d1f4) never thereby re-breaks its out-of-worktree write.
    #[test]
    fn writable_root_survives_every_permission_mode() {
        let state = PathBuf::from("/main/.cosmon");
        for mode in [
            PermissionMode::Plan,
            PermissionMode::AcceptEdits,
            PermissionMode::BypassPermissions,
        ] {
            let cmd = render_command(
                mode,
                None,
                &RootSpawnDecision::SpawnAsIs,
                std::slice::from_ref(&state),
            );
            assert!(
                cmd.contains("--add-dir /main/.cosmon"),
                "grant dropped under {mode:?}: {cmd}"
            );
        }
    }

    /// A path with an unsafe character is single-quoted (shell round-trip),
    /// and multiple roots each ride the one `--add-dir` (it takes a
    /// space-separated list, verified against `claude --help` 2.1.218).
    #[test]
    fn writable_roots_are_escaped_and_repeatable() {
        let roots = [
            PathBuf::from("/space dir/.cosmon"),
            PathBuf::from("/plain/.cosmon"),
        ];
        let cmd = render_command(
            PermissionMode::AcceptEdits,
            None,
            &RootSpawnDecision::SpawnAsIs,
            &roots,
        );
        assert!(
            cmd.contains("--add-dir '/space dir/.cosmon' /plain/.cosmon"),
            "{cmd}"
        );
    }

    /// Empty `writable_roots` (the absence-default — a bare CI checkout with no
    /// `.cosmon/` ancestor) emits neither `--add-dir` nor `--allowedTools`, so
    /// the command is the bare posture: permission mode and the browser strip,
    /// and nothing the grant would have added.
    #[test]
    fn empty_writable_roots_emit_no_grant() {
        let cmd = render_command(
            PermissionMode::AcceptEdits,
            None,
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert_eq!(
            cmd,
            "claude --permission-mode acceptEdits --settings '{\"disableClaudeAiConnectors\":true}' --disallowedTools 'mcp__playwright-extension mcp__claude-in-chrome'"
        );
        assert!(!cmd.contains("--add-dir"));
        assert!(!cmd.contains("--allowedTools"));
    }

    /// COSMON-DEV #20 / contract-20A: a root dispatcher demotes the worker to
    /// a non-root uid before exec, and NEVER re-arms the old `IS_SANDBOX=1`
    /// root bypass. Reverting the fix (dropping the demotion) re-reds this.
    #[test]
    fn headless_command_demotes_the_worker_under_root() {
        // Stated, not decided: `decide_root_spawn` refuses every root
        // dispatch now (it will not hand a worker the repository's shared
        // objects and refs). This test is about the *command shape* the
        // dormant demote arm produces, so it supplies the decision. See
        // `cosmon_core::root_spawn_policy::decide_root_spawn`.
        let decision = RootSpawnDecision::Demote { to_uid: 10001 };
        let cmd = render_command(PermissionMode::BypassPermissions, None, &decision, &[]);
        assert_eq!(
            cmd,
            "setpriv --reuid 10001 --regid 10001 --clear-groups -- \
             claude --permission-mode bypassPermissions \
             --settings '{\"disableClaudeAiConnectors\":true}' --disallowedTools 'mcp__playwright-extension mcp__claude-in-chrome'",
            "root must demote to a non-root uid: {cmd}"
        );
        assert!(
            !cmd.contains("IS_SANDBOX"),
            "the root path must not re-arm the IS_SANDBOX bypass: {cmd}"
        );
    }

    /// A root dispatcher with a briefing demotes the `claude` invocation
    /// *inside* the self-deleting brace group, not the `rm`.
    #[test]
    fn headless_command_demotes_only_the_binary_with_briefing() {
        // Stated, not decided: `decide_root_spawn` refuses every root
        // dispatch now (it will not hand a worker the repository's shared
        // objects and refs). This test is about the *command shape* the
        // dormant demote arm produces, so it supplies the decision. See
        // `cosmon_core::root_spawn_policy::decide_root_spawn`.
        let decision = RootSpawnDecision::Demote { to_uid: 10001 };
        let cmd = render_command(
            PermissionMode::BypassPermissions,
            Some("/tmp/brief.txt"),
            &decision,
            &[],
        );
        assert!(
            cmd.contains("rm -f /tmp/brief.txt; setpriv --reuid 10001"),
            "the rm runs as root; only the worker binary is demoted: {cmd}"
        );
        assert!(
            cmd.contains("--clear-groups -- claude --permission-mode"),
            "the privilege-drop must wrap the claude binary: {cmd}"
        );
    }

    /// A non-root worker's command is byte-identical to the pre-#20 shape
    /// even under a bypass mode — the common fleet path is untouched.
    #[test]
    fn headless_command_non_root_has_no_sandbox_prefix() {
        let cmd = render_command(
            PermissionMode::BypassPermissions,
            None,
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert!(
            !cmd.contains("IS_SANDBOX"),
            "non-root must not gain an IS_SANDBOX prefix: {cmd}"
        );
        assert!(!cmd.contains("setpriv"), "non-root must not demote: {cmd}");
    }

    /// #6.3: the briefing content rides a file on stdin, never the command
    /// string — so a multi-KB multi-line briefing is never shell-escaped
    /// through the `new-session -> sh -c -> claude` layers. `write_briefing_file`
    /// round-trips the bytes and the built command redirects that exact path.
    #[test]
    fn briefing_travels_on_stdin_not_inline() {
        let briefing = "line one\nline two with 'quotes' and $VARS\n".repeat(200);
        let path = write_briefing_file(&briefing).expect("write succeeds");
        let read_back = std::fs::read_to_string(&path).expect("briefing file readable");
        assert_eq!(read_back, briefing, "briefing bytes must round-trip");

        let cmd = render_command(
            PermissionMode::BypassPermissions,
            Some(&path),
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert!(
            cmd.contains("-p; } < "),
            "must redirect stdin from the file: {cmd}"
        );
        assert!(
            !cmd.contains("line two"),
            "briefing content must never appear in the command string: {cmd}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A briefing-file path with shell-special characters is quoted so both
    /// the `rm` and the redirect survive the outer shell round-trip.
    #[test]
    fn briefing_path_with_spaces_is_quoted() {
        let cmd = render_command(
            PermissionMode::BypassPermissions,
            Some("/tmp/My Dir/brief.txt"),
            &RootSpawnDecision::SpawnAsIs,
            &[],
        );
        assert!(
            cmd.starts_with("{ rm -f '/tmp/My Dir/brief.txt';"),
            "a path with spaces must be single-quoted in the rm: {cmd}"
        );
        assert!(
            cmd.ends_with("} < '/tmp/My Dir/brief.txt'"),
            "a path with spaces must be single-quoted in the redirect: {cmd}"
        );
    }

    /// Security (task-20260721-7a68 finding, `claude.rs:206-227`): the briefing
    /// is created owner-only (`0600`) and with an unpredictable name — never a
    /// guessable `/tmp/cosmon-briefing-<session>-<pid>.txt` an attacker could
    /// pre-create or symlink (TOCTOU), and never world-readable.
    #[cfg(unix)]
    #[test]
    fn briefing_file_is_mode_0600_and_unpredictable() {
        use std::os::unix::fs::PermissionsExt;

        let p1 = write_briefing_file("secret operator context one").expect("write one");
        let p2 = write_briefing_file("secret operator context two").expect("write two");

        let mode = fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "briefing must be owner-only, got {mode:o}");

        assert_ne!(
            p1, p2,
            "successive briefings must get unpredictable distinct paths, not a \
             guessable pid-keyed name: {p1} == {p2}"
        );

        let _ = fs::remove_file(&p1);
        let _ = fs::remove_file(&p2);
    }

    /// Security (task-20260721-7a68 finding, `claude.rs:206-227`): the private
    /// briefing must NOT survive after the worker consumes it. This exercises
    /// the exact shell mechanism the spawn command uses — the group's redirect
    /// opens the fd, `rm` unlinks the name, and the consumer (here `cat`
    /// standing in for `claude`) still reads the full briefing from the open
    /// fd — then asserts the file is gone from temp.
    #[cfg(unix)]
    #[test]
    fn briefing_file_does_not_survive_consumption() {
        let briefing = "SECRET operator context — do not circulate\n".repeat(64);
        let path = write_briefing_file(&briefing).expect("write succeeds");
        assert!(
            Path::new(&path).exists(),
            "briefing exists before consumption"
        );

        // `cat` stands in for the real `claude` binary: identical fd semantics.
        let q = shell_quote(&path);
        let consume = format!("{{ rm -f {q}; cat; }} < {q}");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&consume)
            .output()
            .expect("sh runs");

        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            briefing,
            "consumer must still read the full briefing after the unlink"
        );
        assert!(
            !Path::new(&path).exists(),
            "briefing must not survive consumption: {path}"
        );
    }

    #[test]
    fn test_session_config_builder() {
        let config = session_config(
            "cosmon",
            "test-session",
            "/tmp/work",
            Clearance::Execute,
            Some("hello".to_owned()),
        );
        assert_eq!(config.socket, "cosmon");
        assert_eq!(config.session_name, "test-session");
        assert_eq!(config.work_dir, "/tmp/work");
        assert_eq!(config.permission_mode, PermissionMode::BypassPermissions);
        assert_eq!(config.prompt.as_deref(), Some("hello"));
        assert!(config.telemetry.is_none());
    }

    /// `session_config_with_telemetry` attaches the IFBDD context so the
    /// spawn path emits [`EventV2::WorkerSpawnAttempted`] when invoked.
    #[test]
    fn test_session_config_with_telemetry_attaches_context() {
        let dir = tempdir().unwrap();
        let t = telemetry(dir.path());
        let config = session_config_with_telemetry(
            "cosmon",
            "test-session",
            "/tmp/work",
            Clearance::Execute,
            None,
            t.clone(),
        );
        assert!(config.telemetry.is_some());
        assert_eq!(config.telemetry.as_ref().unwrap().mol_id, t.mol_id);
    }

    /// ADR-097 WS-4 — `consume_briefing` emits an
    /// `AdapterBriefingConsumed` event with the observed seal computed
    /// from the bytes it actually read, separate from the recorded seal
    /// the caller supplied. Disagreement is what the audit looks for.
    #[test]
    fn consume_briefing_emits_event_with_observed_and_recorded_seal() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path();
        let briefing_path = state_dir.join("briefing.md");
        fs::write(&briefing_path, b"hello world").unwrap();

        let t = telemetry(state_dir);
        let bytes = consume_briefing(&briefing_path, "deadbeef", Some(&t)).expect("read succeeds");
        assert_eq!(bytes, b"hello world");

        let envelopes = read_envelopes(state_dir);
        let consumed = envelopes
            .iter()
            .find_map(|e| match &e.event {
                EventV2::AdapterBriefingConsumed {
                    briefing_seal_observed,
                    briefing_seal_recorded,
                    bytes_read,
                    ..
                } => Some((
                    briefing_seal_observed.clone(),
                    briefing_seal_recorded.clone(),
                    *bytes_read,
                )),
                _ => None,
            })
            .expect("AdapterBriefingConsumed event emitted");
        let expected = blake3::hash(b"hello world").to_hex().to_string();
        assert_eq!(consumed.0, expected);
        assert_eq!(consumed.1, "deadbeef");
        assert_eq!(consumed.2, 11);
    }

    /// `consume_briefing` without telemetry must not write any event —
    /// preserves today's behaviour for callers that have not yet
    /// adopted the IFBDD context.
    #[test]
    fn consume_briefing_without_telemetry_emits_nothing() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path();
        let briefing_path = state_dir.join("briefing.md");
        fs::write(&briefing_path, b"silent").unwrap();

        let _ = consume_briefing(&briefing_path, "deadbeef", None).expect("read succeeds");

        let envelopes = read_envelopes(state_dir);
        assert!(
            envelopes
                .iter()
                .all(|e| !matches!(e.event, EventV2::AdapterBriefingConsumed { .. })),
            "no telemetry context → no event"
        );
    }

    /// Galileo §2.1 audit-query negative test — a `claude` adapter call
    /// path that does *not* go through `consume_briefing` leaves the
    /// audit-query for `AdapterBriefingConsumed` returning empty.
    /// That empty match is the WS-4 silent-failure signal.
    #[test]
    fn missing_consume_briefing_yields_empty_audit_match() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path();
        // Emit some other Worker-Spawn Port event to ensure the file
        // exists with at least one envelope — the audit query must
        // still return empty for the missing variant.
        emit_worker_spawn_attempted(
            state_dir,
            &mol(),
            &wkr(),
            ADAPTER_NAME,
            "/tmp/wt",
            "uuid",
            0,
            None,
        );

        let envelopes = read_envelopes(state_dir);
        let consumed_count = envelopes
            .iter()
            .filter(|e| matches!(e.event, EventV2::AdapterBriefingConsumed { .. }))
            .count();
        assert_eq!(
            consumed_count, 0,
            "WS-4 detection: missing consume_briefing → empty audit match"
        );
    }
}

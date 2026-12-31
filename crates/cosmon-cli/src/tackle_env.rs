// SPDX-License-Identifier: AGPL-3.0-only

//! Env-propagation helpers used by `cs tackle` when assembling the
//! command string handed to the tmux backend for a `claude` worker.
//!
//! # Multi-account Claude support (`CLAUDE_CONFIG_DIR`)
//!
//! Resolution order for the Claude config directory:
//!
//! 1. **`cb next`** — if the `cb` binary is on PATH and exits 0, its
//!    stdout (trimmed) is treated as an email address. The config dir
//!    becomes `~/.claude-accounts/<email>/`. This integrates the
//!    round-robin account balancer without requiring the operator to
//!    pre-export `CLAUDE_CONFIG_DIR`.
//! 2. **`CLAUDE_CONFIG_DIR` env var** — fallback when `cb` is absent or
//!    returns non-zero. Preserves backward compat with `claude-account`
//!    and `pizzaiolo`.
//! 3. **Neither** — no prefix emitted; Claude uses its default config.
//!
//! Without explicit propagation the variable is **silently dropped** at
//! the tmux boundary: a long-lived cosmon tmux server captures the env
//! it was spawned with, and every subsequent `new-session` inherits the
//! **server's** snapshot — not the client's.
//!
//! [`build_claude_command`] threads the resolved value through the same
//! `VAR=value cmd` mechanism already used for `COSMON_MOL_DIR` and
//! `COSMON_PARENT_MOL_ID`.
//!
//! See `crates/cosmon-transport/src/tmux.rs` for why the variable does
//! not propagate by default through `tmux new-session`, and
//! `docs/architectural-invariants.md` §8m (multi-account adapter env)
//! for the structural rule this helper enforces.

use std::fmt::Write as _;

use cosmon_core::pilot_env::PilotVar;
use cosmon_core::root_spawn_policy::{demotion_command_prefix, RootSpawnDecision};

/// MCP servers that drive a **browser attached to the operator's
/// desktop** and therefore can never respond inside a headless fleet
/// worker.
///
/// Re-exported from [`cosmon_core::worker_argv::OPERATOR_BOUND_BROWSER_MCPS`],
/// which is where the list lives now that both dispatch paths render the same
/// launch posture (COSMON-DEV #75). The alias is kept because the constant is
/// public API of this module and is asserted against by name in the tests that
/// pinned the headless deadlock fix (`task-20260704-f153`).
pub use cosmon_core::worker_argv::OPERATOR_BOUND_BROWSER_MCPS;

/// Shell-quote a string for safe embedding in a `VAR=value cmd`
/// expression. Mirrors `TmuxBackend::shell_quote` (which is module-
/// private to `cosmon-transport`) so the cosmon-cli side can quote
/// without taking a dependency on that internal helper.
///
/// Safe characters are returned verbatim; anything else is wrapped in
/// single quotes with embedded single quotes escaped as `'\''` (the
/// standard POSIX dance). A path with spaces, `$`, or quotes survives
/// the outer shell round-trip without losing or gaining tokens.
#[must_use]
pub fn shell_quote(s: &str) -> String {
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

/// Resolve `CLAUDE_CONFIG_DIR` by trying `cb next` first, then the env.
///
/// Resolution chain:
/// 1. `cb_runner()` — calls `cb next`; on success returns the email and
///    we derive `~/.claude-accounts/<email>/`.
/// 2. `env_lookup("CLAUDE_CONFIG_DIR")` — direct env override (backward
///    compat with `claude-account` / `pizzaiolo`).
/// 3. `None` — neither source produced a value; no prefix emitted.
///
/// Both `cb_runner` and `env_lookup` are injectable for testing.
pub fn resolve_claude_config_dir<C, F>(cb_runner: C, env_lookup: &F) -> Option<String>
where
    C: FnOnce() -> Option<String>,
    F: Fn(&str) -> Option<String>,
{
    if let Some(email) = cb_runner() {
        let trimmed = email.trim();
        if !trimmed.is_empty() {
            let home = env_lookup("HOME").unwrap_or_else(|| "/tmp".to_owned());
            return Some(format!("{home}/.claude-accounts/{trimmed}/"));
        }
    }
    env_lookup(PilotVar::ClaudeConfigDir.name()).filter(|v| !v.is_empty())
}

/// Whether the `cb next` probe should be suppressed entirely.
///
/// True when `COSMON_API_REQUEST=1` — the adapter-driven request path
/// running inside a tenant container where the host-side `cb`
/// (claude-reservoir) binary is absent. Probing there only yields a
/// misleading failed-exec trail; suppressing it is pure noise reduction
/// (the probe already returns `None` on a missing `cb`). `env_lookup`
/// is injected so the predicate is unit-testable without mutating the
/// process environment.
fn cb_probe_suppressed<F>(env_lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup("COSMON_API_REQUEST").as_deref() == Some("1")
}

/// Run `cb next` as a subprocess; return `Some(email)` on exit 0.
///
/// Returns `None` when:
/// - `COSMON_API_REQUEST=1` — the adapter-driven request path. `cb`
///   (claude-reservoir) is a host-side tool absent from tenant
///   containers; probing for it there only produces a misleading
///   failed-exec trail in strace and a noisy spawn attempt. The probe
///   already degrades gracefully via `.output().ok()?`, so skipping it
///   is a pure noise-reduction, not a behaviour change.
/// - `cb` is not on PATH (spawn fails)
/// - `cb next` exits non-zero
/// - stdout is empty after trimming
#[must_use]
pub fn run_cb_next() -> Option<String> {
    if cb_probe_suppressed(|k| std::env::var(k).ok()) {
        return None;
    }
    let output = std::process::Command::new("cb")
        .arg("next")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let email = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if email.is_empty() {
        None
    } else {
        Some(email)
    }
}

/// The role a session plays in the spawn hierarchy.
///
/// Propagated as the `CB_SESSION_ROLE` env var across `cs tackle`
/// boundaries. A broker orchestrates other molecules; a worker
/// executes leaf work. The guard layer uses this to prevent brokers
/// from being recursively spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// Session orchestrates other molecules (e.g. `cs run`, patrol).
    Broker,
    /// Session executes leaf work (standard `cs tackle` worker).
    Worker,
}

impl SessionRole {
    /// Parse from the `CB_SESSION_ROLE` env var value.
    #[must_use]
    pub fn from_env(s: &str) -> Option<Self> {
        match s {
            "broker" => Some(Self::Broker),
            "worker" => Some(Self::Worker),
            _ => None,
        }
    }

    /// Env-var representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Broker => "broker",
            Self::Worker => "worker",
        }
    }
}

/// Resolve the current spawn depth from `CB_DEPTH` env.
///
/// Returns 0 when the variable is absent or unparseable (root session).
#[must_use]
pub fn resolve_depth<F>(env_lookup: &F) -> u32
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup("CB_DEPTH")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Resolve the current session role from `CB_SESSION_ROLE` env.
#[must_use]
pub fn resolve_session_role<F>(env_lookup: &F) -> Option<SessionRole>
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup("CB_SESSION_ROLE").and_then(|v| SessionRole::from_env(&v))
}

/// Assemble the shell command string passed to
/// `TransportBackend::spawn_worker` for a `claude` adapter worker.
///
/// The env-prefix block is built in this order: optional
/// `CLAUDE_CONFIG_DIR` (resolved via [`resolve_claude_config_dir`]),
/// optional `ANTHROPIC_MODEL` (model pin pass-through, see below),
/// then `CB_SESSION_ROLE=worker`, `CB_DEPTH=<parent+1>`, and the
/// always-present `COSMON_MOL_DIR` and `COSMON_PARENT_MOL_ID`. The
/// final command is
/// `<env> exec <claude_bin> --permission-mode <perm_mode> [--settings <file-or-json>] --disallowedTools '…' 2> <stderr>`,
/// where the `--disallowedTools` fragment removes the operator-bound
/// browser MCP servers (see [`OPERATOR_BOUND_BROWSER_MCPS`]) that would
/// otherwise deadlock a headless worker. The explicit `exec` makes the worker
/// the tmux pane's foreground program under Bash even though stderr is
/// redirected; `cs whisper` uses that foreground identity as a fail-closed
/// delivery guard.
///
/// # Model pin pass-through (avatar-surface D1)
///
/// When `ANTHROPIC_MODEL` is present (non-empty) in the `cs tackle`
/// process env, it is re-emitted as a command prefix so it survives
/// the tmux boundary (same silent-drop mechanics as
/// `CLAUDE_CONFIG_DIR` above) and reaches the worker `claude`, which
/// reads it as its model setting. The variable is set by the
/// rpp-adapter's subprocess envelope from the instance-config key
/// `claude_model` (`rpp.toml`) — this helper carries the value
/// **opaquely**: no model-id literal lives here, and a host-side
/// operator can equally pin a model by exporting the variable before
/// `cs tackle`. Absent or empty → no prefix; the claude CLI resolves
/// its own default.
///
/// The same value is also rendered as `--model <id>` by the shared launch
/// builder (issue #81 point 2), which is the channel the in-process
/// dispatch path carries it on. Both carriers name the one model the
/// caller decided; `--model` is the one Claude Code ranks first.
///
/// `env_lookup` is a pure function so the helper can be unit-tested
/// without manipulating the process environment (which would race
/// other tests). Production callers pass `|k| std::env::var(k).ok()`.
///
/// `cb_runner` is a closure that attempts to call `cb next` and returns
/// `Some(email)` on success. Production callers pass [`run_cb_next`].
///
/// # `IS_SANDBOX` pass-through
///
/// When `env_lookup("IS_SANDBOX")` yields a non-empty value it is re-emitted
/// as a command prefix (value-agnostic, like the model pin) so an
/// operator-exported value survives the tmux boundary. Absent → no prefix.
/// The root path is **no longer** handled by forcing this variable to preserve
/// a root worker — see the root-spawn policy below, which demotes the worker to
/// a non-root uid instead (COSMON-DEV #20 / contract-20A).
///
/// # Root-spawn policy (COSMON-DEV #20 / contract-20A)
///
/// `decision` is the [`RootSpawnDecision`] the caller resolved *before* this
/// function — and, for a [`Refuse`](RootSpawnDecision::Refuse), before any live
/// worker could exist. On [`Demote`](RootSpawnDecision::Demote) the
/// [`demotion_command_prefix`] is composed **at the binary token**, in the same
/// `format!` that emits the binary, exactly as
/// `cosmon_transport::claude::build_headless_command` does.
///
/// That structural composition is the fix, not a detail. The predecessor
/// spliced the prefix into the already-assembled string with
/// `replacen("{claude_bin} --permission-mode", …, 1)`, on the documented but
/// unenforced assumption that the anchor was unique. It is not: every value in
/// the env prefix ahead of the binary is caller-influenced, and `replacen`
/// matches **inside** shell quotes. A `CLAUDE_CONFIG_DIR` (or `ANTHROPIC_MODEL`,
/// `IS_SANDBOX`, or the molecule state path) carrying that token sequence put
/// the privilege drop inside a quoted value — inert — and the real `claude`
/// exec'd as uid 0 with no error, no event, no log line: contract-20A's
/// forbidden third outcome, silently. Reproduced by two independent reviewers
/// (task-20260723-d66d F1, task-20260723-7e12 F2) and pinned by
/// `demotion_wraps_the_real_binary_despite_hostile_env_values`. Composing at
/// the token makes the collision unreachable by construction: there is no
/// search, so there is nothing to divert.
///
/// [`SpawnAsIs`](RootSpawnDecision::SpawnAsIs) — the entire non-root fleet path
/// — emits no prefix, leaving the command byte-identical to pre-#20.
///
/// # Out-of-worktree writable-dir grant (COSMON-DEV #20 facet B)
///
/// `writable_roots` lists directories the worker must be allowed to **write**
/// beyond its worktree cwd — in practice the main repo's out-of-worktree
/// `.cosmon/` (which holds `state/`, the fleet lock, and `events.jsonl` the
/// worker writes on `cs evolve` / `cs complete`). Under `acceptEdits` only
/// writes **inside** the cwd auto-accept, so an out-of-worktree write to the
/// molecule state dir trips a permission prompt an unattended worker cannot
/// answer — the container hang Jesse Thaler reported.
///
/// `acceptEdits` is reached by `cs thaw` and the patrol respawn backstop, which
/// map a worker's `Clearance::Write` onto it; the interactive `cs tackle
/// --adapter claude` path runs under `bypassPermissions`
/// (`cs tackle`'s own `default_permission_mode`) unless the operator passes
/// `--permission-mode`. An earlier revision of this comment said `tackle` itself
/// ran under `acceptEdits`; it never did, and the claim was quoted back to us as
/// evidence in issue #20. The grant is emitted for **every** mode anyway (see
/// below), so the fix does not depend on which of them a given path picks.
/// Each root is declared writable via Claude Code's first-class
/// `--add-dir <DIR>` flag (empirically confirmed 2026-07-23 as the fix), plus
/// a `--allowedTools Bash Edit Write` grant for the Bash prompt class. This
/// mirrors the codex adapter's `--add-dir` fix (`build_codex_command`).
/// **Structural**, like the `IS_SANDBOX` valve: emitted regardless of
/// permission mode so a worker demoted to a hardened `acceptEdits` posture
/// (the non-root root-spawn policy above) never thereby
/// re-breaks its own completion write. Empty (a bare checkout with no
/// resolvable `.cosmon/`) emits nothing and leaves the command byte-identical
/// to the pre-fix shape.
// Eight parameters, one over clippy's threshold. The eighth is `decision`, and
// bundling it into a struct is exactly what must NOT happen: the whole point of
// threading it here is that the privilege drop is composed by the same code
// that emits the binary token, in one place, with no intermediate
// representation a later caller could forget to apply. The predecessor's
// separate `apply_root_spawn_policy` step was the smaller argument list — and
// the security hole. See the root-spawn-policy section above.
#[allow(clippy::too_many_arguments)]
pub fn build_claude_command<C, F>(
    mol_dir_str: &str,
    parent_id_str: &str,
    claude_bin: &str,
    perm_mode: &str,
    writable_roots: &[std::path::PathBuf],
    decision: &RootSpawnDecision,
    settings: Option<&cosmon_core::worker_argv::WorkerSettings>,
    harness_args: &[String],
    cb_runner: C,
    env_lookup: F,
) -> String
where
    C: FnOnce() -> Option<String>,
    F: Fn(&str) -> Option<String>,
{
    let mut prefix = String::new();
    if let Some(value) = resolve_claude_config_dir(cb_runner, &env_lookup) {
        push_pilot_var(&mut prefix, PilotVar::ClaudeConfigDir, &value);
    }
    // Model pin pass-through (avatar-surface D1) — value-agnostic
    // re-emission across the tmux boundary; see the doc comment.
    let model = env_lookup(PilotVar::AnthropicModel.name()).filter(|v| !v.is_empty());
    if let Some(model) = &model {
        push_pilot_var(&mut prefix, PilotVar::AnthropicModel, model);
    }
    // Root-under-bypassPermissions escape valve (task-20260720-18bb / BUG #6).
    // Claude Code v2.x refuses `--permission-mode bypassPermissions` (and
    // `--dangerously-skip-permissions`) when the process euid is 0, printing
    // "cannot be used with root/sudo privileges for security reasons" to
    // stderr and calling `process.exit(1)` — verified against the shipped
    // 2.1.215 binary, whose guard is literally
    //   process.getuid()===0 && process.env.IS_SANDBOX!=="1" && !CLAUDE_CODE_BUBBLEWRAP
    // A worker that exits at spawn never reaches its composer, so the tmux
    // send-keys briefing lands in a dead pane — the "runtime hang" the tester
    // reported. `IS_SANDBOX=1` is Claude Code's own documented bypass for the
    // check; the caller sets it (via `env_lookup`) ONLY when the worker will
    // run as root under a bypass mode, so the common non-root fleet path is
    // byte-identical. Re-emitted value-agnostically across the tmux boundary,
    // exactly like the model pin above (the tmux server freezes its env at
    // startup and drops later shell overrides).
    if let Some(sandbox) = env_lookup(PilotVar::IsSandbox.name()).filter(|v| !v.is_empty()) {
        push_pilot_var(&mut prefix, PilotVar::IsSandbox, &sandbox);
    }
    // Gödel self-reference guards: propagate role and depth.
    // Spawned workers always inherit role=worker and depth=parent+1.
    let child_depth = resolve_depth(&env_lookup) + 1;
    push_pilot_var(&mut prefix, PilotVar::SessionRole, "worker");
    push_pilot_var(&mut prefix, PilotVar::Depth, &child_depth.to_string());
    // Capture the grand-child's stderr to `<mol_dir>/worker.stderr` (C2,
    // delib-20260614-98f2). The worker `claude` is a detached grand-child
    // — `cs tackle` spawns it via tmux and returns; nobody is left holding
    // its stderr, so a crash backtrace or the model-unavailable error
    // (`isApiErrorMessage`, observed 2026-06-12) vanishes and the forensic
    // pass has to scrape `~/.claude/projects/*.jsonl` instead. Redirecting
    // ONLY fd 2 leaves stdout (the TUI the readiness probe captures via
    // `capture-pane`) untouched — claude renders its interface to stdout,
    // so the `❯`-prompt liveness check still sees it. `>` truncates per
    // spawn so the file is the post-mortem of *this* worker, not a pileup.
    let worker_stderr = shell_quote(&format!("{mol_dir_str}/worker.stderr"));
    // The worker's launch posture — permission mode, the out-of-worktree
    // writable grant, the receipt overlay, the harness pins and the
    // browser-MCP strip — comes from the ONE builder both dispatch paths
    // render (COSMON-DEV #75). This path turns those tokens back into a shell
    // string by quoting each one; the in-process path hands the same tokens to
    // `execve`. Neither owns the list, so a flag added for one is carried by
    // the other by construction.
    // The model rides the argv as well as the env (issue #81 point 2): the
    // in-process path has no env channel, so the shared builder carries it,
    // and `--model` outranks any `ANTHROPIC_MODEL` the worker might inherit.
    let launch = cosmon_core::worker_argv::ClaudeLaunch::new(perm_mode)
        .with_model(model.as_deref())
        .with_writable_roots(writable_roots)
        .with_settings(settings)
        .with_harness_args(harness_args);
    let flags = launch
        .render()
        .iter()
        .map(|token| shell_quote(token))
        .collect::<Vec<_>>()
        .join(" ");
    // Privilege-drop prefix, composed AT the binary token (never spliced into
    // an assembled string — see the doc comment). Empty for the non-root path
    // and, defensively, for a `Refuse` the caller must have intercepted.
    let demote = match decision {
        RootSpawnDecision::Demote { to_uid } => demotion_command_prefix(*to_uid),
        RootSpawnDecision::SpawnAsIs | RootSpawnDecision::Refuse { .. } => String::new(),
    };
    // Both molecule identifiers are shell-quoted like every other value in the
    // prefix. `shell_quote` returns a safe path verbatim, so an ordinary state
    // path keeps the command byte-identical; a path carrying a space or a
    // shell metacharacter stops being an injection surface.
    for (name, value) in cosmon_transport::spawn::molecule_environment(
        Some(std::path::Path::new(mol_dir_str)),
        Some(parent_id_str),
    ) {
        let _ = write!(prefix, "{name}={} ", shell_quote(&value));
    }
    // ADR-080 §3.5 hand-off. `COSMON_API_REQUEST=1` means "this process IS
    // the network request"; a tmux worker is not — it is the tenant's own
    // machinery, and its entire job is `cs evolve` / `cs complete`, both on
    // the operator-only closed list. `cs` now refuses those under the
    // envelope (the §3.5 second lock), so a worker that inherited the marker
    // would die on its first step.
    //
    // It can inherit it: the tmux server freezes its environment at startup,
    // and in a per-tenant container that server is started by the first
    // `cs tackle` the adapter spawns — with the marker set. Emitting the
    // neutralised value here makes the worker's posture deterministic
    // instead of a function of who happened to start tmux.
    //
    // This drops no confinement. `cs tackle` never pushed an egress variable
    // onto the tmux path, and the exposed-host decision the marker feeds
    // (`egress_launch_is_exposed` → fail-closed refusal) has already been
    // taken, in this process, *before* this command is built: an exposed
    // dispatch that could not be kernel-enforced never reaches a spawn.
    if cosmon_core::api_envelope::envelope_active(&env_lookup) {
        push_pilot_var(&mut prefix, PilotVar::ApiRequest, "");
    }
    // Briefing-receipt overlay (`--settings`) and the harness settings
    // (ADR-177 / issue #65) are rendered by the shared builder above — see
    // `cosmon_core::worker_argv::ClaudeLaunch` for why each is additive and
    // why an absent one leaves the command byte-identical to the shape that
    // predates it.
    format!("{prefix}exec {demote}{claude_bin} {flags} 2> {worker_stderr}")
}

/// Append one `NAME=value ` pair to the env prefix, taking the name from the
/// [`PilotVar`] manifest and shell-quoting the value.
///
/// These names and the shared molecule environment come from [`PilotVar`],
/// which makes the manifest a *producer* list rather than a copy: a new pilot
/// variable has to be declared in [`PilotVar`] to be emitted at all, and
/// everything declared there is stripped by the gate boundary
/// (`scripts/no-pilot-env.sh`). See `cosmon_core::pilot_env` for why that
/// closure, and not a hand-maintained denylist, is the protection against the
/// variable nobody has invented yet.
fn push_pilot_var(prefix: &mut String, var: PilotVar, value: &str) {
    prefix.push_str(var.name());
    prefix.push('=');
    prefix.push_str(&shell_quote(value));
    prefix.push(' ');
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real tmux server used by a test must not outlive that test, including
    /// when an assertion panics.
    struct TmuxServerGuard(String);

    impl Drop for TmuxServerGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .status();
        }
    }

    /// Compile a silent, blocking worker stub at `path`.
    ///
    /// A script would make `pane_current_command` report its interpreter, so
    /// this fixture is a real executable whose basename is the adapter
    /// program name. It accepts and ignores every launch flag.
    fn compile_worker_stub(path: &std::path::Path) {
        use std::io::Write as _;
        use std::process::Stdio;

        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let mut child = std::process::Command::new(rustc)
            .args(["--crate-name", "cosmon_worker_stub", "-o"])
            .arg(path)
            .arg("-")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap_or_else(|err| panic!("spawn rustc for worker stub: {err}"));
        child
            .stdin
            .as_mut()
            .unwrap_or_else(|| panic!("rustc worker-stub stdin was not piped"))
            .write_all(b"fn main() { std::thread::sleep(std::time::Duration::from_secs(30)); }\n")
            .unwrap_or_else(|err| panic!("write worker stub source: {err}"));
        let status = child
            .wait()
            .unwrap_or_else(|err| panic!("wait for worker-stub rustc: {err}"));
        assert!(status.success(), "worker-stub rustc failed: {status}");
    }

    /// Issue #154 RED: Bash retains the pane foreground slot when the final
    /// simple command has a stderr redirect. Run the exact rendered command
    /// under `bash -c` in a real tmux pane and assert the observable property
    /// `cs whisper` relies on: the foreground command is the worker program.
    #[test]
    fn bash_tmux_observes_worker_program_for_rendered_command() {
        let temp = tempfile::tempdir().unwrap_or_else(|err| panic!("create tempdir: {err}"));
        let worker = temp.path().join("claude");
        compile_worker_stub(&worker);

        let command = build_claude_command(
            temp.path()
                .to_str()
                .unwrap_or_else(|| panic!("tempdir path is not UTF-8")),
            "task-test",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_else(|err| panic!("system clock precedes Unix epoch: {err}"))
            .as_nanos();
        let socket = format!("cosmon-tackle-env-{}-{nonce}", std::process::id());
        let session = "rendered-command";
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(temp.path().to_path_buf())
                .chain(std::env::split_paths(&inherited_path)),
        )
        .unwrap_or_else(|err| panic!("assemble worker-stub PATH: {err}"));

        let spawned = std::process::Command::new("tmux")
            .args(["-L", &socket, "new-session", "-d", "-s", session])
            .arg("bash")
            .arg("-c")
            .arg(&command)
            .env("PATH", path)
            .status()
            .unwrap_or_else(|err| panic!("spawn real tmux pane: {err}"));
        assert!(spawned.success(), "tmux new-session failed: {spawned}");
        let _guard = TmuxServerGuard(socket.clone());

        let mut observed = String::new();
        for _ in 0..50 {
            let output = std::process::Command::new("tmux")
                .args([
                    "-L",
                    &socket,
                    "display-message",
                    "-p",
                    "-t",
                    session,
                    "#{pane_current_command}",
                ])
                .output()
                .unwrap_or_else(|err| panic!("query pane_current_command: {err}"));
            if output.status.success() {
                observed = String::from_utf8(output.stdout)
                    .unwrap_or_else(|err| panic!("pane_current_command is not UTF-8: {err}"))
                    .trim()
                    .to_owned();
                if observed == "claude" {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(
            observed, "claude",
            "the rendered worker command must replace bash in the tmux pane"
        );
    }

    /// COSMON-DEV #75 parity guard: everything between the binary token and
    /// the stderr redirect is EXACTLY the shared builder's tokens, quoted.
    ///
    /// This is the clause the defect was an instance of. `cs tackle` and the
    /// in-process library executor used to assemble their flags independently,
    /// so the library one could be — and was — empty while this one was
    /// complete. Re-hardcoding a flag here, or dropping one, breaks this
    /// equality rather than silently re-opening the drift.
    #[test]
    fn the_shell_command_carries_exactly_the_shared_launch_tokens() {
        let roots = vec![std::path::PathBuf::from("/repo/.cosmon")];
        let overlay = std::path::PathBuf::from("/run/receipts/w/settings.json");
        let settings = cosmon_core::worker_argv::WorkerSettings::default()
            .write_overlay(serde_json::json!({}), |_| Ok::<_, ()>(overlay))
            .unwrap();
        let harness = vec!["--fallback-model".to_owned(), "sonnet".to_owned()];
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260917-1b1a",
            "claude",
            "bypassPermissions",
            &roots,
            &RootSpawnDecision::SpawnAsIs,
            Some(&settings),
            &harness,
            cb_absent,
            |_| None,
        );
        let expected = cosmon_core::worker_argv::ClaudeLaunch::new("bypassPermissions")
            .with_writable_roots(&roots)
            .with_settings(Some(&settings))
            .with_harness_args(&harness)
            .render()
            .iter()
            .map(|t| shell_quote(t))
            .collect::<Vec<_>>()
            .join(" ");
        let flags = cmd
            .split_once("claude ")
            .and_then(|(_, rest)| rest.split_once(" 2> "))
            .map(|(flags, _)| flags.to_owned())
            .unwrap_or_else(|| panic!("unrecognised command shape: {cmd}"));
        assert_eq!(
            flags, expected,
            "the shell path must render the shared launch tokens and nothing \
             else: {cmd}"
        );
    }

    /// Helper: a `cb_runner` that always fails (simulates cb absent).
    fn cb_absent() -> Option<String> {
        None
    }

    #[test]
    fn no_claude_config_dir_yields_unchanged_command() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260522-62c3",
            "/usr/local/bin/claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert_eq!(
            cmd,
            "CB_SESSION_ROLE=worker CB_DEPTH=1 \
             COSMON_MOL_DIR=/tmp/state/mol-X \
             COSMON_PARENT_MOL_ID=task-20260522-62c3 \
             exec /usr/local/bin/claude --permission-mode bypassPermissions \
             --settings '{\"disableClaudeAiConnectors\":true}' --disallowedTools 'mcp__playwright-extension mcp__claude-in-chrome' \
             2> /tmp/state/mol-X/worker.stderr"
        );
        assert!(!cmd.contains("CLAUDE_CONFIG_DIR"));
    }

    // -- COSMON-DEV #20 facet B: out-of-worktree writable-dir grant --

    /// The deterministic repro that fails for the RIGHT reason before the fix.
    /// A cosmon worker's cwd is its worktree, but the molecule state dir it
    /// writes on `cs evolve` / `cs complete` sits OUTSIDE the worktree in the
    /// main repo's `.cosmon/`. The interactive TUI's `acceptEdits` only
    /// auto-accepts edits inside the cwd, so that write prompts and an
    /// unattended worker hangs (the root-container hang Jesse Thaler reported).
    /// The launched command MUST declare the resolved dir writable via
    /// `--add-dir` and grant Bash — before the fix `build_claude_command` took
    /// no writable roots and emitted neither, so the worker could never write
    /// out of its worktree unattended.
    #[test]
    fn writable_root_declares_out_of_worktree_state_dir_and_grants_bash() {
        let state = std::path::PathBuf::from("/Users/op/galaxies/cosmon/.cosmon");
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260723-2aa4",
            "claude",
            "acceptEdits",
            std::slice::from_ref(&state),
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(
            cmd.contains("--add-dir /Users/op/galaxies/cosmon/.cosmon"),
            "state dir not declared writable: {cmd}"
        );
        assert!(
            cmd.contains("--allowedTools Bash Edit Write"),
            "Bash/Edit/Write grant missing: {cmd}"
        );
    }

    /// The grant is **structural** — emitted regardless of permission mode, so
    /// a worker demoted from `bypassPermissions` to a hardened `acceptEdits`
    /// posture (task-20260723-d1f4) never thereby re-breaks its out-of-worktree
    /// write. A path with a space is single-quoted for the shell round-trip.
    #[test]
    fn writable_root_survives_modes_and_is_shell_escaped() {
        let state = std::path::PathBuf::from("/space dir/.cosmon");
        for mode in ["plan", "acceptEdits", "bypassPermissions"] {
            let cmd = build_claude_command(
                "/tmp/state/mol-X",
                "task-20260723-2aa4",
                "claude",
                mode,
                std::slice::from_ref(&state),
                &RootSpawnDecision::SpawnAsIs,
                None,
                &[],
                cb_absent,
                |_| None,
            );
            assert!(
                cmd.contains("--add-dir '/space dir/.cosmon'"),
                "grant dropped or unquoted under {mode}: {cmd}"
            );
        }
    }

    /// Empty `writable_roots` (a bare checkout with no resolvable `.cosmon/`)
    /// emits neither `--add-dir` nor `--allowedTools`, leaving the command
    /// byte-identical to the pre-fix shape (backward compatible).
    #[test]
    fn empty_writable_roots_emit_no_grant() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260723-2aa4",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(!cmd.contains("--add-dir"), "{cmd}");
        assert!(!cmd.contains("--allowedTools"), "{cmd}");
    }

    #[test]
    fn operator_bound_browser_mcps_are_disallowed_for_headless_worker() {
        // task-20260704-f153: a headless worker has no attached Chrome,
        // so the extension-bound browser MCPs can never answer and would
        // deadlock the worker. They must be stripped at the spawn
        // boundary; the headless-safe `playwright-headless` MCP must NOT
        // be — it is the correct tool for a live-URL screenshot.
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260704-f153",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(
            cmd.contains("--disallowedTools 'mcp__playwright-extension mcp__claude-in-chrome'"),
            "extension-bound browser MCPs must be disallowed: {cmd}"
        );
        assert!(
            !cmd.contains("playwright-headless"),
            "headless-safe browser MCP must stay available: {cmd}"
        );
        // The disallowed fragment sits before the stderr redirect.
        assert!(
            cmd.ends_with("2> /tmp/state/mol-X/worker.stderr"),
            "got: {cmd}"
        );
    }

    #[test]
    fn worker_stderr_is_captured_to_mol_dir() {
        // C2: the spawn command must redirect fd 2 to
        // `<mol_dir>/worker.stderr` so the detached grand-child's crash
        // trail survives. fd 1 (the TUI) must stay on the pane.
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260522-62c3",
            "/usr/local/bin/claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(
            cmd.ends_with("2> /tmp/state/mol-X/worker.stderr"),
            "stderr must be redirected to <mol_dir>/worker.stderr, got: {cmd}"
        );
        assert!(
            !cmd.contains("1>") && !cmd.contains("&>"),
            "stdout must NOT be redirected — the readiness probe reads it: {cmd}"
        );
    }

    #[test]
    fn worker_stderr_path_is_shell_quoted_when_mol_dir_has_spaces() {
        let cmd = build_claude_command(
            "/tmp/My State/mol-X",
            "task-20260522-62c3",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(
            cmd.ends_with("2> '/tmp/My State/mol-X/worker.stderr'"),
            "a mol_dir with spaces must be single-quoted in the redirect: {cmd}"
        );
    }

    /// COSMON-DEV #20 / contract-20A — the frozen contract test. Under a root
    /// dispatcher, the assembled command must **demote** the worker to a
    /// non-root uid and must NOT preserve the old root bypass. Reverting the
    /// fix (dropping the demotion prefix) re-reds this test — the differential
    /// refutation the contract demands.
    #[test]
    fn root_dispatch_demotes_the_worker_and_drops_the_root_bypass() {
        let bin = "/usr/local/bin/claude";
        // A root dispatcher with the default worker uid available → Demote.
        // Stated, not decided: `decide_root_spawn` refuses every root dispatch
        // now — a demotion can only be made to work by handing the worker the
        // repository's shared objects and refs. These tests are about the
        // command SHAPE the dormant demote arm produces, so they supply the
        // decision rather than asking a policy that no longer selects it.
        let decision = cosmon_core::root_spawn_policy::RootSpawnDecision::Demote { to_uid: 10001 };
        let demoted = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260723-d1f4",
            bin,
            "bypassPermissions",
            &[],
            &decision,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        // The worker execs behind a privilege-drop to the non-root uid.
        assert!(
            demoted.contains("setpriv --reuid 10001 --regid 10001 --clear-groups --"),
            "root dispatch must demote the worker to a non-root uid: {demoted}"
        );
        // The demotion sits immediately before the binary, not inside the
        // env prefix.
        assert!(
            demoted.contains(&format!("--clear-groups -- {bin} --permission-mode")),
            "the privilege-drop must wrap the worker binary: {demoted}"
        );
        // The forbidden third outcome is gone: no IS_SANDBOX bypass keeping a
        // root worker alive.
        assert!(
            !demoted.contains("IS_SANDBOX"),
            "the root path must not re-arm the IS_SANDBOX root bypass: {demoted}"
        );
    }

    /// A non-root dispatcher (the entire normal fleet path) is untouched by
    /// the policy — byte-identical to pre-#20.
    #[test]
    fn non_root_dispatch_is_byte_identical() {
        let bin = "/usr/local/bin/claude";
        let build = |decision: &RootSpawnDecision| {
            build_claude_command(
                "/tmp/state/mol-X",
                "task-20260723-d1f4",
                bin,
                "bypassPermissions",
                &[],
                decision,
                None,
                &[],
                cb_absent,
                |_| None,
            )
        };
        let decision = cosmon_core::root_spawn_policy::decide_root_spawn(1000, Some(10001));
        let after = build(&decision);
        assert_eq!(
            after,
            build(&RootSpawnDecision::SpawnAsIs),
            "non-root path must be untouched"
        );
        assert!(
            !after.contains("setpriv"),
            "no demotion for a non-root dispatcher"
        );
    }

    #[test]
    fn is_sandbox_is_emitted_when_env_lookup_forces_it() {
        // BUG #6: when the caller forces `IS_SANDBOX=1` (root + bypass), the
        // value is re-emitted across the tmux boundary so Claude Code v2.x
        // does not `exit(1)` under root. It precedes the claude binary.
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260720-18bb",
            "/usr/local/bin/claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "IS_SANDBOX" {
                    Some("1".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(
            cmd.contains("IS_SANDBOX=1 "),
            "IS_SANDBOX must be re-emitted in the env prefix: {cmd}"
        );
        let sandbox_at = cmd.find("IS_SANDBOX=1").expect("present");
        let claude_at = cmd.find("/usr/local/bin/claude").expect("present");
        assert!(
            sandbox_at < claude_at,
            "IS_SANDBOX must precede the claude binary: {cmd}"
        );
    }

    #[test]
    fn is_sandbox_absent_when_env_lookup_yields_nothing() {
        // The common non-root fleet path: no IS_SANDBOX forced, none exported
        // → the prefix must be byte-identical to today (no IS_SANDBOX token).
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260720-18bb",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(
            !cmd.contains("IS_SANDBOX"),
            "IS_SANDBOX must not appear when neither forced nor exported: {cmd}"
        );
    }

    #[test]
    fn empty_is_sandbox_is_treated_as_absent() {
        // A defensively empty value (operator exported `IS_SANDBOX=`) must
        // not emit a bare `IS_SANDBOX=` token — same guard as the model pin.
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260720-18bb",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "IS_SANDBOX" {
                    Some(String::new())
                } else {
                    None
                }
            },
        );
        assert!(
            !cmd.contains("IS_SANDBOX"),
            "an empty IS_SANDBOX must be treated as absent: {cmd}"
        );
    }

    #[test]
    fn empty_claude_config_dir_is_treated_as_absent() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260522-62c3",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "CLAUDE_CONFIG_DIR" {
                    Some(String::new())
                } else {
                    None
                }
            },
        );
        assert!(!cmd.contains("CLAUDE_CONFIG_DIR"));
    }

    #[test]
    fn env_fallback_when_cb_absent() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260522-62c3",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "CLAUDE_CONFIG_DIR" {
                    Some("/Users/you/.claude-forfait-2".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(cmd.starts_with("CLAUDE_CONFIG_DIR=/Users/you/.claude-forfait-2 "));
        assert!(cmd.contains("COSMON_MOL_DIR=/tmp/state/mol-X"));
        assert!(cmd.contains("COSMON_PARENT_MOL_ID=task-20260522-62c3"));
    }

    #[test]
    fn cb_next_success_overrides_env() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260522-62c3",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            || Some("user-b@example.org".to_owned()),
            |k| match k {
                "HOME" => Some("/Users/you".to_owned()),
                "CLAUDE_CONFIG_DIR" => Some("/should/be/ignored".to_owned()),
                _ => None,
            },
        );
        assert!(
            cmd.starts_with("CLAUDE_CONFIG_DIR=/Users/you/.claude-accounts/user-b@example.org/ ")
        );
        assert!(!cmd.contains("/should/be/ignored"));
    }

    #[test]
    fn cb_next_failure_falls_through_to_env() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            || None, // cb failed
            |k| {
                if k == "CLAUDE_CONFIG_DIR" {
                    Some("/Users/you/.claude-forfait-2".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(cmd.starts_with("CLAUDE_CONFIG_DIR=/Users/you/.claude-forfait-2 "));
    }

    #[test]
    fn cb_next_empty_output_falls_through_to_env() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            || Some("  \n".to_owned()), // whitespace-only
            |k| {
                if k == "CLAUDE_CONFIG_DIR" {
                    Some("/fallback".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(cmd.starts_with("CLAUDE_CONFIG_DIR=/fallback "));
    }

    #[test]
    fn path_with_spaces_is_single_quoted() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "CLAUDE_CONFIG_DIR" {
                    Some("/Users/Foo Bar/.claude".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(cmd.starts_with("CLAUDE_CONFIG_DIR='/Users/Foo Bar/.claude' "));
    }

    #[test]
    fn path_with_embedded_quote_is_escaped() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "CLAUDE_CONFIG_DIR" {
                    Some("/Users/it's/me".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(cmd.starts_with("CLAUDE_CONFIG_DIR='/Users/it'\\''s/me' "));
    }

    #[test]
    fn cb_derived_path_with_special_chars_is_quoted() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            || Some("user+tag@example.com".to_owned()),
            |k| {
                if k == "HOME" {
                    Some("/Users/test".to_owned())
                } else {
                    None
                }
            },
        );
        // '+' triggers quoting
        assert!(
            cmd.contains("CLAUDE_CONFIG_DIR='/Users/test/.claude-accounts/user+tag@example.com/'")
        );
    }

    #[test]
    fn neither_cb_nor_env_yields_no_prefix() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(!cmd.contains("CLAUDE_CONFIG_DIR"));
        assert!(cmd.starts_with("CB_SESSION_ROLE=worker CB_DEPTH=1 COSMON_MOL_DIR="));
    }

    #[test]
    fn resolve_uses_home_from_env_lookup() {
        let resolved = resolve_claude_config_dir(|| Some("test@example.com".to_owned()), &|k| {
            if k == "HOME" {
                Some("/home/custom".to_owned())
            } else {
                None
            }
        });
        assert_eq!(
            resolved.unwrap(),
            "/home/custom/.claude-accounts/test@example.com/"
        );
    }

    // -- Model pin pass-through (avatar-surface D1) --

    #[test]
    fn anthropic_model_in_env_is_threaded_through_tmux_boundary() {
        // The adapter exports ANTHROPIC_MODEL into the `cs tackle`
        // env (from the rpp.toml `claude_model` key); this helper must
        // re-emit it as a command prefix or the tmux server snapshot
        // silently drops it before the worker `claude` starts.
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-20260610-3791",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "ANTHROPIC_MODEL" {
                    Some("pinned-model-id".to_owned())
                } else {
                    None
                }
            },
        );
        assert!(
            cmd.contains("ANTHROPIC_MODEL=pinned-model-id "),
            "got: {cmd}"
        );
        assert!(
            cmd.contains(" --model pinned-model-id "),
            "the model must also ride the argv (issue #81 point 2): {cmd}"
        );
    }

    #[test]
    fn absent_anthropic_model_emits_no_prefix() {
        // No pin in the env → no prefix; the claude CLI resolves its
        // own default (documented fallback).
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(!cmd.contains("ANTHROPIC_MODEL"), "got: {cmd}");
        assert!(!cmd.contains("--model"), "got: {cmd}");
    }

    #[test]
    fn empty_anthropic_model_is_treated_as_absent() {
        let cmd = build_claude_command(
            "/tmp/state/mol-X",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| {
                if k == "ANTHROPIC_MODEL" {
                    Some(String::new())
                } else {
                    None
                }
            },
        );
        assert!(!cmd.contains("ANTHROPIC_MODEL"), "got: {cmd}");
    }

    // -- Gödel self-reference guard tests --

    #[test]
    fn depth_defaults_to_zero_when_absent() {
        assert_eq!(resolve_depth(&|_| None), 0);
    }

    #[test]
    fn depth_parses_from_env() {
        assert_eq!(
            resolve_depth(&|k| (k == "CB_DEPTH").then(|| "3".to_owned())),
            3
        );
    }

    #[test]
    fn depth_returns_zero_on_garbage() {
        assert_eq!(
            resolve_depth(&|k| (k == "CB_DEPTH").then(|| "abc".to_owned())),
            0
        );
    }

    #[test]
    fn child_depth_increments_parent() {
        let cmd = build_claude_command(
            "/tmp/mol",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| (k == "CB_DEPTH").then(|| "2".to_owned()),
        );
        assert!(cmd.contains("CB_DEPTH=3"), "got: {cmd}");
    }

    #[test]
    fn root_session_produces_depth_one() {
        let cmd = build_claude_command(
            "/tmp/mol",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(cmd.contains("CB_DEPTH=1"), "got: {cmd}");
    }

    #[test]
    fn session_role_always_worker_in_child() {
        let cmd = build_claude_command(
            "/tmp/mol",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(cmd.contains("CB_SESSION_ROLE=worker"), "got: {cmd}");
    }

    // -- ADR-080 §3.5 hand-off: the worker is not the request --

    /// A worker spawned from an RPP dispatch must not carry the request
    /// marker: `cs evolve` and `cs complete` are on the operator-only
    /// closed list, so an inherited `COSMON_API_REQUEST=1` would make the
    /// §3.5 second lock refuse the worker's own first step.
    #[test]
    fn an_rpp_dispatch_neutralises_the_request_marker_for_its_worker() {
        let cmd = build_claude_command(
            "/tmp/mol",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |k| (k == "COSMON_API_REQUEST").then(|| "1".to_owned()),
        );
        assert!(cmd.contains("COSMON_API_REQUEST=''"), "got: {cmd}");
        assert!(
            !cmd.contains("COSMON_API_REQUEST=1"),
            "the worker must never inherit the live marker: {cmd}"
        );
    }

    /// …and an ordinary operator dispatch is byte-identical to before:
    /// no marker in, no marker out.
    #[test]
    fn a_local_dispatch_emits_no_request_marker_at_all() {
        let cmd = build_claude_command(
            "/tmp/mol",
            "task-Y",
            "claude",
            "bypassPermissions",
            &[],
            &RootSpawnDecision::SpawnAsIs,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert!(!cmd.contains("COSMON_API_REQUEST"), "got: {cmd}");
    }

    // -- COSMON-DEV #20 / contract-20A: anchor-collision adversarial suite --

    /// Split a shell command into tokens, honouring POSIX single quotes.
    ///
    /// Deliberately naive (no double quotes, no escapes outside `'…'`) — the
    /// commands under test are assembled by [`build_claude_command`], which
    /// only ever emits bare words and [`shell_quote`]d single-quoted words.
    fn shell_tokens(cmd: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        let mut started = false;
        let mut in_quotes = false;
        for ch in cmd.chars() {
            match ch {
                '\'' => {
                    in_quotes = !in_quotes;
                    started = true;
                }
                c if c.is_whitespace() && !in_quotes => {
                    if started {
                        tokens.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                c => {
                    current.push(c);
                    started = true;
                }
            }
        }
        if started {
            tokens.push(current);
        }
        tokens
    }

    /// The worker program token reached by the shell's explicit `exec`: the
    /// first token that is neither a leading `NAME=value` environment
    /// assignment nor the `exec` special builtin.
    ///
    /// This is the *positional* observation the contract needs. A mere
    /// `contains("setpriv … -- <bin>")` substring check is satisfied by the
    /// hostile case too — the fragment is present, just inside a quoted env
    /// value, where the shell treats it as data and the real binary runs
    /// unwrapped as uid 0.
    fn executed_token(cmd: &str) -> String {
        let is_assignment = |t: &str| {
            t.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty()
                    && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        };
        shell_tokens(cmd)
            .into_iter()
            .find(|t| !is_assignment(t) && t != "exec")
            .unwrap_or_default()
    }

    /// The reviewers' reproduced blocker (task-20260723-d66d F1 /
    /// task-20260723-7e12 F2). Every value spliced into the env prefix ahead
    /// of the binary is caller-influenced. If any of them contains the token
    /// sequence `<bin> --permission-mode`, a `replacen`-based splice lands the
    /// privilege drop **inside that value** — inert — and the real `claude`
    /// execs as uid 0 with no error, no event, no log line: contract-20A's
    /// forbidden third outcome, silently.
    ///
    /// The assertion is positional: whatever the env prefix says, the token
    /// the shell actually executes must be `setpriv`, and the real binary must
    /// follow the `--` terminator.
    #[test]
    fn demotion_wraps_the_real_binary_despite_hostile_env_values() {
        let bin = "/usr/local/bin/claude";
        let hostile = format!("{bin} --permission-mode");
        // Stated, not decided: `decide_root_spawn` refuses every root dispatch
        // now — a demotion can only be made to work by handing the worker the
        // repository's shared objects and refs. These tests are about the
        // command SHAPE the dormant demote arm produces, so they supply the
        // decision rather than asking a policy that no longer selects it.
        let decision = cosmon_core::root_spawn_policy::RootSpawnDecision::Demote { to_uid: 10001 };

        for var in ["CLAUDE_CONFIG_DIR", "ANTHROPIC_MODEL", "IS_SANDBOX"] {
            let cmd = build_claude_command(
                "/tmp/state/mol-X",
                "task-20260723-778a",
                bin,
                "bypassPermissions",
                &[],
                &decision,
                None,
                &[],
                cb_absent,
                |k| (k == var).then(|| hostile.clone()),
            );
            assert_eq!(
                executed_token(&cmd),
                "setpriv",
                "hostile {var} diverted the privilege drop away from the binary: {cmd}"
            );
            let tokens = shell_tokens(&cmd);
            let sep = tokens
                .iter()
                .position(|t| t == "--")
                .expect("the setpriv argument terminator must be present");
            assert_eq!(
                tokens.get(sep + 1).map(String::as_str),
                Some(bin),
                "the token executed under the privilege drop must be the real binary: {cmd}"
            );
        }
    }

    /// The same collision reachable through the molecule state path, which was
    /// interpolated **raw** (no `shell_quote` at all) — so a state dir whose
    /// name carries the anchor both diverted the splice and was an independent
    /// shell-injection surface the new security control had come to depend on.
    #[test]
    fn demotion_wraps_the_real_binary_despite_a_hostile_state_path() {
        let bin = "/usr/local/bin/claude";
        // Stated, not decided: `decide_root_spawn` refuses every root dispatch
        // now — a demotion can only be made to work by handing the worker the
        // repository's shared objects and refs. These tests are about the
        // command SHAPE the dormant demote arm produces, so they supply the
        // decision rather than asking a policy that no longer selects it.
        let decision = cosmon_core::root_spawn_policy::RootSpawnDecision::Demote { to_uid: 10001 };
        let cmd = build_claude_command(
            &format!("/tmp/state/{bin} --permission-mode"),
            "task-20260723-778a",
            bin,
            "bypassPermissions",
            &[],
            &decision,
            None,
            &[],
            cb_absent,
            |_| None,
        );
        assert_eq!(
            executed_token(&cmd),
            "setpriv",
            "a hostile COSMON_MOL_DIR diverted the privilege drop: {cmd}"
        );
    }

    #[test]
    fn session_role_parse_roundtrip() {
        assert_eq!(SessionRole::from_env("broker"), Some(SessionRole::Broker));
        assert_eq!(SessionRole::from_env("worker"), Some(SessionRole::Worker));
        assert_eq!(SessionRole::from_env("unknown"), None);
        assert_eq!(SessionRole::Broker.as_str(), "broker");
        assert_eq!(SessionRole::Worker.as_str(), "worker");
    }

    // -- cb-probe suppression under COSMON_API_REQUEST (task-20260602-ef26) --

    #[test]
    fn cb_probe_suppressed_when_api_request_set() {
        assert!(cb_probe_suppressed(
            |k| (k == "COSMON_API_REQUEST").then(|| "1".to_owned())
        ));
    }

    #[test]
    fn cb_probe_not_suppressed_by_default() {
        assert!(!cb_probe_suppressed(|_| None));
    }

    #[test]
    fn cb_probe_not_suppressed_for_other_values() {
        // Only the exact "1" sentinel suppresses; "0"/"true"/empty do not.
        assert!(!cb_probe_suppressed(
            |k| (k == "COSMON_API_REQUEST").then(|| "0".to_owned())
        ));
        assert!(!cb_probe_suppressed(
            |k| (k == "COSMON_API_REQUEST").then(|| "true".to_owned())
        ));
        assert!(!cb_probe_suppressed(
            |k| (k == "COSMON_API_REQUEST").then(String::new)
        ));
    }

    #[test]
    fn resolve_session_role_from_env() {
        assert_eq!(
            resolve_session_role(&|k| (k == "CB_SESSION_ROLE").then(|| "broker".to_owned())),
            Some(SessionRole::Broker)
        );
        assert_eq!(resolve_session_role(&|_| None), None);
    }
}

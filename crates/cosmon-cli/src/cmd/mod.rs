// SPDX-License-Identifier: AGPL-3.0-only

//! Subcommand implementations for the cosmon CLI.
//!
//! Each submodule corresponds to one CLI verb. All handlers receive a
//! [`Context`] carrying the global flags.

use std::path::{Path, PathBuf};

pub mod agy_pane;
pub mod apps;
pub mod archive;
pub mod artifacts;
pub mod ask;
pub mod await_operator;
pub mod briefing_backstop;
pub mod claim;
pub mod cluster;
pub mod collaboration;
pub mod collapse;
pub mod collapse_receipt;
pub mod complete;
pub mod config;
pub mod cross_galaxy;
pub mod daemons;
pub mod demo;
pub mod deps;
pub mod dispatch_ledger;
pub mod diverge;
pub mod doctor;
pub mod done;
// The harvest-authority decision moved to `cosmon-harvest` with the
// transaction it authorises; re-exported so `cmd::done_authority::…` still
// resolves for this crate and its tests.
#[allow(unused_imports)] // named as `cmd::done_authority` by this crate's tests.
pub use cosmon_harvest::done_authority;
pub mod drop;
pub(crate) use cosmon_harvest::egress_delegate;
pub mod dsh_pane;
pub mod ensemble;
pub mod errors;
pub mod events;
pub mod evolve;
pub mod examples;
pub mod fleet;
pub mod freeze;
pub mod galaxies;
pub mod gates;
pub mod guard;
pub mod harvest;
pub mod harvest_authority;
pub mod health;
pub mod heartbeat;
pub mod help;
pub mod inbox;
pub mod init;
pub mod inspect;
pub mod interaction;
pub mod journal;
pub mod key;
pub mod kill;
pub use cosmon_harvest::lineage;
pub(crate) mod codex_update;
pub(crate) mod harvest_queue;
pub mod land_train;
pub mod listen;
pub mod livelock;
pub(crate) mod machine_reading;
pub mod markdown_help;
pub mod migrate;
pub mod mission;
pub mod motion;
pub mod mur;
pub mod notarize;
pub mod note;
pub mod notify;
pub mod nucleate;
pub mod observe;
pub mod operator_signature_relay;
pub mod opt_in_share;
pub mod panel;
pub mod paths;
pub mod patrol;
pub mod patrol_abandon;
pub mod patrol_api_stall;
pub mod patrol_background;
pub mod patrol_heal;
pub mod peek;
pub mod peek_tui;
pub mod pilot;
pub mod preflight;
pub mod presence;
pub mod prime;
pub mod pulse;
pub mod purge;
pub mod quench;
pub mod realized_watch;
pub mod reconcile;
pub mod release_audit;
pub mod replay;
pub mod resume;
pub mod resurrect;
pub mod review;
pub mod route;
pub mod run;
pub mod scheduler;
pub mod security;
pub mod sensorium;
pub mod session_reclaim;
pub mod sessions;
pub mod sessions_hook;
pub mod sessions_launch;
pub mod sessions_lifecycle;
pub mod sessions_verify;
pub mod spark;
pub(crate) mod spawn_admission;
pub mod spec_audit;
pub mod spore;
pub mod status;
pub mod stitch;
pub mod stress_test_lint;
pub mod stuck;
pub mod sync;
pub mod tackle;
pub mod tag;
pub mod tail;
pub mod teardown;
pub mod terminal;
pub mod test;
pub mod thaw;
pub mod tokens;
pub mod topology;
pub mod trust;
pub mod validate;
pub mod verify;
pub mod verify_graph;
pub mod verify_trace;
pub mod vllm_mlx;
pub mod wait;
pub mod whisper;
pub mod witness;
pub mod work;
pub(crate) mod work_location;
pub mod worker_supervise;
pub(crate) mod worker_transport;
pub mod worktree_reclaim;

/// Shared context derived from global CLI flags.
///
/// Threaded to every subcommand handler so they can respect `--verbose`,
/// `--json`, and `--config` without re-parsing.
#[allow(dead_code)]
pub struct Context {
    /// Whether `--verbose` was passed.
    pub verbose: bool,
    /// Whether `--json` was passed (NDJSON output mode).
    pub json: bool,
    /// State directory selected for this invocation.
    ///
    /// The CLI resolves the global override and environment only once before
    /// constructing this context. Tests may still provide a fixture path or
    /// leave this absent to exercise the fallback resolver.
    pub config: Option<PathBuf>,
}

/// Keep the formula registry and briefing configuration tied to the same store.
struct Selection {
    state: PathBuf,
    origin: cosmon_filestore::StateDirOrigin,
    formulas: PathBuf,
}

impl Selection {
    fn config_path(&self) -> PathBuf {
        std::env::var("COSMON_CONFIG")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                explicit_galaxy(&self.state, self.origin).map(|dir| dir.join("config.toml"))
            })
            .unwrap_or_else(|| cosmon_filestore::resolve_config_path_for_state_dir(&self.state))
    }
}

fn explicit_galaxy(state: &Path, origin: cosmon_filestore::StateDirOrigin) -> Option<&Path> {
    state.parent().filter(|dir| {
        origin == cosmon_filestore::StateDirOrigin::Explicit && dir.join("config.toml").is_file()
    })
}

impl Context {
    fn select(&self, own: Option<&Path>, formulas: Option<&Path>) -> Selection {
        use cosmon_filestore::StateDirOrigin;
        let (state, origin) = if let Some(path) = own {
            (path.to_path_buf(), StateDirOrigin::Explicit)
        } else {
            // main stores even the global fallback in config. Preserve its
            // warning and strict-mode semantics without warning a second time.
            let (ambient, origin) = cosmon_filestore::classify_state_dir();
            match &self.config {
                Some(path) if path != &ambient => (path.clone(), StateDirOrigin::Explicit),
                _ => (ambient, origin),
            }
        };
        let formulas = formulas
            .map(Path::to_path_buf)
            .or_else(|| std::env::var("COSMON_FORMULAS_DIR").ok().map(PathBuf::from))
            .or_else(|| explicit_galaxy(&state, origin).map(|dir| dir.join("formulas")))
            .unwrap_or_else(|| cosmon_filestore::resolve_formulas_dir(None));
        Selection {
            state,
            origin,
            formulas,
        }
    }
}

/// Resolve the ambient state directory for contexts without a stored path.
///
/// Delegates to [`cosmon_filestore::resolve_state_dir`] which uses
/// walk-up discovery (like `git` finding `.git/`). See that function
/// for the full precedence chain.
pub(crate) fn default_state_dir() -> PathBuf {
    cosmon_filestore::resolve_state_dir(None)
}

/// Refuse a resolved state path that exists but is not a directory.
///
/// `--config` used to be documented as a configuration *file*, so a caller
/// who passed one got it read as a state directory: the fleet loaded as
/// empty and a projection rewrote tracked surfaces from that empty fleet
/// before the first write failed. Runs at `Context` construction, before any
/// I/O, and names the source of the path so the caller knows which flag or
/// variable to correct. A path that does not exist yet is accepted: commands
/// such as `cs init` create their state directory.
pub(crate) fn reject_non_directory_state_dir(
    state_dir: &Path,
    origin: cosmon_filestore::StateDirOrigin,
) -> anyhow::Result<()> {
    if !state_dir.exists() || state_dir.is_dir() {
        return Ok(());
    }
    let source = match origin {
        cosmon_filestore::StateDirOrigin::Explicit => "--config",
        cosmon_filestore::StateDirOrigin::Env => "COSMON_STATE_DIR",
        _ => "the resolved state path",
    };
    anyhow::bail!(
        "{source} must name a state directory (e.g. .cosmon/state), but {} is not a directory; nothing was read or modified",
        state_dir.display()
    )
}

impl Context {
    /// Resolve the state directory honored by this invocation.
    ///
    /// The CLI stores its one process-level resolution in `ctx.config` before
    /// dispatch; direct test contexts retain the fallback for fixture setup.
    pub(crate) fn state_dir(&self) -> PathBuf {
        self.config.clone().unwrap_or_else(default_state_dir)
    }

    /// Resolve the galaxy `config.toml` for this invocation.
    ///
    /// `ctx.config` holds a state directory, never a config file, so it must
    /// not be passed to `resolve_config_path` as an explicit file.
    pub(crate) fn config_path(&self) -> PathBuf {
        cosmon_filestore::resolve_config_path_for_state_dir(&self.state_dir())
    }

    /// Obtain the hexagonal state-store adapter rooted at the resolved
    /// state directory.
    ///
    /// **This is the single seam where the persistence backend is chosen.**
    /// Handlers depend on `dyn StateStore`, not on the concrete JSON
    /// adapter — swapping to a SQLite/Dolt backend means changing this one
    /// method, not the ~30 call sites that imported
    /// `cosmon_filestore::FileStore` directly (the decorative-port pathology
    /// flagged in delib-20260622-187a F-ARCH-6). The
    /// `cosmon_filestore::FileStore` name must not reappear in a command's
    /// *production* path; tests may still construct a concrete adapter for
    /// fixture setup.
    pub(crate) fn store(&self) -> Box<dyn cosmon_state::StateStore> {
        self.store_at(self.state_dir())
    }

    /// Obtain the state-store adapter rooted at an explicit state
    /// directory.
    ///
    /// Worker-callable commands (`cs evolve`, `cs complete`, `cs collapse`)
    /// accept a per-invocation `--ops-dir` override that may differ from the
    /// global `--config`. They resolve that path themselves and then ask the
    /// Context to build the adapter, keeping the `FileStore` construction in
    /// the same single seam as [`Context::store`].
    ///
    /// `&self` is intentionally retained even though the current JSON
    /// adapter ignores it: keeping backend construction a method of
    /// `Context` means a future adapter that *selects* its backend from
    /// `self.config` / env (the SQLite/Dolt path) extends this one method
    /// rather than reintroducing scattered construction sites.
    #[allow(clippy::unused_self)]
    pub(crate) fn store_at(
        &self,
        state_dir: impl Into<PathBuf>,
    ) -> Box<dyn cosmon_state::StateStore> {
        open_store(state_dir)
    }

    /// Obtain the host-reading adapter behind the
    /// [`MachineProbe`](cosmon_core::admission::MachineProbe) port.
    ///
    /// **The sibling of [`Context::store`], and the same kind of seam.** A
    /// command that constructed `HostMachineProbe` inline would be untestable
    /// on any branch the developer's own machine does not happen to be in —
    /// an unreadable counter, a probe that fails outright — which is precisely
    /// where this instrument has to be right (noogram/cosmon #58). Handlers
    /// therefore depend on `dyn MachineProbe` and a test drives every branch
    /// from a canned snapshot.
    ///
    /// `&self` is retained for the same reason [`Context::store_at`] keeps it:
    /// a future probe selected from config or env (a cgroup reader inside a
    /// container, say) extends this one method rather than every call site.
    #[allow(clippy::unused_self)]
    pub(crate) fn machine_probe(&self) -> Box<dyn cosmon_core::admission::MachineProbe> {
        Box::new(cosmon_transport::machine_probe::HostMachineProbe::real())
    }
}

/// The single point where the concrete persistence adapter is constructed.
///
/// [`Context::store`] / [`Context::store_at`] funnel through here, and so do
/// the handful of Context-free reads that address a state directory *directly*
/// rather than selecting this invocation's own backend: a foreign galaxy's
/// store (`cs deps`, cross-galaxy ref resolution) and a captured session's
/// store (`cs diverge`). Routing them through this helper keeps the
/// `cosmon_filestore::FileStore` name out of every command's production path
/// (delib-20260622-187a F-ARCH-6) — swapping the JSON backend for SQLite/Dolt
/// stays a one-function change even for path-addressed foreign reads.
///
/// A future backend that *selects* its implementation from env/config extends
/// this single function; [`Context::store_at`] keeps `&self` so the
/// Context-driven selection path can additionally consult `self.config`.
pub(crate) fn open_store(state_dir: impl Into<PathBuf>) -> Box<dyn cosmon_state::StateStore> {
    Box::new(cosmon_filestore::FileStore::new(state_dir.into()))
}

/// Guard: require a valid `project_id` in `.cosmon/config.toml`.
///
/// Transport-touching commands (tackle, done, watch, patrol) must call this
/// before proceeding. If `.cosmon/` exists but `config.toml` has no
/// `[project]` section with `project_id`, the user must run
/// `cs init --upgrade` to establish project identity.
pub(crate) fn require_project_identity(
    ctx: &Context,
) -> anyhow::Result<cosmon_core::id::ProjectId> {
    let config_path = resolve_config_from_context(ctx);
    cosmon_filestore::resolve_project_id(&config_path).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Derive the `config.toml` path from context.
///
/// When `--config` provides the state dir (`.cosmon/state/`), the config
/// file lives at `.cosmon/config.toml` (= parent of state dir). Falls back
/// to checking the state dir itself (for test environments where the state
/// dir is a flat temp directory), then to CWD walk-up discovery.
pub(crate) fn resolve_config_from_context(ctx: &Context) -> PathBuf {
    if let Some(ref state_dir) = ctx.config {
        // Production: state_dir = .cosmon/state/ → parent = .cosmon/
        if let Some(parent) = state_dir.parent() {
            let candidate = parent.join("config.toml");
            if candidate.exists() {
                return candidate;
            }
        }
        // Flat layout: config.toml next to fleet.json in the same dir.
        let sibling = state_dir.join("config.toml");
        if sibling.exists() {
            return sibling;
        }
    }
    cosmon_filestore::resolve_config_path(None)
}

/// Resolve the tmux socket name from project config.
///
/// Delegates to [`cosmon_filestore::resolve_tmux_socket_name`], which uses
/// `project_id` when set and otherwise derives a globally unique name from
/// the project root path. Every cosmon invocation passes this through
/// `tmux -L <socket>`, so two fleets on the same host never share a tmux
/// server (sibling-isolation invariant).
pub(crate) fn tmux_socket_name(ctx: &Context) -> String {
    let config_path = resolve_config_from_context(ctx);
    cosmon_filestore::resolve_tmux_socket_name(&config_path)
}

/// Resolve the working directory for a worker from its `repo` field.
///
/// Worker repo paths are stored relative to the project root (portability).
/// Legacy fleet.json files may contain absolute paths — those are used as-is.
/// Falls back to `$HOME` if no repo is set and no project root is available.
/// Build the [`ClaudeSessionConfig`](cosmon_transport::claude::ClaudeSessionConfig)
/// for a **respawn** — `cs thaw` and the
/// patrol backstop — with the out-of-worktree writable grant already filled.
///
/// # The fault this closes (COSMON-DEV #20 defect A4)
///
/// `cosmon_transport::claude::session_config` hardcodes
/// `writable_roots: Vec::new()`, which is the right default for a generic
/// constructor and the wrong value for a real worker. A cosmon worker's cwd is
/// its worktree, but the molecule state, fleet lock, and `events.jsonl` it
/// writes on `cs evolve` / `cs complete` live in the MAIN repo's
/// out-of-worktree `.cosmon/`; under `acceptEdits` only writes *inside* the cwd
/// auto-accept, so that write trips a permission prompt an unattended worker
/// cannot answer, and the worker hangs looking alive. The interactive `cs
/// tackle` path fills the grant (facet B); thaw and patrol never did, so every
/// thawed or patrol-respawned worker re-entered the exact hang facet B was
/// opened to close (task-20260723-7e12 F4). A resumed worker is not a lesser
/// worker — it writes the same state through the same verbs.
///
/// The root is resolved with [`cosmon_filestore::walk_up_find_cosmon_dir_from`],
/// the same helper `cs evolve` and the tackle path use, so the grant and the
/// actual write target agree by construction rather than by coincidence. A
/// workdir with no `.cosmon/` ancestor yields an empty grant and a command
/// byte-identical to the pre-fix shape.
pub(crate) fn respawn_session_config(
    config_path: &std::path::Path,
    socket: &str,
    session_name: &str,
    workdir: &str,
    clearance: cosmon_core::clearance::Clearance,
) -> cosmon_transport::claude::ClaudeSessionConfig {
    let mut config =
        cosmon_transport::claude::session_config(socket, session_name, workdir, clearance, None);
    // Resolve from the invoking galaxy, even when the worker checkout has
    // its own copy of the configuration.
    let project = cosmon_filestore::load_project_config(config_path).unwrap_or_default();
    config.settings = cosmon_core::worker_argv::WorkerSettings::from_entry(
        project.adapters.as_ref().and_then(|a| a.entry("claude")),
    );
    config.writable_roots =
        cosmon_filestore::walk_up_find_cosmon_dir_from(std::path::Path::new(workdir))
            .into_iter()
            .collect();
    config
}

pub(crate) fn resolve_worker_workdir(
    worker: &cosmon_state::WorkerData,
    project_root: Option<&std::path::Path>,
) -> String {
    match (&worker.repo, project_root) {
        (Some(repo), Some(root)) => cosmon_filestore::resolve_repo_path(repo, root)
            .to_string_lossy()
            .into_owned(),
        (Some(repo), None) => repo.clone(),
        (None, _) => std::env::var("HOME").unwrap_or_else(|_| ".".to_owned()),
    }
}

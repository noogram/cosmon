// SPDX-License-Identifier: AGPL-3.0-only

//! Per-subcommand `after_help` example blocks.
//!
//! These constants are attached via `#[command(after_help = ...)]` on the
//! `Command` enum variants in `main.rs` and also mirrored into `build.rs`
//! so `man cs` and `cs help <cmd>` stay symmetric.
//!
//! Style rule: every block starts with `EXAMPLES:` and contains at least
//! one runnable invocation. When a command has siblings that solve a
//! related problem (e.g. `kill` vs `quench`), we list them under `SEE ALSO:`
//! so operators find the right verb without leaving the help page.

pub const ENSEMBLE: &str = "EXAMPLES:
  cs ensemble                      # all molecules, all fleets
  cs ensemble --tag temp:hot       # actionable backlog snapshot
  cs ensemble --fleet research     # one fleet only
  cs ensemble --json               # NDJSON for scripting";

pub const DEMO: &str = "EXAMPLES:
  cs demo                              # interactive prompt → full cycle
  cs demo --prompt \"Implement X\"       # skip TTY, classify as task-work
  cs demo --formula deep-think --prompt \"Is X viable?\"
  cs demo --adapter llama-cpp --prompt \"Hello, world\"  # route through llama.cpp
  cs demo --no-teardown                # leave worktree intact for inspection

Runs nucleate → tackle → wait → done in one shot. All artefacts persist.

The --adapter flag is threaded to `cs tackle` so the demo cycle exercises
any registered Adapter (claude, aider, openai-chat, llama-cpp, …). Per
ADR-106 the legacy alias `llama` canonicalises to `llama-cpp` at the
CLI seam — both invocations route to the same in-process adapter.";

pub const NUCLEATE: &str = "EXAMPLES:
  cs nucleate task-work --var topic=\"refactor CLI help\"
  cs nucleate deep-think --kind deliberation --var question=\"...\"
  cs nucleate patrol --blocks root-mol         # add a DAG edge
  cs nucleate constellation --kind constellation \\
      --var pattern=\"three molecules re-invent the same missing primitive\" \\
      --var citations=\"delib-example-0001,task-example-0002,idea-example-0003\"
  cs nucleate --from molecules/               # hydrate from TOML declarations

KINDS (--kind):
  idea 💡, task 🔧, decision 📐, issue 🐛, signal ⚡,
  deliberation 🧠 (use with the deep-think formula),
  constellation 🌌 (fil-rouge artifact; see cs help guide).

LINK FLAGS:
  --blocks <id>       DAG progression edge (target cannot advance until this one completes)
  --blocked-by <id>   symmetric counterpart of --blocks
  --decayed-from <id> information edge: parent this molecule emerged from
  --refines <id>      citation edge (no progression semantics), auto-populated
                      from --var citations for --kind constellation

SEE ALSO: cs tackle (launch a worker on the molecule you just nucleated).
          docs/guides/constellation-pattern.md (when to use 🌌 vs 🧠).";

pub const OBSERVE: &str = "EXAMPLES:
  cs observe task-example-0001          # one-shot snapshot (never poll!)
  cs observe task-example-0001 --json   # for scripts

SEE ALSO: cs wait (block until terminal), cs peek (fractal TUI).";

pub const EVENTS: &str = "EXAMPLES:
  cs events --mol task-example-0001
  cs events --since 2026-04-13T00:00:00Z
  cs events --kind transition --json
  cs events journal task-example-0001
  cs --json events journal task-example-0001

'journal' projects one molecule's history out of the ledger. It is a view,
never a stored file: it exists from nucleation, it shows blockages where the
worker produced nothing (a refused dispatch, a failed gate), it survives
worktree teardown and archival, and asking for it writes nothing.";

pub const EVOLVE: &str = "EXAMPLES:
  cs evolve <mol> --evidence \"step 1 done\" \\
      --formula .cosmon/formulas/task-work.formula.toml

Worker-callable. Advances the molecule one step per invocation.";

pub const COLLAPSE: &str = "EXAMPLES:
  cs collapse <mol> --reason \"superseded by <other>\"
  cs collapse <owner|seat> --with-seats --reason \"superseded by <other>\"
  cs collapse <mol> --reason \"Claude usage limit reached\" \\
      --cause rate_limit --account default --kind max_rolling_5h

Terminal transition. Use instead of leaving stale pending molecules.

--with-seats (molecule in a declared `cs work` roster): also collapse every
other live member of the roster, with the same reason. Reads the roster once,
then runs the ordinary collapse per seat; a completed seat is skipped and
`cs done <seat>` printed; nothing is merged. --reason may be omitted when the
named molecule is already collapsed: its recorded reason is inherited with the
seat and work appended. Exit is non-zero if any seat failed; rerun to retry.

Pass --cause to attribute the failure with a structured tag (ADR-062):
  rate_limit  — quota refused; pair with --account ALIAS --kind CURRENCY
                (max_rolling_5h, max_weekly, api_key_org_monthly, …).
                Surfaces as ghost: quota-exhausted in cs peek.
  inference_stall  — worker alive but stopped emitting tokens.
  manual           — operator decision (default if --reason alone).
  process_death    — worker process died (OOM, signal).
  unknown          — could not be classified.

Conditional, idempotent collapse (a broker executing an approved collapse):
  rev=$(cs --json observe <mol> | jq -r .revision)
  cs --json collapse <mol> --reason \"<approved reason>\" --key <KEY> \\
      --expect-status running --expect-revision \"$rev\"
  cs --json collapse-receipt <mol> <KEY>    # after a lost response
The same key and request replays the stored receipt. Outcomes and exit codes:
transitioned / replayed 0, unleased_pilot_gesture 16,
idempotency_key_reused 20, already_completed 21, already_collapsed 22,
approval_expired 23, unexpected_status 24, stale_revision 25.";

pub const COMPLETE: &str = "EXAMPLES:
  cs complete <mol> --reason \"all steps done\"

Idempotent Active→Completed transition. Worker-callable. Does NOT merge
the branch or teardown the tmux session — use `cs done` for that.
Exits 1 if any molecule fails. An already completed molecule counts
as a success (exit 0).

SEE ALSO: cs done (merge + teardown), cs evolve (advance one step).";

pub const DECAY: &str = "EXAMPLES:
  cs decay <parent> --into task --var topic=\"subtask A\"
  cs decay <parent> --formula task-work --var topic=\"subtask B\"

1 → N. Children get a `DecayProduct` link back to parent. Remember to
`cs tag <child> --add temp:warm` so backlog curation works.";

pub const MERGE: &str = "EXAMPLES:
  cs merge <a> <b> <c> --into synthesis-<topic>
  cs merge <a> <b> --formula synthesis --var kind=decision

N → 1. Inverse of `decay`.";

pub const TRANSFORM: &str = "EXAMPLES:
  cs transform <mol> --to task          # idea → task
  cs transform <mol> --to decision

Preserves molecule ID; rewrites kind + formula bindings.";

pub const INIT: &str = "EXAMPLES:
  cs init                      # bootstrap .cosmon/ in the current directory
  cs init ./new-galaxy         # create ./new-galaxy/, then populate .cosmon/
  cs init --soft               # generate only CLAUDE.md (no .cosmon/)
  cs init --soft --template rust   # Rust-specific conventions
  cs init --soft --template data   # data/research conventions
  cs init --upgrade            # backfill missing canonical formulas

Creates `.cosmon/{config.toml, state/, formulas/, …}`. The target path
may not exist — `cs init` runs `mkdir -p` before populating. Running
twice on the same path is a strict no-op.

Does NOT run `git init` (that is git's job) and does NOT write
CLAUDE.md by default — pass `--soft` to generate an agent template.
Refuses to nest: if an ancestor already carries `.cosmon/`, exits
non-zero — no `--force`.

On a terminal, the first `cs init` of your life also asks the one-time
developer-share question (deny-by-default, `cs opt-in-share --status` to
review). Never asked under `--json`, never asked when stdout is captured.

Symmetric undo: removing the `.cosmon/` directory it created deletes
every artifact `cs init` wrote.";

pub const KILL: &str = "EXAMPLES:
  cs kill worker-3            # DEPRECATED — see below

DEPRECATED (ADR-052 §D3): use `cs purge worker-3 --force` instead. This
alias will be removed after one release cycle.

SEE ALSO: cs purge (canonical), cs freeze (preserve state), cs done
(teardown after a molecule completes).";

pub const QUENCH: &str = "EXAMPLES:
  cs quench worker-3          # DEPRECATED — see below

DEPRECATED (ADR-052 §D3): use `cs freeze worker-3 --reason quench`
instead. Graceful shutdown with state preservation IS freeze; `--reason`
captures operator intent. Note: the canonical path lands in `Paused`
(resumable via `cs thaw`) rather than `Stopped`. This alias will be
removed after one release cycle.

SEE ALSO: cs freeze (canonical), cs purge (fleet teardown), cs teardown
(fleet-wide graceful shutdown).";

pub const FLEET: &str = "EXAMPLES:
  cs fleet list-templates     # installed templates
  cs fleet init research      # scaffold a .fleet.toml from a template
  cs fleet resolve            # flatten a composable fleet.toml (ADR-038)
  cs fleet resolve --json     # NDJSON for scripting

SEE ALSO: cs tackle (dispatch a molecule; reads .cosmon/fleet.toml for the
  agent prompt), cs nucleate (create a molecule under the fleet's review
  policy).";

pub const FREEZE: &str = "EXAMPLES:
  cs freeze worker-3                           # suspend, keep state for later thaw
  cs freeze worker-3 --reason \"rotating OOM\"   # graceful shutdown with recorded intent

`--reason <str>` is the canonical replacement for the former `cs quench`
verb (ADR-052 §D3): graceful shutdown with state preservation IS freeze,
and the reason captures operator intent on the audit event.

SEE ALSO: cs thaw (resume a frozen worker), cs tackle (launch replacement
  after freezing an incumbent — priority inversion = freeze + tackle).";

pub const THAW: &str = "EXAMPLES:
  cs thaw worker-3            # resume a previously frozen worker

SEE ALSO: cs freeze (counterpart), cs resume (nudge idle workers).";

pub const TRUST: &str = "EXAMPLES:
  cs trust             # grant, after reviewing the commands and their scripts
  cs trust --status    # trusted, untrusted or stale, and what is not covered
  cs trust --revoke    # withdraw the grant

The grant covers .cosmon/config.toml, the formulas, and the scripts their
commands run: named from the repository root, named after `cd <dir>` or
`-C <dir>`, or matched by a pattern such as deploy/*.sh. A pattern that
matches more than 256 files has the first 256 read, and only the names of the
others. A change to any of them makes the grant stale.

`not covered` lines name the parts of a command that cannot be followed: a
variable, a substitution, a tool with scripts of its own (npm run), a
directory. They are warnings and never refuse the grant; review those scripts
yourself. Scripts run by a covered script are not followed.

SEE ALSO: cs done --review-shell (review a merge that changes these files).";

pub const PRIME: &str = "EXAMPLES:
  cs prime task-20261028-3daf # print the propulsion reminder for one molecule
  cs prime --hook             # same, for the first running molecule (SessionStart hook)

Prints the current step, its description and exit criteria, and the completed
and pending steps. Read-only; prints nothing for a completed or collapsed
molecule. Remote: `cosmon-remote molecule prime <id>`.";

pub const RESUME: &str = "EXAMPLES:
  cs resume                   # nudge all idle workers
  cs resume worker-3          # nudge one

Convenience alias for `cs patrol --propel --molecule <id>` — maintains the
Propelled regime by re-delivering the propulsion signal. Does NOT change
state or advance molecules.

SEE ALSO: cs patrol --propel (canonical command), cs thaw (frozen workers).";

pub const TEARDOWN: &str = "EXAMPLES:
  cs teardown                 # gracefully stop every worker in the default fleet
  cs teardown --fleet research

SEE ALSO: cs kill (single worker, hard), cs quench (single worker, graceful).";

pub const PURGE: &str = "EXAMPLES:
  cs purge                    # sweep: remove Stopped / Error / Stale workers
  cs purge worker-3           # targeted: remove a single worker (graceful path)
  cs purge worker-3 --force   # targeted + SIGKILL tmux (supersedes `cs kill`)

ADR-052 §D3 collapses `cs kill` + `cs purge` into this one verb: both
are infrastructure teardown. Sweep mode (no argument) stays unchanged;
targeted mode with `--force` replaces `cs kill`.

SEE ALSO: cs freeze (graceful + state preservation), cs teardown
(fleet-wide graceful shutdown).";

pub const MIGRATE: &str = "EXAMPLES:
  cs migrate                           # legacy flat→fleet migration (pre-residence galaxies)
  cs migrate to solo                   # atomic data+git migration to solo residence
  cs migrate to team                   # move to team residence (seal → stage → verify → flip + git-side)
  cs migrate to team --dry-run         # seal manifest, print plan, touch no state
  cs migrate to solo --no-git          # skip the git-side half (data only — outside a git repo)
  cs migrate to solo --no-commit       # stage git-side changes, let operator commit
  cs migrate verify                    # re-walk state, compare against sealed manifest
  cs migrate rollback                  # inverse rename + restore git index / ignore files
  cs migrate rollback --dry-run        # preview the rename pair, touch nothing
  cs migrate genre github-surface --to solo --yes    # scoped: apply solo to one genre (ADR-057)
  cs migrate genre chronicle --to team --yes         # seed orphan branch cosmon/chronicle
  cs migrate genre github-surface --to solo --dry-run  # preview the plan, touch nothing

RESIDENCE VALUES:
  solo       local, single operator (default layout) — state goes into .git/info/exclude
  team       local, shared via git (cosmon-le-repo)  — state goes into .gitignore
  encrypted  local, encrypted at rest                — same gitignore rule as team
  remote     server-backed, network transport        — same gitignore rule as team

EXIT CODES (cs migrate verify, mirrors cs verify):
  0  manifest matches current state (A_pre ⊆ A_post, seal intact)
  1  divergence: offending entries listed on stderr
  2  no manifest on record (pre-migration galaxy or stale state)

The residence migration writes migration-manifest.pre.json at the galaxy
root before touching any state, then stages the new tree alongside as
state.next/, verifies it against the manifest, performs two atomic
rename(2) calls to flip, and finally runs the git-side half:
`git rm -r --cached` on the state directory, appends the state path to
the residence's ignore file (.git/info/exclude for solo, .gitignore for
team-class), and commits `chore(cosmon): migrate to <residence>
residence (git-side)` unless --no-commit is passed. state.prev/ is kept
as the rollback anchor; the pre-migration manifest also carries a
snapshot of the git HEAD and ignore files so rollback restores the git
side byte-for-byte. Orphan files (not tied to any molecule) are carried
in a distinct bucket and never silently discarded.";

pub const HEALTH: &str = "EXAMPLES:
  cs health                   # read-only anomaly catalog, current galaxy
  cs health --all             # every project below the configured root
  cs health --json            # NDJSON: one header line, one line per finding
  cs health --no-tmux         # state-only (skip the tmux liveness probe)

The Witness (ADR-137 Phase 1): a zero-mutation, control-plane-only scan
that surfaces the molecule-health anomaly catalog (A1 unsent-paste, A3
auth-dead, A4 idle-after-complete, A5 idle-running-zombie, A6 overloaded,
A7 ghost-merge, A8 completed-unharvested, A9 crash-zombie) the way
`cs peek` surfaces fleet state. Every signal is read from the state
machine — molecule status, liveness lease, transport probe — NEVER from a
pane glyph (the be1e use/mention guard). It heals nothing; the remedies it
prints are advisory. Exit code: 0 all-healthy, 1 findings present
(CI/monitor-friendly).";

pub const PULSE: &str = "EXAMPLES:
  cs pulse                    # runtime-vitality: RPM tachometer + six voyants
  cs pulse --window 10m       # widen observation window (default 5m)
  cs pulse --json             # cosmon.pulse/v1 NDJSON line (CI/scripting)

Pulse (ADR-138 Phase 1): a zero-mutation, stateless projection of fleet
liveness onto a single tachometer headline + six-voyant strip.

Headline: RPM = dΦ/dt = completions/min in the observation window W.
The event log is the pre-integrated derivative — no stored Φ, no new
state store (IFBDD). A word replaces the number when magnitude lies:
  SPINNING — tokens burn, Φ flat (P==0, B>b_min) → RED
  DRAINAGE OFF — no forward tick in τ → RED

Traffic light (first-match wins):
  RED   — subsystem dead (H_sched>τ) OR fuel exhausted OR spinning
  AMBER — stalled (P==0, L>0, ¬dead) OR starved molecules present
  GREEN — doing work (P>0) OR quiescent (L==0)

Voyant strip: scheduler / drainage / propel / heal / fuel / workers
A dead subsystem serializes 'off' (red-class) — never silently absent.

Provider accounts: the account lines and accounts[] that `cs peek` shows,
from the same reader (allowance left, reset, pace, credits, age, worker
shares). Not on the --swiftbar face.

JSON worker_usage[] contains live canonical usage records with unknown counters
marked unavailable. For OpenCode 2 workers it also includes the observed
provider/model and any terminal rate-limit or quota refusal; for dsh workers,
the latest run's outcome and any refusal. The fuel
percentage still comes from usage events in the journal.

Exit code: always 0 (read-only, non-blocking — callers use --json state).";

pub const PATROL: &str = "EXAMPLES:
  cs patrol                   # run one health sweep
  cs patrol --propel          # nudge stale molecules
  cs patrol --respawn         # restart dead workers
  cs patrol --harvest         # close Completed-but-unmerged molecules
  cs patrol --silence-detect  # flag workers that stopped heartbeating
  cs patrol --livelock        # detect circular blocked-on waits
  cs patrol --event-age       # flag Running molecules with a quiet event log
  cs patrol --heal            # remediate safe anomaly classes, each §5-guarded
  cs patrol --heal --dry-run  # preview the Deacon's actions, mutate nothing

Designed to be run by an external scheduler (cron, launchd) in the
Propelled regime. `--harvest` is the belt-and-suspenders sweep that
complements the tmux pane-died hook installed at `cs tackle` time.
`--silence-detect`, `--livelock`, and `--event-age` are the
runtime-independent stall detectors: they read state from disk only, so
they fire even when `cosmon-runtime` is dead (the watchdog's liveness is
independent of the thing it watches). `--event-age` is the external-modal
backstop — it keys on the age of any event-log append, so it catches a
worker parked at a Claude Code AskUserQuestion modal that emits no
cosmon-visible state. Alerts are tiered by irreversibility: only an
irreversible-class block (signature/push/publish) fires `cs notify`.";

pub const PROJECT: &str = "EXAMPLES:
  cs project                  # materialize surfaces from the ledger
  cs project --check          # dry-run; exit 1 if surfaces are stale
  cs project --fetch          # pull current GitHub Issue state before comparing

Pure projection. Writes STATUS.md / ISSUES.md / GitHub issues per
.cosmon/surfaces.toml. Always safe to rerun. Reads as \"materialize views
from the ledger\" (ADR-052 §D3).";

pub const RECONCILE: &str = "EXAMPLES:
  cs reconcile                # DEPRECATED — see below

DEPRECATED (ADR-052 §D3): use `cs project` instead. The new verb reads
as \"materialize views from the ledger\"; `reconcile` read as \"patch
something that drifted\", which is the framing ADR-052 retires. This
alias will be removed after one release cycle.

SEE ALSO: cs project (canonical).";

pub const STATUS: &str = "EXAMPLES:
  cs status                   # pulse + staleness: age, reconcile, unmerged growth; a dead worker is named, never counted alive
  cs status --verbose         # the same, as a dashboard with a Backlog section
  cs status --fleet research
  cs status --json            # adds `backlog`, `unmerged`, `galaxies`, `hygiene`, `missing_blockers`; `molecules.dead_workers` / `alive_healthy`
  cs status task-20260907-b25f        # one molecule: status/phase/updated_at/terminal
  cs status task-20260907-b25f --json # same four fields, machine-readable

BLOCKED-BY: only completion satisfies a dependency. A collapsed or frozen
      blocker keeps pending dependents held. Human status names those dependents;
      finish and harvest a frozen blocker (`cs complete`, then `cs done`), or collapse and re-nucleate a
      dependent with a new --blocked-by edge after its blocker collapses.
      The pulse also names pending dependents of absent blockers and blockers
      outside the current project. Re-nucleate the dependent with a valid
      --blocked-by edge, or omit the edge. A referenced legacy blocker without
      project_id remains visible to the resident scheduler.

STALENESS: the pulse carries derivatives, not only levels — `oldest 39d · 2 >48h`
      is the age of the oldest waiting molecule and how many are past the
      threshold, from the same arithmetic `cs peek` renders in its vitals
      line. `surfaces ✅ reconciled 2h ago` tells hash-drift from
      projection age: the tick is about the hashes and has never said
      anything about when the projection ran. `3🔀 branch residue (+1 in 3h)`
      counts unresolved molecule branches (`feat/<id>`, never `backup/*` or
      `spore/*`). Active branches and retained branches with a recorded
      lifecycle disposition remain visible but do not inflate that gauge. It
      compares against `<state>/status-gauge.json`, refreshed at most hourly.

HYGIENE: a `clean` token (or, in `--verbose`, a `Hygiene:` line) reports
      whether finishing left residue behind — a zombie session, an
      un-harvested `Completed` molecule, or an unresolved molecule branch.
      `--json`'s `hygiene.clean` is the same verdict for a script to poll;
      human output names every unresolved item. Active work is not residue;
      retained branches show the lifecycle audit disposition that justified
      keeping them.

LEASES: a molecule named by the pilot-lease ledger carries the cockpit
      between sessions and converges by design never, so it is excluded from
      every backlog counter and reported on its own (`+1 lease`). Discovered
      from the ledger, never from an id. In `--json`, `molecules.alive` still
      counts it; `molecules.alive_excluding_leases` and `backlog.count` do not.

NOTE: with a molecule id the answer is the cheap read — no coupling report,
      no token totals, no model attribution, and none of the staleness work
      above. `cs observe <id>` is the full one. The id is exact, never a prefix.

SEE ALSO: cs observe (full molecule read), cs wait (block until it moves),
          cs peek (fractal TUI — same staleness definition),
          cs reconcile (what the freshness signal asks for),
          cs ensemble (full snapshot), cs galaxies list (four-family taxonomy).";

pub const GALAXIES: &str = "IMAGE:
  The fleet of repositories is not a flat list — it is four families,
  classified by the direction the bits flow across the galaxy's boundary:

    infra        bits flow inward    the galaxy enables its sisters
    project      bits flow through   artefacts + illuminated principles
    social-hub   bits flow laterally human-to-human coordination
    editorial    bits flow outward   one-way publication to strangers
    nascent      not yet classified  awaiting W=28d observable tests

EXAMPLES:
  cs galaxies list              # grouped view, one section per family
  cs galaxies list --json       # flat array + `by_kind` totals

SEE ALSO: cs status --json (embeds the same `galaxies` block).";

pub const MUR: &str = "IMAGE:
  Le Mur du Matin est une fresque, pas un tableau de bord d'équipe.
  Quatre bandes horizontales empilées de haut en bas, pas une grille 2×2 :

    ═══ INFRA ══════════════════════════════════════════
        cosmon

    ─── PROJECT ────────────────────────────────────────
        showroom  earshot  cadence  mailroom …

    ─── SOCIAL-HUB ─────  ║  ─── EDITORIAL ─────────────
        showroom  incr.     ║      chancery

  La marge verticale vide entre social-hub et editorial est de
  l'information : elle signale une dérive si un hub dérive vers la
  publication ou inversement. Les positions sont fixes — l'opérateur
  mémorise les adresses comme on mémorise son quartier.

  Sept canaux visuels :
    • taille        log(activité) avec un plancher non-nul
    • couleur       santé, palette par famille (infra blue→red,
                    project green→red, hub rouge-saturé→gris,
                    editorial encre→crème)
    • position      fixe par galaxie
    • halo          épaisseur = North Star (succès, log-scaled)
    • mouvement     réservé à l'alerte de dérive
    • point rouge   ONE galaxie dont le North Star a bougé
                    > variance hebdomadaire hier
    • halo pointillé mesures plafonnées —
                     editorial reach, social-hub authenticity,
                     project principle-value — rendues avec une
                     ligne brisée plutôt qu'une ligne nette.

EXAMPLES:
  cs mur                   # fresque ANSI dans le terminal
  cs mur --json            # structure complète (tiles + delta leader)

SEE ALSO: cs galaxies list (la taxonomie sans la peinture),
          docs/handbook.md (chapitre 'Mur du Matin').";

pub const MOTION: &str = "IMAGE:
  La grande salle de contrôle : un tableau mural qui montre quels trains
  roulent, où, et à quelle vitesse. Cinq bandes verticales, toutes en
  temps quasi-réel (polling 3 s) :

    WORKERS             workers tmux live + molecule + heartbeat
    RUNNING MOLECULES   status=running, step N/M, last_evolve_at
    RECENT COMMITS      git log --since=<window> par galaxy
    RECENT WHISPERS     .md déposés dans .cosmon/whispers/inbox/ (30 min)
    RECENT SPARKS       spark-YYYYMMDD-xxxx créés pendant la fenêtre

  Agrégation cross-galaxy : tout ~/galaxies/*/ avec `.cosmon/`. Même
  mécanique que l'endpoint `GET /motion` de cs-api — la CLI lit le
  système de fichiers localement, pas de daemon, pas d'HTTP.

EXAMPLES:
  cs motion                        # snapshot ANSI (workers + molecules + commits + whispers + sparks)
  cs motion --watch                # refresh 3 s, clear-screen entre cycles
  cs motion --json                 # agent-first (utilise la même forme que /motion)
  cs motion --window 1h            # étend la fenêtre des sections 'recent'
  cs motion --galaxies cosmon,mailroom
  cs motion --include workers,molecules

SEE ALSO: cs-api GET /motion (même payload en HTTP),
          docs/guides/motion-view.md,
          cs peek (TUI fractal, plongée par worker).";

pub const SCHEDULER: &str = "IMAGE:
  cosmon-scheduler is the house's alarm clock. It looks at the wall
  clock every 60s, reads its tablet (`~/.config/cosmon/patrols.toml`),
  and asks: 'was anything supposed to ring now?'. If yes, it fires a
  short-lived command, the command finishes, it dies. Cron-like.

  (See the seven-clocks chronicle and the '2026-04-19 — Deux métiers,
  deux outils' chronicle for the full réveil/veilleur-de-nuit image.)

WHEN TO USE THE SCHEDULER:
  - periodic gesture, short burst (executor-pulse every 2h, mailroom-sync
    every 15min, chronicle-lint every Sunday morning)
  - fire-and-forget: the command finishes on its own
  - no persistent connection to maintain
  If the command must stay alive between fires, use `cs daemons` instead.

EXAMPLES — operator-facing (cs scheduler):
  cs scheduler status                   # pretty table of patrol last-fires
  cs scheduler status --json            # NDJSON, one object per patrol
  cs scheduler status --log-lines 20    # also tail last 20 log lines
  cs scheduler status --state-file /tmp/state.json
  cs scheduler validate                 # lint ~/.config/cosmon/patrols.toml
  cs scheduler validate --config cand.toml   # pre-flight a candidate file

CARDINAL PATROLS (copy-ready reference): docs/guides/patrols-cardinal.md
  cosmon-ward-mayor, reading-club-tick, leaks-watchdog,
  backlog-frontier-rot, digest-personnel — one [[patrol]] block each.

MINIMAL patrols.toml (~/.config/cosmon/patrols.toml):
  [scheduler]
  state_file            = \"~/.cosmon/scheduler.state.json\"
  log_file              = \"~/.cosmon/scheduler.log\"
  kill_switch           = \"~/.cosmon/stand-down.lock\"
  tick_interval_seconds = 60

  [[patrol]]
  name             = \"executor-pulse\"
  interval_seconds = 7200               # cadence: every 2h
  command          = [\"mailroom\", \"executor-pulse\"]
  enabled          = true

  [[patrol]]
  name        = \"chronicle-lint-weekly\"
  cron        = \"0 9 * * 0\"            # cadence: Sundays 09:00
  command     = [\"cs\", \"nucleate\", \"chronicle-lint\"]
  working_dir = \"~/galaxies/example-project\"
  enabled     = true

HOT-RELOAD:
  The scheduler re-reads `patrols.toml` on every tick (default 60s). Edit
  the file, save it, and the change takes effect within one tick — no
  signal, no reload command. Add a patrol = it fires on the next tick;
  disable one = it stops.

KILL-SWITCH:
  `touch ~/.cosmon/stand-down.lock` — the scheduler observes the lock at
  the next tick and quietly skips every patrol until the file is
  removed. No child is killed; already-firing patrols finish on their
  own. Same lock convention as cs daemons (one lockfile silences both
  worlds).

SEE ALSO:
  cs daemons (long-running processes), ADR-050 (unified patrol scheduler).";

pub const SECURITY: &str = "EXAMPLES:
  cs security status                  # show on-disk + recorded posture
  cs security activate                # prepared → active (warn → deny)
  cs security activate --rollback     # active → prepared (deny → warn, ~30s)
  cs security activate --dry-run      # preview the file edits
  cs security activate --no-commit    # write files, leave commit to operator
  cs security activate --no-push      # commit locally, push manually

Operator-only binary posture toggle for the supply-chain layer.
One gesture flips deny.toml + .github/workflows/deny.yml together —
no partial state.

Refuses to run inside a worker context (COSMON_MOL_DIR set): the
posture toggle is a kill-switch peer, manual, non-overridable.

Posture states:
  prepared — supply-chain gates wired, severity = \"warn\". WebAuthn
             câblé, required = false. Default shipping state.
  active   — severity = \"deny\" partout. WebAuthn required = true.
             Reached only by explicit operator gesture.

Records the chosen mode in ~/.config/cosmon/security.toml (cache, not
source of truth — the gate files on disk are authoritative).

SEE ALSO:
  ADR-076 (binary security posture),
  cs key (operator notary key).";

pub const JOURNAL: &str = "EXAMPLES:
  cs journal start                             # open a carnet
  cs journal start --galaxy example --root delib-example-0001
  cs journal note \"Torvalds elected path a\"
  cs journal note --tag insight \"the carnet is the primitive\"
  cs journal note \"!spark implémenter session-to-spark\"  # prefix auto-promotes
  cs journal end                               # seal with BLAKE3 + auto-commit
  cs journal end --no-seal                     # ephemeral scratch close

PROMOTE — turn journal notes into spark molecules:
  cs journal promote 10:46:55                  # promote one note by timestamp
  cs journal promote 10:46:55 10:47:01         # promote several
  cs journal promote --all-spark-prefix        # promote every !spark-prefixed note
  cs journal promote --dry-run                 # show what would be promoted
  cs journal promote --session session-2026-04-22T10-31-31Z 10:46:55

Notes beginning with `!spark ` are automatically promoted by the
session-to-spark LaunchAgent (when installed, fires every 5 min).
Explicit `cs journal promote <ts>` works regardless of prefix and is
idempotent — sidecar markers under .cosmon/state/journals/.promoted/
prevent duplicate sparks.

Exit codes:
  2    a session is already open (on `cs journal start`)
  3    no open session (on `cs journal note` / `cs journal end`)

Journals live under .cosmon/state/journals/ as append-only markdown
files. The seal is a BLAKE3 hash of the body between the frontmatter
and footer — a trace, not a lock (architectural-invariants.md §8b).
Promotion never mutates a sealed journal — markers are sidecar-only.";

pub const SESSIONS: &str = "EXAMPLES:
  cs sessions discover                         # provider sessions in this repo
  cs sessions discover --all --provider codex  # every Codex session on the host
  cs sessions show claude:4940f28e --tail 5    # one session, named exactly
  cs sessions attach --role copilot --follow claude-sid \\
      --as codex:0198aabb --capability observe
  cs sessions list --role primary              # who holds a seat
  cs sessions peers                            # who is around me, and which way
  cs sessions send --to claude-sid --message 'that evidence ref is circular'
  cs sessions inbox                            # read and consume; --peek to look

HAND-OVER:
  cs sessions checkpoint publish --mission task-20260731-e4d0 \\
      --include 'the cockpit' --exclude 'the probe' \\
      --next 'merge-strategy:deny=do not merge before the doc gate' \\
      --evidence 'merge-strategy=docs/adr/168.md'
  cs sessions checkpoint list --mission task-20260731-e4d0
  cs sessions drift claude-sid codex-sid --mission task-20260731-e4d0
  cs sessions takeover show    --mission task-20260731-e4d0
  cs sessions takeover trust                   # which key may seat a pilot
  cs sessions takeover request --mission task-20260731-e4d0 --reason 'quota'

THE OPERATOR GESTURE (the part an agent cannot type for itself):
  cs sessions takeover challenge --mission task-20260731-e4d0 \
      --request req-… --by emmanuel > takeover.txt
  minisign -Sm takeover.txt                    # your passphrase, your gesture
  cs sessions takeover grant --mission task-20260731-e4d0 \
      --request req-… --by emmanuel --attestation takeover.txt.minisig

`--by` is a label; the signature is the authority. A grant with no valid
attestation seats nobody — including one appended straight into the ledger,
because every line is checked when it is *read*. Pin the public key at
`.cosmon/takeover.pub` and commit it, so a swapped trust root is a diff.

WITHOUT TYPING ANYTHING (the hook, mission M6):
  cs sessions hook install --provider claude --user # ~/.claude/settings.json
  cs sessions hook install --provider claude   # .claude/settings.local.json
  cs sessions hook install --provider codex    # ~/.codex/config.toml notify
  cs sessions hook status                      # wired? and what has it cost
  cs sessions checkpoint stage --mission task-20260731-0d49 \\
      --next 'gate:affirm=run just gates before done'
  cs sessions hook uninstall --provider claude --user # leaves foreign hooks untouched
  COSMON_COPILOT_HOOK_OFF=1                    # quiet now, still wired

The hook pings presence, drains the mailbox where the pilot can read it
and publishes a *staged* checkpoint at a transition. It never claims a
seat and never writes a checkpoint's content: a hand-over record is the
pilot's own words, and only its moment is the hook's.

Launch an interactive pilot through the supported identity boundary:
  cs sessions launch claude -- --model sonnet
  cs sessions launch codex -- --model gpt-6-sol

A client that owns a Codex app-server connection forwards only lifecycle kind
and a per-session monotone sequence:
  cs sessions lifecycle --session <sid> --sequence 41 --event turn-start
  cs sessions lifecycle --session <sid> --sequence 42 --event approval-request
  cs sessions lifecycle --session <sid> --sequence 43 --event turn-complete
  cs sessions lifecycle --session <sid> --sequence 44 --event disconnect

The sequence must continue across reconnects. Duplicate and lower sequences
are no-ops. Disconnect records `unavailable` with no state; it is never idle.
Before forwarding its first event, the connected client must establish the
session's presence row with `sessions attach` or a provider hook. Lifecycle
ingress refuses to invent the provider session's pid or cwd. On the existing
row it updates heartbeat, state, source, and sequence, clears lifecycle detail,
and initializes only an absent provider to `codex`. Cosmon does not own or
reconnect the app-server transport.

Codex tool subprocesses use the provider's native `CODEX_THREAD_ID` or
`CODEX_SESSION_ID`. When both are present they must agree. A Codex callback's
`thread-id` must agree with that environment identity too; disagreement
refuses the identity and publishes no presence row. This native identity takes
precedence over a launch marker for presence, takeover checks and lifecycle
guards. Workers retain their dispatch identity instead of an inherited native id.

Each launch also creates a fresh anonymous `COSMON_SESSION_ID` and matching
`COSMON_SESSION_LAUNCH_ID` marker. It replaces inherited pilot ids and clears
inherited Codex native ids before starting the provider. The provider may then
supply its own native identity. When no native environment identity is
available, hooks and tool subprocesses use the marked launch id. This is the
supported Claude tool identity boundary; no Claude native tool environment
binding has been verified. A second launch receives a different anonymous
fallback id, including a resumed provider conversation. Provider arguments pass
verbatim without shell interpolation, and the provider retains its exit status.
Launching does not install hooks: wire them as shown above.

Without a native environment identity or marked launch, pilot callbacks use
the payload's native id: Codex 0.161 legacy `notify` uses `thread-id`; Claude
uses `session_id`. An unmarked inherited `COSMON_SESSION_ID` cannot override
that payload. This callback fallback alone does not establish identity parity
with tool subprocesses. A callback without a usable identity publishes no row
and reports the limitation on stderr. A hook outside a Cosmon galaxy exits
successfully without writing.

The canonical name of a session is `<provider>:<native-session-id>`, and
nothing else ever breaks a tie: a title, a cwd and a modification time
help you recognise a session, never choose one. A selector that matches
zero or two sessions prints the candidates and refuses.

Exit codes (`drift`, matching `cs diverge`):
  0    AGREE — the compared positions match
  1    FINDING — a decidable test fired, both sides cited
  2    INCONCLUSIVE — not comparable; never rendered as agreement

Authority is a lease with an epoch (ADR-168 §D6). A co-pilot may
observe, message and checkpoint; only the operator grants the controls,
and no quota reading transfers them.

SEE ALSO: cs presence (the substrate), cs journal (operator carnet),
cs pilot (cognitive REPL), cs diverge.";

pub const DAEMONS: &str = "IMAGE:
  cosmon-daemon-supervisor is the night watchman. It does not look at
  the clock. It looks at the dogs — processes that must always be
  alive. It reads its tablet (`~/.config/cosmon/daemons.toml`), keeps
  each dog alive; if one dies, it calls it back. Dogs never die
  voluntarily; if they die, it is an accident.

  (See the '2026-04-19 — Le gardien des chiens,
  et le gardien des portes' and '2026-04-19 — Deux métiers, deux outils'
  chronicles for the full gardien-de-chiens / veilleur-de-nuit image.)

WHEN TO USE THE SUPERVISOR:
  - long-running process, persistent connection (Telegram long-polling,
    IMAP IDLE, MCP stdio server, Emacs daemon)
  - must be restarted if it dies
  - throttle respawns to avoid crashloops
  Synthetic examples: notification-bot, archive-service, editor-daemon,
  metrics-dashboard.
  If the command should run once-and-exit on a cadence, use `cs
  scheduler` instead.

EXAMPLES — operator-facing (cs daemons):
  cs daemons list                       # declared daemons (from daemons.toml)
  cs daemons status                     # per-daemon status + last spawn age
  cs daemons status --json              # NDJSON, one object per daemon
  cs daemons reload                     # touch config → supervisor hot-reload
  cs daemons logs --lines 100           # tail the supervisor aggregate log

MINIMAL daemons.toml (~/.config/cosmon/daemons.toml):
  [supervisor]
  state_file  = \"~/.cosmon/daemon-supervisor.state.json\"
  log_file    = \"~/.cosmon/daemon-supervisor.log\"
  kill_switch = \"~/.cosmon/stand-down.lock\"

  [[daemon]]
  name             = \"notification-bot\"
  binary           = \"~/.local/bin/notification-bot\"
  args             = []
  throttle_seconds = 30
  env              = { RUST_LOG = \"info\" }
  log_stdout       = \"~/.local/state/notification-bot/stdout.log\"
  log_stderr       = \"~/.local/state/notification-bot/stderr.log\"
  enabled          = true

HOT-RELOAD:
  `cs daemons reload` touches `~/.config/cosmon/daemons.toml`. The
  supervisor's notify watcher picks up the modification, runs the diff,
  and restarts ONLY the daemons whose spec actually changed (debounce
  ~200ms). Adding a new `[[daemon]]` block makes that daemon appear;
  removing one makes it exit gracefully. No signal sent to the
  supervisor itself.

SUPERVISOR-OF-THE-SUPERVISOR:
  The supervisor itself is a long-running process — it needs its own
  watchman. That is `launchd` (macOS): scripts/install-daemon-supervisor.sh
  installs one LaunchAgent for the supervisor, and launchd keeps it
  alive. The supervisor keeps N dogs alive. One plist, N dogs.

  Install the LaunchAgent:
    scripts/install-daemon-supervisor.sh install
    scripts/install-daemon-supervisor.sh status
    scripts/install-daemon-supervisor.sh uninstall

KILL-SWITCH:
  `touch ~/.cosmon/stand-down.lock` — the supervisor SIGTERMs every
  child and parks them until the file disappears. Same convention as
  cs scheduler (one lockfile silences both).

SEE ALSO:
  cs scheduler (tick-based patrols), ADR-053 (cosmon-daemon-supervisor),
  ADR-016 §Autonomous (the regime this lives in).";

pub const TACKLE: &str = "EXAMPLES:
  cs tackle task-example-0001        # worktree + tmux + Claude (one node)
  cs tackle <mol> --dry-run           # print the bootstrap prompt
  cs tackle <mol> --no-worktree       # reuse current directory
  cs tackle <mol> --base release/2.0  # cut from — and merge back to — that trunk

`--base` makes the integration branch a property of the MOLECULE: the
worker's branch is cut from it, the name is persisted in the molecule's
state, and `cs done` merges back into it with no `COSMON_BASE_BRANCH` in
the environment. Without `--base`, the branch is cut from the ambient
HEAD and `cs done` falls back to COSMON_BASE_BRANCH → origin/HEAD → main,
exactly as before.

`cs tackle` is ALWAYS leaf — it spawns one worker on the named node and
never walks the DAG. To walk a DAG of N≥1 nodes (1 = leaf, N = full
orchestration), use `cs run` instead. Human only. Workers never
self-tackle. Pairs with `cs done`.

Dispatch claims are per molecule and precede model selection. If another
tackle wins, this command exits non-zero and names its worker, adapter and
selected model. An unpinned adapter default is reported as unrecorded.

The historical `--leaf` and `--force-runtime` flags are deprecated
no-ops since the verb-unification: the routing decision is now the
verb itself, not a flag on a polymorphic command.

SEE ALSO: cs run (DAG walk), cs done (teardown), cs wait (block on completion).";

pub const TAG: &str = "EXAMPLES:
  cs tag <mol> --add temp:hot
  cs tag <mol> --remove temp:warm --add temp:frozen

Temperature tags govern backlog curation — see CLAUDE.md § Molecule
Temperature Tags.";

pub const CLAIM: &str = "EXAMPLES:
  cs claim <mol>                 # reserve before cs tackle <mol>

Writes the durable `hold:pilot` tag. The resident runtime defers to a
claimed molecule unconditionally, so a pilot can reserve pending work before
tackling it. Idempotent: claiming an already-claimed molecule is safe.

SEE ALSO: cs release (return work to the runtime), cs tackle (start work).";

pub const RELEASE: &str = "EXAMPLES:
  cs release <mol>               # let cs run consider it again

Removes the durable `hold:pilot` tag. Idempotent: releasing an unclaimed
molecule is safe.

SEE ALSO: cs claim (reserve work), cs run (resident runtime).";

pub const NOTE: &str = "EXAMPLES:
  cs note <mol> \"observed flaky tmux reattach under load\"

Append-only audit trail. Shown in `cs observe` and `cs peek` notes tab.";

pub const WHISPER: &str = "EXAMPLES:
  cs whisper <mol> --message \"check the latest ADR before merging\"
  cs whisper <mol> --file hint.md
  echo \"nudge\" | cs whisper <mol> --stdin
  cs whisper <mol> --message \"…\" --dry-run      # validate, do not paste

Experimental v0. Perturbation port, not a control-plane event.
Refuses unless the target pane's foreground command has an allowed pane
signature. Built-in signatures: claude, claude*, node, <version>, codex,
codex*, agy, and cs (an agy worker's pane runs the `cs agy-pane` driver, which
sends each submitted line to agy as the next turn; a dsh worker's pane runs
`cs dsh-pane`, which resumes the dsh Session for it). A money-stake marker or a
recognised unknown confirmation/menu widget refuses with exit 5; unknown means
the widget is real but its choice is not safe to infer. Ordinary output without those signals is delivered. Routine
permission prompts remain deliverable. A refusal prints the matching rule and
pane tail lines so the operator can inspect the choice. If no tmux session
of the recorded name exists (killed or renamed), it refuses with exit 6
(session not found).

To wait for the worker's answer, follow with `cs wait <mol>`: even on
a completed molecule it returns only after a new commit on feat/<mol>.";

pub const DONE: &str = "EXAMPLES:
  cs done task-example-0001                      # merge + teardown
  cs done <mol> --strategy ff-only                # linear history; attribution off
  cs done <mol> --force                           # skip completion check
  cs done <mol> --if-completed                    # silent no-op if not Completed

Not-the-worker. Legitimate callers: humans, external schedulers
(cron/launchd), and transport watchdogs (tmux pane-died hooks via
`cs done --if-completed`). Required to close the nucleate → tackle →
wait → done cycle: without it the branch never merges and the tmux
worktree persists.

`--if-completed` is the hook-friendly gate: exits success without
touching state when the molecule is not `Completed` or already merged;
otherwise behaves like plain `cs done`, except that a held molecule is
answered `reserved`. Supersedes the
former `cs harvest` verb (ADR-052 §D3).

BASE BRANCH — the branch this merge lands on is resolved once per run,
in this order (first that answers wins):

  1. the molecule's own base, stamped by `cs tackle --base <branch>`
  2. the COSMON_BASE_BRANCH environment variable
  3. `git symbolic-ref refs/remotes/origin/HEAD`
  4. the literal main

Rung 1 is why a `cs done` fired from a tmux hook — whose environment
froze when the tmux server started and never saw a later `export` —
still merges onto the right trunk. Molecules tackled without `--base`
resolve through rungs 2-4 exactly as they always did. `cs done` still
refuses (NotOnBase) when HEAD is not the resolved base: git merges into
the current HEAD, never into a branch by name.

SEE ALSO: cs complete (state transition only), cs tackle (counterpart).";

pub const HARVEST: &str = "EXAMPLES:
  cs harvest --molecule task-example-0001      # DEPRECATED — see below

DEPRECATED (ADR-052 §D3): this alias will be removed after one release
cycle. In scripts and hooks, use `cs done --if-completed <mol>`.

The two differ. When `cs harvest --molecule <mol>` typed by hand lands a
molecule, it runs plain `cs done`, so it also merges one held for a train
(`no-auto-harvest`, `harvest_to:<branch>`). `cs done --if-completed`
answers `reserved` and changes nothing. With `--from-pane-died`, harvest
answers `reserved` too.

SEE ALSO: cs done, cs patrol --harvest (belt-and-suspenders sweep).";

pub const LAND_TRAIN: &str = "EXAMPLES:
  git switch -c train main
  git merge --no-ff -m \"$(cs done A --print-merge-message)\" feat/A
  git merge --no-ff -m \"$(cs done B --print-merge-message)\" feat/B
  cs land-train --check --train-base <main-at-build> --train-tip <train-tip> \\
                --member A=<head-of-A> --member B=<head-of-B>
  # ... gate the train once ...
  cs land-train --train-base <main-at-build> --train-tip <train-tip> \\
                --member A=<head-of-A> --member B=<head-of-B>

Both modes check the same conditions before landing. The base still
equals --train-base; every first-parent commit of base..tip is a --no-ff merge
of the next named member, with that member's pinned head as second parent and
the message `cs done --print-merge-message` renders (trailer lines a hook
appends are tolerated; pass the text with -m \"$(...)\", not -F, so a sign-off
hook sees what it sees for `cs done`); each member is Completed and its branch
is still at its pinned head; each local blocker is merged or earlier in the
train; `[harvest_authority] required` is false; a shell-surface change is covered
by a trust grant; and the checkout permits the fast-forward. Each member's own
commits also pass the guards `cs done` runs before its merge: security review
verdict, publish identity, operator authorship, `scope_allow`, protected paths.
`[hooks] pre_done` is not checked: it runs when each member is closed, after the
base has moved, and a refusal there leaves the train landed.

`--check` leaves refs, the index, the working tree and Cosmon state in place.
Landing checks again under the trunk lock. The base then moves by
`git update-ref <base> <tip> <train-base>`, the lock is released, and each
member is closed with `cs done <id> --expect-head <head>`, stopping at the
first failure. If the train already landed upstream, fast-forward the local base
with `git pull --ff-only` before rerunning. Once the tip is on the local base's
first-parent chain, the rerun skips the landing and its trust check, and closes
only open members. `cs done` warns about changed trusted shell files. Configured
`pre_done` hooks still require trust.

See docs/guides/train-landing.md.";

pub const GATES: &str = "EXAMPLES:
  cs gates slot -- just gates                     # full gate, one slot of the `full_gate` pool
  cs gates slot --pool docker_build -- make image # a project's own heavy command, its own pool
  cs gates slot --pool docker_build --configured  # print the pool's size; exit 3 when unbounded

Pools and sizes come from `[gate_slots]` in .cosmon/config.toml
(`full_gate = N`, `[gate_slots.pools] <name> = N`). The verb waits for a free slot,
runs the command with your stdio, frees the slot when it ends, and exits with the
command's own exit code. A pool with no configured size is unbounded: the command
runs at once, as before. A killed holder frees its slot. `cs done` never takes one.";

pub const STITCH: &str = "EXAMPLES:
  cs stitch <root-id>                    # merge mission's DAG into base under one lock
  cs stitch <root-id> --dry-run          # show planned order, do not touch git
  cs stitch <root-id> --cargo-check      # BLOCKING gate: red check rolls the merge back
  cs stitch <root-id> --push             # `git push origin <base>` after each merge

Walks the DAG closure
rooted at <root-id> via DagPolicy::compile_plan, sorts leaves → root
(Kahn toposort), acquires the trunk lock, then iterates:
  • `git merge --no-ff --no-edit <feat/<mol>>` into base (default `main`)
  • on textual conflict: `git merge --abort`, surface files
  • on untracked debris that duplicates branch content: auto-discard
    and retry; if it differs, report `untracked_overwrite` (NOT a conflict)
  • `--cargo-check` is a GATE, not a label: a red check rolls the merge
    back to its pre-merge SHA (`git reset --hard`), withholds the push,
    and the run exits non-zero (broken-trunk fix, 2026-06-11)
  • a failure poisons only its downstream lineage — independent DAG
    branches keep stitching (no global halt on the first conflict)
  • `--push` is a soft warning (no remote / network hiccup ≠ code failure)

`cs stitch` is the merge half of `cs done` — no worktree removal,
no branch deletion, no tmux teardown. Pair with `cs done` afterwards
when you also want the per-leaf cleanup. SEE ALSO: cs done, cs run.";

pub const STUCK: &str = "EXAMPLES:
  cs stuck <mol> --reason \"waiting on ADR-30 decision\"

Terminal-ish: freezes the molecule with a recorded blocker. Consider
`cs tag <mol> --add temp:frozen` for backlog hygiene.";

pub const AWAIT_OPERATOR: &str = "EXAMPLES:
  cs await-operator <mol> --question \"Sign and transmit the act, or revise?\"
  cs await-operator <mol> --question \"Push to the shared remote?\" --question \"Tag v1.2?\"

Worker-callable (ADR-123). The ONLY sanctioned way to block on an operator
decision at an IRREVERSIBLE boundary (signature transmitted, push to a shared
remote, publish, an authoritative value downstream consumers act on). NEVER
raise an off-cosmon modal (AskUserQuestion) — it is invisible to cosmon and the
DAG stalls silently.

Routes on the molecule's `op-block:<boundary>` capability (granted at nucleation
via `cs nucleate --may-block-on-operator <boundary>`):
  • capability present  → BLOCK: writes blocked_on.json, emits
    worker_blocked_on_operator, tags temp:awaiting-op, and yields. Molecule
    stays Running.
  • capability absent    → SURFACE-AND-CONTINUE: writes responses/needs-review.md
    and tells you to pick a sensible default and keep working (reversible).

SEE ALSO: cs nucleate --may-block-on-operator, cs patrol --event-age.";

pub const HEARTBEAT: &str = "EXAMPLES:
  cs heartbeat worker-3 --status thinking
  cs heartbeat worker-3 --status waiting --detail \"cargo test\"

Worker-callable. Emitted periodically so `cs patrol` can spot stalls.";

pub const NOTIFY: &str = "EXAMPLES:
  cs notify \"v1.2.1 tenant-demo deploy ok\"                    # default channels
  cs notify \"worker quartz silent 240s\" --level warn --molecule cs-20260426-a7e6
  cs notify \"hello\" --channel macos --channel file-drop      # override channels
  cs notify \"automata gen 4096\" --channel telegram          # Telegram DM
  cs notify \"dry test\" --dry-run                              # don't dispatch

Pushes one line to every channel in [notify].channels of .cosmon/config.toml
(macos | file-drop | element | telegram). Best-effort: a single channel failure is
logged but the others still fire. Closes the silent-24h gap by giving the
fleet a primitive to reach the operator's attention surface.";

pub const TOPOLOGY: &str = "EXAMPLES:
  cs topology map                      # PageRank-ranked module graph
  cs topology outline crates/cosmon-core/src/lib.rs
  cs topology symbols MoleculeId

Thin wrapper over the `topon` CLI. Structural view, not runtime state.";

pub const DEPS: &str = "EXAMPLES:
  cs deps <mol>                       # blocking, lineage, citation links
  cs deps <mission> --transitive      # planned children and pipeline closure
  cs --json deps <mol>                # for scripting

Walks `Blocks` / `BlockedBy`, `DecayProduct` / `DecayedFrom`, and citation links.
Only `BlockedBy` is a completion prerequisite; a planner can freeze after
verification while its lineage-linked first child becomes dispatchable.";

pub const PEEK: &str = "EXAMPLES:
  cs peek                         # TUI over the current .cosmon/
  cs peek --phase done,failed     # + the archive; project scope unchanged
  cs peek --phase harvestable     # the harvest queue: finished work still
                                  #   owed a `cs done` (completed, unarchived)
  cs peek --all-galaxies          # same phases, every .cosmon/ + tmux socket
  cs peek --all                   # sugar for --all-galaxies --phase all
  cs peek --no-tui                # plaintext event stream
  cs peek --snapshot              # byte-deterministic 120-col canonical view
  cs peek --snapshot > /tmp/a     # capture from any device, then `diff` two
                                  #   captures and expect zero bytes (see
                                  #   docs/guides/peek-snapshot.md)

The context gauge uses the latest reported turn's input tokens over the
model window. An unknown turn or window shows no percentage; IN/CACHED/OUT/RSN
remain cumulative session counters. Snapshot follows the same rule. JSON keeps
its existing cumulative usage schema and exposes no context percentage.

Antigravity (agy) shows reported input, cache reads, output, and thinking
tokens from the molecule receipt. A dash marks missing counts. JSON includes
the raw counters in agy_usage alongside the canonical usage record, whose
input total includes cache reads. Quota refusals show quota-exhausted with
the reset delay the provider announced, when available.

OpenCode 2 workers show cumulative IN/CACHED/OUT/RSN, reported API cost,
provider/model, and any terminal rate-limit or quota refusal. Input includes
cache reads and writes, and output includes reasoning. A dash marks missing
counts. JSON carries the canonical usage plus opencode model and refusal
metadata. This requires a session started by cs tackle with a usage binding.

DeepSeek Harness (dsh) workers show cumulative IN/CACHED/OUT/RSN summed from
the step usage in the molecule receipt, then the latest run's outcome
(completed, aborted, error <code>, no turn, failed) and any quota-exhausted
or rate-limited refusal. Input includes cache reads and writes. A step that
reported no usage makes the totals unknown, never zero. JSON carries the
canonical usage plus a dsh object with the outcome and refusal.

Provider accounts (codex, claude) appear as account lines under the worker
strip, in --no-tui output and as accounts[] in --json: allowance left per
window, time to reset, pace against an even spread (in deficit or in
reserve, and when the allowance runs out at the current rate), credits when
the provider reports them, and the reading's age, marked stale after ten
minutes. --no-tui and JSON add each worker's share of uncached input plus
output tokens. No rate-limit reading means no account line, never 0%.

The selected dependent's blocked-by detail names a collapsed or frozen
blocker and the operator gesture that can release or replace the edge.

Keys in the TUI: j/k navigate, p tmux pane capture, b/l/e/s/r/n/g
briefing/log/events/synthesis/responses/notes/git tabs.";

pub const WAIT: &str = "EXAMPLES:
  cs wait <mol>                           # block until terminal
  cs wait <mol> --timeout 600             # 10-minute cap
  cs wait <mol> --for completed           # before `cs done`: a collapse fails
  cs wait <mol> --timeout 21600 &  # background; exit 0 = reached, 95 = worker gone, 124 = timed out, 125 = ended otherwise
  cs whisper <mol> -f fix.md; cs wait <mol>   # wait for the correction

This is kubectl-wait, not kubectl-watch. One molecule, bounded poll,
exits 0 when the target is reached, 95 when the molecule's worker is gone
(same liveness as `cs status` dead workers; the output gives the worker's
exit code and reason, or \"unknown\"; `--json` carries them in `worker_gone`),
124 on timeout (target not reached), or 125 at once when the molecule ended
in a terminal status outside the target, such as a collapse under
`--for completed` (the output gives the collapse reason; it will not move
again). Never poll `cs observe` in a shell loop.

After a whisper to a molecule already in the target status, the wait
also covers the worker's answer: it returns once feat/<mol> has moved
past the HEAD the whisper recorded and the pane is no longer working.
A whisper answered without a commit ends on --timeout (exit 124).
If the pane is gone before the answer, the command fails with exit 1, not 95.

SEE ALSO: cs observe (snapshot), cs peek (live fleet view).";

pub const RUN: &str = "EXAMPLES:
  tmux new -d -s runtime cs run <root> --poll-interval 5
  cs run <leaf-id>                   # also valid: 1-node DAG = single dispatch
  cs run <root> --force-runtime      # bypass the ADR-048 backlog-sanity guard

Resident runtime — walks a DAG of N≥1 nodes. Calls `cs tackle` for each
ready node and `cs done` automatically as predecessors complete. The
single-node case (1 = leaf) is the same code path as the N-node case;
`cs tackle <id>` is the no-walk equivalent if the operator wants exactly
one worker without any runtime ceremony.

NEVER run `cs run` in the foreground; always detach via tmux so the
pilot stays responsive.

SEE ALSO: cs tackle (single node, no runtime), docs/handbook.md#one-primitive.";

pub const SPORE: &str = "EXAMPLES:
  cs spore install github:noogram/cosmon/spores/cosmon-dev  # fetch + place
  cs spore validate ./spore.toml --var subject=\"octopus cognition\"
  cs spore run ./bundle/ --var subject=\"...\" --var axes=a,b,c
  cs spore run ./spore.toml --allow-unchecked-seal     # sealed, no TLC
  cs spore export ./spore.toml --out dist/             # bundle hash + ASTRA
  cs spore validate ./spore.toml --json                # NDJSON expansion

VERBS:
  install    fetch a shareable bundle and place it in this project, copying
             its recipes into .cosmon/formulas/ so their pins reach dispatch.
  validate   parse + expand as a dry run; prints the ordered nucleate
             call list, germinates nothing.
  run        parse + expand + seal gate, then germinate the polymer into
             the live state store. --json emits one NDJSON line per molecule.
  export     content-addressed bundle hash + ASTRA descriptive layer (D6).

SEAL (ADR-140 D4): a sealed spore fails closed unless --allow-unchecked-seal
is passed; the status line never claims 'verified' when TLC did not run.

SEE ALSO: cs nucleate (one molecule), ADR-140, docs/design/spore-impl-dag-manifest.md.";

pub const SPORE_VALIDATE: &str = "EXAMPLES:
  cs spore validate ./spore.toml --var subject=\"octopus cognition\"
  cs spore validate ./bundle/ --var axes=a,b,c        # directory ref
  cs spore validate ./spore.toml --json               # NDJSON expansion

Dry run only: parse (N2) + expand (N3), print the ordered
'cs nucleate ... --blocked-by ...' call list, germinate nothing. The seal
is reported but never gated here; use it to inspect what 'cs spore run'
would create. Each --var is coerced into its declared ParamSchema type
before expansion; a list<string> param splits on commas. Every formula file a
node references must exist next to the manifest; a missing one fails, naming
the node and the file.

SEE ALSO: cs spore run, cs spore export, ADR-140 D3.";

pub const SPORE_RUN: &str = "EXAMPLES:
  cs spore run ./spore.toml --var subject=\"...\" --var axes=a,b,c
  cs spore run ./bundle/ --fleet default               # directory ref
  cs spore run ./spore.toml --allow-unchecked-seal     # sealed, no TLC
  cs spore run ./spore.toml --json                     # one NDJSON line/molecule

Germinates the whole polymer: parse + expand + seal gate, then replays the
call list against the live state store via the canonical 'cs nucleate'
path. Every germinated molecule is tagged temp:warm and wired to its
blocked-by predecessors. The seal status note goes to stderr so --json
stdout stays clean NDJSON.

SEAL (ADR-140 D4): a spore with no [spore.seal] germinates freely. A sealed
spore fails closed unless --allow-unchecked-seal is passed, in which case
the status line reads 'seal: present, NOT verified' and never 'verified'.

SEE ALSO: cs spore validate (dry run), cs run (DAG of existing molecules).";

pub const SPORE_EXPORT: &str = "EXAMPLES:
  cs spore export ./spore.toml             # bundle hash to stdout
  cs spore export ./spore.toml --out dist/ # ASTRA into dist/
  cs spore export ./bundle/ --json         # machine-readable

Emits a content-addressed bundle id over the manifest and every recipe
and seal file it references (BLAKE3, sorted paths), plus an
ASTRA-compatible RO-Crate descriptive layer (ADR-140 D6) when
[spore.astra].emit is true. The seal verdict is attached honestly: marked
present/absent and never claimed verified. The bundle hash is stable: the
same bundle content always yields the same id (content-addressing is the
registry, ADR-039).

SEE ALSO: cs spore run, ADR-140 D6, ADR-039.";

pub const SPORE_INSTALL: &str = "EXAMPLES:
  cs spore install github:noogram/cosmon/spores/cosmon-dev
  cs spore install https://github.com/noogram/cosmon/tree/main/spores/cosmon-dev
  cs spore install ../shared/bundle --dest spores/shared   # local copy
  cs spore install github:o/r@v1 --expect-hash blake3:...  # verified fetch
  cs spore install github:o/r --dry-run --json             # plan only

Fetches the bundle (git remote or local path), places it under
<project>/spores/<spore-name>/ unless --dest says otherwise, and copies each
[spore.formulas.*] recipe into .cosmon/formulas/ under the name the recipe
DECLARES — which is the name 'cs tackle' resolves at dispatch. That second
half is why the verb is called install and not add: without it a bundle
germinates fine and then runs with every per-step adapter/model pin silently
inert (task-20260725-eb3b).

SOURCE: a local path, 'github:owner/repo[/subdir][@ref]', a GitHub tree/blob
URL, or any other git remote (use --git-ref / --subdir to pin one).

REFUSALS, all before anything is written: a bundle whose hash does not match
--expect-hash; a bundle missing a file its manifest declares; a symlink
inside the fetched tree; a non-empty destination (without --force); and a
registry that already holds a DIFFERENT recipe of the same name (without
--force), since overwriting changes what already-germinated molecules run.
An identical recipe is a no-op, so re-installing is idempotent.

SEE ALSO: cs spore validate (inspect what was installed), cs spore export
(the id --expect-hash checks), docs/cs-spore.md.";

pub const HELP: &str = "EXAMPLES:
  cs help                         # grouped command reference
  cs help tackle                  # detailed help for one command
  cs help guide                   # embedded operator handbook
  cs help charter                 # visual charter swatch";

pub const REPLAY: &str = "EXAMPLES:
  cs replay                       # spin up the D3 timeline on localhost
  cs replay --since 2026-04-01    # filter by start date

Interactive post-mortem view of events.jsonl.";

pub const VERIFY: &str = "EXAMPLES:
  cs verify <mol>                 # walk the event hash chain
  cs verify <mol> --strict        # also replay gates

Proof-of-work chain integrity check.";

pub const VERIFY_GRAPH: &str = "EXAMPLES:
  cs verify-graph --relation blocks         # check the Blocks subgraph for cycles
  cs verify-graph --relation refines        # check Refines (cycles permitted, reported as WARN)
  cs verify-graph --all                     # every registered relation
  cs verify-graph --all --json              # NDJSON, one row per relation

Tarjan SCC check on the subgraph induced by a typed MoleculeLink
relation. Substrate primitive for the organization-twin programme.
Read-only — does not mutate state.

Exit code:
  0  every DAG-required relation is acyclic
  1  at least one DAG-required relation contained a cycle
  Cycles in non-DAG-required relations (e.g. `refines`) are
  reported but do not flip the exit code.";

pub const SPEC_AUDIT: &str = "EXAMPLES:
  cs spec-audit                          # default: cosmon-run × events.jsonl
  cs spec-audit --fleet default          # explicit fleet (advisory today)
  cs spec-audit --events path/to/events.jsonl
  cs spec-audit --json                   # NDJSON drift report
  cs spec-audit --no-git-probe           # skip the c1cb merge-topology probe

Multi-spec:
  cs spec-audit --spec mycelial-gate     --events .cosmon/state/attestor-events.jsonl
  cs spec-audit --spec attestor-graph    --events .cosmon/state/attestor-events.jsonl
  cs spec-audit --spec witness-freshness --events .cosmon/state/attestor-events.jsonl
  cs spec-audit --spec noogram/specs/MycelialGate.tla   # path also accepted

Ledger audit: replays events through the TLA+ spec and flags drifts. For
--spec cosmon-run (default), drifts include c1cb bypass_merge and
disabled-action-fired. For the noogram specs, drifts are emitted as
spec_invariant_violation with stable (spec, invariant) tags
— see crates/cosmon-core/src/attestor_audit.rs for the full taxonomy
and docs/specs/attestor-events.schema.json for the AttestorEventV1
NDJSON schema. One-shot, not a daemon.
Exit 0 if clean, 1 if any drift is found.";

pub const RELEASE_AUDIT: &str = "EXAMPLES:
   cs release-audit --dry-run             # simulate the release chain on the live tree
   cs release-audit --dry-run --json      # machine report for CI / jq
   cs release-audit --repo /path/to/clone # audit an explicit repo root

Dry-run drift detector for the public cosmon distribution — the release-side
analogue of `cs reconcile --check`.

PRIMARY MEMBRANE — deny-by-default allowlist (ADR-127). Ship nothing except
positively-cleared paths: every tracked, non-purged path must carry a per-path
permit in .cosmon/release-allowlist.toml, or it is a `path-not-permitted`
regression. A new confidential file is caught BY CONSTRUCTION (new = unpermitted
= refused), instead of slipping past a frozen denylist. Content-bound permits
(with a blake3 `seal`) go `permit-stale` when the file changes — cleanliness-now,
not freshness-at-t0. The membrane is ARMED by the presence of the allowlist
file; absent it, the audit runs in legacy denylist mode and says so LOUDLY
(a warning, never a silent pass). Bless paths with scripts/release/
bless-allowlist.sh (a separate tool — the audit stays read-only).

CONTENT BACKSTOP — the legacy detectors still run on permitted files:
  - a private-sibling path dependency reappeared (the claudion vendoring case);
  - a client name reintroduced in a tracked path the rename chain misses;
  - a structural string the chain does not scrub (operator homeserver, etc.);
  - a live instance oidc-identity.toml re-tracked under a non-purged path.
The confidential detector literals live in the PRIVATE, purged-from-release
.cosmon/release-rules.toml (Bucket-3) — not in the shipped source, so the
detector is no longer its own leak. Absent that file the backstop is inert and
the audit warns.

Exit 0 if the distribution is clean, 1 if it would regress. One-shot, not a
daemon; reports, does not remediate. See ADR-127.

The audited repo may exempt structural strings that are intentionally public in
it (e.g. a maintainer-contact domain) via .cosmon/release-audit.toml, each with
a mandatory justification — the same exemption list its own forbid-strings CI
gate should read, so both referees agree.";

pub const TEST: &str = "EXAMPLES:
  cs test --binding-report        # constitution ↔ scenario binding audit

Spec-suite entry point only. This is NOT a wrapper around `cargo test`
— use `cargo test --workspace` for unit/integration tests.";

pub const ARCHIVE: &str = "EXAMPLES:
  cs archive list                         # every archived molecule, all months
  cs archive list --year 2026             # scoped to one year
  cs archive list --year 2026 --month 04  # scoped to one month
  cs archive list --json                  # NDJSON for scripting
  cs archive show <mol>                   # manifest + artifact inventory
  cs archive verify <mol>                 # recompute hashes (exit 1 if tampered)
  cs archive prune --dry-run              # what retention policy would delete
  cs archive prune                        # execute the retention policy

Operator view onto `.cosmon/state/archive/`. Terminal transitions
(`cs done` / `cs collapse` / `cs freeze` / `cs stuck`) populate the
archive when `[archive] enabled = true` in the project config — the
default since 2026-09; set `enabled = false` to opt out. Enabling is
not retroactive. The archive outlives worktree teardown and branch
deletion — a fresh clone sees every merged molecule's canonical
snapshot. If entries never reach `git status`, run
`cs doctor gitignore`.

Retention is controlled by `[archive.retention]` in config.toml:
  keep_all      (default true)  — safety switch; must be false to delete
  max_age_days  (default 0)     — 0 disables the age rule
  max_total_mb  (default 0)     — 0 disables the size rule
  keep_kinds    (default decision, deliberation)

Hash-chain integrity is enforced: a molecule referenced as parent
(DecayedFrom / BlockedBy / MergedFrom) by a kept entry is never
deleted.";

pub const OPT_IN_SHARE: &str = "EXAMPLES:
  cs opt-in-share             # first-run prompt (once per user)
  cs opt-in-share --status    # show current consent state
  cs opt-in-share --decline   # non-interactive: record decline
  cs opt-in-share --accept    # non-interactive: record acceptance
  cs opt-in-share --json      # NDJSON output for scripting

Deny-by-default. The first time `cs init` runs interactively, this prompt
fires automatically (once) and the answer is persisted to
~/.config/cosmon/consent.toml. No trace in your project's git log.

The prompt names the encryption (age), the sole recipient (the Noogram
maintainer), and the no-trace-in-commits guarantee, then asks [y/N].
Anything but an explicit yes is recorded as a decline; `o`/`oui` are still
accepted, from when the prompt was French (noogram/cosmon#76).

The question is asked only where an answer can arrive: stdin AND stdout
must both be terminals. A captured stdout (CI, scripts, `OUT=\"$(cs ...)\"`)
records a decline without asking and says so on stderr. `cs tackle` never
asks — nothing on the dispatch path may block on a human (ADR-163).

SEE ALSO: cs init (the first-run hook site).";

pub const INSPECT: &str = "EXAMPLES:
  cs inspect docs/lore/2026-04-20-x.md      # classify one path
  cs inspect STATUS.md --verbose            # show the matched glob
  cs inspect src/main.rs --json             # NDJSON for scripting

Reads `.cosmon/artifact-map.toml` (ADR-057), matches the path against
declared globs (longest-fixed wins), prints the genre, audience,
derived residence, and computed `rot` (days since last commit).

When the TOML is absent, every path falls through to the `code`
catch-all (backwards-compatible default).

SEE ALSO: cs artifacts audit (walk git ls-files), ADR-057.";

pub const ARTIFACTS: &str = "EXAMPLES:
  cs artifacts audit                # walk git ls-files, count per genre
  cs artifacts audit --json         # NDJSON: one line per genre + summary

Audit exits 0 when the four ADR-057 invariants hold (every tracked
path classifies); exits 1 on any I1 totality violation.

SEE ALSO: cs inspect (classify one path), docs/guides/artifact-map.md.";

pub const CLUSTER: &str = "EXAMPLES:
  cs cluster show                                    # pretty-print the resolved config
  cs cluster show --json                             # machine-readable form
  cs cluster edit                                    # $EDITOR on the file (seeds a template if absent)
  cs cluster bootstrap http://192.0.2.10:4222      # fetch + install from a peer

The cluster.toml file lives at ~/.config/cosmon/cluster.toml and describes
the **topology** of your cosmon cluster (hosts, Tailscale IPs, surfaces
like cs-api and matrix-echo-tick, app bundle ids).

It is **references-not-secrets** by design (ADR-066): paths to credential
files appear here, credentials themselves never do.

New device onboarding: run `cs cluster bootstrap <primary-url>` on the new
device — it fetches /cluster from the primary's cs-api and caches the
topology locally. No code rebuild, no hardcode.

SEE ALSO:
  docs/guides/surfaces-cluster-config.md
  ADR-066 (docs/adr/066-surfaces-cluster-config.md)";

pub const SPARK: &str = "EXAMPLES:
  cs spark \"réunion demain : revoir le pitch\"
  cs spark \"debug the flaky test\" --kind task
  cs spark \"CI broken on macOS\" --kind issue --tag temp:warm
  cs spark \"constellation idea\" --nucleon operator-demo@example.com

A spark is the pre-task — a one-line operator intent dropped into the
Inbox (HOT bucket by default) with the sparker's identity attached. The
demo criterion: operator-demo on her iPhone via
Blink Shell SSH types a single spark and the operator sees it on the
next 'cs peek' refresh. No Claude Code in the chain.

DEFAULTS:
  --kind idea                # 💡 one-line Inbox shape
  --tag  temp:hot            # surfaces in 'cs inbox' HOT bucket
  nucleon_id: git user.email, else $USER@$(hostname)

SACRIFICES: offline fails, auth ≡ SSH access, no push (next
refresh), raw Blink terminal UX, v1 is one-way (no pilot reply from
Inbox).

SEE ALSO: cs inbox (where sparks land), cs tackle (promote to work),
          cs transform (re-kind), cs collapse (reject with reason).";

pub const KEY: &str = "EXAMPLES:
  cs key generate                              # ~/.config/cosmon/operator.key (0600)
  cs key generate --output /tmp/dev.key        # alternate destination
  cs key generate --force                      # overwrite an existing key
  cs key show                                  # print pubkey hex of the default key

Generates a fresh Ed25519 secret (32 bytes of OS randomness, 64-char
lowercase hex) at the path `cs notarize --key` already expects. Silent
rotation is forbidden: without `--force` the command refuses to
clobber an existing key file. For retirement / successor publication,
see ADR-060 (`cs rotate-key`, deferred post-S4).

SEE ALSO:
  cs notarize (sign a molecule under the operator key),
  docs/guides/notary-operator-guide.md, ADR-056, ADR-060.";

pub const INBOX: &str = "EXAMPLES:
  cs inbox                         # vertical pile of atomic actions
  cs inbox --json                  # NDJSON: one row per actionable molecule

The pile has four buckets, top to bottom:
  ✓ completed (awaiting `cs done`)    🔥 temp:hot pending
  ❓ frozen (question from a worker)   ⚡ signal molecules

Keys: j/k move · Enter open briefing · d done · t tackle · w whisper
      · c collapse · r reload · q quit. One panel, one stack — no graph
viewer, no chat, no split, no editor, no dashboard, no search bar — the
deliberate non-features.

Success metric: 5 days out of 7 without opening Claude Code
to pilot cosmon. See docs/guides/inbox-trial.md.

SEE ALSO: cs ensemble (full backlog), cs peek (fractal TUI portal),
cs journal (operator carnet that inbox reads as its sticky top line).";

pub const DROP: &str = "EXAMPLES:
  cs drop                     # universal Inbox gesture — captures whatever is in scope

Equivalent of `cs spark` reachable from hotkey / zsh widget / menubar.

SEE ALSO: cs spark (canonical), cs nucleate spark (formula form).";

pub const LISTEN: &str = "EXAMPLES:
  cs listen                   # voice-driven spark capture (whisper.cpp)
  cs listen --once            # single utterance, then exit

Voice ingress to the fleet. Wraps whisper.cpp transcription and
produces a `spark` molecule per utterance.

SEE ALSO: cs spark, cs drop.";

pub const TAIL: &str = "EXAMPLES:
  cs tail                     # live tail of the current galaxy events.jsonl
  cs tail --all-galaxies      # multiplex all known galaxies

Live `notify`-driven reader over `events.jsonl`. Default scope is the
current fleet; --all-galaxies multiplexes across the registered
cosmon roots.

SEE ALSO: cs events (one-shot dump), cs ensemble (snapshot view).";

pub const DIVERGE: &str = "EXAMPLES:
  cs diverge <mol_id>         # structural agreement check between two sessions

A structural-agreement primitive: two independent sessions on
the same molecule are compared for divergence on the artifacts they
produced. Used by livelock detection and consensus checks.

SEE ALSO: cs observe, cs deps.";

pub const WITNESS: &str = "EXAMPLES:
  cs witness attest <mol>                       # default prior path: <mol_dir>/prior.md
  cs witness attest <mol> --prior-path prior.md # explicit prior file
  cs witness attest <mol> --witness-id ci-bot   # deterministic identity (LaunchAgent/CI)
  cs witness attest <mol> --json                # NDJSON for scripting

Layer-2 witness-quorum seal for stress-test molecules (ADR-085 §3).
A separate cosmon agent reads the prior file's bytes, computes its
BLAKE3 hash, and emits a SealAttested event distinct from the
molecule's tackler session. Refuses if the molecule's class is not
stress-test, or if the witness identity matches the tackler's
session_name (cheap structural-independence check).

SEE ALSO: cs notarize (operator Ed25519 attestation, ADR-056).";

pub const PANEL: &str = "EXAMPLES:
  git diff main | cs panel convene                   # seat the panel from the staged diff
  cs panel convene --diff change.patch               # seat from a diff file
  cs panel convene --diff change.patch --json        # NDJSON for scripting
  cs panel decide --diff change.patch \\
    --vote wheeler=approve --vote torvalds=refuse:breaks I1 \\
    --vote feynman=approve --vote shannon=approve \\
    --vote jobs=approve --out panel.role-log.json    # tally + inscribe role-log

Convene a hash-pinned supermajority panel to gate a *constitutional*
amendment — anything operator-uncapturable, a forbid_operator_* lint, or a
new operator_* field. The cost of amendment rises from O(1 PR) to
O(panel convocation): what was legislative becomes constitutional.

A panel is a fixed constitutional CORE (default wheeler,torvalds,feynman,
shannon) plus rotating SEAT(S) drawn from a POOL by hashing the diff. The
rotating seat is a pure function of the diff, so the convener cannot pick a
friendly judge after seeing the test (audience-after-the-test, delib
20260503-5a74). `decide` refuses ballots from non-panelists and refuses to
rule until every seat has voted. Verdict needs a 4/5 supermajority (--rule).

EXIT CODES (decide): 0 approve, 2 refuse, 1 error.

SEE ALSO: cs notarize (operator Ed25519 attestation), cs witness (quorum seal).";

pub const COLLABORATION: &str = "EXAMPLES:
  cs collaboration bind --issuer https://idp.example --subject pilot-b \\
      --audience cosmon-rpp-demo --tenant demo \\
      --work-owner <owner> --seat review --scope cosmon:work:write \\
      --proof-out ./review.proof                  # proof written once, 0600
  cs collaboration list                           # every binding, no proofs
  cs collaboration show <binding-id>
  cs collaboration revoke <binding-id>            # refuses the next admission and commit

The proof file is the client's secret: move it to the client machine, store
it in its credential store, then delete the file. The host keeps only a
verifier.";

pub const WORK: &str = "EXAMPLES:
  cs nucleate task-work --var topic='review task-2026...-0001'  # reviewer molecule
  cs tackle <reviewer> --adapter codex --model gpt-5.6-sol    # on another provider
  cs work declare <owner> --seat impl=<implementer> --seat review=<reviewer>
  cs work send --to review --text 'finding: the retry loop never backs off'
  cs work inbox                                                # pull what is addressed to me
  cs work ack <key> --considered                               # or --deferred / --rejected
  cs work list <owner>                                         # messages I sent or received

RECIPE — implementer + cross-vendor reviewer (book: how-to/pair-implementer-and-reviewer):
  1. Launch. Nucleate the implementer, then the reviewer with the
     implementer's id as a variable (no `sed` into a brief):
       impl=$(cs nucleate task-work --var topic=\"...\" --json | jq -r .id)
       rev=$(cs nucleate task-work --var topic=\"review $impl\" --var impl=$impl --json | jq -r .id)
       cs work declare \"$impl\" --seat impl=\"$impl\" --seat review=\"$rev\"
       cs tackle \"$impl\" --adapter claude --model <model>
       cs tackle \"$rev\"  --adapter codex  --model <model>
     The owner is the implementer. Pin the model explicitly on each seat.
  2. Implementer brief: goal, the request verbatim, inputs by path,
     numbered items, constraints, deliverables. Read `cs work inbox` at
     each milestone and ack. Send `--phase final` to `review`, naming the
     final sha, before `cs complete`. Notes go to a per-molecule path.
  3. Reviewer brief: use the impl id from the brief to identify the peer;
     challenge at each milestone with `cs work send --to impl`;
     3-6 task-specific checks; recompute one number independently from
     saved outputs; every verdict names the impl sha it reviewed; do not
     `cs complete` until the impl sent `final` or is terminal.
  4. Steer with `cs whisper` to each seat, never with `cs work send`: a
     roster message can be acked --rejected, a steering order must not be.
     A real stop is `cs collapse`.
  5. Watch lifecycle with `cs observe <seat>`. From a declared seat,
     `cs work list` shows its sent and received messages. An impl that is
     collapsed while the reviewer is live, or a reviewer completed against
     an older impl sha, is yours to decide on.
  6. When the implementer terminates, read its reason kind. A worker that
     finished but could not pass the gates for an infrastructure cause
     collapses with `--reason-kind verification_blocked --reason 'work
     committed at <sha>; <gate> failed: <class>'` (find them with `cs
     errors --kind verification_blocked`). That label is the worker's
     claim, never merge-safety evidence: check `git log main..<branch>`
     and whether the failing test touches the diff, then decide. Audit any
     collapsed branch before deleting it.
  7. Settle: `cs collapse <impl> --with-seats` collapses every live seat
     with the owner's reason, skips a completed seat (and prints `cs done
     <seat>`), never merges. Then `cs done` per seat; add `--no-merge` for
     an implementer you already merged by hand.
  8. Continue under a NEW owner: settle the old pair, nucleate both new
     seats with `--decayed-from <old>`, open the brief with \"Continuation
     of <old id> (<reason>): merged, do not redesign: ...; remains: ...\".
     Never re-declare a seat name onto another molecule under the old
     owner. The new reviewer starts cold; that cost is accepted.
  9. Review notes: one file per molecule (notes/<mol_id>.md); regenerate
     aggregates on main. Never union-merge code.
 10. Cost: reviewer on the other or the cheaper provider; strongest
     models for framing and arbitration only. No savings are measured yet.

Neither molecule's lifecycle moves because of a message: retries,
acceptance and integration stay with each molecule's own owner. Provider
diversity, if a formula requires it, is declared on the seat — see ADR-182
§'Provider diversity is a seat property' — not implied by using `cs work`
at all.

SEE ALSO: cs sessions (two live sessions on one mission, human-signed
handover), cs nucleate (create the reviewer molecule), cs tackle (spawn its
worker).";

pub const PRESENCE: &str = "EXAMPLES:
  cs presence ping            # heartbeat for current session
  cs presence ls              # list live sessions
  cs presence gc              # garbage-collect dead sessions
  cs presence detach          # withdraw this session's snapshot (repeatable)
  cs presence poll            # one-shot poll of the text channel, exit

CO-PILOTING (mission co-pilotage M2):
  cs presence ping --provider claude --native-session-id 4940f28e \\
      --role primary --capability mutate
  cs presence ping --provider codex --native-session-id 019823ab \\
      --role copilot --follows claude-sid --capability observe
  cs presence ls --role copilot --follows claude-sid
  cs presence send --to claude-sid --message 'evidence ref is circular'
  cs presence inbox                 # read pending envelopes and consume them
  cs presence inbox --peek          # look without consuming
  cs presence inbox --all           # include already-read envelopes

Live-session registry — who is currently working in the fleet.
Sessions ping their liveness; `ls` enumerates; `gc` reaps the dead.

`send`/`inbox` carry traced envelopes: each has an id, a sequence, a
content hash and a state (queued|read|expired). Delivery is at least
once and consumption is idempotent — a message not acknowledged is
served again, and the same envelope delivered twice is read once.
This is a different channel from `cs whisper --to-session`, whose
plain text line `poll` reads, and from `cs whisper <molecule>`, which
perturbs a worker (ADR-038) and is untouched by any of it.

SEE ALSO: cs ensemble, cs peek (presence row in TUI), cs whisper.";

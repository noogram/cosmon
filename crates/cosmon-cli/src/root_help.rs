// SPDX-License-Identifier: AGPL-3.0-only

//! Long-form help text attached to the root `cs` command.
//!
//! Kept in a separate module so the rich multi-paragraph narrative
//! (pilot workflow, monitoring toolkit, scheduler/supervisor split,
//! archive) lives next to the `Cli` derive in `main.rs` without
//! drowning it. The constants are referenced from
//! `#[command(long_about = ..., after_long_help = ...)]` on `Cli`, so
//! `cs --help`, `cs help`, and the generated man page all read from
//! one source.

use cosmon_filestore::project_upgrade::COSMON_ORCHESTRATION_BODY;

/// Short about, rendered by `cs -h`.
#[must_use]
pub fn about() -> String {
    format!(
        "Cosmon — compose, pilot and audit long-haul AI missions where the trace matters.\n\n\
         {COSMON_ORCHESTRATION_BODY}"
    )
}

/// Long about, rendered by `cs --help` (long form) and by
/// [`clap_mangen::Man`] for the `DESCRIPTION` section of the man page.
#[must_use]
pub fn long_about() -> String {
    format!("{COSMON_ORCHESTRATION_BODY}\n{LONG_ABOUT}")
}

/// Long about attached to the root `cs` command.
///
/// The narrative body — [`long_about`] prepends the canonical
/// [`COSMON_ORCHESTRATION_BODY`] to it.
const LONG_ABOUT: &str = "Cosmon keeps a fleet of AI agents on track. Run several on one \
             codebase and a session will crash, or fill its context window and forget what it \
             was doing, and you lose track of which agent was on what — cosmon gives each a \
             durable identity and writes every step to disk, so a dead session resumes where it \
             stopped and you can always see who is doing what. More generally it runs missions \
             you delegate to AI: it breaks a hard problem into typed, ordered steps, executes \
             them, and records every step so the finished work carries an auditable trace — the \
             reasoning matters as much as the result. Nothing in it is code-specific; it aims \
             just as well at research-grade missions, where a technical lock demands long, \
             decomposed, checkable work. It is model-agnostic, \
             sitting above any model, so your context and data stay with you and a mission can \
             run entirely on local models. Cosmon is the kernel of noogram — the open-source \
             substrate for composing, piloting and auditing missions entrusted to AI systems.\n\n\
             PILOT WORKFLOW — the full cycle is nucleate → tackle → wait → done:\n  \
             cs nucleate <formula> ...       create molecule\n  \
             cs tackle <id>                  spawn ONE worker on this node — always\n                                  \
               leaf, never walks the DAG. The verb is\n                                  \
               picked by the operator: cs tackle = single\n                                  \
               node; cs run = N≥1 nodes (resident runtime).\n  \
             cs wait <id> --timeout 21600 &  # background; exit 0 = reached, 95 = worker gone, 124 = timed out, 125 = ended otherwise\n  \
             cs done <id>                    merge branch to its base + teardown (required!)\n\n\
             WORKER HOST. [transport] backend defaults to tmux. Herdr protocol 22
\
             supports Codex Exec with worker_exit_receipts=true and an explicit
\
             HERDR_SOCKET_PATH. Stops go through the supervising parent; terminal
\
             ids never authorize close. Config changes do not migrate workers.

\
             TASK BRIEFING. 'cs nucleate' writes the task topic and every bound \
             variable into the molecule's durable briefing.md. 'cs tackle' \
             points the worker there for the authoritative task and current \
             step; the pane prompt does not repeat the task text when the \
             briefing has a Task section.\n\n\
             IN-PROCESS FAILURE. If an in-process worker has executed a tool \
             and its agent loop then fails, 'cs tackle' collapses the molecule \
             with reason kind agent_loop_failed. Its branch, worktree and partial \
             synthesis remain for audit. A failure before work still rolls back \
             the dispatch.\n\n\
             A branch that changes the trusted shell surface needs an operator \
             review after merging. Run 'cs done <id> --review-shell' to see the \
             merged diff, grant trust over those on-disk files, and run the \
             post-merge gate before teardown. Declining rolls the merge back.\n\n\
             If a train already landed upstream, switch to the local base, run \
             `git pull --ff-only`, and rerun `cs land-train` to close its members.\n\n\
             DECLARED WORK (ADR-182): a pilot records a finite seat roster \
             with 'cs work declare <owner> --seat a=<molecule> --seat b=<molecule>'. \
             Members use 'cs work send --to <seat> --text <evidence>', \
             'cs work inbox', and 'cs work ack <key> --considered|--deferred|--rejected'. \
             'cs work list <owner>' shows stages for messages the calling member \
             sent or received, from canonical evidence. Messages and receipts never advance \
             a molecule or grant lifecycle authority.\n\n\
             COLLABORATE — 'cs sessions' vs 'cs work'. Two commands cover two \
             different shapes of collaboration; pick by what you are actually \
             running. 'cs sessions' is TWO LIVE SESSIONS ON ONE MISSION: one \
             holds the controls and may change it, the other reads the same \
             material and advises, and only a human signature ('cs sessions \
             takeover grant') moves the controls between them. 'cs work' is \
             SEPARATE MOLECULES — an implementer and a reviewer, say, on the \
             same provider or on two different ones — each with its own \
             lifecycle, branch and permissions, visible in 'cs peek' and \
             harvested on its own, exchanging bounded findings with no \
             authority over each other. Neither replaces 'cs whisper' \
             (pilot-to-worker steering only). A client that already owns a \
             Codex app-server connection may forward content-free lifecycle \
             observations with 'cs sessions lifecycle'; disconnect is typed \
             unavailable, and cosmon never owns that connection. An existing \
             presence row from attach or a provider hook is required.\n\n\
             Pilots NEVER poll 'cs observe' by hand — always use 'cs wait'. \
             Pilots NEVER skip 'cs done' — without it the branch never merges. \
             A failed 'cs done' names the merge error and dirty checkout paths. \
             A galaxy may set [project] merge_subject in .cosmon/config.toml \
             with {mol_id} (required) and {title} (optional); unset keeps \
             the default merge subject. \
             A successful harvest commits trackable archive and event state \
             and skips molecule directories ignored by the project. \
             Pilots NEVER run 'cs run' in the foreground — wrap it in a detached \
             tmux session: tmux new -d -s runtime cs run <root> --poll-interval 5 \
             (cs run calls cs done automatically on completion). The historical \
             '--leaf' and '--force-runtime' flags on 'cs tackle' are deprecated \
             no-ops since the verb-unification: pick the \
             right verb instead.\n\n\
             BASE BRANCH. The branch a molecule merges back into is a property \
             of the MOLECULE, not of your shell: 'cs tackle --base <branch>' cuts \
             the worker's branch from that trunk and persists the name, and \
             'cs done' reads it back. Resolution order: the molecule's own base → \
             $COSMON_BASE_BRANCH → origin/HEAD → 'main'. Tackle without --base and \
             nothing changes — the branch is cut from the ambient HEAD and the \
             harvest uses the environment chain, as it always did. This is what \
             lets you pilot several molecules on several trunks from one session \
             without a git checkout dance, and what lets a 'cs done' fired by a \
             tmux hook (whose environment froze when the tmux server started) still \
             land on the right trunk.\n\n\
             ADMISSION. A project may set [admission].max_active and \
             [admission].min_free_bytes in .cosmon/config.toml. When the number of \
             active molecules (status running with a live worker session) has \
             reached the cap, or the volume holding .worktrees/ has fewer free \
             bytes than the floor, 'cs tackle' exits 1 before any worktree, branch \
             or session exists, naming the bound and the observed value. Unset \
             means no check; a failed free-space probe admits with a notice.\n\n\
             DISPATCH CLAIM. A manual 'cs tackle' and a resident 'cs run' \
             serialize on the molecule before adapter and model selection. \
             The losing tackle exits non-zero and names the winning worker, \
             adapter and selected model; an unpinned adapter default is \
             reported as unrecorded. Every tackle also records WHO dispatched it: \
             'cs tackle --by human' \
             (the default) or 'cs tackle --by runtime:<pid>' (what 'cs run' passes). \
             The walker re-reads each candidate fresh from disk right before dispatch \
             and SKIPS anything no longer Pending, carrying a sticky 'human' claim, \
             or tagged 'hold:pilot'. Use 'cs claim <id>' before reaching for a pending \
             molecule: it writes the durable pilot hold before 'cs tackle', and \
             'cs release <id>' removes it. The runtime defers when its \
             post-lock recheck sees that hold. Otherwise the first tackle \
             to claim the molecule wins. Operators do not normally \
             type '--by'; 'human' is the default.\n\n\
             SPORE (ADR-140) germinates a whole polymer from a shareable \
             'spore.toml' template, the way 'cs nucleate' germinates one \
             molecule. A spore is a parameterizable mission plan: a fleet, \
             per-node formulas, a ParamSchema, a DAG of typed edges, and an \
             optional '.tla' seal. Four verbs, one role each:\n  \
             cs spore install <source>       fetch a shareable bundle and place\n                                  \
               it in this project, copying its\n                                  \
               recipes into .cosmon/formulas/ so\n                                  \
               their per-step pins reach dispatch.\n  \
             cs spore validate <ref>         admission (when declared), then\n                                  \
               parse + expand as a dry run; prints\n                                  \
               the ordered nucleate call list,\n                                  \
               germinates nothing.\n  \
             cs spore run <ref>              admission (when declared), then\n                                  \
               expand + seal gate, then\n                                  \
               germinate the polymer into the live\n                                  \
               state store (every node tagged\n                                  \
               temp:warm, wired to its blocked-by).\n  \
             cs spore export <ref>           content-addressed bundle hash +\n                                  \
               ASTRA descriptive layer (D6).\n\n\
             '<source>' is a local path, 'github:owner/repo[/subdir][@ref]', a \
             GitHub tree/blob URL, or any other git remote. Install refuses \
             before writing anything: on an '--expect-hash' mismatch, a bundle \
             missing a declared file, a symlink in the fetched tree, a non-empty \
             destination, or a registry recipe of the same name with different \
             content (all overridable with '--force' where that is meaningful). \
             An identical recipe is a no-op, so re-installing is idempotent.\n\n\
             '<ref>' is a 'spore.toml' file or a directory containing one. \
             '--var k=v' (repeatable) binds a parameter, coerced into its \
             declared ParamSchema type before expansion. '--json' on validate \
             and run emits NDJSON (agent-first invariant). A spore is a \
             declarative front end over the existing 'cs nucleate' verb, not a \
             new scheduler and not a new molecule type.\n\n\
             SPORE ADMISSION (ADR-183): a manifest with [spore.admission] requires\n\
             '--admission <FILE>' on validate and run. The versioned TOML record\n\
             declares work type, baseline, target base, reporter evidence and\n\
             available review/execution resources. A mismatched work type is\n\
             refused before expansion or allocation; accepted admission emits\n\
             pinned refs, paths, risk, gates, reviewer needs and molecule count.\n\n\
             SEAL GATE (ADR-140 D4), stated honestly: a spore with no \
             [spore.seal] germinates freely ('seal: none'). A sealed spore \
             cannot be proven on a machine without the TLC verifier wired in, \
             so 'cs spore run' fails closed by default and refuses unless the \
             operator opts into the risk with '--allow-unchecked-seal', in \
             which case the status line reads 'seal: present, NOT verified'. \
             It never claims 'verified' when TLC did not run. See \
             docs/cs-spore.md and docs/design/spore-impl-dag-manifest.md.\n\n\
             MONITORING — the operator's toolkit (use these, not tmux/tail/cat):\n  \
             cs peek                         watchdog TUI — every unfinished molecule\n                                  \
               (running, pending, frozen, starved; the\n                                   \
                archive is hidden by default; press A\n                                   \
                to cycle or pass --phase)\n  \
             cs peek --phase done,failed     + the archive (completed + collapsed)\n  \
             cs peek --phase harvestable     the harvest queue — finished work still\n                                  \
               owed a 'cs done' (completed, not yet\n                                   \
                archived, not reopened since)\n  \
             cs peek --all-galaxies          same phases, every project\n  \
             cs peek --all                   sugar for --all-galaxies --phase all:\n                                  \
               everything, every project, archive\n                                  \
               included (multi-galaxy)\n  \
             cs peek --snapshot              byte-deterministic 120-col canonical view\n                                  \
               (same bytes on any device; cf.\n                                   \
               docs/guides/peek-snapshot.md)\n  \
             cs peek --json                  machine view: one JSON document,\n                                  \
               printed once, sorted by molecule id\n  \
             cs status                       names pending dependents held by a\n                                  \
               missing or out-of-project blocker, with a\n                                   \
               re-nucleation gesture\n  \
             cs status <id>                  names dependents held by a collapsed\n                                  \
               or frozen blocker; complete the blocker\n                                   \
               or re-nucleate the dependent with a new\n                                   \
               --blocked-by edge; shows the latest recorded\n                                   \
               briefing outcome and recovery gesture\n  \
             cs ensemble --tag temp:hot      actionable backlog snapshot\n  \
             cs wait <id> --timeout 21600 &  # background; exit 0 = reached, 95 = worker gone, 124 = timed out, 125 = ended otherwise\n  \
             cs events journal <id>          one molecule's whole history, projected\n                                  \
               out of the ledger — including the case\n                                   \
                where the worker produced nothing\n\n\
             THE PER-MOLECULE JOURNAL. 'cs events journal <id>' answers \"what \
             happened to this molecule?\" for every molecule, including the ones that \
             have nothing to show: a dispatch refused before any worker existed leaves \
             no worktree, no artifacts and no molecule-local log, and the journal is \
             where the refusal is readable. It is a PROJECTION of the one canonical \
             ledger ('.cosmon/state/events.jsonl'), never a second file written \
             alongside it — so there is only ever one truth, it exists from the instant \
             'cs nucleate' returns, it survives the worktree teardown and the archival \
             at 'cs done', and asking for it writes nothing. '--json' emits the \
             projected ledger rows verbatim; 'cs done' materialises the same rows into \
             the archive entry as 'journal.jsonl'.\n\n\
             Observability is a fractal portal, not a dashboard: one tool (cs peek), \
             recursive, from fleet overview down to per-molecule artifact. Reach for \
             'cs peek' before 'tmux attach', 'tail -f', or 'cat briefing.md'.\n\n\
             cs peek navigates three continuous scales via zoom keys: '+' steps in \
             (ville → immeuble → peau), '-' steps out, '=' resets to ville. Ville \
             is the fleet table; immeuble is one molecule pleine-page with adjacent \
             neighbours wired by straight monospace DAG cables; peau is the raw \
             artifact (briefing / synthesis / log / …) at full resolution. See \
             docs/guides/peek-zoom.md.\n\n\
             cs peek --json — the machine projection. One JSON document, printed \
             once: {\"filter\", \"molecules\": [{\"id\", \"project\", \"status\", \
             \"heartbeat\", \"last_activity\", \"updated_at\"}]}, sorted by id so two \
             captures of an unchanged fleet diff to nothing. 'status' is the raw core \
             status — the same word 'cs observe --json' reports for the same molecule, \
             never re-lettered, and an unrecognised future status serialises as its own \
             snake_case name rather than being laundered into 'pending'. 'heartbeat' is \
             the liveness tier (active|idle|quiet|stalled|orphaned); 'last_activity' is \
             the timestamp it was classified from, but it folds in tmux's attach-bumped \
             session clock, so merely attaching moves it — 'updated_at' moves only on a \
             state write and is what a stall or orphan patrol should read. 'filter' names \
             the published slice, so absence is distinguishable from filtered-by-design. \
             'project' is a display label, not a join key. '--phase'/'--all' select the \
             same molecules as on screen; '--json' wins over '--snapshot'. No bucket \
             field: that taxonomy is under active redesign, and publishing it would \
             freeze a machine contract to the one object with a demonstrated re-cut \
             cadence. Token counts live in 'cs ensemble --json'.\n\n\
             cs peek also drives the fleet from inside the TUI. Cockpit action \
             keystrokes open a thin modal that fires one 'cs <verb>' and waits: \
             'n' nucleate (formula + topic), 't' tackle the selected row, 'm' \
             merge-and-done (cs done) with y/N confirmation, 'w' whisper a body \
             to the selected worker, '.' append a session note. Esc cancels any \
             modal. Detail-pane letters 'n' and 't' moved to 'N' (notes) and 'T' \
             (tree); the mouse-capture toggle moved from 'm' to 'M'.\n\n\
             cs peek — the '?' overlay, two pages. Page 1 is the keybindings. \
             'Tab' turns to page 2, the GLYPH LEGEND: what every symbol on the \
             table means, stated as what to do about it rather than which enum \
             it maps to. Both pages scroll with j/k and PgUp/PgDn. The legend is \
             derived from the renderers themselves and a test fails when a glyph \
             exists on screen and not in it, so it cannot go stale.\n  \
             The vocabulary it documents: the '♥' column is LIFECYCLE (♥ healthy, \
             💤 idle-awaiting-triage, '·' blocked on something it does not \
             control, 🧊 frozen by design, 👻 running with no tmux behind it, ⚠ \
             self-contradictory, ◌ terminal). 'W' is WHISPER — 🫧 means a human \
             whispered within the last 60 minutes; blank means not in that \
             window, never 'never'. 'T' is TEMPERATURE (🔥 hot, 🌡 warm, ❄ cold, \
             🧊 frozen) and is ORTHOGONAL to ♥ by charter — a hot molecule that \
             is idle shows 🔥 in T and 💤 in ♥, never the same signal twice. \
             '● STEP' packs three signals: the ledger's status glyph, the \
             molecule-health probe, and the step counter — when the first two \
             disagree, believe the probe. Beside the molecule label, 🧠 is the \
             cognition worker and 🎛️ the runtime supervisor. TRUST is lineage \
             coverage, where a '—' is 'not verified yet' and not a low score. \
             ENERGY is '<context bar> <tokens> <cost>', where a lone '·' means \
             no context window was REPORTED — unknown, not zero.\n\n\
             cs peek — presence header strip. When '.cosmon/state/presence/*.json' \
             files exist, a one-line strip under the title lists every live Claude \
             session (galaxy \"headline\"). Stale entries (heartbeat > 3 min) render \
             greyed; files without a heartbeat are dropped. The strip is a read-only \
             wheat-paste over the presence registry owned by C-PRESENCE-CORE ('cs \
             presence ping|ls|gc|poll|send|inbox|lease'). 'send' and 'inbox' are the \
             traced pilot-to-pilot mailbox of ADR-168: 'send' writes one message \
             envelope into a peer session's inbox, 'inbox' reads the pending ones \
             and acknowledges them by id, so a reader that dies before acking sees \
             the message again and one that dies after does not.\n\n\
             cs presence lease — who may pilot a mission, and how the controls \
             change hands (ADR-168 D6). Authority is a lease with an epoch, and a \
             gesture carries the epoch it believes it holds; anything unknown is \
             read-only. 'lease show' prints the holder, the epoch and the \
             unanswered asks; 'lease request' lets a pilot ask and confers nothing \
             by itself; 'lease grant' is the operator gesture that seats a session \
             at the next epoch; 'lease check' answers the guard's question and \
             exits 0 or 1. There is no takeover verb and no quota trigger — the \
             transfer is an operator decision by construction, and since ADR-171 \
             it is an operator *signature*. In one command: 'cs sessions takeover \
             grant --mission M --to S --by N --sign-with <secret-key>' prints the \
             transfer for you to read, then hands the signing to minisign(1), \
             which asks for your passphrase on the terminal — cosmon never sees \
             it, owns no signer, and leaves no '.minisig' behind. When the key \
             lives elsewhere, the three-step form still works: 'takeover \
             challenge' prints the bytes, minisign signs them out of band, and \
             'grant --attestation <sig>' seats the pilot. '--by' is a label an \
             agent can type; the signature is not — and because '--by' is inside \
             the signed bytes, omitting it on the grant makes the signature cover \
             a different transfer, which the refusal now says in those words. \
             Every \
             ledger line is re-checked when it is read against the key pinned at \
             '.cosmon/takeover.pub' ('cs sessions takeover trust' reports it), so \
             a grant appended by hand confers nothing. The ledger is two \
             append-only JSONL files under '.cosmon/state/pilot-lease/', so the \
             whole authority history of a mission reads with cat and jq. Taking \
             the primary seat with 'cs presence ping --role primary --mission M \
             --epoch N' is refused unless the ledger agrees, and a pilot whose \
             lease moved is demoted by its own next heartbeat.\n\n\
             cs peek — ensemble tab ('E' key). Hot-swaps the molecule table for a \
             fleet-wide events view, newest-first. Columns: ts | mol_id | kind | \
             summary. 'j/k' scrolls; Enter closes the tab and zooms on the selected \
             molecule. Useful above N≈50 live molecules when the per-row detail \
             panes drown the signal.\n\n\
             cs peek — non-interactive filter flags: '--filter <str>' \
             pre-populates the TUI '/' field; '--tag <t>' restricts to molecules \
             carrying that tag; '--since <ts|dur>' hides rows older than an \
             RFC-3339 timestamp or a duration suffix ('30m', '2h', '3d'); \
             '--since-event N' keeps only the last N events per molecule in the \
             ensemble view. Together they keep cs peek readable at large N.\n\n\
             cs peek — phases. Every molecule sits in exactly one phase, and the \
             phase is a total function of its status: 'live' (running), \
             'waiting' (pending + queued), 'blocked' (starved — an external \
             authority refused service, ADR-062), 'parked' (frozen), 'failed' \
             (collapsed) and 'done' (completed). The TUI table and the \
             '--no-tui' baseline both default to the unfinished ones — every \
             phase that is not 'failed' or 'done'. The archive is what drowns \
             the daily signal; the frozen, starved and pending rows are the \
             signal, and no other instrument reports them. One flag per axis \
             widens the slice: '--phase' selects the phases ('--phase \
             done,failed' adds the archive, '--phase harvestable' narrows to \
             the harvest queue — completed and not yet archived, i.e. still \
             owed a 'cs done', minus molecules reopened since completion), \
             '--all-galaxies' selects the \
             projects, and neither touches the other's axis. '--all' is sugar \
             for '--all-galaxies --phase all' and is the only flag that speaks \
             to both. The interactive 'A' key \
             cycles the phase filter (unfinished → all → unfinished) with a \
             status-line label; the lowercase 'a' key still toggles the \
             all-projects scope independently. Live transition events (status change, step \
             advance, worker reassignment) are always shown in '--no-tui' \
             mode regardless of the filter — they are the signal the \
             operator subscribed to. See docs/guides/peek-temporalities.md.\n\n\
             REGISTERING A SERVICE — two métiers, two tools:\n  \
             cosmon-scheduler (patrols.toml)   the house's alarm clock. Periodic,\n                                    \
               short-lived gestures — cron/interval fires.\n                                    \
               Example: executor-pulse every 2h, chronicle-\n                                    \
               lint Sunday 09:00, WhatsApp sync every 15min.\n  \
             cosmon-daemon-supervisor          the night watchman. Long-running\n                                    \
             (daemons.toml)                    processes that must stay alive —\n                                    \
               Telegram bot, Emacs daemon, MCP servers.\n\n\
             Decision rule — does the command finish on its own?\n  \
             Yes, re-fire on a cadence               -> cosmon-scheduler\n  \
             No, runs forever, restart if it dies    -> cosmon-daemon-supervisor\n\n\
             Operator views: cs scheduler status / cs daemons list|status|logs|reload.\n\
             Shared kill-switch: 'touch ~/.cosmon/stand-down.lock' silences both,\n\
             and every other autonomous path (patrol, heal, cs ask --execute).\n\
             'cs patrol' waits 120 seconds after a tackle before declaring its\n  \
             worker dead; '--dead-worker-grace-secs' configures that wait.\n  \
             A scan or '--nudge' reports orphans without changing molecule\n  \
             status. '--auto-freeze' and '--auto-collapse' opt into the\n  \
             corresponding lifecycle transitions.\n\n\
             Every patrol also scans live panes for blocking dialogs and pages\n  \
             the operator for update, reasoning, or rate-limit menus. 'cs tackle'\n  \
             checks a codex launch menu before sending its briefing. Startup\n  \
             update policy comes from the operator's codex configuration.\n  \
             An update can end a worker pane. 'cs purge <worker>' reclaims the\n  \
             dead worker without collapsing its Running molecule. Resume with\n  \
             'cs tackle <molecule> --force' in the same worktree.\n  \
             Patrol reports the missing worker but holds its molecule for\n  \
             re-tackle, even with '--auto-collapse'.\n\n\
             SCHEDULER DRY-RUN OUTPUT — four row types, one per patrol:\n  \
             FIRE     patrol is due; dispatch would spawn the command now\n  \
             SKIP     gate rejected (disabled, kill-switch, not-due-yet,\n           \
               already-sunsetted, missing require_env var, …)\n  \
             SUNSET   a [patrol.sunset] convergence rule fired. Scheduler\n           \
               records sunset_decided_at, emits patrol.sunsetted, runs\n           \
               on_sunset hooks, then short-circuits to SKIP on every\n           \
               subsequent tick.\n  \
             INVALID  schema or cadence error (cron parse failure, cadence\n           \
               XOR violation). Exit code 3.\n\n\
             Auto-sunset for probes: attach [patrol.sunset] to stop a measurement \
             campaign on a statistical criterion (variance-threshold / sample-count \
             / operator-trigger-only) instead of a calendar timer. TSV shape and \
             hook flags (notify_telegram, write_chronicle_stub) are described in \
             docs/probes/sample-file-convention.md.\n\
             Canonical image: the chronicle 2026-04-19 'Deux métiers, \
             deux outils' (réveil vs. veilleur de nuit) and 2026-04-19 'Le gardien \
             des chiens, et le gardien des portes' (the supervisor-of-the-supervisor \
             is launchd — one plist for the watchman, N dogs under its care).\n\
             Future: dynamic service registration (today both layers are TOML-\n\
             edited; a planned design will let a service register itself via \n\
             event/API/molecule — see the internal design notes for the design space).\n\n\
             ARCHIVE — durable proof-of-work trail (ADR-030, see docs/archive.md):\n  \
             cs archive list                 every archived molecule, all months\n  \
             cs archive list --year 2026     scoped to one year\n  \
             cs archive show <mol>           manifest + artifact inventory (prefix ok)\n  \
             cs archive verify <mol>         recompute SHA-256 hashes (exit 1 if tampered)\n  \
             cs archive prune --dry-run      what [archive.retention] would delete\n  \
             cs archive prune                execute the retention policy\n\n\
             Terminal transitions (cs done / cs collapse / cs freeze / cs stuck) \
             populate '.cosmon/state/archive/YYYY/MM/<id>/' when [archive] enabled = true \
             in the project config — the default since 2026-09 (issue #60); set \
             enabled = false to opt out. Enabling is not retroactive: molecules that \
             terminated before it was on left nothing behind to archive. The archive \
             outlives worktree teardown — a fresh clone sees every merged molecule's \
             canonical snapshot without running cs. If 'cs archive list' shows entries \
             that never reach git status, run 'cs doctor gitignore'.\n\n\
             Worked example — verify the current month's archive in CI:\n  \
             cs archive list --year \"$(date +%Y)\" --month \"$(date +%m)\" --json \\\n    \
               | jq -r '.entries[].molecule_id' \\\n    \
               | xargs -I{} cs archive verify {}\n\n\
             LOOPS — three places an agent loop can live \
             (chronicle 2026-05-19 'Trois places, un nom différé'):\n  \
             L-Ext         outside cosmon. The loop runs in an external binary \
             cosmon spawns through a tmux pane;\n                \
             cosmon owns spawn / supervision / pane-signature / liveness, \
             nothing of the loop itself.\n                \
             Adapters today: claude, aider, codex, opencode. \
             SupervisionMode = TmuxPane, LoopOwnership = External.\n  \
             L-Native      inside cosmon. The loop runs in-process inside \
             'cs tackle' (cosmon-provider +\n                \
             cosmon-agent-harness); cosmon owns the FSM, tool dispatch, message \
             log, briefing seal.\n                \
             Adapters today: openai, anthropic, llama-cpp (with 'llama' as \
             legacy CLI alias).\n                \
             SupervisionMode = InProcess, LoopOwnership = Cosmon.\n  \
             L-Composite   above cosmon. N typed roles share a typed state \
             (RoleRoutingTable). Vocabulary, not a\n                \
             Rust enum yet — a meta-deliberation refused the \
             three-variant enum because\n                \
             Composite is set-level (a property of an aggregate) while \
             External and Cosmon are atom-level\n                \
             (a property per Adapter). Lives today in academy's meta-fleet, \
             barely instantiated cosmon-side.\n\n\
             A second axis, RuntimeOwnership, names *who runs the model server* \
             the loop talks to (ADR-104). It is orthogonal to LoopOwnership: \
             a Cosmon loop can talk to a Vendor server (openai, anthropic via \
             the Direct-API path) or to an Operated server (llama-cpp \
             in-process, vllm-mlx sidecar). The 2×2 grid:\n  \
             (Cosmon, Operated)    cosmon runs the loop, the operator can pull \
             the model-server's plug.\n                          \
             llama-cpp today (in-process FFI), vllm-mlx tomorrow (Path B \
             sidecar).\n  \
             (Cosmon, Vendor)      cosmon runs the loop, the model server is a \
             vendor cosmon merely consumes.\n                          \
             openai, anthropic today (Direct-API).\n  \
             (External, Vendor)    cosmon spawns an external CLI talking to its \
             vendor cloud.\n                          \
             claude, aider, codex, opencode today (tmux-pane subprocess).\n  \
             (External, Operated)  reserved — no shipped row yet (e.g. \
             self-hosted Codex driven by cosmon).\n\n\
             Per-Adapter axes are read from BUILT_IN_AXES at \
             crates/cosmon-core/src/spawn_seam.rs and validated at every \
             'cs tackle'. ADRs: ADR-099 (ValidatedAdapterName), ADR-101 \
             (SupervisionMode), ADR-103 (LoopOwnership), ADR-104 \
             (RuntimeOwnership).\n\n\
             ADAPTERS — canonical names and their per-Adapter axes \
             (registry projection, ADR-106 D2/D4):\n  \
             claude        (TmuxPane,  External, Vendor)    Claude Code CLI in \
             a tmux pane — vendor cloud. Account connectors are off by default. \
             [adapters.claude].pass_account_connectors = true restores login defaults.\n  \
             aider         (TmuxPane,  External, Vendor)    aider CLI in a \
             tmux pane — non-LLM coding agent.\n  \
             codex         (TmuxPane,  External, Vendor)    OpenAI Codex CLI \
             in a tmux pane — vendor cloud. Interactive steerable TUI by \
             default (whisperable, parity with claude); \
             [adapters.codex].mode = \"exec\" for the legacy fire-and-forget \
             'codex exec' batch path. Strips OPENAI_API_KEY/CODEX_API_KEY \
             from the worker by default (a codex login/ChatGPT worker must \
             not be diverted onto a stale key frozen into the tmux server's \
             env); [adapters.codex].pass_api_key = true opts back into \
             pass-through for an installation that bills codex by API key. \
             Account connectors are off by default. Set \
             [adapters.codex].pass_account_connectors = true to restore login \
             defaults or use --harness features.apps=true for one dispatch. \
             base_url + api_key_env + default_model configure one worker for \
             an OpenAI-compatible gateway without changing global config. \
             [adapters.codex].update = \"auto\" (default) checks before \
             launch and resolves update menus; \"skip\" disables the \
             launch check and skips a menu; \"operator\" only alerts.\n  \
             opencode      (TmuxPane,  External, Vendor)    opencode \
             (sst/opencode) CLI in a tmux pane — vendor cloud. base_url + \
             api_key_env + default_model configure one worker for an \
             OpenAI-compatible gateway without changing global config.\n  \
             agy           (TmuxPane,  External, Vendor)    Antigravity CLI \
             in a tmux pane, in its multi-turn print mode under cosmon's \
             pane driver: the pane is readable and stays open after the \
             brief, a typed line or 'cs whisper' is the next turn, and the \
             raw stream is appended to <mol>/agy-stream.jsonl, where 'cs \
             peek' reads usage and a quota stop.\n  \
             dsh           (TmuxPane,  External, Vendor)    DeepSeek Harness \
             headless profile under cosmon's pane driver: one dsh run per \
             turn, a typed line or 'cs whisper' resumes the dsh Session, \
             '--model <provider>/<model>' becomes a profile patch, and the \
             run events are appended to <mol>/dsh-stream.jsonl, where 'cs \
             peek' reads usage, the outcome and a quota refusal. Refuses any \
             dsh but the tested 0.2.3-alpha.3 (a developer preview).\n  \
             openai        (InProcess, Cosmon,   Vendor)    OpenAI chat-\
             completions HTTP, in-process loop (cosmon-agent-harness).\n  \
             anthropic     (InProcess, Cosmon,   Vendor)    Anthropic messages \
             HTTP, in-process loop (cosmon-agent-harness).\n  \
             llama-cpp     (InProcess, Cosmon,   Operated)  llama.cpp FFI \
             in-process — operator-run weights on operator hardware.\n  \
             llama         (InProcess, Cosmon,   Operated)  legacy CLI alias \
             of llama-cpp (ADR-106 D4) — emits the canonical name in events.\n  \
             local         (InProcess, Cosmon,   Operated)  Ollama OpenAI-compat \
             /v1 in-process loop — the built-in default, no Claude Code.\n  \
             ollama        (InProcess, Cosmon,   Operated)  canonical alias of \
             'local' (task-20260707-7d27) — '--adapter ollama' routes to the \
             same floor and stamps 'ollama' in events.\n\n\
             Selection happens at 'cs tackle' time. Resolution order:\n  \
             'cs tackle --adapter <NAME>'      → CLI flag wins.\n  \
             molecule adapter pin              → durable choice stamped by \
             'cs nucleate --adapter'.\n  \
             formula step 'adapter = \"<NAME>\"'  → per-workflow override \
             (e.g. a deep-think panel pins claude).\n  \
             $COSMON_DEFAULT_ADAPTER            → operator session hammer \
             (one export, everywhere, no committed config).\n  \
             '.cosmon/config.toml::[adapters.default]'  → per-galaxy \
             default for the project.\n  \
             '~/.config/cosmon/config.toml::[adapters.default]'  → global \
             machine-wide default (only when the per-galaxy config is silent).\n  \
             built-in 'local'                  → config-undeletable floor \
             (Ollama-backed, no Claude Code in the default path).\n\n\
             Every 'cs tackle' invocation — with or without the flag — emits \
             one 'adapter_selected' envelope to events.jsonl carrying \
             { adapter_name, selection_source \
             (cli|molecule_pin|formula_step|env_var|config|global_config|default), \
             role_hint?, loop_ownership (cosmon|external) }. The cat-test \
             over the event log answers \"which Adapter ran for this \
             molecule?\" without parsing shell history (jq -c \
             'select(.type == \"adapter_selected\")'). The same envelope is \
             what 'cs demo' will reuse when its --adapter pass-through lands \
             — the demo verb \
             merely forwards the flag to 'cs tackle'; the dispatch site is \
             unchanged.\n\n\
             Discovery path: an unknown name on 'cs tackle --adapter \
             <UNKNOWN>' aborts with a typed 'AdapterNotFound' carrying the \
             available names — no silent fallback (godin's error-path \
             discoverability rule). The full registry projection is exposed \
             read-only via 'cs config adapters [--json]' (cs.adapters.list/v1 \
             envelope, ADR-106 D3).\n\n\
             Loud fallback: a local model hard-\
             failure (crash/oom/timeout/connection-refused) reaches a remote \
             oracle ONLY via 'cs tackle --adapter <REMOTE> --fallback-from-\
             local <CAUSE>'. That re-tackle mints a 'local_fallback' line in \
             the same atom as the 'remote_egress_opt_in' egress grant, so a \
             fallback can never be silent. There is no automatic in-loop \
             fallback; soft 'is the output good?' judgement is undecidable \
             (Rice) and is not a valid cause.\n\n\
             MODEL SELECTION (per-molecule, ADR-097). A model \
             pin is the sibling of the adapter axis, resolved fresh at every \
             'cs tackle' — strong is NEVER inherited, silence resolves cheap. \
             Resolution order:\n  \
             'cs tackle --model <ID>'          → CLI flag wins.\n  \
             molecule 'cosmon_model=<ID>'      → child recommendation stamped \
             with 'cs nucleate --var'.\n  \
             formula step 'model = \"<ID>\"'     → per-workflow pin (does NOT \
             propagate across nucleation).\n  \
             $COSMON_DEFAULT_MODEL (else legacy $ANTHROPIC_MODEL)  → operator \
             session hammer.\n  \
             '.cosmon/config.toml::[adapters.<name>.default_model]'  → \
             per-galaxy default, SCOPED to the adapter.\n  \
             '~/.config/cosmon/config.toml::[adapters.<name>.default_model]'  \
             → global default (only when the per-galaxy config is silent).\n  \
             floor 'None'                      → cosmon pins NO model; the \
             adapter's own default applies (byte-identical to no pin — a \
             strong model is unreachable from silence).\n\n\
             The id is carried opaquely: cosmon keeps no model allowlist. A \
             decidable mismatch between named adapter/model provider families \
             is refused before spawn; unknown ids and self-hosted endpoints \
             remain opaque and pass through. \
             The claude adapter carries the pin on its launch argv as \
             '--model <ID>', which Claude Code ranks above any inherited \
             ANTHROPIC_MODEL, on both 'cs tackle' and the API dispatch path, \
             and also through the ANTHROPIC_MODEL per-session closure-shadow \
             at spawn (no shared-state mutation); \
             the Direct-API adapters take it above their config default_model.\n\n\
             HARNESS SETTINGS (per-step, how the model runs — ADR-177). \
             The model axis pins WHICH model runs; this pins HOW it runs, by \
             handing an opaque 'key=value' pair to the adapter's own override \
             channel. Cosmon recognises ZERO keys: the pair is carried \
             verbatim and logged verbatim as sent, never normalised, and an \
             unknown key fails in the harness's own parser at launch rather \
             than against a cosmon allowlist nobody can version.\n  \
             'cs tackle --harness <KEY>=<VALUE>'  → repeatable; CLI flag \
             wins.\n  \
             formula step '[steps.harness]'       → the per-workflow pin a \
             spore carries.\n  \
             the harness's own config            → reached by cosmon \
             emitting NO key; it is silence, not a cosmon surface.\n\n\
             Merged PER KEY, never wholesale: overriding one key leaves every \
             sibling the step pinned exactly where it was. Carriers: codex \
             takes one '-c key=value' per entry (including \
             'service_tier=default' for Standard / Fast off, and \
             'service_tier=priority' or 'service_tier=fast' for Fast; Fast \
             availability depends on the selected model and account); claude \
             and agy take '--<key> <value>' (agy refuses at launch an \
             'effort' that contradicts its model id's effort suffix); any \
             other adapter (dsh included: it has no per-session settings \
             flag) REFUSES a non-empty \
             map at launch, \
             naming itself — a setting is never silently dropped. The \
             '[adapters.<name>.harness]' config level is deferred (it would \
             sit beside the wholesale-replace 'extra_args' on the same node).\n\n\
             Each resolved key mints one 'harness_setting_selected' line \
             carrying { key, value, selection_source (flag|formula), \
             argv_fragment, channel, harness_version?, launch_status }. That \
             receipt is EX-ANTE: read it as DISPATCHED at, never \"ran at\". \
             Paired with the harness's own echo ('effort_observed', parsed \
             from the harness log and never inferred from the pin), the \
             strongest true sentence is \"cosmon requested E through channel \
             C; the harness's own log reported E\" — a two-party agreement, \
             not a proof of behaviour.\n\n\
             MODEL BUDGET (fail-closed strong-dispatch ceiling, ADR-097). \
             Declare which ids are STRONG (expensive) per adapter and \
             cap strong dispatches per window — both opt-in:\n  \
             '[adapters.<name>].strong = [\"<id>\", ...]'  → the strong \
             cost-class set. FAIL-OPEN: an unlisted id is non-strong (cheap); \
             a cost-class annotation, NOT a validity table.\n  \
             '[model_budget] strong_dispatch_cap = <K>'  → at most K strong \
             dispatches per 'window_hours' (default 24); absent ⇒ no ceiling. \
             'on_overflow' = \"downgrade\" (default — drop to the safe floor) \
             or \"abort\" (refuse).\n  \
             The count is a fold over 'events.jsonl' (never a counter file); \
             the (K+1)th strong pin fails closed and mints a 'model_ceiling_hit' \
             event. SAFE-DEFAULT GUARD: strong is reachable ONLY from --model / \
             a formula-pin; a strong config/env default is dropped to the floor, \
             and a strong '[adapters.<name>].default_model' FAILS 'cs reconcile \
             --check' (config may only downgrade).\n\n\
             Name stability: 'llama-cpp' is the canonical CLI name for the \
             in-process llama.cpp FFI adapter; 'llama' is a legacy alias kept \
             at the CLI seam only (ADR-106 D4) — the persisted ProviderId \
             serialises as 'llama_cpp' with serde(alias = \"llama\"), and \
             AdapterSelected emits the canonical name even when the operator \
             typed the alias. The KebabRenameBait set { openai, llama } is \
             tolerated at input but excluded from the published ProtocolStable\
             Names list the TLA+ invariant I3 RegistryTruth reads \
             (docs/specs/CosmonDocHarness.tla).";

/// References footer appended after the long-help body.
pub const AFTER_LONG_HELP: &str = "REFERENCES:\n  \
             Operator handbook — run 'cs help guide' or read docs/handbook.md \
             for conceptual clarification on cosmon's lifecycle, DAG, tags, \
             and monitoring model.\n  \
             Help-text audit — an internal note records the per-command \
             rationale for the examples rendered here.";

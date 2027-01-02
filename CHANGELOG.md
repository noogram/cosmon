# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The pinned contract is **every user-facing binary a release ships** — `cs`,
`cosmon-remote`, `cosmon-rpp-adapter` and `cs-oidc-mock` all print the version
sealed by the matching git tag (`vX.Y.Z`) and the section heading below. The
canonical list is [`packaging/shipped-binaries.txt`](packaging/shipped-binaries.txt).
Library crates inside the workspace (`cosmon-core`, `cosmon-state`, …) are
internal and versioned independently; they carry no public API guarantee at
this stage.

> The commit-by-commit development history before `0.1.0` is preserved in the
> git log. This file starts its curated, public-facing record at the first
> tagged release.

## [Unreleased]

- **Changes a default.** Claude and Codex workers now start with account
  connectors off. Set `pass_account_connectors = true` under
  `[adapters.claude]` or `[adapters.codex]` to restore access for that adapter.
- fix: **Work could be lost.** When the post-merge gate refused a merge, `cs done` put the base back with a hard reset of the checkout. That erased uncommitted edits of tracked files the merge never touched, and deleted the state files `cs done` had committed just before the merge, among them the archive entries of other molecules. The rollback now undoes the merge and nothing else: local edits stay, and the `chore(state): flush before merge` commit stays on the base.
- fix: **Changes what a refused gate can leave behind.** When a file the merge wrote was edited while the gate ran, `cs done` no longer erases the edit. It leaves the merge on the base, says `NOT rolled back`, names the files and gives the commands that undo the merge by hand. Once the edit is out of the way, the next `cs done` of that molecule runs the gate again and undoes the merge itself if the gate refuses. One case stays manual: when the repository tracks its journal and the merge changed it, every `cs done` writes to that file first, so a rerun cannot undo the merge. Set the edited files aside with `git stash push -- <files>` (add `--include-untracked` for an untracked one), then, while HEAD is still that merge, run `git reset --keep <previous base>`. `cs done` prints both commands.
- fix: **A merge could be closed without its gate.** When `cs done` was killed while the post-merge gate ran, or could not undo a refused merge, the next `cs done` took its own merge for a landing by somebody else and closed the molecule with no gate. It now recognizes the merge, runs the shell-surface check, the gate and the `post_merge` hook, and undoes the merge if the gate refuses. When the records do not say who made the merge, the gate runs. Only a passed gate settles a merge: one that was refused, undone and then brought back to the base is gated again, and new commits on the branch do not hide an older merge without its gate. A branch landed outside `cs done` still gets none, also after a refused `--strategy ff-only`.
- fix: When a hook or a failed signature stopped `git merge` before its commit, `cs done` left the merge in progress, and a later `git commit` landed the branch with no gate. `cs done` now aborts that merge. If a merge is already in progress in the base checkout, it refuses, names that merge and leaves it alone. Both messages say what to do when git refuses to abort because a file changed after the merge wrote it.
- fix: `cs done` merges the branch head it checked. A commit added to the branch after the checks no longer lands with them: it stays on the branch, `cs done` exits 1, and a rerun checks and merges it. The commits `cs done` adds to the branch itself are recognized by id, so a hook that rewrites commit subjects does not hide them and a commit that copies their subject does not pass for one.
- fix: **A changed script could run without review.** `cs trust` covered the scripts a command names from the repository root, and missed those it reaches another way: `cd deploy && sh ./run.sh`, `make -C deploy`, `for f in deploy/r*.sh`. A branch could change such a script, and `cs done` merged it and ran it from `post_merge`. These scripts are now part of what a grant covers, and `cs done` refuses the merge and names them. **Action on upgrade:** in a repository whose commands use one of these forms, the grant reads as stale and its hooks stop until you run `cs trust` again; the message says that nothing you trusted has changed and names the files to review. Other grants stay valid.
- feat: `cs trust` and `cs trust --status` print a `not covered` line for each part of a command they cannot follow, such as a variable or `npm run` (`uncovered` under `--json`). It is a warning and never refuses a grant.
- fix: After a refused `cs done --review-shell`, the trust grant from before the merge is put back as it was. A shell file edited while the gate ran now reads as stale.
- fix: **A file name with an accent blocked every landing.** In a default galaxy the archive of a molecule keeps the names of the files in its `responses/`. One `réponse.md` there made every later `cs done` stop at `flush state dir before merge failed`. Any name git accepts now goes through. When the state flush is refused, for example by a hook, the index is left exactly as it was, with what was staged before; it used to keep the state files staged so far.
- fix: **A moved file hid the place it left.** When a branch moved a source from one crate to another, the post-merge gate checked only the crate that gained it. It now checks both. The scope guard, the shell-surface review of `cs done` and the one of `cs land-train` also see the old path, so a file taken from outside `scope_allow`, or out of the trusted shell surface, no longer leaves unseen. A crate that is renamed or removed makes the gate check the whole workspace.
- fix: `cs done` also handles other accented names as it handles plain ones: a perimeter in `scope_allow`, an artifact left in `molecule/`, an ADR whose number is taken, a journal both sides appended to, an untracked file rescued by `--force`. When it refuses because of a path that is not UTF-8, it names the path.
- fix: **One listed term blocked every later landing.** With a `[confidential_blocklist]`, `cs done` scanned every published file instead of those the landing brought, so a term already on the base refused each new molecule. It now scans the files of the landing: what the gate covers for its own merge, what the landing commit brought for a branch landed by hand. When that cannot be established it still scans every published file, and the refusal says so.
- fix: **Changes what a refused scan leaves behind.** The confidentiality scan now comes before the molecule is recorded as merged. A refusal still leaves the merge on the base, but the molecule stays open and its dependents wait. Remove the term on the branch or on the base and rerun `cs done`: it runs the gate and the scan again over the same files, then the `post_merge` hook, which used to be lost.
- fix: **`DEPLOY GAP` after every landing.** After a `post_merge` hook, `cs done` compared the installed `cs` with the repository it had merged, whatever that repository was, and warned in every galaxy but cosmon's own. The comparison now runs only where `crates/cosmon-cli/Cargo.toml` declares the `cs` binary. Elsewhere there is no warning, and the `post_merge_hook` event has no `deploy_verified` field. A `cs` older than this release cannot read such an event and skips it.
- fix: **Deleted untracked files.** In a repository with `status.showUntrackedFiles=no`, `cs done --if-completed` took a worktree with untracked files for a clean one and removed it, and the files with it. `cs done` and `cs purge` now ask git for untracked files whatever the setting says. New files under `.cosmon/state/` are committed in such a repository too.
- fix: **Keeps an ADR number that is free.** When several ADRs of a branch were added and one collided with the base, `cs done` could give it the number of the next one and move that one as well. Every file whose number is free now keeps it, and only the others get new numbers.
- fix: **Changes what `cs land-train` refuses.** A train moved the base before its members were closed, so the guards of `cs done` compared each branch with a base that already held it, and passed. A member that rewrote one of its protected paths, left a strict `scope_allow`, or carried an identity `[publish_identity]` or `[attribution]` forbids was landed. `cs land-train --check` and the landing now run these guards for each member, over its own commits, before the base moves. They also ask for the review verdict of a security member and check `[git_remote_blocklist]` first. A refusal names the member, changes nothing and exits as `cs done` does. A scope warning that does not refuse names the member. A train has no option to override a guard: close such a member alone with `cs done`.
- fix: `[hooks] pre_done` still runs when each train member is closed, after the base has moved. `cs land-train` now says so, and a closure the hook refuses says that the branch is already on the base (`"merged": true` in JSON) instead of "not merged".
- fix: A rerun of `cs land-train` finishes a member whose closure stopped after `merged_at` was set, for example on uncommitted files in its worktree. It used to call that member closed and leave its worktree and branch.
- fix: **A change made during `cs done` could be lost.** `cs done` saved the copy of the molecule it had loaded earlier, so a `cs tag` that ran meanwhile reported success and its tag disappeared. The window was as long as the archive entry takes to write, and with `--if-completed` as long as the worktree takes to remove. `cs done` now sets only its own fields, on the molecule as it is at that moment.
- fix: `cs done --if-completed` no longer puts back the `process` record it has just cleared, and no longer removes the fleet entry of another molecule that runs under the same worker name.
- fix: **Changes what `cs done` leaves after a refused stop.** When a supervised worker (`worker_exit_receipts = true`) could not be stopped, `cs done` removed its worktree and branch although it might still be writing, and erased the launch record the next run needs. It now keeps the launch record, the fleet entry, the worktree and the branch, and says what to run next: `cs done <id>` once the worker has exited, or `cs done <id> --no-kill` when its supervisor was killed and you have checked that no process is left. It still exits 0. `cs done --if-completed` on a merged molecule now asks for the same stop before it reclaims the worktree; it used to remove the worktree under the worker.
- fix: With `[harvest_authority] required = true`, a rerun of a finished `cs done` now removes a worktree that the first run left behind. It used to return at once. A worktree with uncommitted changes is still refused.
- fix: `cs done` retries a worktree removal that failed half-way also when git speaks another language than English.
- fix: `cs land-train` sees a change to a trusted script marked `export-ignore` in `.gitattributes`, and no longer refuses a valid grant over a script marked `export-subst`.
- fix: **Deleted ignored files.** `git status` does not list the files git ignores, so `cs done` removed a worktree with the results, logs or `.env` a worker had left there, and said nothing. It now copies them to `rescued-ignored/` in the molecule's directory first, where no commit takes them. What can be rebuilt is not copied: `target`, `node_modules`, `__pycache__`, `*.pyc`, Python environments and directories with a `CACHEDIR.TAG`. The report names both.
- fix: **Changes when `cs done` keeps a worktree.** It keeps the worktree and its branch when the ignored files are over 200 MiB or 10 000, hold another git repository, or cannot be listed or copied, and when an untracked file cannot be copied under `--force`. The molecule is closed and the exit code is 0; a warning gives the command that finishes the teardown. `cs done --if-completed` on a merged molecule copies nothing and keeps a worktree whose ignored files would be lost.
- fix: `cs done --if-completed --dry-run` removed the worktree and the branch of a merged molecule. It now prints the plan and changes nothing.

## [0.13.0] — 2026-12-27

### Breaking changes and operator actions on upgrade

- `cs complete` exits 1 when any molecule failed. A script under `set -e`, or
  one that chains with `&&`, now stops there.
- `cs wait` with an explicit `--for` exits 125 as soon as the molecule ends in
  another terminal status. It used to wait until `--timeout` and exit 124.
- `cs tackle` refuses to dispatch while the worker registry cannot be read, and
  names the damaged file. Repair or restore that file, then dispatch again.
- Commands that used to ignore `--config` now act on the state directory it
  names; they are listed under Changes. They used to act on the galaxy found
  from the working directory. Check that every script passing `--config` names
  the galaxy it means.

### Changes

- fix: `cs wait <id> --for completed` on a collapsed molecule waited until `--timeout` (600 s by default) and exited 124, as if the molecule were still working. A molecule that ends in a terminal status outside `--for` now ends the wait at once with exit 125, as `cosmon-remote wait` does, and the output gives the status and the collapse reason (`"error": "other_terminal"` under `--json`). The `cosmon_wait` MCP tool reports the same case instead of a timeout.
- fix: **Work could be lost.** When a re-dispatch failed to start (for instance `cs tackle --force` after a worker died), `cs tackle` deleted the previous worker's worktree and branch: its commits were left to `git fsck` and its uncommitted files were lost. The same happened to a worktree passed with `--workdir`, and could happen when `cs patrol --dialogue-scan` restarted a worker after a Codex update. A failed dispatch now deletes only what it created and says on stderr which earlier worktree or branch it kept. Affects every version since 0.1.0.
- fix: Since 0.10.0, rendering a briefing could prevent a second user of the state directory from reading the entire molecule, including `events.jsonl`. Rendering now respects the process umask for the briefing and its digest. Existing directories and files keep their mode. To restore access, run `chmod 755` on the affected molecule directory and `chmod 644` on its `briefing.md` and `briefing.md.rendered-blake3`.
- fix: The Telegram router (`scripts/cosmon-tg-route.sh`) drops a message nobody can receive into the galaxy of its state directory instead of the host-global fleet, and a tick no longer launches one command per message already handled.
- fix: Interactive `cs peek` reuses unchanged molecule state across refreshes and skips presence files older than 24 hours. An idle dashboard over 2,000 finished molecules now uses 0.55 s of processor time in 25 s, down from 2.55 s.
- docs: Clarify that `cs tackle --force` is required to re-dispatch a non-collapsed molecule after its recorded worker dies or is purged, because the dispatch claim outlives the worker.
- fix: a dispatch no longer replaces an unreadable worker registry with an empty one. `cs tackle` now refuses and names the damaged file; workers already running stay listed.
- fix: The provenance gate (`scripts/check-provenance.sh`) looks a merge up in `docs/provenance-waivers.tsv` before reading its subject, and accepts a waived merge inside the pull request that carries it; five merges already on main get a line.
- fix: The help of the deprecated `cs harvest` and its deprecation notice no longer say it behaves identically to `cs done --if-completed`. A hand-typed `cs harvest --molecule <id>` merges a molecule held for a train (`no-auto-harvest`, `harvest_to:*`), which `--if-completed` answers `reserved`; the notice now names `cs done <id>` for a by-hand merge. Text only; the behaviour is unchanged.
- fix: **Changes the exit code scripts see.** `cs complete` now exits 1 when any molecule failed (missing, collapsed, refused by mindguard, write error); it used to exit 0. A script under `set -e` or using `&&` now stops there.
- fix: Lifecycle commands, event readers, `cs ask`, `cs collapse-receipt`, `cs drop`, `cs fleet`, `cs heartbeat`, `cs prime`, `cs spark` and `cs spore` now honor the state directory selected by `--config`. New molecules use the selected galaxy’s formulas and briefing gates unless overridden.
- fix: Nucleation, decay and merge no longer replace a molecule created the same day when a random id repeats. Cosmon draws again when the id is taken in any fleet or in the legacy store; after 16 taken draws, creation stops and reports the last id.
- fix: Closing an agy or dsh worker pane no longer leaves the agent process running; the pane driver stops it (SIGTERM, then SIGKILL after 5 s).
- chore: Extend the RUSTSEC-2026-0543 (chrono, unmaintained) exception in `deny.toml` to 2027-03-31; no patched version exists.
- docs: The release verification examples pin the certificate identity to the exact tag instead of a pattern, and the guides check a molecule's outcome before harvesting it.

## [0.12.0] — 2026-12-13

- feat: With `[land_train]` configured, `cs land-train --check` and landing refuse stale generated files or unexpected writes on the assembled tip. Refs #266.

- fix: `cs gates slot --configured` reports a missing `[gate_slots]` section, missing pool, zero bound, or unreadable configuration with its path on stderr, retaining exit 0 with the configured count and exit 3 otherwise. Refs #266.

- fix: A completed molecule reopened by a whisper no longer stays in the harvest queue. `cs complete` and the formula tails of `cs evolve` and `cs tackle` record the branch head in the molecule directory (`completion-head`); `cs status` and `cs peek --phase harvestable` leave a `Completed` molecule out while its pane reads as working or its branch has moved past that head, and name it with the reason (`harvestable.reopened` in `cs status --json`, `reopened` in `cs peek --json`). A second `cs complete` re-records the head and puts the molecule back. No lifecycle status is added. `docs/specs/HarvestReopen.tla` models the race, with a must-fail configuration without the guard and a must-pass one with it, both checked by the TLA+ workflow. Refs #266.

- fix: Preserve concurrent molecule edits and transitions when formula gates or native steps fail; retry a conflicting conditional collapse once.

- test: Order the evolve gate timeout fixture after prepare and assert the completed step.

- fix: Preserve formula gate timeout verdicts on macOS when the process group leader has exited before final SIGKILL.

- fix: Enforce formula gate deadlines in tackle and evolve, terminating the process group and preserving captured output.

- fix: Keep gate and native failure tails within 500 bytes on UTF-8 character boundaries; render malformed Unicode patrol subjects and notarization keys without panicking.

- fix: Keyed collapse now reports a conflict and preserves concurrent link updates when the target changes after reservation.

- fix: bump serde_json to 1.0.157 to clear RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659 (cargo audit and cargo deny red on main).

- fix: State missing worker exit codes explicitly in adapter conformance run-exit diagnostics while retaining event JSON.

- fix: Use valid molecule IDs in the run-exit diagnostics conformance test so its assertions can run.

- fix: Complete committee SOR test candidates with neutral plan-quota fields to preserve v1 admission and ordering.

- Adapter conformance RunExit timeouts include molecule events and exit codes, private tmux pane state and hooks, and worker.exit contents.

- feat: `sor` scores plan quota (`SCORE_VERSION = 2`, ADR-193): readings admit or reject a seat (`PlanWindowExhausted`, `WouldSpend`, `BelowClassFloor`, `BillingClassNotAdmitted`) and order admitted seats by earliest long-window reset, then headroom, with ordinal ranks only in the receipt; a future-dated observation is no longer `Fresh`.
- fix: Claude plan hooks retain per-attempt samples and write private machine-wide samples keyed by the resolved account, using a machine-secret keyed digest.

- fix: Handle the shared worker-gone wait error in MCP and cover exit attribution when another molecule has a later worker-exited event.
- fix: `cs wait` returns when the awaited molecule's worker is gone instead of polling to `--timeout`. It exits 95 (distinct from 0 and 124) using the same liveness decision as the dead workers of `cs status`, post-tackle grace included, and prints the worker's exit code and reason or `unknown`; `--json` carries them in a typed `worker_gone` field.
- Every external worker receives `COSMON_MOL_DIR` and `COSMON_PARENT_MOL_ID`; agy, dsh, opencode, and aider now carry the same molecule context as Claude and Codex, checked at the harness process boundary by the adapter conformance suite.

- fix: the provenance gate (`scripts/check-provenance.sh`) accepts `Merge pull request #N from <owner>/feat/<mol_id>` when the branch carries the fold `Merge branch 'feat/<mol_id>'` of that same molecule over a provenance-clean history; a molecule-shaped branch with no fold, or another molecule's fold, is still refused. It had failed on main since 2026-11-28 because every PR now arrives in this shape. PRs #268 and #265 (hand-named `chore/` and `docs/` branches) get per-commit entries in `docs/provenance-waivers.tsv`. A PR to main starts from `feat/issue-<N>` or `feat/<mol_id>`.

- docs: Give background `cs wait` help examples an explicit six-hour timeout and distinguish exit 0 (target reached) from 124 (timed out). The default timeout remains 600 seconds.

- fix: `pin-project-lite` 0.2.17 was yanked from crates.io, which failed `cargo deny` (`error[yanked]`) and `cargo audit`; `Cargo.lock` now pins 0.2.19 (no other crate changes) and the `cargo vet` exemption follows it.

- `docs/specs/cross-machine-collaboration.md` marks W8 delivered after the two-machine run of `scripts/w8-acceptance.sh` (19 steps, 97 checks) and the off-host restore check with `cs sessions checkpoint verify`, resolves O7, and records the two limits of the run: a demo identity provider, and a restore by copy rather than from a configured RR-4b backup path (#212).

- One adapter conformance suite, `crates/cosmon-cli/tests/adapter_conformance.rs`, dispatches `claude`, `codex`, `agy`, `dsh`, `opencode` and `aider` against fake harnesses and checks one table of capabilities through the built `cs` binary: spawn, a completed turn, `--harness` carried or refused, the sandbox posture receipt, the model pin, and `cs whisper`. A capability an adapter lacks is a declared absence with its reason, and a pane adapter without a row fails the suite. The book's adapter page carries the table (#258).

- A `cs tackle` dispatch of `claude`, `codex`, `agy` or `dsh` writes one `sandbox_posture_selected` line on `events.jsonl` with the requested and the realized sandbox posture (`harness-sandbox-off/worktree-boundary`, or `harness-own` when the operator replaced the adapter's flags) and the argv words that carry it. No default changes. The book's adapter page tabulates what the worktree-and-pane boundary contains per adapter (#256).

- `docs/design/acp-transport.md` is a design note on an Agent Client Protocol transport: which harnesses cosmon drives speak ACP (sourced and dated), what the protocol exposes that the pane does not, how it fits ADR-079's adapter obligations, and a measurement-only first increment. No code changes (#257).
- `scripts/w8-acceptance.sh` runs the two-machine acceptance of the collaboration contract: a host with the adapter and the demo IdP, two clients (the second through a forwarded port) exchanging presence, pilot messages, checkpoints and evidence, the third attachment, takeover and post-revocation refusals, and a restore check of a copy of the host state. Every step writes JSON evidence without bearer, proof, host name or path; `local` runs it all on one machine (#212 W8b; see `docs/guides/w8-acceptance.md`).
- `cs sessions checkpoint verify [--mission <ID>] [--json]` resolves every evidence reference of every stored checkpoint on the host and prints each checkpoint's completeness and reference statuses, with the names `GET /v1/pilot/{mission}/checkpoints/{revision}` uses. It writes nothing and exits 0 only when every checkpoint is `complete` or `none_cited`; 1 when one is `incomplete`, 2 when there is no checkpoint, 3 when the store cannot be read (`custody_unavailable`). Run it on a host restored from backup (#212 W8a).
- W7d closes the pilot collaboration surface audit (#212). The server refuses remote takeover requests and reads without writing state, and two-machine acceptance and off-host restore verification remain in W8.

- `cs tackle --adapter dsh [--model <provider>/<model>]` runs a DeepSeek Harness worker under a hidden `cs dsh-pane` driver: one headless `dsh --json` run per turn, the brief first, each line typed into the pane or sent with `cs whisper` resuming the same dsh Session. Raw run events are appended to `dsh-stream.jsonl`, and `cs peek` and `cs pulse --json` show cumulative usage, the latest run's outcome, and quota or rate-limit refusals. `cs tackle` refuses any dsh version but the tested 0.2.3-alpha.3, a model pin without a provider route, and `--harness` (#244).
- `cosmon-remote pilot checkpoint publish|show|compare` and `pilot evidence put|get` reach five new RPP routes under `/v1/pilot/{mission}/checkpoints` and `/v1/pilot/{mission}/evidence/{sha256}` (#212 W7c). A remote checkpoint declares `cosmon.checkpoint/v2` and cites evidence only as `{sha256, size}` of bytes already uploaded for the mission; publication is refused, and writes nothing, unless every cited reference is readable. Reads resolve each reference at the time of the read (`readable`, `unknown`, `missing`, `mismatched`, `unresolvable`) and never store completeness; a store failure is `custody_unavailable`, never a status. Evidence is admitted per mission, up to 1000 digests and 104857600 bytes (`evidence_limit`), at most 1048576 bytes a blob, and no route removes it. The comparison requires `against` and never reports AGREE over an incomplete side. New code `unknown_checkpoint` (404).
- `cs sessions evidence put --mission <ID> <FILE>` admits a host file as evidence of a mission and prints the `{sha256, size}` a v2 checkpoint cites; `evidence get` reads it back. `cs sessions checkpoint publish` and `drift` are unchanged.
- `cs peek` and `cs pulse --json` show OpenCode 2 worker tokens, reported cost, provider/model, and terminal rate-limit or quota refusals (#243).
- `cs peek` shows agy token usage and quota stops with the provider's reset delay. The existing usage event stream supplies agy totals to `cs pulse` (#241).
- An agy worker's pane is readable and stays open after the brief: agy runs in its multi-turn print mode under a hidden `cs agy-pane` driver, a line typed into the pane or sent with `cs whisper` is the next turn, and the raw stream is still appended to `agy-stream.jsonl`, so `cs peek` keeps reading usage and quota stops. The pane ends when agy exits, with agy's exit status in the pane and in `agy-exit.code` (#240).
- `cs tackle --harness` and a formula step's `[steps.harness]` reach agy as `--<key> <value>`, e.g. `--harness effort=high`; agy refuses at launch an effort that contradicts the pinned model id's effort suffix (#245).
- `cs peek` (TUI, `--no-tui`, `--json`) and `cs pulse` show each codex and claude account window: allowance left, time to reset, pace and projected exhaustion, credits when reported, reading age with stale and reset states, and each worker's token share; unknown stays unknown (#242).

- Integration tests locate prebuilt `cs` and `trunk_lock_holder` artifacts when Cargo uses a separate build directory.

### Security

- `ed25519-dalek` moves from 2.x to 3.x so that `curve25519-dalek` resolves to 5.1.0, which fixes RUSTSEC-2026-0620 (scalar multiplication in the AVX-512 backend of 4.1.3, compiled only on nightly). Signatures and minisign verification are unchanged; RFC 8032 vectors and a real minisign signature pin them.

## [0.11.0] — 2026-11-26

- `cs gates slot` supervises the command it runs: the command gets its own process group and TERM, INT and HUP are forwarded to the whole group; `--timeout <secs>` kills the group and records `timed_out`; `--require-dir <path>` refuses to start, or reclassifies a finished run, when the directory is missing or not writable, recording `could_not_run:<reason>`; `--verdict-file <path>` writes `ran:<code>`, `timed_out` or `could_not_run:<reason>`; `--hand-descriptor` lets the command keep a named slot until its last descriptor closes. Without the new flags the exit status is unchanged (ADR-192 I7, decision D).

- `cs pulse` lists each gate-slot pool's holders and queued runs with run age and output-silence age, for runs inside and outside molecules; a record whose lock is no longer held is shown as stale.

- `cs land-train --check` runs every landing check without the trunk lock, the compare-and-swap or any write; landing and `--check` also refuse a member whose blocker is neither landed nor earlier in the same train (ADR-192 I5 and I11).

- A molecule tagged `no-auto-harvest` (or `harvest_to:<branch>`) is never merged by an automatic path: the resident loop, the legacy `cs run` teardown and `on_complete`, the tmux pane-died harvest and `cs patrol --harvest` all land through `cs done --if-completed`, which answers `reserved` and changes nothing. An explicit `cs done <id>` and `cs land-train` still close it (#237).

- A failed Codex Exec launch with a confirmed absent worker now collapses the molecule and preserves its branch and worktree for inspection.
- The resident runtime waits for cross-galaxy blockers to complete and land. Unknown or unreadable blocker records keep the dependent pending.
- `cs run --resident` rejects `--policy noop` before starting the runtime.

- `cs land-train` names the local base in a shell-trust refusal and explains how to resume member closure after the train has already landed upstream.

- Dependencies: `cookie` 0.18.1 → 0.18.3 (RUSTSEC-2026-0594, private cookie nonces can repeat in processes that fork). It is reached only through `axum-test`, a dev-dependency of `apps-transport-http`, so no shipped binary contained it; the cargo-vet exemption moves to 0.18.3 and remains unaudited.

## [0.10.1] — 2026-11-22

- Dependencies: `url` 2.5.8 → 2.5.9 (RUSTSEC-2026-0592, stack overflow in `Url::origin()` on nested `blob:` URLs), which brings `form_urlencoded` 1.2.2 → 1.2.3; the cargo-vet exemption for `url` moves to 2.5.9 and `form_urlencoded` 1.2.3 is exempted, both unaudited.

- The event journal keeps every acknowledged event replayable after an interrupted append: a torn final line, including one cut inside a UTF-8 character, no longer makes the next event reuse or lose a sequence number, and `cs reconcile` rebuilds molecules nucleated after such an append.

- Concurrent writers of the frontier projection each publish a complete file instead of colliding on one temporary name, and a leftover temporary file from an older version no longer blocks `cs reconcile`.

- A molecule frozen at its final step is replayed as frozen, not as completed.

- FileCas can read blobs with a caller-supplied size limit, repairs corrupt blobs on re-upload, and publishes concurrent writes atomically.

- `cs sessions send` takes the mission's mailbox lock when the recipient's presence names a mission, the lock the remote pilot send already takes, so a local and a remote sender no longer pick the same sequence (#212 W7b). Mailbox format, output and exit codes are unchanged.

- `cosmon-remote pilot send/inbox/ack` reaches three new RPP routes under `/v1/pilot/{mission}/messages` (#212 W7b) on the existing pilot mailbox. The author is the bound attachment and the recipient must pilot the mission; a send is idempotent by key, at most 65536 bytes and 1000 unacknowledged messages per attachment; inbox reads without acknowledging, 100 messages or 1048576 bytes per page; ack is safe to repeat.

- A revoked pilot binding no longer keeps its remote attachment place: when a mission already holds two attachments, `cosmon-remote pilot attach` removes the records whose binding was revoked and is accepted if that leaves room. Records of valid bindings are still removed only by their own detach (#212 W7a).

- `cosmon-remote pilot attach/heartbeat/detach/peers` reaches four new RPP routes under `/v1/pilot/{mission}/attachments` (#212 W7a). Mission and attachment come from the operator-provisioned pilot binding; a mission holds at most two attachments, a heartbeat is server-timed and accepted at most once per 10 seconds, detach is safe to repeat and peers writes nothing. Presence takes no role and no lease.

- Repeat `cs land-train --exclude <id>=<head>` for each removed member when landing a rebuilt train. Landing is refused before moving the base or closing members if a member carries excluded work, an excluded ID also appears in the member list, or Git cannot resolve an excluded head (#213).

- `cs land-train --exclude` detects carriers of the removed member's first own commit even when they lack its later pinned head. An excluded head already reachable from the train base has no own commits to check.

## [0.10.0] — 2026-11-19

- `cs tackle --if-needed` on a live worker that matches the request now succeeds even when spawn admission is closed (cap reached or disk floor unmet); a call that would start a new worker is still refused before any worktree, branch or session exists.

- Concurrent `cs sessions checkpoint publish` calls for the same key no longer collide on a shared temporary file: each publication writes its own file and is installed without overwriting, so the surviving record is exactly one publisher's content and a different-content retry is still refused.

- The Assert Guard recognises a removed Rust assertion written with whitespace before the macro bang (`assert !(…)`), which it previously missed.

- `cs tackle --if-needed` exits 0 and prints `already dispatched to <session> (adapter <a>, model <m>)` when the molecule already has a live worker matching any explicit `--adapter`/`--model`; a different adapter or model, or a dead worker, fails as before, and it conflicts with `--force` (#217).

- `cs done` rolls a refused post-merge gate back with a compare-and-swap: the base is restored to its pre-merge revision only while it still points at this invocation's own merge; if it moved, nothing is touched, the refusal names the pre-merge, own-merge and current revisions, and the branch, worktree and session are kept (#214).

- `cs presence detach [--session <SID>] [--json]` removes a session's presence snapshot and nothing else (mailbox, checkpoints, logs and leases stay); repeating it succeeds, writes nothing and reports "nothing to detach".

- `cs sessions ack <key>` acknowledges one pilot-mailbox envelope separately from reading it; duplicate acknowledgments succeed without writing, and unknown keys are refused.

- `cs sessions checkpoint publish` is idempotent on `--id`: the same id with the same content succeeds without writing, other content is refused. It also refuses a checkpoint over 262144 bytes or citing more than 100 evidence references, and evidence that names a path on the publisher's machine; `checkpoint show` refuses a stored record over 262144 bytes.

- Step changes preserve edited `briefing.md` bytes as `briefing.md.edited-<step>` and warn with the saved path and `--var-file` guidance; retries never overwrite an existing backup.

- `cs done --expect-head <oid>` refuses, on the merge path and the already-merged path alike, when the molecule branch tip is not that object id; `cs done --print-merge-message` prints the exact completion merge message (subject and trailers) without changing state (#213).

- `cs done` reports `empty_branch` only for a branch that never had a commit of its own, not for work that reached the base by fast-forward; the harvest queue names plain `cs done <id>` for landed work instead of `--no-merge`, and counts only first-parent merges as landing evidence (#213).

- `cs land-train --train-base <rev> --train-tip <rev> --member <id>=<head>...` lands an operator-built, operator-gated train: under the trunk lock it checks the train's first-parent shape (one `--no-ff` merge per member, pinned head, `cs done --print-merge-message` text), the members, `[harvest_authority] required` and the trusted shell surface, fast-forwards the base by compare-and-swap, releases the lock, then closes each member with `cs done --expect-head`; a rerun after a kill closes only the members still open (#213).

- `cs patrol --propel`, `--nudge` and `--propel-api-stall` no longer nudge a worker waiting on background work: a running Claude background task reported on `Stop`, or a live `scripts/run-gates-bg.sh` run, suppresses the nudge for up to 45 minutes; `cs presence` rows gain an optional `background_tasks` record (count and kinds only) (#216).

- `task-work`, `producer-work`, and `merge-conflict` use the project's own verification gates; `cs nucleate` includes declared `[gates]` commands in the briefing. Existing formula copies need updating: `cs init --upgrade` only backfills missing files and preserves existing ones.

- `cs purge --worktrees` reclaims external build directories a project declares with `[[worktree_reclaim.external]]` (`root`, `base`, optional `suffix`): a worktree's `target` link to `<base>/<molecule-id><suffix>`, and orphans left under a base after `cs done`, for molecules of this store that are Completed or Collapsed and whose build locks are acquired; each item is reported with its base and size, an unmounted base is reported and skipped, an invalid declaration stops the pass, and nothing changes without a declaration (ADR-191, #218).

- `cs complete`: when `surface_visual` refuses and the galaxy lacks `verify-surface`, show `cs init --upgrade` before the nucleation command.

- The resident runtime stamps `merged_at` only when `cs done` exited 0 and git shows the molecule branch reachable from its base; a failed or unmerged `cs done` is logged with the molecule and exit code, leaves `merged_at` unset and keeps dependents blocked (#214).

- The stale-trust refusal now says that one `cs trust` covers every pending closure, that the refused command must be rerun, and that `cs done <id> --review-shell` reviews and grants in one step when the change arrives with the merge; the trust model is unchanged (#215).

- `cs done` of a branch already on the base (landed outside `cs done`, `pre_merge_head..HEAD` empty) runs no post-merge gate and no `post_merge` deploy hook, makes no trust check on their behalf, records the landing commit as `landed_outside_cs_done`, and warns which trusted-shell-surface paths changed between the branch's fork point and the landing commit; a configured `pre_done` under stale trust is refused with its own wording, never "merge rolled back" (#215, #213).

- `cs done` finishes removing a worktree that `git worktree remove` left half-deleted because a process was still writing under it: up to ten retries over five seconds, confined to `.worktrees/<id>` without following symlinks; if the directory remains, the warning names its path, the likely cause and `cs purge --worktrees` (#218).

- `cs done` refuses overlapping uncommitted base-checkout edits before attempting a merge, names the files and asks the pilot to commit or stash them, and preserves the harvestable molecule; unrelated unstaged edits remain allowed (dirty-base preflight requires Git 2.38+).

- `[gate_slots]` in `.cosmon/config.toml` bounds how many full gates run at once on a machine, across every worktree of a galaxy (`full_gate = N`, plus named pools under `[gate_slots.pools]`); `cs gates slot [--pool <name>] -- <command…>` runs a command while holding a slot, and `scripts/run-gates-bg.sh` goes through it. A run waiting for a slot writes `gates.queued` and then `gates.pid` once it holds one; `cs patrol` leaves a queued run alone while its pool has a live holder, and the 45-minute ceiling counts from slot acquisition. Unset keeps today's behaviour; `cs done` never takes a slot. (#214)

- Work messages now show `delivery_state=exhausted` in local and remote work lists when delivery attempts are used up; pulls keep serving other messages and acknowledgment preserves the exhaustion history.

- `cs tackle` refuses a spawn before any worktree, branch or session exists when `[admission].max_active` is reached (active = status running with a live worker session) or the volume holding `.worktrees/` has fewer than `[admission].min_free_bytes` free; the refusal names the bound and the observed value, unset config changes nothing, and a failed free-space probe admits with a notice (#214).

- W-LIST and local `cs work list` expose message metadata only to its sender or recipient; the work roster remains visible to admitted seats.

- Dependencies: `rustix` 1.1.4 → 1.1.6 (RUSTSEC-2026-0486); the cargo-vet exemption moves to 1.1.6 and remains unaudited.

- Recorded a justified exception for RUSTSEC-2026-0543 (chrono is unmaintained, no patched version), to be reviewed by 2026-12-18.

## [0.9.0] — 2026-11-09

### Added

- `cs tackle`: The `agy` adapter (Google Antigravity CLI) is now supported alongside `claude`, `aider`, `codex`, and `opencode`. The pane command is portable POSIX sh (no `set -o pipefail`, which dash rejects): agy's status is written to `agy-exit.code` in the molecule directory and the pipeline exits with it.

- Add the issue #147 W4 acceptance run `tests/e2e/test_work_exchange.py`: two `cosmon-remote` clients with distinct OIDC identities (the second in its own container, no bind mount) exchange `work` messages through the compose stack, each verdict judged on the host store read inside the service container.

- Tighten the opencode liveness probe: the >= 2.2.5 preamble now counts only as a full `> <mode> · <model>` line, not any text containing ` · `.

- Add `[harvest] on_pane_died = "merge" | "mark"` to `.cosmon/config.toml`: `mark` makes the `pane-died` hook record the worker exit without running `cs done`, leaving the molecule in the harvest queue; an unknown value is refused when the config loads. Default stays `merge`.

- Add `agy` (Google Antigravity CLI) as a third interactive pilot provider in `cs sessions launch`, clearing an inherited `ANTIGRAVITY_CONVERSATION_ID` and recognising it as a native caller identity.

- Add container witnesses for mission harvest grants and remote harvest refusals. (#128)

- Add container witnesses for the legacy `required = true` upgrade and for service crashes inside the documented gate and `post_merge` windows. (#128)

- Document bot-reader enrollment, transfer, 409 recovery and verification, with script help and an offline runbook rehearsal. (#146)

- Bot readers durably stop after HTTP/API 409 until an explicit local reconciliation; fenced and transferred sources cannot reconcile. (#146)

### Fixed

- Upgrade bundled SQLite through rusqlite 0.41.1 and the MCP transport to rmcp 3.9.0, clearing RUSTSEC-2026-0459 and RUSTSEC-2026-0462; source builds now require Rust 1.89 (ADR-189).

- `cs done`: a merge rolled back by the post-merge gate is no longer listed as `merged` in the action list (text and `--json`); it reads `merge rolled back by post-merge gate (NOT merged)`, and the footer says the base branch was restored. Exit code (1) and the molecule staying harvestable are now pinned by tests.

## [0.8.0] — 2026-10-30

### Breaking changes and operator actions on upgrade

- RPP adapter: a binding that declares `[scopes]` is the scope ceiling; token
  scopes cannot widen it. Its `allowed` list is the complete grant for every
  scope, and `allowed = []` grants nothing. A binding without a `[scopes]`
  section keeps admission on the token's scopes, as before. Before upgrading,
  check that every binding with a `[scopes]` section lists each scope its
  holder uses.
- RPP handoff bootstrap preserves an explicit `scopes = []` as `[scopes]
  allowed = []`, so a token cannot supply write authority. Omitted handoff
  scopes keep the defaults and now log a warning naming the binding and the
  scopes it grants. Existing bindings remain operator-owned: bootstrap reports
  drift without rewriting them. Review bindings created from empty handoffs
  and set `[scopes] allowed = []` explicitly where no grants were intended.
  (#209)
- A collapsed molecule is now terminal for lifecycle writes: `cs stuck` and
  `cs evolve` refuse a molecule in a terminal status before changing energy or
  events, where they could previously move it out of that status. Completed to
  Frozen (freeze on last step) is still permitted. Scripts that relied on
  reviving a collapsed molecule with either command must nucleate a new one.
- `POST /v1/molecules` no longer returns the adapter's local `molecule_dir`
  path in its response. Clients that read that field must stop depending on it.

### Added

- RPP and `cosmon-remote`: `decay` — `POST /v1/molecules/{id}/decay`,
  `cosmon-remote molecule decay <id> --formula … --reason …`. An idea, issue or
  deliberation completes and one product molecule is nucleated from the named
  formula. The route calls the operation `cs decay` calls
  (`cosmon_state::ops::decay`). It creates exactly one product, as `cs decay`
  allows; there is no `--count` or `--chain` on the wire. Scope
  `cosmon:molecule:write`.
- RPP and `cosmon-remote`: `merge` — `POST /v1/molecules/merge`,
  `cosmon-remote molecule merge <id> <id>… --formula … --reason …`. The
  sources complete and one synthesis molecule is nucleated. Every source is
  looked up in the caller's own tenant before anything is written; a source the
  tenant does not hold, whether nonexistent or another binding's, refuses the
  whole merge with the `404 not_found` a nonexistent molecule gets, and
  creates, changes and appends nothing. Scope `cosmon:molecule:write`.
- RPP and `cosmon-remote`: `transform` — `POST /v1/molecules/{id}/transform`,
  `cosmon-remote molecule transform <id> --to … --reason …`. Changes a
  molecule's kind along an edge of the kind graph. Scope
  `cosmon:molecule:write`.
- RPP and `cosmon-remote`: `evolve` — `POST /v1/molecules/{id}/evolve`,
  `cosmon-remote molecule evolve <id> --evidence …`. It calls the operation
  `cs evolve` calls, so a remote advance leaves the molecule's state, log,
  briefing, events and briefing seal as a local one does. The formula is the
  one the tenant's project holds; a step that declares a shell verification
  command is refused `501 evolve_unsupported_step`. Scope
  `cosmon:molecule:write`. `evolve` leaves the ADR-080 §5.1 operator-only list
  (§5.6); `complete` stays on it.
- RPP and `cosmon-remote`: `resurrect` — `POST /v1/molecules/{id}/resurrect`,
  `cosmon-remote molecule resurrect <id> [--dry-run]`. The preconditions, lock,
  prompt, breadcrumb and events are shared with `cs resurrect`
  (`cosmon_runtime::resurrect`); the worker is spawned through the library
  executor `tackle` uses. Scopes `cosmon:molecule:write` and
  `cosmon:worker:spawn`; counts against the per-noyau live-worker ceiling
  (`429 tackle_ceiling`).
- RPP and `cosmon-remote`: `deps` — `GET /v1/molecules/{id}/deps[?transitive=true]`,
  `cosmon-remote molecule deps <id> [--transitive]`. Cross-galaxy links are
  listed, not resolved. Scope `cosmon:molecule:read`.
- RPP and `cosmon-remote`: `prime` — `GET /v1/molecules/{id}/prime`,
  `cosmon-remote molecule prime <id>`. A read returning the step context
  `cs prime` prints; a terminal molecule answers `terminal: true`. Scope
  `cosmon:molecule:read`.
- Cross-machine advisory work exchange: `cosmon-remote work list/send/inbox/ack`
  and five binding-admitted RPP routes (list, send, peek, pull, acknowledge)
  use an operator-bound seat and attachment proof, with bounded explicit pull,
  idempotent send and durable acknowledgments separate from result messages.
  An envelope the wire cannot carry is reported as undeliverable instead of
  blocking the inbox, and a sender sees the 100 most recent acknowledgments.
  Host-local declaration and binding management remain local.

- Worker host configuration: `[transport] backend = "tmux"` or `"herdr"`
  resolves project, global, then default with recorded provenance. Supervised
  Herdr hosting stops a worker through its parent process over an
  identity-bound local channel; purge and harvest stop a supervised launch
  before teardown and refuse rather than fall back when that stop is refused.
  Zellij is not available. The first qualified path is Codex Exec: launch-bound
  terminal identity keeps observation, teardown and harvest independent of
  later configuration changes. Unsupported hosts fail before dispatch
  resources. Positive dispatch history prevents name-based fallback even after
  loss of a process snapshot, including reuse of a worker name by a different
  legacy molecule; genuine legacy fleet records remain compatible. Harvest
  without a recorded worker target performs no terminal or fleet teardown
  inferred from a same-name molecule label. New Exec pins refuse interactive
  continuation and freeze/thaw rather than launching a different adapter.
  Legacy Interactive behavior is preserved.

- Portable supervision of workers: opt-in durable child exit receipts for
  POSIX Codex workers launched through `cs tackle` in tmux with explicit
  `mode = "exec"`. Opt-in Interactive is refused before dispatch effects;
  default legacy Interactive remains unchanged. Normal exit codes, signals,
  exec failures and unknown observations remain distinct; exit zero grants
  neither completion nor integration authority. Initial terminal qualification
  is macOS only. See the worker exit receipts guide.

- `cs terminal` and client integrations: `cs --json terminal EXACT_ID` exposes
  a versioned local terminal capability with explicit unknown/unavailable
  states. Read-only attachment requires its fresh incarnation token and
  preserves worker size and session environment; legacy launches without a
  creation-time witness remain unknown. `cs terminal --mode interactive` adds
  explicit guarded human input with participating dimensions, keeping the
  read-only default. Optional, independent client packages consume this
  contract: a Herdr plugin (numbered molecule selector, read-only worker
  terminal, worktree shell, canonical artifact viewer; native views with honest
  unknown semantic state), cmux tooling and a Pi package. None installs itself
  or adds startup hooks or lifecycle controls. See `tools/herdr-companion`,
  `tools/cmux-companion` and `tools/pi-companion`. (#210, #211)

- Conditional, idempotent collapse. `cs collapse --key --expect-status
  --expect-revision [--approval-digest] [--not-after]` runs under the
  molecule's dispatch lock and records a durable receipt; `cs collapse-receipt
  <ID> <KEY>` reads it back. `cosmon-remote molecule collapse` with the same
  flags uses the new PUT receipt route, and `molecule collapse-receipt`
  recovers its result. Molecule GET returns the computed `revision` and a
  strong ETag, and `cs observe --json` includes the revision. Both HTTP
  collapse routes enforce the tenant lease guard. Approval time is sampled
  after the lock is acquired, so a wait crossing `not_after` is refused.
  `POST /v1/molecules/{id}/collapse` now passes `reason_kind` through.
  (#207, ADR-187)

- RPP read surface: `GET /v1/ledger` replays and then follows the tenant ledger
  as server-sent events with an opaque resume cursor and a `ledger.reset`
  frame when the log was replaced or the cursor cannot be honoured (requires
  `events:subscribe` and `molecule:read`; one stream per principal).
  `GET /v1/molecules` pages on request (`limit` up to 200, `cursor`), carries a
  weak `ETag` with `If-None-Match` support and a `ledger_cursor` watermark,
  and its rows gain phase, timestamps, kind, fleet, typed links and
  integration facts. Molecule reads expose branch facts. Read responses are
  validated against the OpenAPI schemas, `/v1/auth/me` reports the surface and
  contract versions, and 429 responses carry a retry delay that
  `cosmon-remote` surfaces. (#184, #185, #186, #187, #190)

- Handoff bindings accept `preset = "observer"`, a read-only service principal
  scoped to `molecule:read`, `artifact:read`, `worker:read` and
  `events:subscribe`; naming both a preset and `scopes`, or an unknown preset,
  refuses the handoff. `cosmon-remote token` can export a refreshed token.
  (#188, #189)

- `cs sessions`: `launch` starts Claude or Codex with a fresh identity shared
  by hooks and tools; `seats` prints ledger-derived pilot authority as
  versioned JSON (with the galaxy root under `--all-galaxies`); `lifecycle`
  records content-free lifecycle events from a connected client, and Codex
  lifecycle events are ingested; `checkpoint stage` writes versioned drafts
  that the hook publishes at the next transition; `hook install` can be
  installed at user level, chains behind Codex Computer Use's `notify` and
  records the Codex provider correctly; takeover challenges can be batch-signed
  (see the batch-sign how-to). The Claude hook distinguishes a pilot waiting on
  a question (`asking`, held past the question notification) from a permission
  prompt, and a new session attaches as copilot of the galaxy's sole mission,
  never as primary. Codex presence is keyed by thread identity, native caller
  identity is preferred when verified, and worker callbacks keep their fallback
  without a dispatch id. (#179, #180, #192, #193, #195, #196, #197, #200,
  #201, #202)

- `COSMON_MODEL_PROBE_TIMEOUT_SECS` sets the availability probe budget that
  `cs tackle` applies to Claude (60 seconds by default). The probe no longer
  starts MCP servers. (#182, #191)

- `cs done` warns when a spore molecule has files in its `output_dir` but no
  commits beyond its base, so the deliverable's location is visible during
  harvest. The warning does not prevent teardown. (#205)

- WSL2: `verify-wsl2-host` can verify a served release installation. (#143)

### Changed

- `cs ensemble` and `cs status` report a worker as suspect rather than dead
  when a probe failed to answer or `cs tackle` has bound the worker before its
  tmux session exists, and no longer print the dead banner or `cs purge`
  advice for it. A probe answering "no pane" on every backend, past the
  post-tackle grace, is still dead. (#204)
- `cs status` no longer lists merged work under Harvest, and keeps merged work
  listed only while it still holds a worktree, live session or roster entry,
  with `cs done <id> --no-merge` as the advised command. `cs peek --phase
  harvestable` uses the same predicate. (#174)
- `cs status` names a molecule whose `state.json` cannot be parsed and exits 3
  instead of aborting the listing; the frontier keeps its dependents blocked.
  (#178)
- `cs tail --all-galaxies --json` adds the source galaxy to every row, and
  follow mode keeps following. (#183)
- Forced `cs purge` can reclaim a proven-dead server or a confirmed stale
  terminal without killing a same-name replacement, and reports whether any
  terminal was killed. A rollback whose fleet cleanup failed is reported as
  such, with the possible leftover worker.
- Pilot grant ledgers that cannot be verified now fail closed. (#194)

### Fixed

- `cs run` retains realized-model capture per molecule across DAG ticks, reading only appended journal bytes after the initial fold.

- `cs wait` keeps its realized-model capture between polls, so a poll reads only
  what was appended since the previous one instead of re-parsing the whole
  journal and spawning tmux each time.

- `cs fleet resolve` dropped an agent's `adapter` key without a word. `adapter`
  is now an agent field next to `model`, carried into the resolved output
  (`--json` and the plain listing). Any other key the fleet schema does not
  carry is reported as one warning on stderr naming the key, the agent or
  table, and the file; the new `--strict` flag turns the first such key into
  an error. Dispatch (`cs tackle`, `cs nucleate`) is unchanged.
- `cs fleet` help and the `cs fleet init` next-steps pointed to `cs deploy`,
  which does not exist; they now point to commands that do. The book check
  that every cited `cs <verb>` resolves no longer allowlists `deploy`.
- A codex worker launched with `[adapters.codex] mode = "exec"` could not write
  its worktree, commit, or write the galaxy state store: `codex exec` ran with
  its read-only default sandbox, and `workspace-write` keeps `.git` read-only
  even under `--add-dir`. Exec mode now gets the same
  `--dangerously-bypass-approvals-and-sandbox` posture as interactive mode.
  A sandbox setting in `--harness`, or a non-empty `extra_args`, replaces it.
- `cs decay --blocks <id>` with an `<id>` that does not exist no longer leaves the
  product molecule behind: every refusal is now checked before the first write.
  `cs merge` likewise loads and checks every source before writing the
  synthesis molecule.
- `cs prime` help described a config self-check ("load .cosmon/config.toml and
  self-check gates") that the command never performed. It re-injects the
  current step context of a running molecule, and its help, man page and book
  reference now say so.
- Failed worker startup now removes retained dead or unlisted tmux sessions during rollback, without affecting similarly named sessions, while preserving the explicit debug keep-session option.
- `cs spore validate` fails, naming the node and file, when a node's formula
  file is missing; before, the error surfaced at dispatch. (#173)
- `cs observe` points to `cs archive` when the molecule is archived, and
  `cs peek --once` works without a terminal.
- Session discovery honours configured session roots. (#181)
- `cs collapse --ops-dir` reads the pilot lease from the directory it mutates,
  and atomic writes use a unique temporary file in the target directory.
  (#207)
- RPP harvest effects refuse an issuer removed from the live trust store, and
  log and ledger streams close after issuer removal. (#209)

### Security

- Updated `quinn-proto` from 0.11.18 to 0.11.19 (RUSTSEC-2026-0523, RUSTSEC-2026-0524) and `quinn-udp` from 0.5.14 to 0.5.16 (RUSTSEC-2026-0538).
- Updated `pulldown-cmark` from 0.13.5 to 0.13.6 to fix RUSTSEC-2026-0433: quadratic parsing of nested image wikilinks with `ENABLE_WIKILINKS`.
- Updated `pulldown-cmark` from 0.13.3 to 0.13.5 to fix RUSTSEC-2026-0414: exponential event growth with `ENABLE_WIKILINKS`.
- Updated `tokio` from 1.50.0 to 1.51.6 to fix RUSTSEC-2026-0386: `AsyncFd`
  constructors violated I/O safety.
- Dependency advisories fixed by updating locked versions: `quinn-proto`
  0.11.16 to 0.11.18 (RUSTSEC-2026-0338, -0339, -0340, -0341, -0342), `rustls`
  0.23.45 to 0.23.46 (RUSTSEC-2026-0346, -0347, -0348, -0349), `rustls-webpki`
  0.103.15 to 0.103.16 (RUSTSEC-2026-0382) and `webpki-roots` 1.0.6 to 1.0.10
  (RUSTSEC-2026-0381).
- Advisories accepted as temporary exceptions, each with its reason in
  `deny.toml` and `.cargo/audit.toml`:
  - RUSTSEC-2026-0370, -0371, -0372 (`zvariant`, `zbus_names`,
    `zvariant_derive`): reached through `keyring` 3, `secret-service` 4 and
    `zbus` 4 on the Linux credential backend. RustSec lists no patched
    standalone versions; the fixes live in `zbus` 6. These are maintenance
    exceptions, not corrected vulnerabilities, and lapse when the backend
    migrates to `zbus` 6.
  - RUSTSEC-2026-0002 and -0253 (`lru`, through `ratatui`): not reachable from
    cosmon code, which never iterates the cache mutably and whose only cache
    key is a numeric `(Rect, Layout)` pair with no `Drop`. The fix needs a
    `ratatui` upgrade that was deferred pending supply-chain review.
  - RUSTSEC-2025-0141 (`bincode` 1.x) and RUSTSEC-2024-0320 (`yaml-rust`)
    through `syntect`, RUSTSEC-2024-0436 (`paste`) through `ratatui`, and
    RUSTSEC-2026-0097 (`rand` 0.9, custom-logger unsoundness, test-only
    `proptest` path): unmaintained or unreachable, awaiting upstream.
- `POST /v1/molecules` no longer discloses the adapter's local path.

## [0.7.3] — 2026-10-06

### Breaking changes and operator actions on upgrade

- A `state.json` that does not parse is now refused, with the file and the
  reason named, and is never rewritten. Move the file aside and run
  `cs reconcile`, which rebuilds it from the molecule's events. A file that
  holds only NUL bytes or whitespace is archived to `state.json.broken.<n>` and
  rebuilt automatically when events exist. `cs reconcile` names every refused
  path and exits non-zero after processing the rest. (#171)
- `--config` must name a state directory. A path to a file is refused before
  any I/O. (#171)
- `cs project` now fails when its frontier or snapshot write fails, before it
  touches tracked surfaces, where it previously continued. Scripts that ignored
  the exit status will see the failure. (#171)
- Read-only commands (`status`, `observe`, `peek`, `project --check`) no longer
  append `operator_present` events. A consumer that counted those events as
  activity from them must stop. (#171)
- To keep an intentional `COSMON_STATE_DIR` override that differs from the
  walk-up galaxy, declare it with `<state-dir>/galaxy.toml`
  (`project_id = "<the galaxy's project_id>"`). Without it, the shadowing
  warning is printed once per command. (#171)

### Added

- **EXPERIMENTAL: Linux and WSL2 as a supported host.** The public installer
  gains an opt-in `--with-services`. It downloads and verifies a separate
  service archive, installs `cosmon-daemon-supervisor` and `cosmon-scheduler`
  next to `cs` (in `--dir`), creates minimal valid supervisor and scheduler
  configurations only when they are absent (existing files are left untouched),
  and activates the services through the systemd user-service and user-timer
  scripts. A default install stays client-only. (#143)
- A "Linux evidence" CI lane runs the real systemd user-manager harnesses in an
  isolated account on Ubuntu 24.04. It is Linux evidence, not WSL evidence.
  (#143)
- `scripts/verify-wsl2-host.sh`, a resumable phase-by-phase host witness, with
  the procedure in `docs/guides/wsl2-host-validation.md` and the results in
  `docs/measurements/wsl2-host-validation.md`. (#143)

  Limits of the evidence. It was measured on one WSL2 x86_64 Ubuntu 24.04 host
  with candidate binaries, not yet with a published release. It covers install,
  one tackle-to-done lifecycle, supervisor and child crash recovery, and timer
  firing. Last-shell logout, distribution shutdown and relaunch, host reboot
  and sleep/resume are not yet recorded as measured. Other distributions,
  architectures and filesystems are not claimed. WSL does not start itself when
  Windows boots; the services restart on the next distribution start (ADR-186).
  (#143)

### Changed

- `cosmon-daemon-supervisor` and `cosmon-scheduler` are now listed as shipped
  service binaries in `packaging/shipped-binaries.txt`, and each release
  carries a `cosmon-service-<version>-<target>.tar.gz` archive with them and
  their user-service assets. (#143)

### Fixed

- An intentional `COSMON_STATE_DIR` override can be declared with
  `<state-dir>/galaxy.toml` (`project_id = "<the galaxy's project_id>"`); the
  shadowing warning is then silent, and otherwise printed once per command with
  that remedy. Galaxy-level files (`config.toml`, `surfaces.toml`, surfaces)
  resolve from the walk-up galaxy, not from `state_dir/../..`, so `cs project`,
  `cs thaw`, `cs status` and `cs spore` work under the override. Read-only
  commands (`status`, `observe`, `peek`, `project --check`) no longer append
  `operator_present` events. A `state.json` that does not parse is refused
  with the file and reason named, never rewritten. `--config` pointing at a
  file is refused before any I/O, and `cs project` checks its frontier and
  snapshot writes before touching tracked surfaces. (#171)
- `cs status` no longer counts a dead worker as alive or reports the galaxy
  `clean`. A `Running` molecule whose worker session is gone is classified by
  the same ghost function `cs ensemble` uses, counted separately (`N 💀 dead`),
  named with its reclaim gesture (`cs purge <worker-id>`), and makes `hygiene.clean`
  false. `--json` gains `molecules.dead_workers`, `molecules.dead`,
  `molecules.alive_healthy` and `hygiene.dead_workers`; `molecules.alive` keeps
  its meaning. (#172)
- Session presence can now carry an optional, redacted `detail` for Claude
  `Notification` moments, so a dashboard can explain a waiting state without
  storing tool input, question text or transcript content. Details are limited
  to one line and 160 characters; credential-shaped values and absolute paths
  are replaced before the presence record or state-change event is written.
- `session_presence` no longer reports an idle Claude session as
  `waiting_permission`. The `Notification` hook now reads `notification_type`:
  `idle_prompt` gives the new `idle_input` state, `elicitation_dialog` gives
  `asking`, and `permission_prompt` or any other value keeps
  `waiting_permission`. `idle_input` is an additive value of the `state` enum.
- The local harness arm now records per-request usage in the galaxy ledger,
  like the other in-process arms, instead of in the molecule's own
  `events.jsonl`.

### Documentation

- ADR-168 is amended for the presence `detail` field, and
  `docs/book/src/reference/read-contracts.md` documents `idle_input`, `detail`
  and the `session_presence` fields. `cs status` help describes the dead-worker
  count. (#165, #172)
- `docs/guides/release-verification.md` lists the service archive among the
  release artifacts. (#143)

## [0.7.2] — 2026-10-05

### Breaking changes and operator actions on upgrade

- Re-run `tools/cosmon-skill/install.sh` to get pilot presence. It now also
  registers the presence hook in your own harness settings (append-only and
  idempotent; `--no-hook` skips it, `--uninstall` removes it). Workers get the
  hooks through their settings overlay without any action. (#163)
- `[worker].deny_rules` in `.cosmon/config.toml` is a new key. Each entry is
  merged into every worker's harness settings as a `permissions.deny` rule.
  Absent or empty leaves the overlay unchanged. (#163)
- `[adapters.<name>]` accepts the new budget keys `max_turns`,
  `max_tool_calls`, `max_input_tokens` and `max_tokens`, with exact-model
  overrides under `[adapters.<name>.models."<id>"]`. Defaults are unchanged
  (30 turns, 64 tool calls, 32768 input tokens); zero and overflowing values are
  now refused at dispatch. (#151)
- `events.jsonl` records, molecule `state.json` and `cs ensemble --json` now
  carry `schema_version: 1`. Events that spelled the molecule id `mol_id` or
  `molecule` also carry `molecule_id`; the original keys are kept for one
  release, so consumers should move to `molecule_id`. (#164)
- A formula step whose deliverable is the worker's final text needs a
  `response_artifact` on the in-process adapters, which now advance only the
  step they were dispatched for and accept only declared deliverables or fresh
  declared artifacts. Add one to such steps. (#151)
- The in-process `exec_command` shell no longer inherits the harness
  environment. A command that relied on an inherited variable must get it from
  the reviewed allowlist. (#151)

### Security

- Delivered `cs work` payloads can no longer forge a second message frame. The
  frame fences carry a prefix of the envelope digest, which payload text cannot
  contain, and payload lines starting with `---` are escaped. (#160)
- The in-process `exec_command` shell is spawned with a cleared environment and
  a reviewed allowlist, so provider credentials and loader variables are not
  readable by model-issued commands. (#151)
- Every in-process file tool applies one canonical-containment check.
  `read_file` used to follow a symlink to a file outside the work root, and a
  dangling ancestor link counted as missing. (#151)
- `cs work` delivers an envelope only to the molecule bound to the recipient
  seat by its scope revision, so re-declaring a seat no longer hands the
  previous holder's mail to the new molecule. The envelope stays listed with a
  `recipient_not_bound` finding. (#162)

### Added

- The pane dialogue classifier treats Claude "extra usage" screens as a money
  stake and adds a `login_required` class for expired-session and login-method
  screens; neither is ever auto-confirmed. (#161)
- `cs collaboration bind | list | show | revoke` provisions, inspects and
  revokes collaboration bindings on the authoritative host. A binding ties one
  exact token identity to one work seat or pilot mission through an attachment
  with its own proof; the proof is written once to a new 0600 file and the host
  keeps only a verifier. Bindings confer no spawn, harvest, lease or operator
  right, and no network route uses them yet. The four collaboration scopes
  (`cosmon:work:read`, `cosmon:work:write`, `cosmon:sessions:read`,
  `cosmon:sessions:write`) join the RPP scope catalog. (#147)
- Worker settings overlays register presence hooks (session start, turn start,
  turn end, waiting, asking) that run `cs sessions hook run`, so a worker's
  presence is fresh without operator action. (#163)
- The presence hook appends a typed `session_presence` event to the galaxy
  ledger on state change only, records a typed state on the presence record and
  resolves the galaxy from the session's state directory. (#165)
- `[worker].deny_rules` turns per-project prohibitions, such as "never push",
  into harness deny rules instead of brief prose. (#163)
- `cs collapse --with-seats` collapses every live seat of the named
  molecule's declared work through the ordinary path, skipping completed seats
  and merging nothing. `cs work help` and the book gain an implementer and
  reviewer recipe, and `verification_blocked` is documented as a reason-kind
  convention. (#162)
- Molecule `state.json` records `process.worktree_path`, so a reader no longer
  rebuilds the path from the `.worktrees/<id>` convention. (#167)
- `molecule_step_completed.evidence` and `molecule_completed.summary` are
  carried as event fields, so consumers no longer parse markdown. (#164)
- The in-process harness turn, tool-call and input-token budgets are
  configurable per adapter and per model, and `max_tokens` is sent on both
  native request bodies. When `max_input_tokens` is set, the serialized request
  is measured before each call and refused without being sent. (#151)
- The in-process arms persist typed turn and effect evidence (attempt start,
  request intent, assistant envelope, tool intent and receipt, checkpoints,
  terminal response) as ledger rows plus digest-named blobs under the molecule
  directory. A killed attempt can be rebuilt from disk with the unresolved
  effects, possibly billed requests and damaged blobs reported. Only
  checkpoints proven safe are resumed. (#151)
- Per-request usage on the in-process arms is decoded at both wire seams and
  written to the galaxy ledger as `usage_observed` records, deduplicated by
  response id. (#151)
- The messages arm of the in-process harness delivers `cs work` turn input and
  molecule context, as the other arm already did. (#151)
- A formula step may set `response_artifact`: the in-process worker's final
  text is published atomically at that path under the molecule directory before
  the transition is recorded. Non-normal termination never advances a step.
  (#151)
- An identical-task evaluation harness for the in-process arms: a frozen
  six-task corpus with independent acceptance scripts, a runner with
  deterministic mock arms and a validator. Live arms stay inert until an
  operator passes `--live` and a spend cap. (#151)
- The local chat-bot reader can be fenced and drained
  (`scripts/bot-reader-transfer.py` `enroll`, `fence`, `status`), and its
  ownership can be transferred to another host with a bound checkpoint
  (`prepare`, `export`, `import`, `commit`, `activate`, `cancel`). Nothing
  unfences the source or promotes the destination on its own. (#146)

- The `codex` and `opencode` adapters can run against an OpenAI-compatible
  gateway declared in `[adapters.<name>]` (`base_url`, `api_key_env`,
  `default_model`). `cs tackle` renders each harness's native per-process
  provider settings, puts the key only in that worker's tmux session
  environment and keeps it out of molecule state, the event log and the pane
  command. Global harness configuration is not touched. (#168)
- On Linux, `scripts/install-daemon-supervisor.sh` installs the daemon
  supervisor as a systemd user service and `scripts/install-scheduler.sh`
  installs the scheduler as a systemd user timer (ADR-186). (#143)

### Changed

- The in-process arms keep the provider's termination reason instead of
  reporting a generic outcome. (#151)
- `cs work` hook rollouts are resolved from the molecule home rather than from
  the reader's environment. (#158)

### Fixed

- `cs peek` no longer shows a false red `!` on Claude workers when the
  transcript contains record types that carry no model field. Unknown future
  record types are still counted as unclassified. (#157)
- Usage and model evidence for Codex workers launched with a `cs work` hook is
  read from the per-molecule Codex home. (#158)
- Claude turns running longer than a minute are classified as working, not
  ready. The readiness check now recognises the `1m 12s` and `1h 0m 17s`
  spinner clocks, so `cs wait` no longer returns before a long turn ends. (#159)
- Codex update, restart, reasoning and rate-limit dialog rules apply to Codex
  panes only, so a passive restart footer on a Claude pane no longer tags the
  molecule. (#161)
- The bot listener checkpoint is durable. (#146)
- `cs whisper` on a molecule whose recorded tmux session does not exist now
  refuses with `session not found` (exit code 6, JSON `session_not_found`)
  instead of `pane_current_command=<missing>`. (#155)
- When the dispatch watcher parks a molecule whose session has gone, the event
  log records `worker_session_missing` (what was observed) instead of
  `worker_killed`: nothing was killed, and a renamed session looks the same.
  (#155)
- `cs done --no-merge` on a collapsed molecule now kills the live recorded
  session and purges its worker, as `--dry-run` announces. `cs collapse` clears
  the recorded session name, so teardown looked for the molecule id and missed
  functionally named sessions; it now falls back to the preserved worker id.
  (#155)

- `cs init` in a repository whose only trunk is not `main` (for example
  `master`) records that branch as `trunk_branch`, so `cs done` no longer
  refuses on first contact. (#169)
- Every presence writer and reader uses one filename rule
  (`presence/session-<id>.json`), so `cs whisper --to-session` and the chat
  routing helper find sessions registered by the presence hook. Files written
  under the old uuid-only name are still read. (#170)

### Documentation

- The cross-machine collaboration contract is frozen: exposure and custody
  decisions, scopes, routes with CLI counterparts, limits, retry rules, refused
  operations, error codes and phased rollout, with a checker wired into
  `just quick`. (#147)
- The book has a read-contracts page listing the stable fields of events,
  `state.json` and `cs ensemble --json`, the additive and deprecation rules,
  `usage_observed` folding, liveness timestamps, worktree and branch, and
  polymer membership through typed links. (#164, #167)
- `cs whisper` exit code 6 (session not found) is documented. (#155)

## [0.7.1] — 2026-10-02

### Fixed

- `cs whisper` no longer refuses every Claude worker on hosts whose tmux shell
  is bash. The worker was launched as `claude … 2> worker.stderr`; with that
  redirect bash stayed the pane's foreground process, so the whisper allowlist
  saw `bash` (exit code 3). The worker program is now started with `exec`, so
  the pane reports the harness under bash and zsh alike. `cs whisper --help`
  now lists the built-in allowlist instead of `["claude"]`. (#154)
- `cs tackle` without `--adapter` now honours the adapter pinned at
  `cs nucleate --adapter`. The pin used to lose to the configured default.
  Resolution order: explicit `--adapter`, molecule pin, formula-step pin,
  environment and configuration defaults, built-in floor. The selection event
  records `molecule_pin` when the pin wins. (#156)

## [0.7.0] — 2026-10-02

### Breaking changes and operator actions on upgrade

Read this before upgrading. Each item names the action to take.

- `cs spore validate` and `cs spore run` on a spore that declares
  `[spore.admission]` (the shipped `cosmon-dev` recipe does) now require
  `--admission <FILE>`. Supply a version 1 admission file for a defect, or use
  a plan and scoped `task-work` molecules for other work; the recipe refuses
  other work types before it allocates anything.
- Scripts that relied on a collapsed or frozen blocker releasing its
  `blocked-by` dependents must complete the blocker, or re-point or drop the
  edge. Planner formulas that leave a frozen mission as a hand-off with
  `--blocked-by <mission>` on every child must be updated to the shipped
  `mission-plan` formula.
- Installations that deliberately bill a worker by API key must set
  `pass_api_key = true` in that adapter's section of `.cosmon/config.toml`.
- Galaxies that depend on a worker harness update prompt behaving as before
  need no action (the default policy is `operator`); to run unattended, set
  the update policy in `[adapters.<name>]`.
- Anything that parsed the `cs status` "to merge" count as a total of all
  unmerged refs now sees molecule branches only.
- Remote harvest on an explicit profile (`scoped` or `sealed`) needs
  `cosmon:molecule:harvest` in the operator's binding for the exact issuer,
  subject and audience; a token scope does not substitute. Reloading a binding
  does not add it to existing bindings. Galaxies without a `remote` key keep
  the previous behavior.
- Rotating a sealed signing key: run `cosmon-remote harvest init
  --admin-token-file <f> --rotate-from <fingerprint>` on a device holding the
  current key (`--current-key-file <old-key>` if it is outside the default
  directory). If the key is lost, use the host command with `--local-reset`.
- A galaxy that sets `[project] merge_subject` must align its own provenance
  gate and subject hook with the template. The cosmon repository leaves it
  unset.
- A `cosmon-remote` profile that was reset by an earlier reinstall must be
  reconnected with `cosmon-remote login`.
- Daemon supervisor on the operator's machine: run
  `scripts/bootstrap-supervisor-signing-cert.sh` once, install with `just
  install`, check with `cs doctor supervision`, add the installed binary to
  Full Disk Access, then restart the supervisor when convenient. Without the
  certificate the install signs ad hoc and warns, and the access grant will
  not survive a rebuild.
- `stand-down.lock` now stops `cs patrol`, `cs ask --execute` and the curate
  sweep as well. Remove it to resume them.
- Workers can no longer run `cs done` on their own molecule; harvest it from
  the pilot session.
- Duplicate `(issuer, subject, audience)` bindings stop adapter startup;
  remove the duplicate and reload.
- Synchronize issuer and adapter clocks and mint RPP tokens within the
  posture's lifetime (15 minutes active, 24 hours prepared).
- Add `issuer` to subject-only or token-only deny entries to narrow them; each
  principal starts with a fresh rate-limit bucket after upgrade.
- Check the adapter log after editing `oidc-kill.toml` or `oidc-policy.toml`;
  an invalid file closes tenant admission with HTTP 503.
- RPP event and log streams close when admission ends; clients must reconnect
  with a current credential.
- A staged JWKS file for an issuer absent from `security/trusted-issuers.toml`
  is refused, and an empty list denies all issuers.
- `cs land` and `POST /v1/molecules/{id}/land` are withdrawn; use `cs done`
  and `POST /v1/molecules/{id}/done`, which requires `reason`
  (`missing_reason`, exit code 77).
- The retired `COSMON_RPP_CS` variable and the `cs_path` and
  `subprocess_timeout_sec` keys are ignored; `harvest_cs_binary` is kept for
  one release.
- The adapter's tackle route labels `subprocess_timeout`,
  `subprocess_spawn_failed`, `worker_credential_missing` and
  `adapter_backend_unreachable` are retired; clients must handle
  `worker_spawn_failed`, `not_tackleable` and the two `501` labels.
- A bind-mounted galaxy owned by another uid needs a git `safe.directory`
  waiver or matching ownership for the adapter image.
- Maintainers: regenerate the API reference with `cargo xtask gen-api-ref`
  after the route-count change.
- If you installed the skill from `skills/cosmon/`, reinstall it from
  `tools/cosmon-skill/` with `tools/cosmon-skill/install.sh`; on a
  multi-account setup, set the harness's configuration-directory variable first
  so it lands in the directory your harness reads.
- If you use the `cosmon-dev` spore's `risk = security` jury with the previous
  third-family provider, either export `OPENROUTER_API_KEY` or restore that
  provider's settings in the matching `[adapters.<name>]` section.
- Maintainers publishing a release: add the repository secrets
  `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` before pushing the next
  `v*` tag, or the `publish-docs` job fails at its preflight.
- Restart any `cs realized-watch` or `cs peek` process started before the
  upgrade to get the bounded-memory behaviour.

### Security

- **RPP live event and log streams now close when admission ends.** Open SSE
  subscriptions recheck credential expiry, the live issuer and binding maps,
  scope, and deny policy every second and before emitting an item. A loaded
  issuer or binding change closes the stream within one second; edits to
  operator deny files close it within 31 seconds, including the deny cache
  refresh. The adapter logs the closure. Clients must reconnect with a current
  credential after authorization is restored.

- **RPP binding loads refuse duplicate identity triples.** A repeated
  `(issuer, subject, audience)` across binding files now stops adapter
  startup. On `SIGHUP`, the adapter logs the refusal and keeps the prior live
  map. Operators must remove the duplicate and reload again. Binding files
  are operator-controlled configuration; the adapter does not persist or
  verify an independent content seal for them. Existing binding edits take
  effect on reload or restart.

- **RPP token time validation is stricter.** The adapter now rejects `iat`
  and `nbf` more than 30 seconds ahead of its clock and checks the active
  posture's 15-minute cap against both the declared lifetime and remaining
  validity. Prepared posture retains its warn-only 24-hour cap, but rejects
  future-dated tokens beyond the same clock allowance. Refusals and excess
  prepared lifetimes are logged; deployments should synchronize issuer and
  adapter clocks and mint tokens within the posture's lifetime.

- **RPP discovery and secondary controls now use issuer-scoped identity.**
  `GET /v1/noyaux` filters by issuer, subject and audience. Rate-limit and
  quota buckets, revocations, and authz audit keys distinguish equal subject
  strings from different issuers. Existing subject-only and token-only deny
  entries remain broad across issuers; add `issuer` to narrow an entry.
  Subject-only rate-limit bucket files are no longer consulted, so each
  principal starts with a fresh bucket after upgrade. The adapter logs the
  bucket transition at startup and warns about unscoped deny entries.

- **`cosmon-rpp-adapter` closes tenant admission when an OIDC operator file is
  invalid.** At boot and on refresh, an unreadable or malformed
  `oidc-kill.toml` or `oidc-policy.toml` now logs an error and returns
  `global_kill` (HTTP 503) for tenant requests. Missing files remain optional;
  repairing either file restores admission on the next refresh. Misspelled
  kill-switch and policy-structure fields are treated as invalid rather than
  silently ignored. Operators should check the adapter log after editing
  either file.


- **RPP subprocess envelope: the environment half is now an allow-list, not a
  deny-list.** `cosmon-rpp-adapter` clears the inherited environment before
  spawning `cs` and re-admits only the named process-hygiene variables
  (`PATH`, `HOME`, locale, terminal, XDG bases, ssh-agent, proxy, the worker's
  model credentials, `RUST_LOG`). No `COSMON_*` variable is inheritable; the ones the
  child needs are set from adapter configuration after the clear. The deny-list
  it replaces let `COSMON_SKIP_PRE_DONE_HOOK` — the human operator's
  kill-switch for the blocking `pre_done` Definition-of-Done gate — cross the
  perimeter into the `cs run` drain and into every `cs done` that drain
  launched, disarming the gate for all subsequent harvests inside a container
  where no operator exists to make the gesture. Reported as GitHub issue #51,
  adjudicated in `delib-20260819-cda2` (C2), amendment §3.5.1 of
  [ADR-080](docs/adr/080-remote-pilot-port-https-oidc.md).

- **Replacing a remote harvest signing root requires the current key** (GitHub
  issue #148). The admin credential may install the first public root. Replacing
  an installed root also needs a signature by the current private key over the
  tenant, old and new root digests and next epoch, so the admin credential
  alone cannot mint grants under a new key. `cosmon-remote harvest init
  --rotate-from <fingerprint>` signs with the old key (`--current-key-file`
  selects it). A lost key is recovered only on the server host with `cs
  harvest-authority configure --policy sealed --public-key-file <file> --epoch
  <next> --local-reset`, which records an intent in
  `.cosmon/harvest-root-resets.log`.

- **A worker can no longer harvest its own molecule** (GitHub issue #109).
  `cs done <id>` refuses when the worker environment given by `cs tackle` names
  that molecule. Harvesting a different molecule from a worker session, as the
  resident runtime does for its DAG, is unchanged.

- **Protected-path checks cannot be bypassed by unusual filenames** (GitHub
  issue #94). `cs done` reads changed paths NUL-delimited, so Unicode, quoted
  or newline-containing names are matched. `cs nucleate --protect` is refused
  together with `--from` instead of being discarded.

- **Worker dispatch refuses a root caller before any git operation** (GitHub
  issue #75). A dispatch executing as uid 0 is refused with a typed, terminal
  error before any state write, worktree or hook runs, whether or not a launch
  policy is installed. Workers started by thaw, patrol respawn and headless
  briefing now use the same launch arguments as `cs tackle`.

- **Admission policy is rechecked where it is used** (GitHub issue #45).
  `GET /v1/auth/me`, the phone-home path and the harvest effect read the live
  issuer, binding and deny state instead of a value captured at admission.

- **Dependency advisories.** A TLS dependency update fixes RUSTSEC-2026-0285 (TLS 1.3
  handshake messages accepted at the wrong encryption level) and an HTTP/2 dependency update
  fixes RUSTSEC-2026-0258 (unbounded empty DATA frames); both are lockfile
  updates only. A cipher dependency moved to a patched release because earlier releases were
  yanked. RUSTSEC-2026-0253 is exempted as unreachable: the only consumers
  construct a cache whose key cannot panic on drop.

### Added

- **Spore admission before allocation** (ADR-183, step 1). A spore can declare
  `[spore.admission]`, a versioned work-type contract. When it does, `cs spore
  validate` and `cs spore run` require `--admission <FILE>` and refuse
  mismatched work before expansion or any state write. The record printed
  before allocation names the chosen vehicle, the pinned baseline and target
  base, paths, risk, gates, reviewer requirements, execution substrates and the
  expected initial molecule count; an empty path list gets the conservative
  security review floor. The `cosmon-dev` spore declares it for released
  defects and refuses a new-feature request before creating any molecule.
  `docs/cs-spore.md` lists which vehicle fits which work type.

- **`cs run --resident --harness <KEY>=<VALUE>`** (GitHub issue #86, repeatable).
  A run-wide harness-settings directive, the harness twin of `--adapter` and
  `--base`: it is stamped onto every dispatch the run makes — static frontier
  nodes and dynamically-nucleated children alike — and merged **per key** with
  each executing step's own `[steps.harness]` pin (ADR-177 Decision 2), the
  flag winning. Before this, `cs run --resident` had no way to carry an
  operator's in-the-moment harness override to a shelled `cs tackle`; only the
  formula step's own pin reached the dispatch. The in-process executor
  (`cosmon_runtime::tackle_exec::LibraryExecutor`, used by the RPP tenant
  route) grew the matching `DispatchPin::harness` field for embedders that
  hold a run-wide directive of their own.


- **Protected reference inputs** (GitHub issue #94). `cs nucleate --protect
  <path>` (repeatable; a file or a directory, relative to the repository root)
  declares ground truth the worker must read and never modify. The worker's
  brief lists the paths as read-only with the reason, `cs tackle` clears their
  write bits in the worktree, and `cs done` refuses a branch that changed any
  of them with a ninth door refusal, `protected_path_modified` (exit code 78,
  HTTP 409), naming each path. The operator overrides at the terminal with
  `cs done --allow-protected-change`; the override has no wire counterpart.
  The `task-work` verify step now says outright that expected outputs, golden
  files and reference data are never edited to make a result match.

- **`cs doctor gitignore`** — asks real git whether `.cosmon/.gitignore`
  still tracks the archive subtree it claims to track, and names the rule
  responsible when it does not. Warning-level: an un-versioned archive is a
  loss of provenance, not a broken build.


- **The container smoke now dispatches a real worker — the `tackle` leg that
  proves the shipped image is library-direct** (issue #54 U7). Until U6 the
  adapter reached `tackle`, `run` and `land` by running the `cs` binary, which
  its own Dockerfile has never shipped: every in-process suite was green while
  all three routes failed against the image an operator deploys. U6 cut
  dispatch over to the library executor; whether that is true *of the image* is
  not a claim any in-process test can make. `scripts/rpp-remote-e2e.sh` now
  makes it, in the container: `tackle` (a worker pane really opened, a git
  worktree really cut, the briefing really pasted in), a wait for the molecule
  to reach `completed`, then `land`. The falsifier is one knob, not a second
  script — `RPP_E2E_BUILD_ROOT` points the image build at a checkout that
  predates the cut-over and `RPP_E2E_EXPECT_TACKLE_LABEL` names the refusal it
  must return, so the same scenario walks both sides of the change.
  `RPP_E2E_EXPECT_LAND_LABEL` moves with it: the script now arms
  `[harvest_authority] required` in its throwaway galaxy, so the door's
  decision half *admits* the harvest and the pinned refusal is the effect
  half's `land_effect_unavailable` ([ADR-176
  §12](docs/adr/176-remote-harvest-authority-is-a-sealed-capability.md)) — no
  longer `subprocess_spawn_failed`, which named a missing binary rather than a
  missing implementation. Two staging steps became load-bearing and are now
  explicit: the tenant galaxy is `git init`-ed (the library executor resolves a
  repo root from it before cutting the worktree) and the staged compose file's
  build context is rewritten to an absolute path, which also removes the
  `context: ../../..` that only resolved because the run directory happened to
  sit two levels under the repo. The run binding is still materialised from the
  tracked `oidc-identity.toml.example` (issue #53's review fix); what the smoke
  adds on top of it is the third grant `tackle` needs,
  `cosmon:worker:spawn`, applied to its own throwaway binding and asserted
  there. The template keeps the least-privilege pair, because an operator who
  copies it untrimmed must not thereby hand out worker dispatch.

  **Nothing of this is in the image you deploy.** The dummy agent and the
  worker-side `cs` live in a new `e2e` Dockerfile stage — a `FROM runtime`
  layer, tagged `cs-rpp-adapter:e2e`, selected only by the new
  `crates/cosmon-rpp-adapter/deploy/docker-compose.e2e.yml` (`target: e2e`,
  `COSMON_DEFAULT_ADAPTER=claude`). The shipped `runtime` stage is byte-identical
  whether or not the test stage is built, and still contains no `cs` and no
  agent CLI. The stage adds three things and each is named for a reason: a
  `cs` built from the same workspace and lockfile (the worker's job *is*
  `cs complete`; the claim is that the adapter spawns no `cs`, not that none
  exists anywhere), `tests/fakes/fake-claude` installed as `claude` behind a
  wrapper that bakes its mode in (`FAKE_CLAUDE_MODE` is not on the §3.5
  allow-list and must not be — an allow-list with a hole for a test fixture is
  no longer the thing under test), and a `safe.directory` waiver for git. That
  last one is test-stage provisioning of a real deployment concern: a
  bind-mounted galaxy carries the *host's* uid, and `git worktree add` refuses a
  repository it considers someone else's — an operator mounting a galaxy owned
  by another uid needs the same waiver, or matching ownership.
  `tests/fakes/fake-claude` gained the `complete-molecule` mode this needs: the
  only mode that succeeds at the job rather than reproducing a way of failing
  at it, reading the briefing off the pane and running `cs complete` on the id
  it finds.

- **`scripts/rpp-remote-e2e.sh` — a container-level smoke of the Remote Pilot
  Port, and a nightly CI job that runs it.** The third part of GitHub issue #53.
  Every other test of this surface runs the adapter in-process against test
  doubles: that proves the handlers and can prove nothing about the *deployment*
  — that the two images boot, that the JWKS hand-off between them lands where
  the adapter looks for it, that the nucleon binding an operator materialises is
  the shape the loader reads, or that a tenant's `cosmon-remote login` walks the
  mock IdP's authorization-code flow to a persisted credential. The script boots
  the real `crates/cosmon-rpp-adapter/deploy/` stack with `docker compose up
  --wait` (both healthchecks were already declared there; `--wait` is what makes
  them load-bearing) and drives it with the compiled `cosmon-remote` over the
  published loopback ports: `login` → `auth me` → `nucleate` → `observe` →
  `land`. Each step is one NDJSON line `{step, rc, ms, evidence}`; the first red
  step ends the run. It never edits the tracked `deploy/` tree — it copies it,
  materialises the nucleon binding into the copy, and points the stack at a
  throwaway galaxy destroyed with it; `$HOME` is redirected and the credential
  backend named explicitly so the run touches neither the operator's profiles
  nor their OS keychain. A missing `docker` is exit 2 with a sentence, never a
  skip that prints green — that is how an absent prerequisite becomes a passing
  nightly. `tackle` and `done` are deliberately absent: those routes still shell
  out to `cs`, the adapter image has shipped none since it went library-direct,
  and issue #54 owns both the fix and that leg of this scenario. `land` shells
  out too, so the script pins the *name* of the refusal it returns today
  (`subprocess_spawn_failed`) rather than asserting a harvest — when #54 makes
  the door library-direct, the pin goes red and says so, instead of passing for
  a new reason. The compose file gained the four variables the second stack
  needs (`COSMON_RPP_ISSUER`, `COSMON_RPP_HOST_PORT`, `COSMON_OIDC_HOST_PORT`,
  `COSMON_RPP_NAME_SUFFIX`), each defaulting to its previous literal so the
  rendered configuration of the reference deployment is unchanged.

- **Declared work messaging: `cs work`** (GitHub issue #115). Molecules that
  belong to one declared work can exchange messages and intermediate evidence
  while they run, whichever adapter each one uses. Each message is stored
  durably with receipts for admission, delivery and consumption, and it never
  changes a molecule's lifecycle or grants integration. Workers receive pending
  messages at tool boundaries (or at turn boundaries for a worker harness that
  has no tool hook) and report whether they considered, deferred or rejected
  them. Hook wiring is scoped to the work's current roster members.

- **Usage shows API-equivalent USD and subscription usage as two independent
  fields** (GitHub issues #111, #87). Every worker now carries an estimated
  USD value under a documented price manifest keyed by model, and, where the
  worker harness reports it, plan utilisation with its window, freshness and
  scope. Neither replaces the other. Fleet totals no longer drop a worker whose
  price is unknown and no longer record it as zero; the cell reads as
  unavailable and the qualifier travels with the figure. Usage for
  some workers refreshes live from the session log instead of lagging, and an
  unpriced model no longer shows `$0.00`. The same record feeds `cs peek`,
  `cs ensemble` and their JSON output.

- **Realized-model evidence is scoped and labelled** (GitHub issues #73, #126).
  `cs peek` and the JSON surfaces now say how much of a worker's session the
  realized model was observed over, and distinguish a model observed in the
  session log from one inferred from the pin, from a missing bootstrap record
  and from a placeholder. Evidence receipts are kept per scope. The final
  observation is flushed before a completion is accepted, so a `cs done`
  issued right after completion no longer loses the realized model.

- **`cs nucleate --var-file <FILE>`.** Variable bindings can be read from a
  file instead of repeating `--var key=value`, which avoids shell quoting for
  long or multi-line values.

- **`cs nucleate --base <BRANCH>` and `cs run --resident --base <BRANCH>`**
  (GitHub issue #69). The integration base of a molecule can now be set at
  creation. The command refuses a branch that does not exist, and a per-molecule
  base takes precedence over the run-wide one. `cs done --dry-run` reports the
  merge target.

- **`cs tackle --harness <KEY>=<VALUE>` and `[steps.harness]`** (GitHub issues
  #65, #83). A formula step or a single dispatch can pass harness settings,
  such as a reasoning effort or a service tier, verbatim to the adapter's own
  override channel. Flag values override step values key by key. An adapter
  with no carrier for a setting refuses at launch and names itself; a setting is
  never dropped silently.

- **Per-galaxy worker update policy** (GitHub issue #136). A galaxy can state
  in `[adapters.<name>]` whether a worker harness update prompt is left to the
  operator, skipped for that launch only, or handled outside the worker pane.
  The operator's own configuration file is never rewritten. An update menu that
  appears after launch is detected and reported.

- **`cs status` carries staleness signals.** It reports the age of the oldest
  pending molecule and how many are over 48 hours, how long ago surfaces were
  last reconciled (or that they never were), and growth of unmerged work. A
  pilot-lease mission no longer counts as backlog. `cs status --json` adds
  `molecules.alive_excluding_leases`, `molecules.leases`, `backlog`, `unmerged`
  and the reconcile age; existing fields keep their meaning.

- **`cs status` names unresolved branch residue** (GitHub issue #97). The "to
  merge" count covers `feat/<molecule-id>` branches only, galaxy rows whose
  path no longer exists are dropped, and each actionable branch or zombie
  session is listed by name. An unmerged branch left by a collapsed molecule
  still needs an audit verdict before deletion.

- **`cs ensemble --cluster` reports host pressure.** It adds one host snapshot
  (memory pressure and related counters) and machine-wide counts, including a
  `cs done` that is running its post-merge gates while its worker is gone. An
  unreadable counter shows `unavailable` and serialises as `null`, never `0`.
  Observations only; nothing is refused or coloured on this basis.

- **`cs purge --sessions` reclaims tmux sessions of terminal molecules.**
  Sessions of completed or collapsed molecules, which otherwise keep holding
  memory, are captured to the molecule directory and then removed. It reports
  by default, `--allow-unharvested` executes, and `--dry-run` overrides. A
  session that no molecule claims is left alone.

- **Reclaim of rebuildable worktree contents.** `cs tackle --reclaim-derived`
  frees derived directories (default `target`, configurable under
  `[worktree_reclaim].evict`) before creating a new worktree, and `cs doctor
  worktrees` lists candidates with the reason each one is withheld. `--dry-run`
  prints `unknown` for a tree it could not observe. No worktree is removed
  automatically.

- **`just gates-bg` runs the full gate bundle detached** (GitHub issue #112).
  It returns at once and writes `gates.log`, `gates.pid` and `gates.exit` under
  the molecule directory. A project can declare `background_runner_command`, in
  which case the generated worker brief tells the worker to use it and never to
  bound the gates with its own timeout. A slow run is reported as incomplete
  and retryable, never as a failed gate.

- **`just quick` runs the offline CI checks.** About twenty checks that
  previously ran only in CI (docs gate, book links, workflow YAML, provenance
  and session-identifier gates, install script self-test and others) now run
  locally, so a push that is green under `just gates` no longer fails them in
  CI.

- **Authenticated local model endpoints are supported.** An adapter
  pointed at a local endpoint can send its configured credential.

- **Remote harvest profiles on `POST /v1/molecules/{id}/done`** (GitHub issue
  #120). A tenant galaxy now selects `[harvest_authority] remote` as
  `disabled`, `scoped` or `sealed`. `scoped` lets a credential holding the new
  `cosmon:molecule:harvest` scope close and merge ordinary work; `sealed` also
  requires an operator-signed grant. The scope is honoured only when the
  binding for the exact issuer, subject and audience grants it, and it is
  checked again at the effect, so a bearer token claiming it is not enough.
  Explicit profiles refuse `force`, `skip_pre_done_hook` and
  `deploy_off_trunk`. A galaxy with no `remote` key keeps the previous
  behavior. Refusals carry a typed cause that `cosmon-remote` prints with a
  hint, an expired, revoked or rebound credential is reported as such rather
  than as a missing scope, and an unreadable harvest journal is a fault, not
  `already_landed`.

- **Operator commands to provision remote harvest** (GitHub issue #120).
  `cosmon-remote harvest init|configure|grant|status` creates the signer key
  on the operator device, installs only the public half, selects the profile,
  and issues a time-limited grant for a completed molecule. On the server host,
  `cs harvest-authority configure|status|challenge|import` provides the same
  steps locally. The tenant routes `GET /v1/harvest/status`,
  `POST /v1/harvest/challenge` and `POST /v1/harvest/grants` are new, and the
  host-sealed administration route
  `PUT /v1/admin/noyaux/{noyau}/harvest-authority` needs a separate admin token
  file. The how-to page "Run cosmon as a remote service" describes the
  sequence.

- **Per-galaxy merge subject for `cs done`** (GitHub issue #140). A galaxy can
  set `[project] merge_subject` in `.cosmon/config.toml`, for example
  `"chore(merge): {mol_id} {title}"`, so repositories whose push hooks reject
  `Merge branch 'feat/<id>'` need no manual rework. The template must contain
  `{mol_id}`; `{title}` is optional; configuration loading rejects a template
  without `{mol_id}`. The setting applies to merge commits made by `cs done` and
  by the remote harvest, including an automatically resolved conflict, and
  not to `ff-only`. Unset keeps the current subject.

- **`cs status` states whether a finished mission left residue** (GitHub
  issues #95 and #97). It adds a `hygiene` block (`--json`) and a `clean` token
  or `Hygiene:` line covering a leftover worker session, an un-harvested
  molecule and an unmerged branch. A `Harvest:` line and `harvestable` field
  list molecules waiting for `cs done`, each with its branch, worker checkout
  and a concrete `cs done` command. "To merge" now counts only `feat/<molecule
  id>` branches, a retained branch with an audit is told apart from
  unresolved residue, and galaxy registrations whose directory no longer
  exists are not counted. It also reports the oldest pending molecule, the age
  of the last reconcile, and no longer counts a pilot lease as backlog.
  `cs complete` and `cs collapse` print the same locations.

- **`GET /v1/vitals`** (GitHub issue #78). A tenant reads a live fleet view
  keyed by molecule, so a dashboard can tell a running worker from a recorded
  but orphaned one. It requires the existing read scope and returns only the
  caller's own molecules.

- **`GET /v1/molecules/{id}/session`** (GitHub issue #51). A remote client
  reads, read-only, the message thread of a worker's session, including a
  worker waiting on an unanswered prompt. Unlike `/logs`, it has history from
  before the connection and works after the session ends.

- **`GET /v1/molecules/{id}/status`, and `cosmon-remote molecule wait` and
  `molecule status`** (GitHub issue #51). The status route returns the
  molecule's status and three companion fields without the coupling and token
  scans of the full read, so repeated polling stays cheap. `wait` is a client
  verb that polls it with a deadline; `do` and `run` follow a molecule the same
  way.

- **`cs doctor supervision`**. It reads the installed daemon supervisor's
  signing identifier and requirement and warns when the signature is ad hoc or
  derived from the binary's content, which makes the operating system's Full
  Disk Access consent lapse after each rebuild. The warning is also part of
  `cs doctor security`. The probe is read-only.

- **Provenance gate accepts integration-branch merges.** `check-provenance.sh`
  accepts a pull-request merge or local merge of `feat/issue-<N>` (or
  `feat/issue-<N>-<slug>`) into the trunk, including stacked branches, when every
  merge on its second parent is itself clean. The branch name supplies the
  issue number; the pull-request number is no longer compared with it.

- **Session identifiers are refused in the public record.** A new gate rejects
  agent-harness session or thread identifiers in commit messages, trailers,
  pull-request text and, through `publish.sh --check` rule G, tracked files.
  Provenance is the molecule id and merge shape instead. A line can be waived
  with `publish: allow — <reason>`.

- **`cs nucleate --var-file <key>=<path>`.** Binds a molecule variable to the
  contents of a file, so a long task statement no longer has to be quoted on
  the command line. The first-contact text, `cs help` and the pilot guide use
  it in their examples.

- **`cs ensemble --cluster` reports host pressure.** The cross-galaxy view now
  prints one snapshot of the machine (the kernel's own pressure level, passed
  through unchanged) and machine-wide counts derived from the galaxies it
  already scans. A counter that cannot be read prints `unavailable` and is
  `null` in JSON, never `0`. The count includes a `cs done` post-merge gate
  sweep in progress, when the worker is gone and the molecule is `completed`.
  A failed probe leaves the galaxy view intact and prints the reason on stderr.

- **A "who does what" page in the book** (GitHub issue #96). It states what
  the pilot agent does on its own, what only the human decides, when the human
  is expected to look, and how to stop safely. It is linked from `cs help` and
  from the orchestration text written into the project's agent instruction
  file and the skill.

- **The docs site is published when a release tag is pushed.** `release.yml`
  gains a `publish-docs` job that builds the book, deploys it, then fetches the
  live origin and fails the run if the origin does not serve the tagged
  version. It runs after the release is cut and never edits or removes the
  release. Maintainers must set the repository secrets `CLOUDFLARE_API_TOKEN`
  and `CLOUDFLARE_ACCOUNT_ID`; the job fails at its preflight without them.

- **Local-adapter guide covers three server types.** The guide now documents
  three kinds of OpenAI-compatible server as backends for the `local`
  adapter, with the tool-calling flags each needs and the `api_key_env` setting
  for an authenticated server. It states that a remote `base_url` is reachable
  but the egress posture stays strictly local.

- **Formula cookbook documents harness settings** (GitHub issue #86). The
  cookbook explains `[steps.harness]` pins and how they combine with
  `cs run --harness`.

### Changed

- **`cosmon-rpp-adapter` applies HTTP issuer edits on SIGHUP** (GitHub issue
  #45). Audience changes, issuer additions, and `jwks_uri` changes in
  `security/trusted-issuers.toml` now update the live trust configuration and
  trigger an immediate HTTP key refresh. A removed audience stops validating
  at reload; a new issuer or key location becomes usable after its fetch
  succeeds. The adapter warns when configuration changes or a fetch cannot
  complete.

- **`cosmon-rpp-adapter` trusted issuer set is identical at boot and after
  reload** (GitHub issue #45). When `security/trusted-issuers.toml` exists, only
  issuers it lists can be loaded from staged JWKS files. A staged file for an
  absent issuer is refused with a warning at startup and on every SIGHUP;
  removing the issuer entry revokes its staged keys on reload. An existing
  empty list denies all issuers. Without the file, the legacy file-stage
  fallback still applies.

- **Codex interactive dialogs are detected without overriding update policy**
  (GitHub issue #85). `cs tackle` checks the launch pane before sending its
  briefing and leaves a blocked menu for the operator. Every `cs patrol` run
  scans live panes for update, reasoning, and rate-limit menus by default;
  `cs whisper` refuses to paste into them. A
  `model_reasoning_effort=...` harness pin is carried to Codex as `-c`, which
  prevents the reasoning picker by selecting the requested level at launch.
  Cosmon no longer forces `check_for_update_on_startup=false`: the setting is
  the operator's choice, and an explicit harness value remains supported.

- **The consent path speaks the same language as the rest of `cs`** (GitHub
  issue #76). `cs opt-in-share` — and the once-per-user question `cs init`
  fires on a fresh machine — printed four French strings on an otherwise
  entirely English CLI: the prompt itself, and the acceptance, decline and
  auto-decline result lines. They were a leftover from the onboarding brief
  they were first written for, and the published-install-route walk found them
  the hard way: a newcomer on an English substrate met French exactly once, at
  the one moment `cs` asks them to decide something about their own data. They
  are now English. The prompt asks `[y/N]` rather than `[o/N]`, and `o`/`oui`
  are still accepted, so an answer somebody learned against the old prompt is
  not silently turned into a decline.

  One string is deliberately unchanged: `stdin non-tty`, the half of the
  auto-decline reason that names a POSIX condition rather than reading as
  prose, and the fragment operators grep container logs for. Its sibling
  `sortie capturée` — the case ADR-163 added — is now `stdout captured`. The
  ADR keeps its 2026-07-27 transcripts verbatim, because those are a
  measurement record and not current output, and carries a postscript saying
  so.

- **A default cosmon project keeps its archive, and the ignore rule that
  tracks it now works** (GitHub issue #60). `[archive] enabled` defaults to
  `true`: `cs done` tears the worktree down, and until now every artifact a
  molecule wrote outside the diff — deliberation syntheses, per-persona
  responses, outcomes, briefings, reports — went with it, silently and
  irreversibly. Retention still defaults to `keep_all`, so turning the
  subsystem on deletes nothing later. Activation is **not retroactive**:
  molecules that terminated while it was off left no data behind to archive.
  An existing galaxy needs no command for the default itself — it is applied
  when `config.toml` is parsed — and a galaxy that wrote `enabled = false`
  explicitly keeps the archive off.

  The `.cosmon/.gitignore` body shipped since 2026-04 announced that
  `state/archive/` was re-included by negation and did not deliver it: git
  does not descend into a directory excluded by `state/`, so
  `!state/archive/` matched nothing. The bulk exclusion is now `state/*`,
  which lets git descend, and the block opens with `!state/` so it binds
  even when a broader rule precedes it. The behaviour is pinned against a
  real `git check-ignore` in a real repository, not against the file's text
  — asserting the text is what let the defect ship.

- **`cs init --upgrade` can repair a customised `.cosmon/.gitignore`, and
  `cs doctor gitignore` names the state where it cannot.** Cosmon's rules
  now live in a block delimited by `# cosmon:gitignore:start` /
  `# cosmon:gitignore:end`, which `--upgrade` owns and rewrites in place;
  everything outside the markers is preserved byte for byte. A customised,
  marker-less file is still left alone — a user's deliberate edits are not
  cosmon's to overwrite — unless real git reports that it excludes the
  archive subtree, in which case the managed block is *appended* below the
  user's lines, adding cosmon's rules and removing none of theirs. This is
  the reported case of a galaxy whose ignore file had been hand-rewritten
  into a chain of rules that ignored and re-included each other.


- **`cs done` is exposed on the Remote Pilot Port with its full parameter
  set; `cs land` and `POST /v1/molecules/{id}/land` are withdrawn** (GitHub
  issue #51, reopened). `POST /v1/molecules/{id}/done` carries what `cs done`
  carries — `strategy` (`merge` / `ff-only`), `force`, the teardown opt-outs,
  the hook waivers — and the value arrives at the merge, asserted against the
  options the effect receives rather than against a field that parsed. `land`
  was a second name for the same operation, kept only because ADR-080 §5.1
  classed `done` as an administration surface. It is not: closing a molecule
  is the last step of its normal life, and whoever may nucleate it, build its
  worker and run it may legitimately close it. **ADR-080 §5.4** retires the
  row; **ADR-176 D4** is reversed, with the reasoning in the amendment rather
  than in a pointer to a conversation, and with the condition under which it
  returns stated (a requester who is not the operator — the multi-tenant
  phase). ADR-176 D1, D2, D3, D5 and D7 stand; D6 does not travel with D4, so
  auto-propel stays disarmed by default on this route and arming it requires
  `cosmon:worker:spawn`.
- **The harvest reason is carried through and never fabricated.** `land`
  invented a generic one; the route requires `reason` and refuses
  `missing_reason` (the eighth named refusal, exit code 77 — the seven
  ADR-176 refusals keep 70–76 unchanged) rather than writing a sentence on
  the caller's behalf. `cs done --reason` traces it trunk-side on the
  molecule, on the conflicted path as well as the landed one; it stays
  optional at the CLI, where the operator is the author of the history the
  harvest writes.
- **`cosmon-remote do` now closes the molecule it opened.** It nucleated,
  tackled, followed to a terminal status and stopped — the pile-up issue #51
  reports. The close is best-effort and named: a refused harvest leaves the
  deliverable exactly where it was and reports the label. `--no-close` opts
  out; `--close-reason` supplies the sentence.
- **The append-only §8p surface canon can withdraw a route.** A line whose
  exposure column reads `withdrawn` removes the route an earlier line
  mounted; the mounting line is never edited, and
  `cosmon_surface_canon::fold_live` subtracts the pair for every consumer
  (router, help renders, client consts, the API-reference generator). A
  withdrawal naming no live route fails the build.
- **The harvest door's effect half is an operator-chosen port, and its
  default is now a library.** The sealed harvest transaction — merge with
  lineage trailers, the publish / identity / confidentiality gates, the
  `pre_done` gate, the teardown — moved out of the `cs` binary into the new
  `cosmon-harvest` crate. `POST /v1/molecules/{id}/done` **merges on a stock
  deployment**: no `harvest_cs_binary`, no `cs` process, no `501`. One
  implementation and two callers — `cs done` and the RPP route build the same
  argument set and call the same function — so no gate, refusal or trailer
  exists twice. `harvest_cs_binary` in `rpp.toml` is kept for one release as
  the operator's escape hatch (run the harvest as a *specific* build of
  `cs`); it still has no PATH discovery, and this does not restore the
  general ADR-080 §3.5 clause (e) subprocess envelope issue #54 U6 retired.
  The typed `501 harvest_effect_unavailable` survives for a port with no
  implementation and is no longer reachable from any shipped configuration.
  The adapter deliberately does **not** depend on `cosmon-cli`: a server does
  not compile the whole CLI to close a molecule.

The trunk-side non-integration reason projected to the remote client — the
change that made a stranded merge visible instead of silent, and the actual
defect issue #51 first reported — is independent of all this and is unchanged.


- **The Remote Pilot Port no longer spawns the `cs` binary — the ADR-080
  §3.5 clause (e) subprocess envelope is retired** (issue #54 U6,
  [ADR-080 §3.5.3](docs/adr/080-remote-pilot-port-https-oidc.md)). `POST
  /v1/molecules/{id}/tackle` dispatches **in-process** through the library
  tackle executor over the tmux transport port; `POST /v1/molecules/{id}/run`
  drains through the same in-process DAG loop `cs run <root>` executes, with
  the identical named termination tokens; the `land` route's decision half is
  unchanged and its sealed effect answers the typed
  `501 land_effect_unavailable` until the harvest transaction is
  library-callable ([ADR-176 §12](docs/adr/176-remote-harvest-authority-is-a-sealed-capability.md)).
  A formula step kind the library executor does not cover yet answers the
  typed `501 tackle_unsupported_step` with the step kind named — never a
  silent subprocess fallback. The env-hygiene allow-list survives at the new
  boundary: every worker spawn is clamped to the §3.5 allow-list plus the
  set-half (`COSMON_STATE_DIR` tenant pin, `COSMON_ARTIFACT_DIR`, the
  Anthropic key/model, and `COSMON_EGRESS_EXPOSED=1` — the ADR-155 exposed
  posture, re-homed off the retired `COSMON_API_REQUEST` marker). Wire
  changes: `subprocess_timeout` / `subprocess_spawn_failed` /
  `worker_credential_missing` / `adapter_backend_unreachable` labels are
  retired on the tackle route (`worker_spawn_failed`, `not_tackleable` and
  the two 501 labels replace them; `tackle_unavailable` remains the stable
  fallback); the drain's `teardown_failed` token is not emitted by the
  library drain (harvest is not attempted — the enumerated follow-up). The
  `COSMON_RPP_CS` env knob and the `cs_path` / `subprocess_timeout_sec`
  config keys are retired (the latter is still parsed and ignored). The
  container image now carries `git` and `tmux` (the dispatch substrate) and
  its "no `cs` binary" header is a statement of fact.


- **The container-level e2e moved from a shell script to a `pytest` suite under
  `tests/e2e/`.** Answering the review of PR #56: a shell script was the fastest
  way to prove the stack end to end once, and the wrong substrate to grow test
  selection, debugging and reporting on. `scripts/rpp-remote-e2e.sh` is now a
  pass-through to `pytest tests/e2e` (every argument forwarded), so the command
  CI and the how-to page name is unchanged. What the move buys, each of it a
  point the review made: `-k` selection, so `pytest tests/e2e -k healthz` is a
  real command — the scenario's legs reach their preconditions through fixtures,
  not by a sibling test having run first; a JUnit report and per-exchange
  artefacts (request, response, container logs) instead of one NDJSON line;
  `--pdb`, `-x`, `--lf`. Every assertion now states *why* the value it expects is
  the right one, naming the ADR section, route document or invariant it derives
  from, and the helper that carries that sentence prints the request, the
  response and the adapter log tail when it breaks. The **stack is reinitialised
  between test sets** — `down -v` + `up --wait` + reprovisioning, plus a fresh
  tenant galaxy tree, per test class — so no molecule or rate-limiter bucket from
  one set can decide another's verdict; `tests/e2e/test_reinit.py` plants a
  molecule in one set and asserts its absence in the next, and goes red under
  `RPP_E2E_REINIT=0`, which is what makes the boundary a claim the suite supports
  rather than one it asserts. The **mock IdP caveat** the review asked for is
  written where the fixture is defined and on the how-to page: six named
  deviations from a real provider (auto-approving `/authorize`, a readable fixed
  `sub`, a minimal discovery document, unordered token-response extras,
  non-rotating keys, no refresh/revocation/introspection) and the environment
  profile that runs the same tests against a real IdP. The image build stays
  session-scoped: it is minutes of `cargo build --release`, and paying it per
  test would make the suite unusable.

- **`cs wait` after `cs whisper` waits for the worker's answer.** A whisper
  records the molecule status and branch head it found. If `cs wait` then
  reaches the same status, it holds until the branch has moved and the pane is
  idle, ends early if the branch is gone, and fails if the pane died without
  progress. A whisper to a running worker holds nothing, so
  `cs tackle M && cs wait M && cs done M` is unchanged.

- **`blocked-by` is released only by a completed blocker** (GitHub issues #118,
  #88). A collapsed or frozen blocker keeps its dependents blocked, in both
  `cs tackle` admission and the resident runtime, so a freeze pauses the
  dependency graph. Planner hand-off through a frozen mission now goes through
  lineage instead of a blocking edge (GitHub issue #138). When the frozen
  blocker needs to be finished, the refusal names the valid completion gesture.

- **The resident runtime reloads `.cosmon/config.toml` instead of halting**
  (GitHub issue #91). A run now halts on a configuration change only when the
  `[adapters]` dispatch surface changed while a molecule is running under the
  old one. Resident configuration is compared per dispatched adapter, and
  harness settings are carried into the runtime.

- **The default worker model is a newer model** (GitHub issue
  #141). The default chain and the price manifest are updated. Earlier
  sessions that ran the previous default are still recognised in realized-model
  and attribution output.

- **The model selected at dispatch reaches the worker** (GitHub issue #139). A
  planned per-child model is carried into dispatch, and the selected model is
  passed on the worker's command line instead of being overridden by an
  inherited environment setting. An expensive tier is no longer the implicit
  floor of the default chain; it needs a separate pin.

- **`cs tackle` refuses a formula pin the adapter cannot run** (GitHub issue
  #89). A re-tackle resolves adapter and model the way the first tackle did,
  and a model the resolved adapter cannot run is refused before spawning
  instead of leaving an idle worker.

- **The worker brief carries the task** (GitHub issues #124, #125). The topic
  and every formula variable are written to `briefing.md`, and the pasted
  prompt refers to that file. A spawn whose brief is never confirmed delivered
  is reported with a typed event. `cs patrol --nudge` no longer freezes
  molecules unless auto-freeze or auto-collapse was requested.

- **`cs peek` context gauge shows the latest turn.** It now divides the most
  recent turn's context size by the model's context window (GitHub issue
  #127), so long-running workers no longer read `999%`. Cumulative counters
  stay in the IN, CACHED, OUT and RSN columns. Cells are truncated by display
  width.

- **A worker harness's interactive settings stay in the worker.** A setting
  changed inside a worker's own interface, such as a reasoning level, is
  written to a per-worker profile overlay and no longer becomes the default of
  every later worker on the machine.

- **Worker environments drop stale API keys by default.** `cs tackle` strips
  the model provider's API-key variables from a worker's
  environment so a stale exported key cannot divert a login session to key
  authentication. It warns once per stripped variable, by name. Set
  `pass_api_key = true` under the adapter's section to pass them through.

- **One global kill switch stops every autonomous path.** The stand-down lock
  now also stops `cs patrol`, `cs ask --execute` and the curate sweep.
  `health.off`, `autopilot.off` and `ask.off` act as scoped overrides, and
  every switch halts at least one component.

- **`cs done` reviews the merged shell surface on every verification path**
  (GitHub issue #74). A change to the trusted shell surface (scripts,
  `justfile`, `.cosmon/config.toml`, formulas) was refused only when a
  delegated gate command happened to consult trust. It is now checked after
  every merge and rolled back unless the surface is trusted. When the merge
  itself made the grant stale, the rollback report lists the changed paths and
  gives the sequence that lands the branch: review, hand merge under the
  molecule subject, verify, `cs trust`, then `cs done`. A branch merged by hand
  is reported as `already_merged` rather than `empty_branch`.

- **One kill-switch catalogue stops every autonomous path** (GitHub issue
  #108). `~/.cosmon/stand-down.lock` now also halts `cs patrol` (heal,
  API-stall propulsion, expire, respawn, nudge, harvest), the curate sweep and
  autopilot formula steps, and makes `cs ask --execute` refuse. `ask.off` is now
  read, and `health.off` and `autopilot.off` act as scoped overrides. `cs status`
  lists the active switches (`kill_switches` in `--json`). The switches are
  described in `docs/guides/kill-switches.md`.

- **The published OpenAPI document is partitioned and checked against the
  router.** `crates/cosmon-rpp-adapter/openapi/v1.yaml` now describes the
  mounted routes, with deliberate omissions listed in `exclusions.json`; a
  test fails when a route is neither documented nor excluded.

- **Newly provisioned bindings include `cosmon:events:subscribe`** (GitHub
  issue #103). A tenant provisioned from a handoff without explicit `scopes`
  can now watch the lifecycle of the workers it dispatches, without editing its
  binding. Existing bindings are not changed.

- **`cosmon-remote doctor` works against a real OIDC profile** (GitHub issue
  #92 and the login follow-up). It reads the cached credential, presents it to
  `/v1/auth/me` when fresh, and probes discovery when it is stale or absent. It
  no longer mints, refreshes or rotates a token, so the `oidc-mint` check no
  longer fails on a healthy deployment. Mock-issuer profiles are unchanged.

- **First contact starts with the same text everywhere** (GitHub issues #98,
  #96). `cs -h`, `cs help`, `man cs`, the agent instruction file section and
  the skill now render one source, which opens with a "Start here" block
  (nucleate, tackle, peek, whisper/done) before the grouped command list.
  It also covers stopping early, where un-harvested work lives and keeping
  `cs status` clean. `cs help` adds a COLLABORATE block that says when to use
  `cs sessions` and when to use `cs work`, and `cs work --help` now explains the
  implementer-plus-reviewer pattern.

- **`cs init` points to `cs init --upgrade`** to write the agent instruction section,
  instead of `cs init --soft`. When a supported worker harness is on `PATH` and
  no default is set, it prints the `[adapters] default = ...` line to add,
  without writing it.

- **`cs init` no longer prints a shell command to undo itself.** The success
  path prints no undo line, and the nested-galaxy refusal names the ancestor
  `.cosmon/` directory and says to remove it or pick another path. The old line
  interpolated the path unquoted, so a path containing a space would have
  deleted a different directory if pasted. `--help` now says "delete the
  `.cosmon/` directory".

- **The cosmon skill lives in `tools/cosmon-skill/` and installs from there**
  (GitHub issue #137). The `skills/cosmon/` directory is gone; install with
  `tools/cosmon-skill/install.sh`. The installer writes to
  the harness's configured skills directory, prints the resolved
  path, and accepts `--link` to symlink `SKILL.md` instead of copying it.
  Previously it always wrote to a fixed home-directory path, which a harness
  started with a custom configuration directory never reads.

- **Local-adapter preflight no longer steers an agent to start a second
  server** (GitHub issue #93). When the backend is unreachable or does not
  serve the model, the message first says to point `[adapters.local].base_url`
  (or `COSMON_LOCAL_BASE_URL`) at an OpenAI-compatible server that is already
  running, then names the model and `api_key_env` settings and the local-model
  guide. Starting a server or pulling a model is presented as something to ask
  the user first, because it can load a second copy of the weights. The
  `cosmon-remote` hint for the same refusal changed the same way.

- **The `local` adapter works against authenticated and `/v1` endpoints.** The
  credential named by `api_key_env` on the adapter row is sent to the server
  (a server that needs no credential ignores it), and a `base_url` ending in `/v1` is normalised so
  the preflight no longer probes `/v1/v1/models`. A server that rejects the
  credential is reported as an authentication error, separate from a
  connectivity error.

- **The security jury's third provider family can come from OpenRouter**
  (GitHub issue #99). In the `cosmon-dev` spore, `[adapters.openai]` now
  defaults to OpenRouter (`OPENROUTER_API_KEY`) instead of a vendor that
  required its own key; the previous provider remains a documented alternative.
  Routed model ids of the form `<vendor>/<model>` count toward the vendor's
  family, so a routed seat running a model from an already-used family no
  longer counts as a new one. A missing `api_key_env` credential is refused by
  naming that variable.

- **`cs wait` after `cs whisper` waits for the worker's answer.** When a
  whisper reached a molecule that was already `completed`, `cs wait` used to
  return immediately while the worker was still acting. It now holds until
  `feat/<id>` has moved past the HEAD recorded by the whisper and the pane is
  idle; it ends early if the branch is gone and fails if the pane died with the
  branch unmoved. A whisper to a running worker holds nothing, so
  `cs tackle M && cs wait M && cs done M` is unchanged. The `cs wait` help
  example now uses `--for` instead of the nonexistent `--status`.

- **`cs freeze` frees the worker's session name** so `cs thaw` can respawn it.
  Freeze now kills the session after the adapter exits, and fails before
  recording `Paused` if the name cannot be freed. Before, `cs thaw` failed with
  `duplicate session: <worker>` because the dead pane kept the name.

- **`cs nucleate` inside another galaxy no longer implies a parent link.** When
  `COSMON_PARENT_MOL_ID` names a molecule that does not exist in the target
  galaxy, `cs nucleate` prints a one-line notice and creates the child without
  an implicit `DecayedFrom` link. Explicit `--blocked-by` and `--decayed-from`
  still refuse unknown molecules. The notice no longer contains a stray
  backslash.

- **`cs tackle` names the cause of a worker login failure** (GitHub issue
  #92). When the model probe reports that the worker harness is not logged in,
  the error says whether a custom configuration directory is set, which configuration home was
  used and where credentials were looked for. The "no model in the fallback
  chain is available" message is kept for the case where credentials exist and
  no model is usable.

- **The `cosmon-dev` spore keeps measuring nodes read-only.** A new
  `gate-evidence` formula is used by the nodes that measure or judge the tree
  (trace, route, intake, contract, falsify, green, ci-gate, rehearsal,
  release) and checks that the worktree carries no product-code change. The
  `ci-gate` test timeout is now 1800 s and a timeout is reported as incomplete
  and retryable instead of collapsing the molecule. The coding-agent brief only
  asks for a commit when the worktree is dirty and forbids an empty marker
  commit.

### Fixed

- **A loop error after real work no longer deletes the worker's tree** (GitHub
  issue #150). When an in-process worker fails after it has executed tools
  (turn or tool budget, cycle detection, context overflow, a provider error
  after retries), `cs tackle` used to treat it as a launch failure: it removed
  the worktree and branch and returned the molecule to `pending`. It now
  collapses the molecule with the typed cause `AgentLoopFailed`, keeps the
  worktree and branch, and persists the partial output for audit. A failure
  before any tool ran still rolls back as before. The in-process openai and
  anthropic adapters also gain a wall-clock deadline and per-call timeout,
  reusing the local adapter's `timeout_secs` setting.

- **API-dispatched Claude workers no longer stop on the folder-trust dialog**
  (GitHub issue #81, point 4). `cs tackle`, `cs thaw` and the patrol respawn
  pre-grant Claude Code's onboarding, folder trust and bypass disclaimer before
  every spawn; the in-process executor behind `POST /v1/molecules/{id}/tackle`
  and the drain did not, so the first worker on a fresh deployment waited on
  *"Is this a project you created or one you trust?"* with nobody attached.
  All paths now call one routine, `claude_trust::pregrant_worker_consent`, and
  the API path resolves the config files from the worker's enveloped
  environment rather than the server's. A config that cannot be written
  refuses the dispatch with `503 startup_consent_refused` before anything is
  recorded or spawned.

- **Detached patrols survive the tick that dispatched them.** The
  `com.cosmon.scheduler` LaunchAgent template did not declare
  `AbandonProcessGroup`, and launchd SIGKILLs a one-shot job's whole process
  group the instant the job exits. Since `cosmon-scheduler tick` returns in
  milliseconds, every patrol dispatched in `dispatch = "detached"` mode was
  killed before producing anything — while the scheduler had already logged
  `FIRE <patrol> (pid=… detached)`. Measured on one 60-second patrol over a
  48-hour window: 7276 recorded fires, 114 starts reaching the patrol's own
  log, a handful of complete runs; the index it feeds sat frozen ~18 h with
  no log saying so. `nohup` and `trap '' HUP` do not help — the signal goes
  to the group. The template now carries the key,
  `scripts/install-scheduler.sh` refuses to install a rendered plist without
  it and reports the drift on `status`, and
  `scripts/check-abandon-process-group.sh` enumerates other one-shot agents
  missing it. `com.cosmon.daemon-supervisor` is deliberately left without the
  key: it is a long-running supervisor that owns its children by pid, so
  group-kill is its correct teardown. Write-up in
  `docs/diagnostic/2026-08-19-launchd-group-kill-silences-detached-patrols.md`.

- **`cs tackle --model X --adapter opencode` now tells opencode** (GitHub
  issue #72). The pin was resolved and recorded as `ModelSelected`, then
  `opencode run` was spawned with no model, so the audit trail claimed a pin
  the process never received. The opencode arm now emits `--model <pin>`
  verbatim (opencode expects `provider/model`; cosmon adds no prefix), and
  no pin still emits no flag. The in-process executor behind the RPP tackle
  route has no channel for the flag, so a pinned opencode dispatch there is
  refused before any effect (`501 tackle_unsupported_model`) instead of
  spawned with the pin dropped.

- **A harvest that no operator grant covers is refused by name.** The ADR-172
  effect boundary answered an anonymous error for every outcome, so an armed
  galaxy with no grant yet — the state every galaxy passes through the moment
  it arms `[harvest_authority]` — reached `cs done` as a generic exit 1 and
  the harvest route as `500 harvest_failed`. It is now `not_authorized`, exit
  code 71, from both callers, carrying the same operator-facing message and
  the same ADR-172 §D5 claim bound. A genuine I/O fault at that boundary is
  still a fault, not a refusal.
- **The harvest writes its merge events to the galaxy it is harvesting.**
  `EventV2::MergeDispatched` resolved its `events.jsonl` by walking up from
  the process's working directory instead of using the state directory the
  invocation had already resolved. Invisible for `cs done`, which stands in
  its own galaxy; wrong for the library caller, which found the events log of
  whatever galaxy the server was installed in and then tried to commit that
  foreign path into the tenant's repository.
- **A tenant drain whose ready molecule sits on an uncovered step kind
  terminates with the named `unsupported_step` token instead of busy-looping
  to `timeout`** (PR #57 review, findings 1–5). The permanent
  `UnsupportedStep` refusal now maps to the non-retryable
  `RuntimeError::DispatchRefused`; the runtime loop stops on the tick that
  observes it (`ShutdownReason::DispatchRefused`, `cs run` exit `94`), and
  `drain.terminated` names the refused molecule and step kind in its
  `detail`. Companion fixes from the same review: the library dispatch path
  now stamps the PID witness on the ledger from the spawn handle's
  witnessed pane PID (`SpawnHandle::pid`), restoring `orphan_scan`'s PID
  liveness axis for adapter-dispatched molecules; every post-worktree error
  path in the library executor rolls the worktree and branch back (the
  identifier and ledger error paths used to leak them); the executor's one
  spawn seam now takes the `DispatchRecorded` token by reference, making the
  documented spawn-before-record claim true on the library path; the worker
  envelope re-states `PWD` from the worker's own worktree (or drops it)
  instead of leaking the adapter's; and the drain resolves the tenant
  state/formulas directories through the same deterministic helper as the
  envelope's `COSMON_STATE_DIR` pin.


- **No worker could ever start in the adapter image: tmux ran every pane
  command through `/usr/sbin/nologin`.** The service account's login shell is
  `nologin` on purpose, and tmux runs a pane's command with the account's login
  shell — so `new-session` returned 0, `nologin` printed its line and exited,
  the tmux server exited with it, and the dispatch failed one step later with
  `worker not found`: a message about the missing session, not about why it was
  missing. Every route-level suite was green throughout, because they inject an
  in-memory backend; the only test that runs a worker in this image is the
  container smoke, and it found this on its first honest run. The fix is
  `set -g default-shell /bin/sh` in the image's `tmux.conf`, which moves what
  tmux *execs* without touching what `/etc/passwd` says the account may log in
  as — the hardening the `nologin` line exists for is unchanged. Shipped in the
  `runtime` stage, not the test stage: the defect is the deployed image's.

- **Pre-merge review of the issue-#53 work: the container smoke now provisions
  from the operator's own artefact, and the mock IdP requires what RFC 6749
  says is required.** Four findings from an independent adversarial review,
  fixed at their causes.

  `scripts/rpp-remote-e2e.sh` claimed to materialise the nucleon binding "from
  the `.example`" and did not — it wrote its own TOML from an inline heredoc and
  never opened
  `crates/cosmon-rpp-adapter/deploy/state/nucleons/nuc-tenant-demo/oidc-identity.toml.example`,
  which held a single `sub = "…"` line. So the file a fresh operator actually
  provisions from could not produce a binding the loader resolves a noyau from,
  and the smoke stayed green straight through that. The `.example` is now a
  complete template — every key `HabilitationMap::load` reads, each with a
  `REPLACE_ME_*` placeholder and a comment saying what it is — and the script
  `cp`s it and substitutes the run-specific values instead of authoring TOML of
  its own. The `stage` step then asserts, on the materialised file, that no
  placeholder survived and that every required key is present, so a template
  that has lost a key turns `stage` red with the key named rather than passing
  on a private copy the operator will never have.

  `cs-oidc-mock`'s `POST /token` checked `client_id` and `redirect_uri` only
  when the client sent them, which made the code's binding to both opt-in: a
  client that simply omitted a field skipped the check. RFC 6749 §4.1.3 makes
  `redirect_uri` REQUIRED at redemption whenever it was sent at authorization,
  and `/authorize` here refuses a request without one, so it always was. Both
  are now mandatory; absent is `invalid_request` (malformed), distinct from the
  present-but-wrong refusals that follow.

  The nightly CI job set `RPP_E2E_RUN_DIR: rpp-remote-e2e` while `.gitignore`
  ignores `.rpp-remote-e2e/`, so the run's staged deploy tree, throwaway galaxy
  and logs landed untracked-but-visible under the repo root. Both now spell the
  dotted name the script defaults to, and the artifact upload passes
  `include-hidden-files: true` — without it the step would have succeeded while
  uploading nothing.

  Finally the script's teardown trapped `EXIT` only, so a CI cancel (`SIGTERM`)
  left the compose stack up for the next run to meet as "port already
  allocated"; it now traps `INT` and `TERM` as well, idempotently. `observe`
  asserts the recorded lifecycle status, not just the molecule id — a molecule
  that reads back while reporting a status nucleation never produces is exactly
  the envelope drift this smoke exists to notice — and a dead `FAILED_STEP`
  variable is gone.

- **The `COSMON_RPP_CS` line in `deploy/docker-compose.yml` was a fossil.** It
  pointed the adapter at `/usr/local/bin/cs` inside an image that has shipped no
  `cs` binary since it went library-direct (`task-20260504-6ad4`). It read as
  configuration and configured nothing: the two routes that still shell out
  (`tackle`, `land`) fail `subprocess_spawn_failed` there whether it is set or
  not, and setting it made that failure look like a mis-set path rather than the
  missing binary it is. Removed, with the reason and the issue that will retire
  the shell-out (#54) written where the line used to be. No `cs` was added to
  the image.

- **Headless `cosmon-remote login`, and a `cs-oidc-mock` that can actually be
  logged into.** GitHub issue #53 asks for a container smoke that "uses login,
  then …". Neither half existed. The mock IdP served only `/jwks` and `/issue`,
  so there was no `/authorize` for a client to visit and no `/token` to redeem
  a code at; and `login` hard-coded the system browser as the thing that opens
  the authorize URL, which a container has none of. Both halves are now real.
  `cs-oidc-mock` gained `GET /.well-known/openid-configuration` (S256 only —
  `plain` is a PKCE downgrade and is not advertised), a `GET /authorize` that
  auto-approves and 302s back with `code` + the caller's `state` verbatim, and a
  `POST /token` that redeems a **single-use, 60-second** code bound to its
  `client_id` and `redirect_uri`, refusing any request whose PKCE verifier does
  not digest to the challenge presented at `/authorize`. Its V0 endpoints are
  untouched. `cosmon-remote login` gained one seam, not a second CLI surface:
  `$COSMON_REMOTE_BROWSER` names a command that opens the sign-in URL (appended
  as its last argument, run directly, no shell), so
  `COSMON_REMOTE_BROWSER='curl -sS -L -o /dev/null' cosmon-remote login`
  completes a full login with no display attached. Setting it empty is an error
  raised **before** the listener binds, not a silent fallback — the alternative
  is a `login` that opens nothing and then waits five minutes without saying
  why. The default (system browser) is unchanged. `login --help` and
  `man cosmon-remote` were re-blessed to carry the new `NO BROWSER?` block; the
  root `--help` line is byte-identical, because a paragraph about a headless
  environment variable does not belong in a command index. The whole IdP now
  lives in `cosmon-oidc-testkit`'s library as a router, so
  `crates/cosmon-remote/tests/login_headless.rs` drives the **shipped**
  handlers in-process rather than a second mock that would stay green while the
  binary drifted.

- **`cosmon-remote login --bind <IP>` — a configurable bind address for the
  OIDC loopback callback.** The answer to GitHub issue #52: the login flow's
  one-shot redirect catcher bound `127.0.0.1` and advertised
  `http://127.0.0.1:7777/callback` as one indivisible fact, so a client running
  inside a container or a VM could never complete a login — the browser dials
  *its own* loopback and the redirect never crosses the boundary. The two facts
  are now separate. `--bind` moves the **listener**; the advertised
  `redirect_uri` does **not** move, because the IdP enforces its registered
  redirect set by exact match (RFC 8252 §7.3) and because that literal is what a
  port-forward from the browser's machine dials. The documented recipe is the
  reporter's own: forward `127.0.0.1:7777` into the container (`ssh -L`, or the
  runtime's published port) and `login --bind 0.0.0.0` inside it — see
  [Run cosmon as a remote service](docs/book/src/how-to/deploy-remote-service.md).
  The flag carries an address, never `host:port`: the port is shared with the
  advertised URI in a single carried `oidc::LoopbackBind { addr, port }`, which
  also removes the second source of truth the login path used to re-parse out of
  the `redirect_uri` string. `OidcEndpoints`'s `redirect_uri` and `bind` are now
  private, read through accessors and re-established together by
  `with_redirect_uri` / `with_bind_addr`: the two must name the same port, and
  an invariant over two fields belongs to the type that owns them. A non-loopback bind is opt-in and announced on
  stderr, once, before the browser opens; what bounds it is unchanged and
  already load-bearing — only a request echoing the per-flow high-entropy
  `state` can end the wait (`classify_request`), and a captured code is inert
  without the PKCE verifier that never leaves the process. Deliberately **not** a
  `config set` key: a durable profile value would make an unusual posture silent
  and permanent, while the knob is needed exactly as often as a login happens.
  The default path is byte-identical — same authorize URL, same advertised URI.
  `login`'s help golden gains that one option line; the man page is unchanged
  (it carries no per-subcommand flags).
  [ADR-080 §3.1.1](docs/adr/080-remote-pilot-port-https-oidc.md).

- **A harvest door on the Remote Pilot Port — `cs land` and
  `POST /v1/molecules/{id}/land`.** The answer to GitHub issue #51: a tenant
  whose molecule finished had no gesture that put its branch on the trunk,
  because `cs done` is refused across §8p. The door takes the molecule and
  **nothing else** — no merge strategy, no `--force`, no hook waiver, no propel
  message — because a derogation requested by its beneficiary is not a
  derogation ([ADR-176](docs/adr/176-remote-harvest-authority-is-a-sealed-capability.md)
  D4). Two proofs, two keys: the JWT authenticates the requester, an
  operator-sealed `HarvestGrant` authorises the effect, and the verb refuses
  `not_authorized` in any galaxy that has not armed `[harvest_authority]
  required`. Auto-propel is disarmed by construction (D6), the
  closed-but-unintegrated queue is bounded by a configured ceiling and refuses
  past it (D7), and the reply is **200 with the outcome, never 202** — a 202 on
  a transaction that may integrate nothing is the silent failure #51 reports.
  Seven named refusals, mirrored to stable exit codes 70–76.
  `cosmon-remote molecule land` is the delivered client verb; its help golden
  is re-blessed for that one added line. `cs done` is unchanged and stays on
  the closed list of ADR-080 §5.1 — both `NO (NEVER)` coverage rows stand.
  Deliberated in `delib-20260819-cda2` (C7). **Cross-repo**: the smithy
  `docs/specs/cosmon-rpp-api-reference.md` needs regenerating (`cargo xtask
  gen-api-ref`) — the route count moved 39 → 40.

- **`cs whisper` no longer refuses on ordinary pane output** (GitHub issues
  #121, #130). Only a recognised dialogue (menu or confirm widget) blocks
  delivery. An idle pane whose scrollback holds an old question no longer
  blocks, a `[y/n]` prompt anywhere on the last lines is classified as a
  confirmation, and update, reasoning-picker and rate-limit menus still block.
  A live launch menu takes precedence over a stale prompt, and ambiguous menus
  fail closed.

- **Patrol interactive-dialog handling is more accurate** (GitHub issues #85,
  #136). `cs patrol` detects blocking dialogs in live panes, refuses to
  whisper into them, and no longer collapses a freshly spawned worker as dead
  (GitHub issue #117): new workers get a grace period, and `cs health` and
  `cs patrol --nudge` share the same boot-stall threshold (GitHub issue #107).
  A forced `cs tackle --force` no longer races the orphan sweep.

- **Reclaiming a dead worker no longer collapses its molecule** (GitHub issue
  #122). `cs purge` of a worker whose pane was lost, for example to a harness
  self-update, leaves a running molecule re-tackleable in its existing
  worktree with `cs tackle <mol> --force`.

- **A manual `cs tackle` no longer races the resident runtime** (GitHub issue
  #119). The molecule is claimed before model selection, and a tackle that
  loses the claim exits non-zero and names the winning worker, its adapter and
  its model. A pinned model is not silently replaced.

- **A dispatch no longer erases a concurrent collapse, freeze or tag** (GitHub
  issue #129). Commit and rollback of a dispatch apply to the current state and
  refuse when status or tags changed since the claim.

- **`cs freeze` frees the worker's session name so `cs thaw` can respawn
  it.** Previously `cs thaw` failed with `duplicate session`. Freeze ends the
  session, thaw creates a new one, and the molecule directory and worktree are
  kept.

- **A resident run reports a blocker that cannot be found** (GitHub issue
  #133). A dependent of a deleted, archived or legacy blocker is reported with
  the blocker id and the gesture to re-point or drop the edge, and legacy
  blockers without a project identifier resolve. Tag queries in `cs ensemble`
  keep their exact scope.

- **`cs run` stale auto-propel and dispatch claims are refused** (GitHub issues
  #45, #129). A merge retry after the state changed is refused, and a claim
  whose reservation was taken by another tackler is rechecked.

- **Running molecules survive worker reclamation and purge.** `cs purge`
  preserves purged work and serialises update observations, and a committed
  molecule result is kept when the artifact copy is skipped (GitHub issue
  #142).

- **`cs realized-watch` and `cs peek` no longer grow with the journal.** Both
  read the event journal and session logs incrementally. On a large journal a
  watcher previously reached several gigabytes resident; it now stays flat at
  tens of megabytes.

- **Missing adapter credentials are named as such** (GitHub issue #92). When
  the adapter cannot find its configuration home or credentials, the error
  names the missing variable or path instead of reporting that no model in the
  fallback chain is available. On some platforms the message names the configuration
  home, not a credentials file the platform does not use.

- **Worker briefings are held to a delivery postcondition** (GitHub issue
  #40). The submit is re-issued until the composer is observed clear, a spawn
  fails if delivery cannot be confirmed, and each attempt is recorded as a
  `BriefingDelivery` event.

- **`cs done` refuses a worker harvesting its own molecule.** It also checks
  the merged tree for shell-surface changes on every gate path, not only when a
  delegated gate command consults trust.

- **`cs done` names the landing path when a merge invalidates trust** (GitHub
  issue #74), and protected reference paths are parsed without ambiguity.

- **`COSMON_STATE_DIR` warns when it shadows a galaxy.** When the variable
  points elsewhere than the galaxy found from the working directory, `cs` now
  prints both paths on stderr. The variable still wins.

- **Reinstalling `cosmon-remote` from the service's `/install.sh` no longer
  loses the login or resets profile values** (GitHub issue #149). The installer
  asks the binary whether it created the profile (`config init
  --report-created`) and applies server defaults only to a new one, so
  `timeout_secs` and other edits survive. `cosmon-remote --version` shows the
  source commit, and a missing-login error names the profile and expected
  credential location. A profile that was already reset must be reconnected
  with `cosmon-remote login`.

- **The adapter image trusts its issuer handoff and templates the installer
  from it** (GitHub issues #100 and #101). The image now ships an `rpp.toml`
  that reads the handoff volume it creates, and `GET /install.sh` derives its
  profile values from the handoff instead of leaving them empty. A binding that
  already exists is no longer rewritten from the handoff at boot, so scopes
  added later survive a restart (GitHub issue #105).

- **A SIGHUP reload keeps issuer keys already fetched over HTTP** (GitHub
  issue #104). Requests signed by such an issuer no longer fail with
  `issuer_not_pinned` until the hourly refresh, and an issuer removed from the
  configuration is revoked at reload.

- **A failed `cs done` merge says why, and harvest state is committed safely**
  (GitHub issues #123 and #132). The failure report names the merge error and
  the dirty checkout paths. After a successful harvest, tracked archive, event
  and frontier files are committed while holding the trunk lock, so the next
  sibling `cs done` no longer fails with an unexplained `MERGE FAILED`;
  ignored molecule directories are skipped. Completion through the MCP surface
  now records the realized model before marking the molecule `Completed`, as
  `cs complete` does.

- **A remote auto-propel merge is not retried after a conflict** (GitHub issue
  #45). The retry is refused so that a fresh admission and gate pass cover the
  repaired head.

- **`GET /v1/auth/me` reports whether worker credentials are usable**
  (GitHub issue #48). `claude_credentials_present` is `true` only when the
  stored credential would let a worker start (an expired credential with a
  refresh token still counts), and the additive `claude_credentials_status`
  names the precondition that failed. The in-process tackle route again
  refuses with a stable `503` label when a precondition is missing, instead of
  starting a worker that waits at a login prompt.

- **`cs peek` no longer panics on accented titles.** Cells were truncated by
  byte offset, which failed with "not a char boundary" on a title such as
  one containing `é` and clipped such titles early. Truncation now measures
  display columns, so wide characters (CJK, emoji) no longer shift the columns
  to their right. The same fix covers `cs verify`, `cs ensemble`, `cs tackle`
  query previews and `cs apps` probe details.

- **`cs peek` context gauge shows occupancy, not cumulative tokens** (GitHub
  issue #127). The gauge divided the session's cumulative token count by the
  model's context window and clamped to `999%` for any long-running worker. It
  now uses the latest turn's context size. The IN, CACHED, OUT and RSN columns
  keep the cumulative counters, and the `cs peek` JSON schema is unchanged.

- **`cs realized-watch` and `cs peek` no longer grow without bound while idle**
  (GitHub issue #116). Both re-parsed the whole `events.jsonl` on every tick or
  refresh; on a 170 MB journal one watcher reached 4.4 GB resident. They now
  read the journal and the session logs from a byte offset. On the same
  fixture a watcher stays at 20-28 MB and `cs peek` at 71-75 MB, with CPU use
  near zero when idle. Existing long-running watchers keep the old behaviour
  until restarted.

- **`cs` warns when `COSMON_STATE_DIR` overrides the galaxy you are in**
  (GitHub issue #106). The variable still wins, but when it points away from
  the galaxy found from the current directory, `cs` prints a warning on stderr
  naming both paths. Before, `cs peek` silently showed the other galaxy's
  fleet. The warning also applies to the MCP server. An override used outside
  any galaxy stays silent.

### Documentation

- **Install and newcomer pages match the released binary** (GitHub issue #76).
  The recommended install block prints the `PATH` export before
  `cs --version`. The pages name both installed binaries (`cs` and
  `cosmon-remote`) and show the real `cs nucleate` output. The prerequisites
  list apt, dnf, brew and port, and the Ollama step includes `ollama pull`.
  `install.md` states that no man page ships, and `setup.md` lists the three
  files that live outside `.cosmon/` (`.gitleaks.toml`, `consent.toml`, the
  neurion auto-register log) with what removes each, so deleting `.cosmon/` is
  not an uninstall.

- **Ten-minutes guide forks on the harness.** Step 0 separates "I have Claude
  Code" from "I want a local model", and step 4 notes `--adapter claude` for
  the first path.

- **The pilot guide covers the reread, whisper, done loop,** `--var-file` for
  long statements, `cs tackle` versus `cs run`, and the skill install path.

## [0.6.0] — 2026-08-10

229 commits since `v0.5.0` (150 non-merge), 397 files, +52 947 / −2 688 lines.
A MINOR and not a PATCH: `cs sessions` is eleven new verbs, `cs session` was
renamed to `cs journal`, `cs run --json`'s `briefless_parked` counter became
`permanently_parked`, and `cs reconcile` is now deprecated. The decision file
is
[`docs/audit/release-and-doc-audit-2026-08-07.md`](docs/audit/release-and-doc-audit-2026-08-07.md).

Nine of the fixes below were reported by people outside the fleet against the
signed `v0.5.0` binaries, and two of them — a `cargo test` that hangs forever
on a live terminal (#43) and a `cargo test` that does not compile at all on
linux-musl (#33) — are met on first contact by the population least equipped
to diagnose them.

### Acknowledgements

First release with contributions from outside the project. Thanks to:

- **@ph-lean** — OIDC discovery, so `cs` works with identity providers other
  than Forgejo (#44)
- **@jdthaler** — external rate-measurement data, 400 trials on aarch64
  (#41, #42)

### Added

- **`cs sessions` — the co-pilotage cockpit, a new top-level surface with
  eleven verbs.** Two agents working the same mission previously had no way to
  see each other: cosmon knew about molecules and workers, not about the
  *provider sessions* a human and an agent actually sit in. `cs sessions` is
  that missing layer, and it is a surface addition — no existing verb, flag or
  output byte changes. Delivered as mission co-pilotage M1→M8 ([ADR-168](docs/adr/168-a-co-pilot-inherits-the-session-substrate-not-its-delivery-contract.md)):
  - `discover` / `list` / `show` — enumerate the Claude and Codex sessions
    visible on this host, and read one by its canonical
    `<provider>:<native-session-id>` selector. Behind a `session-probe-core`
    port with one adapter per provider, so a third provider is an adapter and
    not a fork. Log references are content-addressed, never quoted content.
  - `attach` / `peers` — take a seat (`copilot` or `primary`), publish this
    session's presence, role and `follows`, and read the neighbourhood back.
  - `send` / `inbox` — a traced mailbox between pilots. Message bodies are
    stored content-addressed and the envelope carries the hash; an unread
    envelope past `--expires-in` reads as `expired` rather than as a fresh
    instruction.
  - `checkpoint publish|stage|list|show` and `drift` — hand-over checkpoints,
    and a **tri-valued** comparison between two pilots' views: `AGREE`,
    `FINDING` or `INCONCLUSIVE`. The third value is the point: two pilots who
    never looked at the same thing must not be reported as agreeing.
  - `takeover show|trust|request|challenge|grant|…` — the **PRIMARY lease**.
    Authority is a lease with an epoch; a gesture carries the epoch it
    believes it holds, and anything unknown is read-only. A request confers
    nothing by itself. The grant is an operator **signature**, not a string
    ([ADR-171](docs/adr/171-the-operator-gesture-is-a-signature-not-a-string.md)):
    `--sign-with <secret-key>` prints the transfer for you to read and hands
    the signing to `minisign(1)`, which asks for your passphrase on the
    terminal — cosmon never sees it, owns no signer, and leaves no `.minisig`
    behind. Every ledger line is re-checked on read against the key pinned at
    `.cosmon/takeover.pub`, so a grant appended by hand confers nothing. The
    ledger is two append-only JSONL files under `.cosmon/state/pilot-lease/`,
    readable with `cat` and `jq`. The guard is wired onto the lifecycle
    gestures, and `cs done` authority is typed as an operator-sealed
    capability ([ADR-172](docs/adr/172-done-authority-is-an-operator-sealed-capability.md)).
  - `hook` — the bootstrap that runs **without being typed**: presence,
    mailbox and staged checkpoints, installed as an idempotent delimited
    block in the provider's own hook mechanism. A cockpit an operator must
    remember to start is a cockpit nobody is sitting in.

- **`cs peek --phase harvestable` — the harvest queue.** Completed molecules
  not yet archived, i.e. still owed a `cs done`. The one slice that says what
  is finished and still un-merged, which no other filter isolated.

- **The galaxy declares its target repository**
  ([ADR-170](docs/adr/170-the-galaxy-declares-its-repository.md)). Machinery
  that needs to know *which repository this galaxy is about* was inferring it
  from ambient git remotes; it is now a declaration in the project config.

- **Algorithmic provenance rides the realized-model observation**
  ([ADR-169](docs/adr/169-algorithmic-provenance-rides-the-realized-model-observation.md)).
  Every conclusion grows a provenance field, and the journal line is named as
  its machine surface — so "which model actually answered" is a recorded fact
  rather than a re-derivation from the pin that was requested.

- **Each briefing is signed with a `UserPromptSubmit` receipt, and every
  keystroke injection names its writer** (noogram/cosmon #26). An operator
  found a `cs done` sitting unsubmitted in a worker's composer with no way to
  tell who had typed it. Injections are now attributed at the transport, and
  `cs tackle` journals `receipt_overlay=installed|unavailable` at spawn, so a
  dispatch that could not arm the receipt says so at the moment it happens
  instead of being reconstructed later.

- **A hermetic boundary between a worker's *pilotage* environment and its
  gates.** `cs tackle` steers a worker with environment variables; the worker
  then runs `just gates`, and `cargo test` inherits them — so test processes
  read instructions addressed to their parent. That produced three false
  verdicts and collapsed one healthy molecule (`COSMON_EGRESS_POLICY`, which
  timed out every loopback HTTP test; `CB_DEPTH`, 11 suites red that ran
  1588 passed / 0 failed once stripped; `ANTHROPIC_MODEL`, an F6 credential
  refusal), each diagnosed by hand from scratch. The pilot-variable list now
  lives once as `cosmon_core::pilot_env::PilotVar`, `cs tackle` *emits*
  through it, and `scripts/no-pilot-env.sh` strips that same list — so it is
  the producer's list, not a denylist somebody must remember to update, and a
  variable that is not declared there cannot be injected at all. `just quick`
  and `just gates` run every step through the wrapper. The boundary is a
  **gate** mechanism only and must never appear on a runtime path, where
  stripping `COSMON_EGRESS_POLICY` would weaken a real jail; that inverse is
  pinned by test too.

- **`cs spore install` — the verb that gets a shared bundle into a project.**
  The spore family could validate, germinate and export a bundle, but every one
  of those verbs started from a bundle already on disk, and getting it there had
  no verb: clone or copy by hand, pick a directory, and copy the recipes into
  `.cosmon/formulas/`. Skipping that last step is silent and expensive — a
  molecule stores its formula by **id** and `cs tackle` resolves that id against
  the mission project's registry, so an uninstalled bundle germinates fine and
  then runs with every per-step `adapter`/`model` pin inert (the 23-node run of
  task-20260725-eb3b). `cs spore install <source>` is both steps: it fetches
  from a local path, `github:owner/repo[/subdir][@ref]`, a GitHub tree/blob URL
  (paste the browser's), or any other git remote (`--git-ref` / `--subdir`);
  places the bundle under `<project>/spores/<spore-name>/` or `--dest`; and
  registers each recipe under the name the recipe **declares**, which is the
  name dispatch looks up — registering under the bundle's file name would leave
  the pins exactly as unreachable. It is called `install` and not `add` (which
  would name a dependency manifest cosmon does not have for spores) or `import`
  (which would claim to invert `export`, an in-place hash-and-RO-Crate emit).
  Fail-closed before anything is written: an `--expect-hash` mismatch against
  the same content-addressed id `cs spore export` prints, a bundle missing a
  file its manifest declares, a **symlink** in the fetched tree (refused, never
  followed), a path that escapes the destination, a non-empty destination, or a
  registry recipe of the same name with different content — the last two
  overridable with `--force`. A byte-identical recipe is a no-op, so
  re-installing is idempotent instead of training the operator to pass `--force`
  past the one conflict that mattered. `--dry-run` prints the plan;
  `--no-formulas` places the bundle and still reports every pin it is leaving
  unreachable. Provenance (`source`, resolved commit, bundle hash) is recorded
  in `.spore-install.toml` in the destination, deliberately outside the coverage
  set the bundle hash binds. See [`docs/cs-spore.md`](docs/cs-spore.md).

- **A formula can declare what it needs of its worker, and `cs tackle`
  refuses a dispatch that cannot supply it** — the open half of
  noogram/cosmon #4, clause 2, and the reporter's own suggestion: *gate
  formulas on adapter capabilities*. The `local` adapter is an in-process
  chat loop with no shell, no VCS and no `cs` command; the earlier fix
  stopped *telling* it to run cargo and commit (adapter-aware briefing,
  `d81b58a`), but a formula's step text still describes shell work, and no
  wording lends a chat loop a shell. Formulas now say so directly —
  `requires_capabilities = ["shell", "vcs"]` — and `cs tackle` refuses the
  pairing with exit code **17**, naming the missing faculties and the
  adapter that has them. The refusal lands before the worktree, the pane
  and the model preflight, so the molecule stays pending and re-tacklable
  with nothing to clean up, and it fires under `--dry-run` too. Declared on
  `producer-work` (its `smoke-dispatch` gate *executes* a script) and
  `merge-conflict` (VCS surgery); opt-in per formula, so every formula that
  declares nothing — including everything `cs demo` routes to on the local
  floor — is untouched. `COSMON_SKIP_CAPABILITY_GATE=1` dispatches anyway
  for deliberate experiments. Vocabulary: `shell`, `vcs`, `cs-cli`
  (`cosmon_core::adapter_capability`); an unknown token fails the formula
  load rather than being silently dropped, since a dropped requirement is a
  formula claiming a gate it does not enforce. The resident runtime treats
  the refusal as **permanent** — like the briefless guard, an identical
  retry reproduces it exactly — and parks the molecule instead of
  re-dispatching it every tick; the `cs run` summary counter is accordingly
  `permanently_parked` (was `briefless_parked`, which the new member would
  have made a lie).

- **A patrol propels a stalled worker only when the *provider* typed the
  stall.** Two workers sat frozen on `API Error: Response stalled mid-stream.`
  with live molecules and live panes, and the operator had to attach each tmux
  and type `continue` by hand. The obvious repair — re-enabling
  `cosmon-fleet-propel` — is the wrong one: that patrol triggers on *apparent
  idleness*, an inference, and a worker that is thinking is indistinguishable
  from one that is stuck (one false positive cost $151 in an orphan livelock,
  `task-20260720-8b63`). This is a narrow channel with a **positive, typed
  warrant** instead: `SessionEventKind::AssistantMessage` gains `api_error`,
  read from the provider's own `isApiErrorMessage` boolean and never from a
  phrase recognised in output — so a `user` record quoting the identical
  sentence normalises to `UserMessage`, which has no such field, and the
  use/mention trap is closed structurally rather than by regex.
  `cosmon_session_probe::last_assistant_api_error` answers the question over a
  bounded tail read, reusing the journal reader `cs sessions` already owns.

- **A versioned surface canon for the cockpit.** Each declared cockpit view
  records the version that introduced it, the command behind it, its maturity
  and the molecule that produced it, in a data file a gate can read — see
  [`docs/cockpit-surface-canon.md`](docs/cockpit-surface-canon.md).

### Performance

- **The workspace dev profile builds at `opt-level = 1`.** The test suite's
  cost was running unoptimised code, not compiling it: 91 % of the gate's CPU
  is integration tests, each spawning real `cs` children also built at
  `opt-level = 0`. Measured on the real gate, two runs 12 s apart on one host:
  **1010.4 s → 299.9 s wall**, 892.7 s → 151.6 s user CPU, 7489 passed /
  0 failed on both sides. `debug-assertions` and `overflow-checks` keep their
  dev defaults, so this changes codegen, not semantics. The cold test-world
  build goes 877 → 2335 CPU-seconds — a developer amortises that, a cold CI
  runner would not, so **no workflow is touched** and CI adoption stays gated
  on a runner-side cold-build measurement. Full table:
  [`docs/measurements/profile-dev-opt-level-2026-08-01.md`](docs/measurements/profile-dev-opt-level-2026-08-01.md).

- **`cs` startup no longer re-parses the whole event log.** Every `cs`
  invocation emits one `operator.present` event, and the writer primed its
  sequence caches by walking and JSON-parsing `events.jsonl` from byte 0 —
  invisible for a long-lived writer, paid in full on every single call for
  this one. Measured in a galaxy with a 151 MB / ~507 k-line log, same binary:
  **2.90–3.68 s per `cs observe` from the checkout versus 0.03 s from a
  tempdir**, linear in log size. The scan cursor is now checkpointed to
  `events.jsonl.seqidx` under the same lock, write-temp-then-rename; a fresh
  writer resumes there and parses only the delta. The sidecar is a cache of a
  pure fold over a prefix and never a source of truth — it carries a digest of
  the prefix tail, and a missing, stale, truncated or rotated one falls back
  silently to the full walk. Old and new binaries interleave correctly against
  the same log. After: 0.01–0.03 s steady state, one full walk on first
  contact. `main()` also stopped hard-coding `None` for the presence event's
  state dir, so `--config` now redirects it as it always claimed to.

- **Cross-process tests stopped shelling out to `cargo`.** A test that runs
  `cargo build` inside itself serialises on the build lock and re-resolves the
  whole workspace; prebuilt test binaries are now resolved explicitly instead.

### Changed

- **The operator's carnet moved from `cs session` to `cs journal`**
  ([ADR-175](docs/adr/175-the-operator-carnet-is-cs-journal.md)). `cs session`
  (the append-only, BLAKE3-sealed carnet) and `cs sessions` (the co-pilotage
  cockpit added in this release) named two unrelated surfaces with one word,
  the plural being a strict prefix-extension of the singular — the only such
  pair in the ~95-verb namespace not separated by a hyphen, and one shell
  completion cannot disambiguate from a bare prefix. A five-persona panel
  found this unanimously to be a design defect; the carnet is the side that
  moved. The name is `journal` and not the deliberation's `carnet`: the
  francophone precedent the synthesis leaned on was checked and is false
  (`cs mur` does not exist; `ensemble`, `spore` and `quench` are English
  words), so `carnet` would have been the only non-English verb in the
  namespace. The on-disk store moved with it,
  `.cosmon/state/sessions/` → `.cosmon/state/journals/` — free exactly once,
  because no carnet existed on disk, and never free again.
  **`cs session` still works**, hidden, with one stderr deprecation line; it
  is deliberately never made visible, since a visible alias would keep the
  confusable token in `cs help` and in completion, which is the defect. Not
  touched: `cosmon-session-probe` (provider transcripts really are sessions),
  the HTTP `/session/*` namespace, and the `session-<ts>.md` file prefix.

- **`cs run`'s summary counter `briefless_parked` is now
  `permanently_parked`.** The capability-gate refusal above is permanent in
  exactly the same sense as the briefless guard — an identical retry
  reproduces it — so it parks under the same counter, and the old name would
  have become a lie. Machine consumers of `cs run --json` must read the new
  key.

- **`cs reconcile` is a deprecated alias of `cs project`** and prints so
  ([ADR-052](docs/adr/052-one-ledger-one-writer-one-witness.md) §D3). It will
  be removed after one release cycle.

### Documentation

- **The external-contributor architecture path now starts with ten concrete
  checks instead of a 3,700-line prerequisite.** The full invariant catalogue
  remains authoritative, but its new front page routes a typical PR only to
  the sections it needs. The PR template expands its compressed coherence
  jargon into one self-verifiable test per checkbox, with an explicit reason
  required for every non-applicable line.

- **The ten-minute quickstart now says to `ollama pull qwen3:8b`, not just
  `ollama serve`** — the remaining docs item of noogram/cosmon #4. A daemon
  with nothing pulled answers, so the setup looks healthy and the dispatch
  dies seconds in. The prerequisite block now names the pull, the
  structured-`tool_calls` requirement that makes `qwen3:8b` the default, and
  the concrete failure of a model that lacks it (`qwen2.5-coder:7b` pastes
  its tool call into the message text as raw JSON). The capability gate
  above is documented in `docs/guides/local-model-selection.md`, beside the
  model choice it is easily mistaken for.

- **The container walkthrough is followable again** (noogram/cosmon #32).
  Three defects an external reader hit on `v0.5.0` following
  `docs/guides/cosmon-mission-in-a-container.md` literally. Steps 4 and 5 were
  circular — step 4 opened the shell with `-w /srv/mission`, step 5 said
  `mkdir -p /srv/mission` from inside it, and uid 10001 cannot write into a
  root-owned `/srv` anyway; the image now creates the directory at build time
  owned by 10001, *created under the identity that consumes it*
  ([ADR-165](docs/adr/165-resources-are-created-under-the-identity-that-consumes-them.md)).
  Step 5 never set the initial branch: Debian's git 2.39 names it `master`
  while cosmon's base branch resolves to `main`, so the mission ran fine and
  `cs done` then refused — correctly, and at the very end. `git init -b main`
  is now in the step, with the reason written beside it.

- **`docs/adr/INDEX.md` is generated by something that actually runs, and a
  gate says so.** The file declared itself *"auto-generated from docs/adr/"*
  while nothing regenerated it: the renderer lived in `cosmon-surface`, but
  `cs reconcile`'s classification loop had no arm for the `project.decisions`
  referent, so the surface was dropped from the plan before it ever reached
  `project_surfaces`. The index had drifted seven ADRs behind (165, 166, 167,
  168, 170, 173, 174 among 27 missing rows) and **every one of its links was
  dead** — they were written as `docs/adr/<file>` from a file that lives *in*
  `docs/adr/`, so each resolved to `docs/adr/docs/adr/<file>`. Both are fixed,
  and `cs project` now regenerates the index like any other surface. A
  generator nobody runs is the same defect one layer up, so the freshness
  check is a test (`crates/cosmon-surface/tests/adr_index_freshness.rs`): it
  re-renders from `docs/adr/` and compares bytes, decidable from a bare clone
  with no fleet state, no network and no `cs` binary.

- **The test-suite speed studies, including the one that was refuted.** Where
  the suite's wall clock actually goes; the second-seat speed study and the
  two-seat comparison; and the `cosmon-cli` rig consolidation, built and then
  **refuted by measurement** rather than quietly dropped. Under
  [`docs/measurements/`](docs/measurements/).

- **A search result in the book no longer lands on a green chequerboard.**
  mdBook highlights a `?highlight=<phrase>` landing by splitting the phrase on
  spaces and marking each word *partially*, so `over` was marked inside
  `discover`, `takeover`, `HAND-OVER` and `takeover.pub` — **561 `<mark>`
  elements** on one reference page, and the content stopped being readable.
  Upstream offers one way out, clicking exactly on a `<mark>`, and leaves the
  parameter in the URL so it travels with every copied link. The highlight now
  holds for 1.2 s — long enough to see where you landed — then clears on the
  first click, on Escape, or after 240 px of deliberate scrolling, and
  `?highlight=` is stripped from the URL on landing while the anchor is kept.
  Added as `additional-js` beside the existing scripts, so the mdBook theme is
  not forked, and it touches only `mark[data-markjs]` — a `<mark>` an author
  wrote is left alone.

- **Ten new ADRs**, 165 through 175 — identity of resource creation, the
  refused root→uid demote path, the per-molecule journal as a projection, the
  co-pilot session substrate, algorithmic provenance, the galaxy's declared
  repository, the operator gesture as a signature, `cs done` authority as a
  sealed capability, the cockpit as a command surface, per-worker storage
  deferred with the bar that reopens it, and the operator carnet as
  `cs journal`.

### Fixed

*The first six entries are the external-tester series against the signed
`v0.5.0` binaries. Anyone who installs `v0.5.0` today still meets all of
them.*

- **`cargo test` did not compile on linux-musl** (noogram/cosmon #33). The
  musl-only safety test called two functions private to `store.rs`, and it is
  `cfg`-ed out on every other target — so the `E0603` was only ever visible on
  the one target the test exists to protect. `pub(super)` on the two
  functions; no logic change.

- **A `kill -9`'d worker no longer holds its seat forever** (noogram/cosmon
  #35). Four defects in the crash-recovery path, all measured on a real
  killed worker, left the molecule assigned to a process that no longer
  exists. Recovery now frees the seat.

- **`cosmon-daemon-supervisor` tests passed on BusyBox** (noogram/cosmon #36).
  A test spawned `/usr/bin/true`; BusyBox ships every applet under `/bin`, so
  on Alpine the path does not exist and the test failed at spawn — the first
  red an external contributor meets in that crate on a musl container.
  `DaemonSpec::binary` is documented as *"absolute (or PATH-resolvable)"* and
  is handed to `Command::new`, so the fix is to **name** the program rather
  than locate it (`true`, `sleep`, `sh`). The SIGTERM-ignoring child of
  `signal_cascade` was a Python one-liner behind a four-step interpreter
  search ending at a hardcoded `/usr/bin/python3`; Alpine has no interpreter,
  so that search fell through to `eprintln!("skipping")` — the escalation
  contract silently untested on the one platform the issue is about. Replaced
  with `sh -c "trap '' TERM …"`, verified ignoring SIGTERM on both macOS `sh`
  and BusyBox `sh`. Proof: `cargo test -p cosmon-daemon-supervisor` under
  `rust:1.97-alpine` — 78 passed, 0 failed; same tree before the change,
  rc 101.

- **Six `cosmon-runtime` resident tests died on `Deadline` instead of saying
  what was missing** (noogram/cosmon #37). The resident stub needs `python3`;
  absent, it now fails fast and names it.

- **A transport test pinned the demote target to a uid the tester does not
  have** (noogram/cosmon #38). The uid is now picked relative to the tester's
  own.

- **Three `cs` unit tests read the runner's terminal instead of establishing
  the condition they assert** (noogram/cosmon #43). Piped — every CI lane,
  every bench — the ambient value happened to match, so they were green
  everywhere; run in a live interactive terminal they inverted. One called
  `ensure_consent()`, which on a terminal printed the real consent question
  and blocked on a real read: at `--test-threads=1` it stole the terminal, and
  under default parallelism libtest swallowed the prompt and the run hung
  forever — the reported *"over 60 seconds"* frozen-terminal symptom, which
  had been wrongly attributed to Alpine. One entered raw mode and the
  alternate screen **on the operator's own terminal**. One asserted coloured
  output as contiguous text. The TTY condition is now a fixture.

- **OIDC login works against IdPs other than Forgejo** (PR #44, contributed by
  @ph-lean). Hardcoded Forgejo endpoint paths are replaced by standard
  OIDC/OAuth discovery, with the pinned issuer validated explicitly at both
  discovery hops (registry and provider metadata, RFC 8414 §3.3) and on both
  token paths (login and refresh).

- **`cs purge` fails closed when a stale worker's molecule holds unharvested
  work.** Purging it silently discarded a branch nobody had merged.

- **`cs tackle` collapses an in-process Direct-API loop that does zero work,
  and names an unresolvable `formula_id`** instead of degrading silently into
  a dispatch with every per-step pin inert.

- **A child worktree is sited at the galaxy, never inside its parent's
  worktree.** `cs tackle` built `<repo_root>/.worktrees/<molecule>` with
  `repo_root` taken from `git rev-parse --show-toplevel`, which inside a
  linked worktree answers with the worktree itself — so a worker dispatching a
  child from its own worktree produced
  `.worktrees/<parent>/.worktrees/<child>`. Five such nestings happened on
  2026-08-08: `cs done <parent>` removed the child's directory along with the
  parent's, git kept the dangling registration, and the child's own teardown
  then failed with *"cannot delete branch used by worktree"*. The resolver now
  redirects a linked worktree sitting under `<main>/.worktrees/` to the main
  working tree via `--git-common-dir`; a worktree kept anywhere else is the
  operator's own topology and is untouched. `cs done` also prunes dead
  worktree registrations before deleting a branch — including the arm where
  the directory is already gone, which used to read as *nothing to do* — so
  pre-existing nestings tear down cleanly.

- **`cs spore run` stopped over-refusing on a relative manifest directory**
  (the [ADR-161](docs/adr/161-spore-run-scoped-output-home.md) containment
  check), and the deterministic red is carried as a composed-resolver
  regression test rather than as a memory.

- **A teardown failure backs off and parks instead of retrying forever**, and
  the teardown-park note is signed as the runtime rather than as a human.

- **Four CI instruments that were reporting green while measuring nothing.**
  A workflow step name containing a colon made the whole YAML unparsable, so
  the job never ran; the external-PR assert-guard interpolated the PR **body**
  as shell source rather than as data (found via noogram/cosmon #44, where a
  body containing backticked `client_id` executed); the provenance gate judged
  GitHub's synthetic merge commit instead of the PR head, so it answered about
  a tree nobody wrote; and three instruments behind the chronic nightly red
  were repaired. Local `RUSTFLAGS` now match what CI sets, so the local gate
  sees what CI sees.

- **Recipient-side spore seal verification is now parallel, observable, and
  actionable.** `cs spore run` invokes TLC with `-workers auto` and the JVM's
  parallel collector, announces long checks, and relays TLC progress to stderr
  while preserving clean `--json` stdout. When TLC rejects a proof, the refusal
  now names the violated invariant instead of selecting the last raw
  counterexample-state line.

- **A committee seat's `contract-hash` is now verified against the contract
  body, instead of being taken on the convener's word.** The hash was compared
  against the roster's own copy of itself and never against the prose it claims
  to address, so a digest-shaped string that digests nothing passed every
  check. The omission was licensed by a written justification — that live
  rosters carry opaque labels, so verifying "would refuse every committee
  convened to date — an outage, not a control." Measured across the 29 live
  contracts under the normalisation the parser itself computes, that
  justification was false in both claims: none of the 29 is an opaque label
  (all are digest-shaped), and 20 already verify. The 9 that do not are
  fabrications the old check could not see — one identical `blake3:7bf51880…`
  appears under three *different* contract bodies, and one names `sha256:` at
  32 hex characters, half a sha256's width. Verification is algorithm-agnostic
  by declared prefix (`blake3`, `sha256`, `blake2b-256`), because 19 of the 20
  honest hashes are not blake3 and a blake3-only check would have been the real
  outage — and each of the three is load-bearing: the corpus's 20 honest
  digests are 18 sha256 (7 of them bare hex), 1 blake3 and 1 blake2b-256, so
  dropping any one algorithm refuses a contract whose author computed it
  correctly. Re-measured over the same 29 after the change: exactly the 9
  fabrications are refused and all 20 honest digests verify.
  Conveners compute the hash with `shasum -a 256 body.md` or
  `cosmon_core::committee::committee_contract_hash`; a stable label is no
  longer accepted.

## [0.5.0] — 2026-07-31

### Fixed

- **`cs tackle` can no longer forge a briefing-delivery receipt from an empty
  pane** (part of noogram/cosmon#26). A `capture-pane` that succeeded but
  returned a blank frame was classified as "the briefing left the composer", and
  two such readings in a row signed the delivery receipt. A blank frame now
  reads `Unobservable`, which signs nothing. In the same family, the receipt's
  needle scan is now wrap-invariant: a briefing whose final line is wider than
  the pane is no longer declared absent because the terminal wrapped it.
- **Every dispatch stopped paying a flat ~90 s briefing-confirmation tax**
  (noogram/cosmon#26). Claude Code 2.1.220 no longer exposes a reliable
  `Working` state, so the old exit condition never fired and every dispatch ran
  out the whole window. Delivery is now proven by the briefing leaving the
  composer. Measured: 105–107 s dispatches down to 24–25 s.
- **The briefing submit-retry now survives the process that started it**
  (noogram/cosmon#26). Past the short in-band window, a detached
  `cs briefing-backstop` in its own process group keeps pressing on a
  twenty-minute budget and removes the pending record only on a delivery
  receipt.
- **`cs` no longer discards its own warnings** (reported by @jdthaler on
  noogram/cosmon#26). The CLI installs a tracing subscriber on stderr — warnings
  and above by default, `RUST_LOG` honoured — so recovery instructions such as
  the still-pending briefing message actually reach an operator.
- **`briefing_backstop_survival` no longer hangs 60 s on every Linux run**
  (noogram/cosmon#31). Its liveness check shelled out to `kill -0 -<pgid>`,
  which procps `kill` parses as an option and answers 0 unconditionally — a
  tautology that panicked the test on Linux and took the CI `Test` job from
  326 s to five consecutive lost runners. The test now proves its claim
  behaviourally: a live bystander in the killed group must die of SIGKILL, and
  the detached backstop's marker must still appear.
- **`cosmon-remote` presents the OIDC `id_token` as bearer and requests
  `openid`** (noogram/cosmon#27, contributed against by @jdthaler's report).
  Bearer selection requires usable identity claims, the login report names the
  identity the token carries, and the rpp-adapter pins the audience on every
  enforced binding projection.
- **The Telegram notify hook no longer mangles angle brackets** on bash ≥ 5.2,
  where an unescaped `&` in a replacement names the matched text; `kind: info`
  events render as prose instead of a raw JSON envelope.
- **`event-listener` 5.4.1 → 5.4.2**, closing RUSTSEC-2026-0221 (unsound
  `Send`/`Sync` on `StackSlot`).

### Added

- **A dispatch-latency profile** on `RUST_LOG=cosmon::dispatch=info`: one
  monotonic clock from `cs tackle` entry through preflight, model resolution,
  spawn, readiness, paste and delivery receipt. Measured on real dispatches, it
  attributes the remaining seconds — the dominant term is the per-dispatch
  model probe, not the harness boot.
- **Spore verdicts are two immutable rounds** — initial then confirmation —
  replacing the N-round convergence loop; a PASS with no paired counter-verdict
  is inadmissible, and the diff decides the lane.
- **The per-molecule journal is a projection of the ledger** — one writer, no
  second source of truth.
- **`cs config` fails the build on a knob no reader consumes.**
- **The release crossing exists as a primitive** (`scripts/release/crossing.sh`
  + `sign-and-push.sh`), with an end-to-end test that runs the whole crossing
  under a real signature.

### Changed

- `just quick` / `just gates` split the verification contract: every gate but
  the test suite in ~90 s, the whole contract before merging.
- `verify_deploy` compares build trees, never SHAs.
- `[project] trunk_branch` governs the merge destination.

## [0.4.1] — 2026-07-29

### Fixed

- **`cs tackle` running as root no longer leaves root-owned residue behind its
  own refusal** (noogram/cosmon#20, reported against v0.4.0). The root-spawn
  refusal preceded the worker session and the cognitive probe, but not the
  filesystem provisioning: it lived inside the claude spawn path, so one
  `sudo cs tackle` exited 1, spawned nothing, and still created root-owned
  `.claude.json`, `settings.json`, `.worktrees/`, `.git/config`,
  `.git/packed-refs`, `fleet.json` and `fleet.runtime.json`. After that single
  mistake the *documented* non-root dispatch died with `mkdir: Permission
  denied` on `.worktrees/` and the molecule timed out `pending`. The decision is
  now taken at the entry of `cs tackle`, above every write — a strictly stronger
  guarantee, with the typed token `root-spawn-refused:*` and the remedy text
  unchanged. Operators already bitten: `chown <uid>:<uid> <galaxy>/.worktrees`
  and remove the two config files (recipe in the container guide).
- **The typed refusal is recorded append-only.** A refused dispatch no longer
  creates an `events.jsonl` it found missing, since that would make the refusal
  the very thing it refuses.

### Changed

- ADR-166's "a refused dispatch leaves no trace on the filesystem" is now
  carried by a test that measures it. The old assertion checked the worktree's
  *owner*, which a refused dispatch never creates; the residue was the
  `.worktrees` **parent**, which nothing looked at. The new end-to-end test
  snapshots every path under the galaxy root and the Claude config home — owner,
  group and mode — and asserts the sets are identical.
- The container guide states the scope of its `unshare`/seccomp claim (which
  engine, which profile, which discriminating arm), names what the shared uid
  costs — any worker can write any sibling worker's worktree — carries a
  recovery recipe, and warns that the missing-prerequisite gate fires *before*
  the root-spawn refusal, so a reproduction without the adapter on `PATH`
  measures the wrong gate.
- The clause describing what the append-only rule changed is corrected. A
  molecule has **no event journal**: the `events.jsonl` that sometimes sits in a
  molecule directory is a diagnostic side-file (152 of the 164 present carry
  nothing but `adapter_pane_signature_checked`). Before this release the refusal
  record created that file, so a refused root dispatch manufactured the very
  artefact that made the refusal look recorded. The fleet ledger is the one
  journal, for refusals and for successful runs alike.

## [0.4.0] — 2026-07-29

**A release about controls that measure the property next to the one that
matters.** Three independent review rounds on noogram/cosmon#20 kept finding the
same shape at every layer — a check that measures *speaking* rather than
*being*, *presence* rather than *content*, the *label* rather than the
*property*. The committee integrity witnesses had zero production callers, so a
roster could claim two providers and be contradicted by nothing; the release
gate `CLAUDE.md` had ordered for months did not exist as a file; the credential
canary proved a hardcoded pattern matched a hardcoded string and never that the
tracked tree had been scanned. All three are now enforced by a tool at a
boundary, each pinned by a falsifier proven red on revert *and* a counterweight
proving the gate can still pass — because a gate proven only to fail is
indistinguishable from an outage.

Minor rather than patch: a supported invocation was **removed**. `cs` running as
root refuses to spawn a worker at all, with or without a demote target. Under
SemVer 0.x a patch is for backwards-compatible fixes, and a user upgrading
0.3.0 → 0.3.1 does not expect their dispatch to start being refused.

### Removed

- **The root → uid demote path.** `cs` running as root with `COSMON_WORKER_UID`
  set no longer demotes a worker; it declines before it writes anything. There
  is no flag to restore the old behaviour, because what made it work was handing
  the worker the repository's shared object store — see the Security entry
  below, and [ADR-166](docs/adr/166-the-root-to-uid-demote-path-is-refused.md).
  The nominal pilot (`cs` running as the same non-root uid its workers run as)
  is unaffected and needs no hand-over at all.

### Security

- **A root dispatcher no longer demotes a worker to another uid — it
  refuses.** Making a demotion work means handing the worker the repository's
  *shared* git object store and *shared* `refs/heads`, because a linked
  worktree commits through both and git offers no way to delegate one branch
  or one object. Any grant large enough to let a worker commit is therefore
  large enough to let it rewrite a sibling molecule's branch and delete an
  object that molecule's history depends on — reproduced at uid 10001 in a
  Linux container and again at uid 501 on macOS. After three narrowings of the
  hand-over in two days, the fourth move is to close the path: `cs` running as
  root with `COSMON_WORKER_UID` set now declines before it writes anything —
  no consent pre-grant, no `chown`, no process — with a typed refusal
  (`root-spawn-refused:demote-shares-repository-storage`) naming the uid to run
  as and pointing at the container guide. The nominal pilot, `cs` running as
  the same non-root uid its workers run as, is unaffected and is what the
  refusal points at; it needs no hand-over at all. The bounded design that
  would make demotion safe — per-worker refs and objects over a read-only
  shared store, with `cs done` fetching rather than merging in place — is a
  different worktree lifecycle and is named, not half-built. See
  [ADR-166](docs/adr/166-the-root-to-uid-demote-path-is-refused.md), which
  supersedes ADR-165 §2.
- **`cs resurrect` rolls back its dispatch ledger when the promotion to
  `Running` fails.** Between `commit_dispatch` (which registers an Active
  worker and emits `WorkerSpawned`) and the spawn itself, two fallible steps
  returned early without undoing those writes — a worker the fleet believed
  live and no process anywhere. `cs tackle` rolled this back at both of its
  exits; this door was missed.

- **`cs-api` now enforces its own bind rule instead of documenting it, and
  no longer grants every browser origin.** The daemon has no
  authentication and one of its routes, `POST /molecules/{id}/tackle`,
  spawns a worker — so the listening address is the only access-control
  boundary the process has. It was a plain pass-through: the "run behind
  Tailscale" caveat lived in a Rust doc comment while `docs/guides/ios-pilot.md`,
  `apps/ios-pilot/README.md`, the in-app settings footer and the LaunchAgent
  installer all instructed an all-interfaces bind. A reader of the guide
  never met the caveat.

  `0.0.0.0` / `::` is now refused outright, with no flag to override it: it
  does not name a network, it names every interface the host has now or
  acquires later, so the exposure cannot be determined and we fail closed.
  Any other non-loopback address requires the explicit
  `--i-know-this-exposes-an-unauthenticated-api`, whose help text states
  what it opens; the admitted address is a value only the check can
  construct, so an unvalidated bind is not a reachable state. CORS defaults
  to emitting no headers at all — the Mac and iOS pilots are native clients
  that never send an `Origin` — and `--allow-web-origin <ORIGIN>` names
  origins explicitly (exact match, repeatable, `*` refused by name). Every
  document that taught the old gesture now teaches the safe one, beside the
  refusal messages the reader will actually see. Ratified as
  `docs/architectural-invariants.md` §8z; the authentication gap that
  remains is stated, with its decided shape, in `crates/cosmon-api/README.md`.

- **The credential canary now proves every rule, through the engine that
  actually scans.** It asserted a *second hardcoded copy* of the github-token
  regex against a loose file with plain `grep` — so breaking the real rule,
  deleting it, or breaking `git grep` still printed PASS. Every rule is now
  driven through the same `git grep -nIE` path as the scan, against a
  shape-only synthetic must-hit keyed by rule name, with coverage checked in
  both directions. It found a live defect on its first run: a pattern beginning
  with `-` is parsed by git as an *option*, so **both PEM rules had never run**
  — git errored, stderr went to `/dev/null`, and the rules reported clean on a
  tree they never searched. Fixed with `-e` at all three call sites.

- **A `.publish-allow` sidecar is a waiver again, not a whole-file exclusion in
  costume.** Its only conditions were "non-empty" and "tracked", and it was
  consulted before the rule was known — so one byte in `x.pem.publish-allow`
  waived *every* credential rule on `x.pem` forever. Four conditions now:
  comment-less formats only (everything else takes the inline marker), a reason
  matching the opt-out shape, the two key-shaped rules only, and a required
  `publish-allow-blob: <sha>` pinning the waived content, so a waiver written
  for a synthetic test key does not inherit whatever bytes land at that path
  next. The canary's `CRED_EXCLUDE` list is pinned to a reviewed literal, so a
  new blind spot costs two edits in one diff.

- **The worker-prompt attribution directive no longer discloses the shape of
  what it protects.** It ended by declaring that a particular operator
  affiliation was private and would never appear in an artifact — a public
  statement that a specific fact is withheld discloses that the fact exists, and
  it leaked twice over, since the string is published source *and* resident in
  every worker's context. Replaced by the positive rule that was doing the real
  work: use the configured public name and no other. The test now asserts the
  property (no withheld-category vocabulary, closure intact) rather than the
  removed sentence verbatim, so a rewording that reintroduces the leak fails in
  CI rather than in review.

### Added

- **`scripts/publish.sh --check` — the release gate `CLAUDE.md` had always
  ordered, and which had never existed.** `git log --all -- scripts/publish.sh`
  was empty: the file was not deleted, it was never written, so the line
  guarding the public projection named a property nobody measured.
  `docs/RELEASE-CHECKLIST.md` step 2 ordered the same absent command. On a tree
  where every existing gate reported PASS it found four violations of "machine
  paths must never be tracked" on main — including a tracked **symlink** to an
  absolute machine path, invisible to every content scan in the tree because
  `git grep` does not open symlink blobs. It is the structural subset decidable
  from a bare clone with git and `python3` and nothing else, which is what lets
  it fail the build where `release-checklist.sh` and `confidentiality-lint.sh`
  honestly report PEND. Per-line waivers only, via the inline marker
  `publish: allow — <reason>`.

- **`cs peek` has a door to its own glyph vocabulary.** The TUI renders a
  lifecycle pastille, a whisper bubble, a temperature, a three-signal step cell,
  a trust bar and an energy bar, and nowhere could an operator look up what any
  of them meant — the `?` overlay documented keybindings only, and `man cs` and
  the handbook said nothing. Page 2 of the `?` overlay is now a glyph legend,
  reached with Tab, scrollable with `j`/`k` and PgUp/PgDn; both pages scroll
  rather than truncate, because hiding half an answer is not a fix for
  illegibility. Every entry is **derived** — it calls the same renderer the
  table calls and iterates the same exhaustive `ALL` lists — and a test fails
  when a glyph exists in a renderer and not in the legend. A stale legend is
  worse than none, because it is believed.

- **`cs reconcile --check` enforces the committee integrity witnesses, which
  until now had zero production callers.** Witness (1) — provider diversity —
  and witness (2) — the seat's durable adversarial contract — were enforced only
  by a worker reading a recipe, so a roster that skipped the check was
  contradicted by nothing. The gate is now a tool at the CLI boundary, and every
  axis it measures is *derived* rather than declared: a seat's provider family
  is re-resolved from the `[adapters.<name>]` section it sits on (a declaration
  that does not survive resolution is refused by name, and a seat naming no
  adapter is refused as unresolvable rather than skipped); the `injected` flag
  is read off the seat's own directory rather than hand-set; the seat's posture
  file is **read**, not merely counted, and checked against the contract version
  and hash its roster entry declares. Committee-hood itself is resolved from the
  molecule's recorded `formula_id`, so a convener who writes no artefact at all
  is still inspected. Terminal molecules are printed in full as HISTORICAL and
  do not fail the gate — a permanently red gate over a committee that can no
  longer write a roster is an outage wearing a control's clothes.

- **`cs tackle` refuses an incoherent `(adapter, model)` pair before it spends
  anything.** Measured 2026-07-28: `cs tackle <seat> --adapter codex` with
  `ANTHROPIC_MODEL=claude-opus-5` in the dispatching shell resolved, dispatched,
  was rejected by codex at launch with an HTTP 400, and left a floor-bearing
  seat sitting mute at a prompt — indistinguishable from a provider outage.
  Earlier seats' `model-selection.json` recorded `"outcome":"available"` for
  that pair: the probe had measured that an id *resolves*, not that the pair is
  *legal*, and reported a positive for what it never checked. The verdict is now
  derived from the same resolution the provider-diversity floor already uses
  (base_url → adapter lineage vs. model-id prefix), so a new `gpt-*` or
  `claude-*` needs no edit and there is no allowlist to rot. Anything not
  resolvable to a named vendor — a local endpoint, an undeclared adapter, an
  unrecognised id — returns `NotChecked` and is **not** refused, because
  refusing on the unknown would break every self-hosted endpoint. The claude
  probe's trail now stamps a `probe_scope` naming what it did not check.

- **A verdict's `confirmed → CLEAN` mapping is read through a required
  `mechanism_polarity`.** Three formula files stated the mapping
  unconditionally, twenty-five lines under a definition whose own example is the
  opposite row — so a seat that *reproduced* a defect would have been filed
  CLEAN. `confirmed` means the stated mechanism holds; whether that is good news
  depends on what the mechanism claimed, which the reader cannot infer. The
  polarity is now load-bearing rather than declarative: `cs reconcile --check`
  refuses a missing polarity and an off-table triple, and the falsifier is
  site-granular — it requires the condition in the same paragraph a reader
  consumes, not merely somewhere in the flattened file.

- **A live-worker container bench (`arm A`) that drives a real mission past the
  credential gate,** with the verdict made honest: it refuses to build from a
  dirty tree, and re-samples HEAD and the porcelain status *after* `docker
  build` so that an edit or a commit landing mid-build is caught. The engine is
  resolved in one place (`scripts/lib/bench-engine.sh`) on a dedicated
  `cosmon-bench` colima profile; an unreachable engine is INCONCLUSIVE (exit 2)
  with the exact `colima start` line, never a silent fallback to another
  context. New: `scripts/container-engine-posture.sh`,
  `scripts/lib/source-provenance.sh` and its test.

### Changed

- **The worker briefing is a protocol, not a jailbreak.** The closing blocks of
  the dispatch prompt were written in the grammar of a prompt injection — a
  `NON-NEGOTIABLE` banner, "This is physics, not politeness", a `DO NOT — These
  are violations` list, and the claim that `cs complete` was the *only* valid
  way to end. Two observed costs, neither hypothetical: the operator read a live
  worker pane and asked whether prompts had been injected into a running
  molecule — they were reading our own briefing, and a control the system's
  owner mistakes for an attack on their own machine spends trust on every
  inspection. And a task refused the ordered exit, correctly: it finished its
  deliverable, found the real state did not support the transition, and declined
  to fabricate one — right on the substance, and left `running` with the work
  done, because the prompt put a good judgement in conflict with a blanket order
  and offered no third door. The anti-stall property is load-bearing and is
  kept, carried now by explanation and by a named third door (`cs note` +
  `cs collapse` with a reason kind) instead of by coercion.

- **`cs tackle` reads the built-in dispatch registry instead of re-typing it.**
  It composed its registry from a literal `vec![…]` of the same ten names
  `spawn_seam::built_in_adapter_names` already held. A second inventory is a
  first inventory that will one day disagree — and the committee roster gate
  measures a seat's adapter against the canonical list, so a name in the literal
  only would dispatch and be unrosterable. Behaviour is unchanged; there is now
  one list to add to.

- **A seat is rostered when its adapter *resolves*, not when it has a TOML
  section.** The gate refused any seat with no `[adapters.<name>]` section —
  the property next to the one that matters, since `codex`, `claude`, `aider`
  and `opencode` all dispatch with no section at all. In a galaxy whose only
  non-generator family is reached through codex, the diversity gate refused the
  sole provider that would have supplied the diversity, and no jury could be
  seated. Worse, the remedy the old message prescribed was a fiction: codex has
  no `base_url` and no `api_key_env`, so any section written to satisfy the gate
  is unverifiable against the real dispatch path. Adapters are now measured on
  two separate questions with two different sentences — *dispatchable* (in the
  canonical registry or the TOML inventory; a name in neither is a ghost) and
  *resolvable* (the section declares an endpoint, or the name carries a vendor
  lineage cosmon knows). A registry-only adapter's family comes from what cosmon
  knows about the binary it spawns, never from the seat's label.

### Fixed

- **A demoted worker can now commit, because cosmon hands over the git
  plumbing its worktree writes through — and the resource set is derived
  in one place instead of remembered at two.** A linked worktree keeps
  almost nothing inside itself: its HEAD, index and reflog live in
  `<repo>/.git/worktrees/<name>`, and the objects and refs a commit
  creates live in the repository's common dir. cosmon chowned the
  worktree and stopped there, so a worker demoted to a non-root uid could
  edit every file and record none of them — measured by an external
  tester, two dispatches, both artefacts written, neither committed, both
  molecules left short of a terminal state. Git additionally refused the
  repository as *dubious ownership*, because it resolves the gitdir to a
  directory owned by somebody else.

  Both git roots are now read out of git's own on-disk pointers (the
  worktree's `.git` file names the gitdir; the gitdir's `commondir` names
  the common dir) rather than assembled from a path template, then
  transferred and judged like every other resource. Ownership is the fix,
  so `safe.directory` is deliberately **not** configured for the worker:
  the *dubious ownership* message was a true report of a real defect, and
  granting the exemption there would have silenced the diagnosis and left
  the `EACCES` underneath it. It is configured for the **dispatcher**
  instead, scoped to the paths just transferred, because handing the
  plumbing to the worker is what makes root the foreign uid.

  The third leaf of the same class, so the class is what was closed. The
  repair list and the judge list were already required to be one list;
  what kept failing was the *list*. Every path is now derived from
  primitives a caller genuinely knows, by a single constructor both demote
  call sites must use — the struct is `#[non_exhaustive]`, so no other
  crate can build one by hand and under-declare — and the transfer is
  recursive over roots rather than exhaustive over leaves, which is what
  makes the enumeration's incompleteness survivable. Walking it also
  surfaced a resource nobody had named: the adapter binary itself, which a
  demoted worker cannot exec when the installer put it under a `0700`
  home. It is now judged (and, alone among them, never repaired — the
  binary belongs to whoever installed it) so the operator is told what to
  `chmod` instead of watching a silent pane. What remains unknowable is
  stated where the next reader meets it, in the port's module docs.

- **`cs tackle` now records a dispatch before it spawns one, so a worker
  cosmon started can no longer be invisible to cosmon.** A tmux worker is
  committed to the operating system the instant it is spawned and outlives
  the process that started it — but the molecule's `Running` flip, its
  worker binding and its `WorkerSpawned` event were written only *after*
  the whole readiness pipeline: the model preflight probe, the 30s liveness
  wait, the briefing paste, the submit-confirmation window. On a healthy
  dispatch that is ~98 seconds during which a live, paid worker exists and
  nothing on disk says so.

  Anything that ended the dispatcher inside that window — a `^C` on a
  dispatch that looked hung, a closed terminal, a host suspend — left a
  worker with no ledger entry at all: `cs observe` read `pending`,
  `cs patrol` could not see it (its orphan scan looks for the opposite
  shape), and the worker's own `cs evolve` was refused, so a molecule could
  finish real committed work with an empty step list. Six of this fleet's
  240 completed molecules carried that signature.

  A filesystem ledger and a `fork`/`exec` cannot commit atomically, so the
  record moves to the near side of the spawn and is rolled back if the spawn
  fails: a molecule marked `Running` with no worker is the shape the orphan
  scan already heals, while a worker with no molecule is visible to nothing.
  The ordering is enforced by the compiler — the commit returns a token that
  the spawn requires and checks against its own `(molecule, worker)` pair,
  so spawn-then-record no longer compiles. `cs resurrect` had the identical
  shape and is fixed with it. Both `cs patrol` and `cs tackle` now name a
  live session whose molecule does not admit being dispatched, telling the
  operator where the worker's commits are. Ratified as
  `docs/architectural-invariants.md` §8ab.

- **`cs tackle` no longer asks a question, and cosmon's first-run consent
  prompt no longer hangs a captured dispatch.** In a container, a dispatch
  with a valid credential ran its full 240s timeout and spawned nothing: `cs
  tackle` had printed the French `opt-in-share` prompt into a stdout the
  orchestrator was capturing, on a stdin that was still the terminal
  inherited from `docker exec -it`. No keystroke could arrive and no output
  could warn. The guard tested `stdin().is_terminal()` — "is a terminal
  attached?" — instead of "can a human see this and answer it?".

  Two repairs, because the predicate and the placement were both wrong. A
  first-run question is now asked only when **stdin and stdout are both
  terminals**; a captured stdout auto-declines down the identical path a
  missing TTY already took, and says so on stderr with the explicit remedy.
  And the question left the dispatch path entirely — it now fires from `cs
  init` (suppressed under `--json`) and from `cs opt-in-share` invoked alone.
  Nothing on the dispatch path may block on a human.

  The regression test allocates a real pty and asserts the process
  *terminates*, not what it wrote: the broken build records the same
  decline, just after somebody types into a terminal nobody is watching.
  [ADR-163](docs/adr/163-a-question-may-only-be-asked-where-an-answer-can-arrive.md),
  architectural invariant §8w. Fifth door of noogram/cosmon#20.

- **The `claude` adapter no longer stalls on Claude Code 2.1.220's first-run
  wizard.** The installer moved from 2.1.218 to 2.1.220 under us; the new build
  opens a syntax-theme wizard on any config directory that has never completed
  onboarding, and cosmon refused the dispatch — correctly and loudly, but the
  work still did not happen. `cosmon-transport`'s consent pre-grant now writes
  `hasCompletedOnboarding` alongside folder trust, so the wizard is never
  rendered. Reported by `@jdthaler` on noogram/cosmon#20.

  The pre-grant is **re-asserted before every spawn**, and that is the load-
  bearing part rather than an implementation detail: Claude Code rewrites
  `.claude.json` wholesale from its own in-memory state when a session ends and
  drops keys the running build does not recognise, so a grant written once can
  be erased by the very worker it allowed to launch. There is no durable place
  to put it — `settings.json` survives but is not honoured for this key, and
  `claude config set -g` is gone. Measured rather than inferred:
  `docs/benches/claude-2.1.220-consent-durability.md`.

  The acceptance criterion is two *consecutive* dispatches on a pristine config
  directory with no human in between — a single green dispatch cannot tell a
  re-asserted grant from a run-once one. Pinned by
  `cargo test -p cosmon-transport --test claude_consent_live -- --ignored`
  against the installed binary, and by arm F of the container bench.

  The dispatch boundary (§8v, ADR-162) is unchanged: no marker was added, the
  classifier still refuses any screen it cannot certify, and cosmon does not
  answer onboarding — it declines to summon it.

- **Every tmux worker pane gets a UTF-8 locale floor, so its TUI is legible.**
  cosmon drives its worker as a TUI under tmux and never ensured the locale that
  makes that TUI readable. In a container with no locale configured — `LANG`
  unset, `LC_CTYPE=POSIX`, the ordinary default of a slim Debian base — tmux
  draws every non-ASCII glyph as `_` and corrupts text with it. Nothing on the
  screen points at the locale, so an external tester reports it as a cosmon
  rendering bug. Measured in `debian:bookworm-slim` + tmux 3.3a: `capture-pane`
  returns the bytes **intact**, so the application writes correct UTF-8 and tmux
  stores it correctly — the substitution happens when tmux draws to a *client*
  whose locale does not declare UTF-8, and a server started under `C.UTF-8`
  still renders `_` to a POSIX client. Both halves are addressed for what they
  are: the pane cosmon spawns is prefixed with `LC_ALL=<utf8 locale>` at the one
  choke point covering all four tmux-backed adapters (and only when neither
  `LC_ALL`, `LC_CTYPE` nor `LANG` already declares UTF-8, so a UTF-8 host keeps
  a byte-identical command), and the attach line `cs tackle` and `cs resurrect`
  print carries it too, because that attach is one cosmon does not spawn.

- **The realized-model observer honours `CLAUDE_CONFIG_DIR`, and says so when
  the seam is broken.** It resolved the Claude session-log root as
  `$HOME/.claude/projects` unconditionally — while cosmon itself exports
  `CLAUDE_CONFIG_DIR` onto every worker it spawns, for multi-account routing and
  for every container deployment its own guide instructs. Measured 2026-07-27 in
  Colima: `$HOME/.claude` absent, the worker's log under
  `/home/cosmon-worker/.claude-fz/projects/…`, and a detached watcher ticking
  every second for 7m34s emitting nothing. `cs peek` rendered
  `realized: … (pending)` for the whole life of every worker, so the
  pin-versus-realized comparison that exists to close the `/model`-hack leak
  could never fire. It worked on the operator's Mac only because an interactive
  install had created `~/.claude` by accident. Fixed at the resolver rather than
  patched at the watcher, and `cs tackle` now carries the config dir forward,
  because a detached watcher cannot re-derive a routed account directory from
  its own environment.

- **A test that skips is no longer a test that passes.** `claude_consent_live`
  printed `SKIP: not runnable` and returned when tmux or `claude` was absent,
  reporting `0 passed; 0 failed; 1 ignored` and a green line — for the only
  automated check of the startup-consent pre-grant. Reaching that code means
  somebody passed `--ignored` and asked for the measurement, so it now fails
  loudly with what is missing. In the same pass: the confidentiality banlist
  states the rule it actually enforces rather than a wider one it does not, and
  a recorded measurement that a later reader had inherited as a falsifier now
  says in its own text that it contains zero assertions.

- **The doc gate is unbroken, and an empty journal now says it is empty.** A
  public doc comment linked to a private const — it compiled, linted and tested
  green and failed only `RUSTDOCFLAGS='-D warnings' cargo doc`, which is why
  that gate is not redundant with the others. Journals now carry a header
  stating how many events they hold and what an event would look like:
  previously an empty journal was pruned by the zero-byte rule and its
  emptiness — the whole measurement — vanished.

- **A jury that records its own compromise may not certify, and a diversity
  floor with no slack is a single point of failure at any floor height.** The
  floor was measured on the roster as planned rather than on the jury that
  actually sat, and an endpoint nobody observed was counted as an endpoint that
  matched. Both are re-checked against what was delivered.

### Documentation

- **Do not put a cosmon galaxy on a `-v` bind mount from macOS.** Those mounts
  are virtiofs, where `chown` is a silent no-op: cosmon chowns the worktree, the
  filesystem ignores it, and the ownership preflight refuses the dispatch with
  no sign that anything failed. Put the project on container-local storage.
  Contributed by `@jdthaler`, who lost an afternoon to it —
  `docs/guides/claude-worker-in-a-container.md`. (Corrected 2026-07-27: this
  entry said "Under Docker Desktop". Measured on both engines, Docker Desktop
  is the one where the mount *honours* `chown` and the whole failure mode is
  invisible; the silent no-op reproduces on colima/virtiofs.)

- **The container benches moved to a dedicated colima profile, and the fidelity
  claim they carried was measured instead of asserted.** The three benches
  pinned `--context desktop-linux` under a header stating that this was the
  external tester's engine and that "a colima context runs an Ubuntu kernel with
  a DIFFERENT user-namespace posture and is NOT faithful". On 2026-07-27 the
  tester corrected his own earlier description, unprompted: his bed is Colima
  (Lima-based), Ubuntu 24.04.4 LTS, aarch64. The benches had been pinned away
  from his real engine by a comment written to keep them faithful to it.

  Both engines were then probed rather than re-guessed. Under the default
  seccomp profile, `unshare` as a non-root uid is **blocked** on colima and
  **succeeds** on Docker Desktop; a bind-mounted `chown` is **silently ignored**
  on colima and **honoured** on Docker Desktop. So the old default reproduced
  neither of the tester's two standing findings — it was not merely mislabelled,
  it was the engine that cannot see them. The block is attributed to the default
  seccomp profile by flipping `--security-opt seccomp=unconfined` and nothing
  else, not by reading a sysctl: on colima both userns sysctls are permissive
  and `unshare` is refused anyway.

  The engine is now resolved in one place (`scripts/lib/bench-engine.sh`) on the
  profile `cosmon-bench`, which belongs to the benches and to nothing else. An
  unreachable engine is **INCONCLUSIVE (exit 2)** with the exact `colima start`
  line — never a silent fallback to another context. New:
  `scripts/container-engine-posture.sh` and
  `docs/benches/engine-fidelity-2026-07-27.md`. Captures taken on the old engine
  are kept as produced and carry a dated note naming the engine they were
  actually taken on.

- **ADR-153 records that "pure and unit-tested" was never enforcement.** Its
  Consequences claimed the dual witness was closed because the logic was pure
  and unit-tested. It was — and it enforced nothing, because the kernel had no
  production callers, so every predicate passed while a witness-failing roster
  was contradicted by no tool. The amendment names the gap, points at the
  boundary that now refuses, and keeps the original rejection of a `cs
  committee` verb intact: no surface was added. A second amendment records the
  identical shape found one layer down, on what seats *emit* rather than on who
  sits, so the next occurrence is recognised rather than rediscovered.

- **The convener owes each seat a distinct entry point, named in the brief.**
  Distinct provider families stop two judges making the same mistake about what
  they read; they do not stop them reading the same place, and the artefact
  hands every seat the same itinerary. Deliberately a briefing rule and not a
  scoring one — folding entry-point distinctness into the diversity floor would
  add a second self-attested axis, which is the defect class the round existed
  to close.

- **Release-bound guidance no longer teaches a mechanism that does not exist and
  is also the named anti-pattern.** `docs/architecture-baseline.md` told
  vendoring galaxies to extend "the path allowlist via `.publish-allowlist.txt`"
  — a file with zero hits in `git ls-files` and zero readers in `scripts/`,
  describing a pathspec exclusion that `publish.sh` forbids by name two hundred
  lines away. This was the worst of the three to leave standing, because
  vendoring guidance is copied into other repositories as a recommendation. A
  guard now asserts on *this* repository, so the prohibition cannot quietly
  become a recommendation again.

- **The two demote integration suites carry a banner saying they exercise a
  dormant path,** now that the root → uid demote path is refused, and the CLI
  pre-flight tests point at the refusal the funnel actually reaches.

- **`cs peek`'s how-to points at the new glyph legend,** and the
  `converge-clean-room` formula is available at galaxy level rather than only
  inside the galaxy that first wrote it.

## [0.3.0] — 2026-07-24

**Root-container safety, hardened by an adversarial double-model review.** The
`claude` adapter now runs unattended in a root Linux container end-to-end — and
it does so by *never running the cognitive agent as root* rather than by
bypassing the guard. The whole #20/#21 surface (reported by @jdthaler) went
through three rounds of adversarial clean-room review (Claude + codex,
context-zero, refutation mandate); every defect the reviewers found — including
two they reproduced as live exploits — is closed and pinned by a test that
replays the exact attack. A three-pass end-to-end gate in the faithful Claude
Code 2.1.218 container confirmed the briefing-submit path before release.

Naming convention: issues are cited by their project number and reporters by
GitHub handle (**@jdthaler** for #20/#21). The reporter behind #22–#26 asked to
remain unnamed; those are cited by issue number only.

### Security

- **Non-root worker demotion (#20, contract-20A).** On a root dispatcher, cosmon
  demotes the cognitive worker to a non-root uid before `exec`, or refuses
  *before any live worker exists* — it never spawns a live agent with root's
  blast radius. The demotion is composed at the binary token (immune to hostile
  `CLAUDE_CONFIG_DIR` / `ANTHROPIC_MODEL` / state-path values that could
  otherwise divert a string-splice), runs its model preflight *as the demoted
  identity* (never as root), and refuses cleanly with a typed error if the
  target uid cannot use its config / worktree / state (instead of a silent
  mid-run `EACCES`).
- **Out-of-worktree write grant (#20, facet B).** The molecule state a worker
  must write on `cs evolve` / `cs complete` lives outside its worktree; under
  `acceptEdits` that write used to prompt and hang an unattended worker. The
  adapter now declares that directory writable (`--add-dir`) and grants
  `Bash`/`Edit`/`Write`, on the `cs tackle`, `cs thaw`, and patrol-respawn paths
  alike.
- **Spore output containment (ADR-161 + hardening).** Germinated spore nodes
  write *only* under a canonicalized, symlink-safe run home; parent-component
  symlinks, regular files planted at a node home, `..` / absolute / `a/b` node
  ids, and case-collisions are all refused. Containment is real
  (canonicalization), not lexical.
- **Spore validation fail-closes** when an emergent loop parameter (e.g.
  `max_rounds`) exceeds its own sealed `[bounds]` ceiling — an emergent value
  can no longer overrun its foaming ceiling.
- **Seal-cache honesty.** An unreadable-but-declared spore config no longer
  collides with a module-only verification-cache entry and reports `verified`;
  it fails closed.
- **Turn-scoped local publishing.** The local-adapter output publisher commits
  *only* what the current turn produced — never pre-existing untracked files,
  branch diffs, or an operator's own uncommitted hunks in a file the worker also
  touched (surfaced-not-committed on that collision).

### Added

- **`cosmon-dev` spore** — the repository's first development spore: red-first
  container reproduction (a failing test as the validation gate), clean-room LLM
  judging, and a provider-diverse cross-model committee. TLA+-sealed
  (`spore.tla` / `spore.cfg`, TLC-verified).
- **Run-scoped output home for germinated nodes (ADR-161).** Germination now
  computes a gitignored, germination-id-namespaced home under the state store —
  `.cosmon/state/spore-runs/<germination-id>/<node>/` — and hands it to every
  node, exactly as molecule state already lives under `.cosmon/state/`. Gate
  records get a defined home instead of polluting the reusable spore definition
  or the repo root.
- **Opt-in `cs run --adapter <name>`.** The resident scheduler can be explicitly
  directed to dispatch pin-less molecules (static and dynamically-nucleated
  children) to a named adapter — without weakening the deliberate
  anti-silent-spend floor (with no flag, pin-less stays `local`).
- **Real TLC seal-gate verification.** `cs spore run` now *verifies* a spore seal
  when a TLC toolchain is available (no `--allow-unchecked-seal` needed), and
  stays fail-closed when it is not.
- **Selectable local model.** The local (Ollama) adapter's model is now
  discoverable and selectable rather than hard-pinned to `qwen3:8b` (#23).
- **Always-on polymer trace sidecar** (+ script and test).
- **codex adapter self-close** — the out-of-worktree cosmon state dir is
  declared writable so a codex worker can persist its audit and complete.

### Fixed

- **Adapter resolution under the resident (#21).** The resident used to silently
  floor every pin-less molecule to the local adapter, making a documented
  `[adapters.default]` workaround a no-op. It now delegates to the same canonical
  resolution chain as `cs tackle` and honours `COSMON_DEFAULT_ADAPTER`; the two
  paths' agreement is documented.
- **First-run on a freshly `git init`'d repo (#22).** A newcomer following the
  getting-started path — `cs init` → `git init` → `cs demo` — hit
  `cs: git branch feat/<mol> failed: fatal: not a valid object name: 'main'`: a
  fresh `git init` leaves an *unborn HEAD*, so cutting the feature branch
  aborted, and the only workaround was an undocumented manual
  `git commit --allow-empty`. `cs tackle` / `cs demo` now detect the unborn-HEAD
  case and seed a single `cosmon: initial commit` before branching, so the
  documented path succeeds with no hidden step. A repository that already has
  history is left byte-for-byte untouched — cosmon never fabricates a commit over
  existing work. `cs init`'s "Next steps" now states the step accurately.
- **Local-adapter output honesty (#24).** The local adapter's `synthesis.md` used
  to report a fabricated `Code written to .../.cosmon/state/.../main.rs` path
  while the file was actually in the worktree; it now reports the real location.
- **Local-adapter first-run friction (#25).** On the documented demo, the local
  worker left its output uncommitted so `cs done` refused without `--force`, and
  the result was buried in `.worktrees/`; the worker now commits its own output
  and the location is surfaced, so the demo completes end-to-end with no
  `--force`.
- **Briefing submit reliability (#26).** On Claude Code v2.1.218 the briefing's
  submit keystroke did not reliably fire, leaving a worker idle with the briefing
  queued (periodic nudges had been masking it). The submit is now a raw carriage
  return with a bounded in-band retry; the guarantee is one window wide. A
  *durable* cross-process backstop beyond that window is tracked as **#26 (open)**
  for a future release; the honest limit is documented in the code.
- **`cs nucleate --adapter` test gate** — allowlisted for the thin-cli parity
  check; the harness's git-identity handling is now environment-independent.

## [0.2.2] — 2026-07-21

**External-tester hardening.** Every issue Jesse Thaler (MIT) raised against
0.2.1 is fixed and converged clean: the flagship `cs verify` tamper check that
tripped on cosmon's own honest output, two adapter faults that left workers
alive but doing nothing, a hard-coded path leaking into worker prompts, and the
missing Linux build prerequisites. A containerised regression bench and a
null-context judge validated the fixes independently, and a math-attack v2
spore ran fourteen nodes to terminal through the local adapter with the LLM
firewall honored — end-to-end proof the sovereign local path carries real work.

### Fixed: a local dispatch no longer collapses a molecule when the backend cannot serve the model

- Dispatching to `--adapter local` against a reachable-but-empty Ollama spawned
  a worker that died within ~30 s. The patrol then auto-collapsed the molecule.
  Collapse is *terminal*, so the brief was lost and had to be re-nucleated by
  hand under a new id — an infrastructure failure destroying work that had
  nothing wrong with it. Observed twice on 2026-07-19.
- `cs tackle` now preflights the `local` / `ollama` adapter before committing a
  molecule to it: one `GET /v1/models` against the same base URL the worker
  will dial, asserting the resolved model is actually served. A backend that is
  down, or that does not serve the model, refuses the dispatch instead of
  spawning a doomed worker. The refusal is recoverable where the collapse was
  not — the molecule stays `pending` and re-tacklable, because the check runs
  before the worktree is created and before the status flips to running.
- The two failures are reported distinctly, because they need different repairs:
  a dead backend says `ollama serve`, an unpulled model says `ollama pull <id>`.
  Both state that the molecule survived.
- Bypass with `COSMON_SKIP_ADAPTER_PREFLIGHT=1`. It skips the check; it never
  weakens it.
- **Not** guarded: "no model was selected". The model chain's floor is `None`
  by design, meaning *"let the adapter use its own default"*, and it is tested
  as such. Refusing on `None` would reject every healthy bare `--adapter local`
  dispatch while still missing the real fault — an explicitly pinned but
  unpulled model dies identically. The serveable-model check catches both.

### Fixed: every shipped binary now reports the version you downloaded

- A fresh install of `0.2.1` gave you `cs 0.2.1` and `cosmon-remote 0.3.0` —
  from an asset named `cosmon-remote-0.2.1-…`. The service tarball was worse
  still: `cosmon-rpp-adapter 2.5.0` and `cs-oidc-mock 0.1.0`. Downloading one
  version and being answered with three others reads as a broken install.
- The four crates that ship a user-facing binary now inherit the release
  version. Library crates keep their independent semver, unchanged.
- **One-time version discontinuity.** `cosmon-remote` moves `0.3.0 → 0.2.1`,
  `cosmon-rpp-adapter` moves `2.5.0 → 0.2.1`, and `cosmon-oidc-testkit` moves
  `0.1.0 → 0.2.1`. The two downward moves are recorded here deliberately. They
  are legal because none of these crates has ever been published to crates.io
  (all are `publish = false`), so no registry ordering and no `cargo add`
  consumer is affected; the numbers were internal counters that no user could
  observe, while the numbers users *could* observe were wrong. From this
  release on there is one version, and it is the one on the tarball.
- `cosmon-rpp-adapter`'s `/healthz` and `/v1/auth/me` report that same version,
  so a self-hoster now reads one number from the download, from `--version`,
  and from the running service instead of three.
- The alignment is enforced, not remembered: `scripts/release-version-conformance.sh`
  runs every shipped binary at release time and fails the release on any
  mismatch, and a workspace test fails on the branch if a shipped-binary crate
  pins its own version or if the release workflow's binary list drifts from
  the canon. Both prior packaging defects (gnu-vs-musl, the missing connector)
  shipped precisely because nothing checked.

### Fixed: a worker waiting on the operator is no longer nudged toward acting

- A worker that finishes its work and holds atomic questions for a human looks
  dead on every clock cosmon owns — no progress events, a silent terminal — so
  all three nudge channels read the deliberate pause as a stall and told it to
  "continue execution immediately", over and over. That is not merely noise: a
  sentence repeated indefinitely at a gated worker is slow pressure toward
  taking the very action the gate exists to withhold.
- `cs patrol --propel`, `cs patrol --nudge`, and the `--heal` re-engagement
  remedy now pass through **one** admission judge instead of three copies of
  "does this look idle?" — so a repair lands everywhere at once, which the
  previous fix (thinking-worker spam, 0.2.1) did not. The operator gate
  outranks every clock in it, and is recognised from either the
  `temp:awaiting-op` tag or the durable `blocked_on.json`. A molecule that is
  not `Running` is likewise never nudged; a `Starved` one especially, where a
  re-prompt can compound the throttle. `--propel` now reports gated workers in
  their own line: the one decline the operator must act on, because the
  molecule is waiting on *them*.

### Added: merge history now reads like the mission that produced it

- A `cs done` completion merge now carries scheduler-derived lineage trailers —
  `Mol-Id`, `Mission-Id`, and `Depends-On` — so the shape of a mission is
  recoverable from the git log alone, not just from the ledger. Base-sync merges
  carry an explicit `Base-Sync` trailer, which replaces the old merge-direction
  heuristic that guessed a merge's purpose from which way it pointed and got it
  wrong on any non-trivial topology.
- A new read-only `cs mission graph <root>` renders the mission DAG by joining
  the ledger's dependency edges to the merge commits that realized them, so you
  can see the whole tree — what depended on what, and where each branch landed —
  without reconstructing it by hand.
- The ordinary single-molecule path is byte-identical to before save for the new
  trailer lines; nothing about a solo `cs done` changes shape. (Phase 1 of
  delib-20260720-cff4.)

### Fixed: `cs verify` read the wrong event schema and failed on every real molecule (Jesse #1)

- The event-chain walker read the legacy kind-tagged envelope, but real
  molecules write EventV2 records (`type` / `emitter_kind`). So `cs verify`
  failed with `missing field kind` on every molecule that had ever run — the
  flagship tamper-evidence claim tripping on cosmon's own honest output, which
  is the worst possible place for it to break.
- The walker now reads the EventV2 `seq` chain, and it requires that sequence to
  be *contiguous*. That second half matters: a dropped middle record (say `0, 2`
  with `1` excised) is now caught as tampering rather than silently accepted,
  closing the hole a schema-only fix would have left open.

### Fixed: `cs verify` seals tripped on honest rewrites (Jesse #1)

- `briefing.md` is rewritten by cosmon at each step of a molecule, and the
  bootstrap seal walked the operator's *ambient* `CLAUDE.md` / `AGENTS.md`. So
  both seals FAILed on any multi-step molecule — again, an honest rewrite read
  as tampering.
- Seals now snapshot the per-step content and verify against that snapshot. A
  legacy seal with no snapshot degrades to an honest `SKIP`-inconclusive instead
  of a false alarm, while a genuine content swap *inside* a snapshot is still
  caught — the check gets quieter about honest change without going blind to
  dishonest change.

### Fixed: the local/Ollama adapter booked no-op-with-chatter missions as completed (Jesse #4)

- The first fix guarded only the *empty* case: a model that produced literally
  nothing failed loudly. A clean-room re-audit reproduced the deeper hole on
  the installed `cs 0.2.2` — the completion criterion was "non-empty synthesis
  OR a worktree deliverable", and **any chat model emits some text**. A
  task-work brief of "reply with the single word hello, create no files" reached
  `completed` with energy untouched, an empty branch, and a synthesis body of
  just "hello." A second run dumped a fabricated `<tool_result>` transcript as
  raw text into the synthesis — a plausible-looking success with zero work
  behind it. A synthesis body is a *thin proxy*, not proof of work.
- Completion now requires a real **work product**, not chatter. On the local /
  ollama floor a turn that leaves an empty branch (no file created or edited) is
  refused: the molecule lands not-completed — recoverable and re-tacklable —
  instead of a silent green checkmark. A genuine *text* deliverable is not
  broken: it satisfies the floor by writing its answer to a file (the formula's
  RESULT CONTRACT, e.g. `result.md`), which the local loop lands in the worktree
  and the guard then counts. A mission that refuses to produce any file is
  chatter, not a task-work deliverable.
- The acceptance-artifact contract is now a first-class primitive. Formulas
  declare machine-checkable `acceptance_artifacts` per step, and the runtime
  refuses completion when a declared artifact is **absent, empty, outside the
  molecule directory, or older than the step start** — enforced not only on the
  per-step `cs evolve` gate but also on the in-process / detached-local
  completion path, which previously never checked it. Enforcement fires only
  where declared, so text-only formulas are unaffected.
- Also corrected a misleading log line: the `local` adapter runs as a *detached*
  worker, not the in-process ADR-100 Direct-API model its completion message
  claimed.
- The worker's **execution protocol is now adapter-aware** — partly addressing
  the issue's second clause ("worker briefing assumes a full coding agent"). A
  `local` / `ollama` / `llama-cpp` / `llama` adapter is a small model running on
  the operator's own hardware with no shell, no git and no `cs` command; it used
  to receive the identical full-coding-agent contract as a Claude coding agent
  ("run all gates", "commit your changes", `cs evolve`, `cs complete`). Its
  protocol wrapper is now matched to what it can do — produce the declared
  deliverable, with cosmon driving the lifecycle transitions on its behalf; the
  Claude / external-CLI coding-agent briefing is unchanged. **This is not the
  whole fix, and we say so honestly:** a clean-room re-audit showed the *formula
  step text* (e.g. `task-work`'s "run all gates: build, test, ...") is itself
  coding-agent-shaped and still renders into the local prompt, contradicting the
  new protocol. Fully closing clause 2 needs adapter-capability gating of
  formulas (a cargo-gates mission should not dispatch to a chat-only model at
  all) - that, and the issue's docs-suggestion prong, are tracked follow-ups,
  not shipped here. The acceptance-artifact guard above still keeps a local
  *failure* honest regardless.

### Fixed: the Claude adapter failed against Claude Code v2.x (Jesse #6)

- Two failures stacked on top of each other. Claude Code v2.x's root permission
  guard refused `bypassPermissions`, and — even past that — the briefing was
  pasted into the TUI but never submitted, so workers sat healthy and idle at
  zero tokens, looking alive while doing nothing.
- The adapter now survives the root guard (`IS_SANDBOX`) and confirms the
  briefing was actually submitted: it re-nudges Enter until the worker is
  observed Working, inside a bounded 90-second window, so a swallowed keystroke
  no longer strands a worker.

### Fixed: a hard-coded `/srv/cosmon` leaked into worker prompts (Jesse #5)

- Worker-prompt and persona paths carried a hard-coded `/srv/cosmon`, which
  surfaced verbatim in prompts on any machine that wasn't laid out that way.
  They now resolve to the project/galaxy root, so the path a worker is told
  about is the path it actually runs in.

### Docs: the Linux build prerequisites are now stated (Jesse #2)

- A from-source build on Linux/glibc needs `pkg-config` and `libdbus-1-dev` —
  the keyring pulls in secret-service, which pulls in libdbus — and nothing said
  so, so the build failed with a cryptic linker error. Getting Started now names
  the two packages up front.

### Fixed: a crashed worker no longer wedges a whole DAG (Jesse #3)

- When a detached worker process died mid-mission, a restarted `cs run` trusted
  the `running` state unconditionally and waited on the orphaned molecule until
  `--timeout` (exit 124), never re-dispatching it. (An initial investigation
  wrongly reported this as "already handled": orphan-detection code existed but
  was gated off by default, so the default `cs run` never reclaimed the orphan.)
- The worker now records a PID + start-time witness, and `cs run` consults
  liveness before treating `running` as in-flight: a molecule whose recorded
  worker is provably dead is reset to `pending` and re-dispatched into its
  existing worktree/branch/event-chain — on by default. The witness is
  conservative (PID reuse cannot reclaim a healthy worker), and completed work
  is still never re-run. Regression test reproduces the kill+restart recovery.
- **Completed for the local/Ollama adapter (the reporter's exact conditions).**
  A clean-room re-audit found the first pass only *partially* closed #3 for a
  detached local worker, with three residual defects — all now fixed:
  - The PID witness never survived in `state.json` for a local worker: it was
    written before the worker's process record was bound and then overwritten
    with `pid: none`, so the liveness check's PID axis was inert. The PID +
    start-time is now stamped on the record `cs tackle` actually persists.
  - `cs run` false-flagged and reset its own *live* (or `SIGSTOP`'d) local
    workers every recheck: a local worker has no tmux pane, yet the scan
    OR-combined the always-dead tmux axis. The liveness axis is now chosen by
    worker kind — a PID witness is authoritative and short-circuits; the tmux
    axis is never applied to a paneless local worker.
  - A re-dispatch re-resolved the model from the ambient environment instead
    of the molecule's original pin, so with `ANTHROPIC_MODEL` set the local
    adapter resolved to a non-served model and every re-dispatch was refused —
    the molecule stalled `pending` to the timeout (exit 124). The re-dispatch
    now carries the molecule's original adapter + model and strips ambient
    model env, so the floor stays the floor. New regression tests reproduce
    the live-worker false reset and the stuck-`pending` re-dispatch.

### Fixed: the headless Claude spawn crashed and could hang (Jesse #6, residual)

- The main `cs tackle --adapter claude` path was already interactive-TUI, but
  the headless spawn in `cosmon-transport` (patrol/thaw respawn paths) still
  built the removed `--prompt` flag (dies on Claude Code v2.x) and passed a
  multi-KB briefing inline through `bash -c` where the escaping left Claude
  waiting on stdin. It now uses `-p` with the briefing on the child's **stdin**,
  and exports `IS_SANDBOX=1` for root + `bypassPermissions`.

### Security: the Claude briefing is no longer exposed in shared /tmp

- The stdin-delivery fix above first wrote the briefing — which routinely
  carries private operator context — to a predictable `/tmp` path that was
  never removed (a TOCTOU / arbitrary-overwrite and confidentiality-leak
  surface, caught by an adversarial review of our own fix). The file is now
  created atomically with an unpredictable name and mode `0600`, and unlinked
  before Claude starts (reaped on spawn failure), so it never persists in
  shared temp storage.

### Security: a spore bundle's advertised hash now covers its crew constitution (task-20260721-f939)

- `cs spore export` computes a content-addressed BLAKE3 bundle id, but the id
  covered `spore.toml` + formulas + seal and **not** the `fleet.toml` crew
  constitution shipped in the same bundle — so the crew could be altered
  without moving the advertised hash (an integrity gap: two bundles differing
  only in `fleet.toml` shared one id). The coverage set now includes
  `fleet.toml` and its `file:` includes, and `cs spore export` explicitly
  lists every covered file (human, `--json`, and ASTRA `spore:bundleFiles`) so
  an integrity audit can see what the id binds. Regression test closes the
  falsifier. This moves previously-advertised bundle ids by design.

## [0.2.1] — 2026-07-19

### Fixed: the Homebrew formula declared the wrong licence

- The rendered tap formula claimed `MIT` while the `cs` binary ships
  AGPL-3.0-only. The renderer now reads the licence from the workspace
  `Cargo.toml` and the formula tests lock the two together, so a future
  re-licence moves both in one edit.

### Added: the served `install.sh` derives from source, with a drift detector

- `install.sh` is now published as a cosign-signed release asset built from
  `infra/install/install.sh`, and a `served-drift` CI job fetches the live
  public installer and fails loudly when it diverges from source. The served
  copy had drifted silently twice (a gnu-to-musl fix, then a v0.2.0 installer
  that discarded the `cosmon-remote` connector without a word); the detector's
  own red path replays that real incident in CI so it can never quietly stop
  detecting. The operator publish step is documented in
  `infra/install/RUNBOOK.md`.

### Fixed: `cs patrol --propel` no longer spams workers that are thinking

- The idle classifier consulted only cosmon events, so a worker in a long
  reasoning stretch was nudged every ~70 s with identical PROPULSION messages
  — polluting the very context it meant to revive. The classifier now checks
  real pane activity before concluding idle, and re-nudges back off
  exponentially with a cap that escalates to a patrol anomaly instead of
  repeating forever.

### Fixed: a trust grant no longer self-revokes on ordinary repo edits (task-20260719-a850)

- **`cs trust` now holds.** The trust gate's delegated-target scan read the
  *entire text* of `.cosmon/config.toml` and every formula looking for paths —
  including prose. A formula step whose `description` merely mentioned
  `README.md` enlisted the repository's real `README.md` into the hashed shell
  surface. On an active repo that pulled in dozens of ordinary tracked files
  (`README.md`, `Cargo.toml`, `crates/**/*.rs`, `docs/**`), so any normal edit
  to any of them revoked every grant. In the field this read as `cs trust`
  reporting success and the very next `cs done` refusing with
  `repository trust is stale` — reproducibly, with nothing edited in between,
  driving operators to `COSMON_ASSUME_TRUSTED=1`.
- The scan now parses each surface file as TOML and follows only values that
  can reach `sh -c`. Prose keys and TOML comments are excluded; neither can
  inject shell, so no coverage is lost. `config.toml` and the formulas are
  still hashed byte-for-byte, so editing a comment still revokes the grant —
  only the *transitive* expansion narrows (26 → 4 targets on this repository).
- The exclusion is a **denylist**: an unrecognized key counts as shell-bearing,
  so a future executor field carrying a command is covered the day it lands
  rather than silently reopening the RCE-by-clone hole. A surface file that
  does not parse as TOML falls back to the previous full-text scan.

### Added: integration test for the real `cs realized-watch` re-exec path

- The detached realized-model watcher armed by `cs tackle` was covered only by
  a simulated spawn; the known reserve from the round-4 adversarial audit. A
  new integration test exercises the actual binary re-exec: watcher starts,
  ticks, emits `ModelObserved` from a synthetic session log, dedups atomically,
  and respects its lifetime bound.

### Fixed: the three CI reds from the 0.2.0 cut

- A rustdoc intra-doc link broke the Documentation job; the help goldens still
  carried the pre-bump version string; and the README-quickstart e2e lost a
  teardown race (`rm -rf` vs a still-alive tmux worker — kill, wait for death,
  then remove, with a bounded retry).

### Fixed: the confidentiality lint's structural check never ran

- `confidentiality-lint.sh` invoked a `scripts/publish.sh` that never shipped
  in this tree, so the gate failed as a tooling error the first time an
  external docs build ran it. It now delegates to the release checklist's
  command-backed GATE items, and the matches it surfaced once it actually ran
  (an operator name in test fixtures, a non-public galaxy name in a formula
  example, an internal French pattern note) were genericized or removed.

### Docs: a front door, one install story, and the cross-examine claim made liable

- The mdBook gains a **Getting Started** ramp (Install cosmon, Ten minutes to
  cosmon) at the head of the sidebar; the release notes, README, book, and
  landing now tell one install story (native script, Homebrew tap, cargo — the
  same signed bytes); and the introduction's *"cross-examine each other's
  findings"* — its most differentiating claim — now links to a real
  adversarial-review section grounded in the deep-think panels and pre-mortem
  rounds. The introduction itself went through a five-profile reading
  pre-mortem plus an independent cross-model proofread; the surviving text
  restores the qualifiers the repository's own README and SECURITY.md already
  carried.

## [0.2.0] — 2026-07-19

**Highlights.** This release hardens the trust perimeter and makes execution
attribution honest, across 62 detailed entries below.

- **Security — trust & egress.** The sovereignty gate is now deny-by-default,
  repo-supplied shell and delegated script targets are hash-pinned behind the
  trust gate (closing an RCE-by-clone class), and exposed multi-tenant egress
  fails closed on non-Linux hosts.
- **Attribution & honesty.** `cs peek` reports the model that actually ran
  (via the new `ModelObserved` event) alongside the one that was pinned;
  merges carry native `Co-Authored-By` trailers with real-adapter folding;
  model selection, adapter, and worker energy are surfaced end to end.
- **Fleet robustness & patrol.** Briefless molecules are parked instead of
  busy-looped, `cs patrol` gains `--heal` and `--dialogue-scan`, `cs done`
  gains a merge-perimeter scope-guard and a blocking `pre_done` gate, and the
  `archived ⇒ terminal` invariant is detected and healed.
- **Release engineering & public projection.** Public releases are produced
  from isolated, scrubbed projections behind a deny-by-default membrane and a
  publish-identity gate; `install.sh` ships a non-destructive pilot-pack and
  the contribution path is open.
- **Remote, OIDC & RPP.** `cosmon-remote` gains real OAuth2-PKCE login with
  silent refresh, the `run`/`do`/`converse` avatar surface, and a unified
  tenant CLI.
- **Adapters & reference.** The `codex` adapter dispatches with energy
  accounting, OpenAI calls are rate-limit paced, and the mdBook now carries a
  generated, CI-enforced command Reference.

### Added: realized-model attribution — intention vs realization (delib-20260718-c70e)

- `cs peek` now distinguishes the model you **asked for** (the pin, resolved
  through the cli → formula → env → config → global → default ladder) from the
  model that **actually ran**. The realized value folds from a dedicated
  `ModelObserved` event and never reads the pin — silence is expressed by not
  emitting the event, so "never fabricate a record of execution" holds by
  construction.
- The realized slot is a faithful **tri-state**: `?` worker died before any
  observation, `-` ran and never reported its model, `X→Y` the observed
  trajectory (a real quota fallback renders as the trajectory it was, not a
  single model that never happened). Agreement with the pin renders **no**
  glyph — drift is the signal, agreement is silence (`claude/opus~>sonnet`).
- Capture rides the runtime seams: a detached watcher armed at `cs tackle`
  emits on the **first** model-bearing assistant turn and re-emits only on
  change; `cs wait` probes per poll; `cs done`/`cs complete` capture
  post-mortem with atomic dedup. `cs peek` is a strict reader — it never
  emits. Hardened over three adversarial pre-mortem rounds before GO
  (per-attempt/worker scoping, typed per-adapter parsers, mandatory worker
  scope, explicit capability declaration).

### Added: automatic `Co-Authored-By` trailers with real-adapter fold (delib-20260717-194b)

- When `[attribution]` is configured, `cs done` stamps the `--no-ff` merge
  commit with a `Co-Authored-By: <name> (<adapter>)` trailer, where the
  adapter is **folded from the molecule's event journal** — the trailer names
  the adapter that actually worked, not the one that was requested. Worker
  commits are never rewritten; the merge commit is the sole trailer carrier.
- Fixed: the append-only `events.jsonl` conflict-resolution merge path
  finalized with `git commit --no-edit`, silently dropping the trailer under
  concurrent fleet activity. The trailer now survives that path too.

### Added: codex worker energy accounting in `cs ensemble` / `cs peek`

- New codex session-log token parser and price table in `cosmon-core`, and an
  adapter-aware energy probe: codex workers now report tokens and cost next to
  their claude siblings instead of rendering as dashes.

### Added: `cs --version` carries build identity

- Dev and release builds print `cs <version> (<short-sha>[+dirty], built <date>)`,
  so "which binary is actually installed?" is answerable from the binary
  itself — the deploy-gap class of confusion (HEAD moved, binary didn't) is
  now diagnosable in one command.

### Fixed: fleet robustness — boot-stall nudge, codex self-update, whisper gate

- `cs patrol` now nudges boot-stalled molecules whose briefing was pasted but
  never submitted (observed 13× in the field) instead of letting them sit
  inert forever.
- Codex workers no longer die mid-task to the CLI's startup self-update
  ("Please restart Codex" killed the pane); the self-update is suppressed on
  every codex worker spawn.
- `cs whisper` accepts env-prefixed pane commands in its signature gate —
  codex workers spawn under a git-identity env prefix and were wrongly
  refused.
- Removed an env-var data race in the runtime backlog-guard tests.

### Release plumbing

- The client tarball ships the `cosmon-remote` connector.
- The brew formula gains a Linux ARM stanza and a real render pipeline
  (checksums computed from actual assets, not placeholders).

### Fixed: native attribution closes alternate merge and Codex startup gaps

- `cs done --strategy ff-only` now refuses configured native attribution
  instead of successfully fast-forwarding without a trailer carrier. The
  operator-identity backstop validates both names and emails, and a missing
  adapter witness emits an explicit warning rather than implying full
  provenance.
- Interactive Codex workers pre-trust their exact canonical worktree path with
  a locked, atomic, formatting-preserving config edit, preventing fresh
  repositories from stalling at the first-run trust screen.
- Shipped Noogram maker/byline slots consistently use `noogram.org`; historical
  and defensive-DNS references to `noogram.dev` remain distinguishable.

### Security: public releases are isolated, scrubbed projections

- Release checks now fail closed on tracked runtime state, credential-shaped
  filenames, operator paths, private infrastructure names, internal IDs, and
  unreviewed binary assets. The gate also renders and scans the mdBook output
  and search assets, and carries a canary for every audited leak class.
- The isolated release clone rewrites author, committer, message, and retained
  blob text to the public Noogram attribution. Development history is never
  rewritten in place.
- Runtime artifacts and private screenshots are removed from the index and
  purged from publishable history. `CLAUDE.md` now resolves to the public
  `AGENTS.md` contributor surface.
### Security: trust gate now hashes delegated script targets, fail-closed and mixed-language (inc-2 fix-2, task-20260715-6200)

- **The repo-supplied-shell trust gate (`cs trust`) now covers *delegated
  script targets*, not just the pointer.** The B5 gate hashed only
  `.cosmon/config.toml` + `.cosmon/formulas/*.toml`. A shell surface that
  *delegates* — `post_merge = "bash scripts/deploy.sh"`, a gate
  `build_command = "python ci/build.py"`, a formula `command = "./gate.sh"` —
  left the actual code that runs *outside* the hash. An attacker could ship a
  benign pointer, get `cs trust` granted, then rewrite the pointed-at script
  (via `git pull`) with the grant still reading `Trusted` — a full RCE-by-clone
  bypass. The surface hash now folds in every path token in the surface that
  resolves to a regular file **inside the repo root** (its repo-relative path
  *and* bytes), so editing a delegated script revokes the grant.
- **Mixed-language coverage.** Delegated-target extraction is language-agnostic:
  a `.sh`, `.py`, `.js`, `.rb`, `Makefile`, or any other referenced file is
  hashed the same way, closing the mixed-language `build_command` gap. Bare
  build-tool invocations that read an implicit default (`make` → `Makefile`,
  `just` → `justfile`) also pin that default.
- **Unconditional, fail-closed hashing.** Every surface file is folded
  unconditionally; a file that exists but cannot be read now contributes a
  distinct `READ-ERROR` sentinel instead of the old `unwrap_or_default()`
  silently-empty bytes, so a readability-toggle cannot make a hostile target
  hash like a benign empty one. Delegated-target resolution is *jailed* to the
  repository root — a token canonicalizing outside the repo (absolute `/tmp/…`,
  an escaping symlink) is never hashed (a different, local-attacker threat).
  Scope stays one hop deep by design (a script that `source`s a third file is a
  documented residual).

### Fixed: the durable merge-result event is now singular and post-gate (PR-B, task-20260714-aa2e)

- **`cs done` writes exactly one `MergeCompleted` per successful merge, and it
  is written *after* the post-merge compile gate — not before.** The old flow
  emitted a `MergeResult::Ok` the instant the branch landed, *before* the gate
  ran. That pre-gate `Ok` lied twice: a merge the gate then rolled back left a
  permanent `Ok` in `events.jsonl` alongside the later `Error`, and a merge the
  gate could only mark **Unverified** was still recorded as a clean `Ok`. The
  event is now keyed on the gate's `GateOutcome`:
  - `Verified` / `NothingToVerify` → `ok` (or `ok:escalated(n)` after `n`
    escalation retries);
  - `Unverified` → the durable witness `ok:unverified` (or
    `ok:escalated(n):unverified`) — never a bare `Ok`.
  The gate-error path still emits its own terminal `error:<detail>` and returns
  before the success event, so that path is likewise a single event. Wire
  strings stay legacy-parseable (`MergeResult::from` maps anything unknown to
  `Other`), so old logs and downstream readers are unaffected.
- **Round-2 hardening (task-20260715-e0a6):** the durable `ok:unverified`
  witness now has an **end-to-end falsifier test** — an `Unverified` gate lands
  the merge (branch torn down, worker content on main) yet persists an
  `ok:unverified` `merge_completed` line, and reverting the fold to a bare `ok`
  reddens it. And the post-gate witness append is no longer swallowed by a bare
  `let _ = emit_one(...)`: an `events.jsonl` write failure now surfaces a
  **loud `CRITICAL` advisory** on stderr and in the warning stream (the merge
  already landed, so teardown still proceeds — but a lost honesty witness is
  never inferred from a silently missing line).

### Security: repo-supplied shell is trust-gated — RCE-by-clone (B5, task-20260714-9602)

- **Cosmon now refuses to run a repository's own shell strings until you
  vouch for the repository once.** A formula's `command` / `verification`
  steps and the `post_merge` / `pre_done` hooks in `.cosmon/config.toml`
  execute via `sh -c` on strings the *repo* supplies. A cloned hostile repo
  could therefore run arbitrary code the moment you `cs tackle` / `cs done` it.
  The fix follows the `direnv allow` model: a one-bit, per-repository trust
  grant recorded **outside** the repo (`~/.cosmon/trust/`), so a clone cannot
  ship its own grant. Detecting a malicious formula is undecidable (Rice), so
  the gate refuses untrusted shell rather than trying to classify it.
- **`cs trust`** — grant (default), `--status`, or `--revoke` trust for the
  current repository. Editing the shell surface (`.cosmon/config.toml` or a
  formula) marks the grant `stale` and requires a re-`cs trust`, exactly as
  editing `.envrc` revokes a `direnv allow`.
- **Gated sinks:** `cs evolve` verification + auto-gate, `cs tackle` gate
  command, `cs done` `pre_done` (hard-refuse) and `post_merge` (advisory
  skip-with-warning, since it runs after the merge lands), and `cs verify`
  shell-gate replay.
- **CI / automation:** `COSMON_ASSUME_TRUSTED=1` bypasses the gate for a repo
  vetted out-of-band; `COSMON_TRUST_DIR` relocates the trust store.
- **Deployment note:** after this lands, your own cosmon checkout needs one
  `cs trust` before the next worker's gates or `post_merge` hook will run.
  Documented in SECURITY.md's threat model and in-scope list.

### Security: exposed multi-tenant egress is fail-closed on non-Linux hosts (task-20260713-8acc)

- **A `deny-external` (strict-local) worker on an exposed multi-tenant host
  that cannot kernel-enforce egress is now refused, not degraded to advisory.**
  On macOS (and any non-Linux host) the egress jail is `Advisory` — the policy
  is recorded but the subprocess runs unjailed and *can* reach the network.
  That is a benign convenience on a single-operator dev host, but a security
  hole on the hosted RPP endpoint: a tenant's unjailed worker could reach a
  remote oracle. `EgressJail::preflight` gains an `exposed_multi_tenant` axis;
  `cs tackle` reads it from the new `COSMON_EGRESS_EXPOSED` var **or** the RPP
  `COSMON_API_REQUEST` marker and refuses the dispatch fail-closed, regardless
  of `COSMON_EGRESS_REQUIRE_NETNS`.
- **Known limitation documented as an invariant.** architectural-invariants.md
  §8u records that egress is kernel-real only on Linux; hosting an exposed
  multi-tenant cosmon endpoint on macOS with strict-local tenants is blocked
  until native enforcement lands.
- **Native macOS enforcement designed.** [ADR-155](docs/adr/155-macos-egress-enforcement-seatbelt.md)
  designs `EnforcementMode::Seatbelt` (a `sandbox-exec` network-deny profile,
  ship-first) with a Network Extension content filter as the robust follow-on.

### Added: `cs done` scope-guard — merge-perimeter gate (P3 of task-20260712-3819)

- **A molecule can now declare its allowed change-perimeter** with
  `cs nucleate --var scope_allow="docs/book/src/**,README.md"` (comma- or
  newline-separated globset patterns). At `cs done`, the files the merge would
  introduce (`git diff --name-only <base>...<branch>`) are partitioned against
  that perimeter and any **out-of-scope** file is surfaced. Closes the P3
  pathology where a docs-only brief silently rewrote 40 crate-source files,
  which would have broken the golden man-page test and changed `cs --help`.
- **Advisory by default, strict opt-in.** An out-of-scope merge prints a
  structured warning and proceeds (invariants §8b — *propose mechanisms of
  verification, do not impose them*; an out-of-scope change is a quality signal,
  not a confidentiality breach). Set `[scope_guard] strict = true` in
  `.cosmon/config.toml` to escalate to a hard `cs done` abort. A molecule that
  declares no `scope_allow` perimeter is unaffected — the guard is inert with no
  perimeter, so this is a zero-cost default for every predating project.
- New pure core primitive `cosmon_core::scope_guard` (I/O-free; injected glob
  matcher seam) and `ScopeGuardConfig` on `ProjectConfig`. Sibling gate to
  `[git_remote_blocklist]` / `[confidential_blocklist]` / `[publish_identity]`.

### Removed: `cs mcp` legacy stdio server — retired; `cosmon-mcp` reclassified as remote-MCP transport (decision C14, task-20260712-74a1)

- **`cs mcp` is gone.** The embedded stdio MCP server (`cs mcp`), the
  standalone `cosmon-mcp` binary, and the `cosmon_mcp::serve_stdio()` library
  entry point are removed. Local worker/pilot operation is the `cs` CLI's job
  (CLI-first invariant) — this surface had no real consumer and was 3 months
  past its 2026-04-11 deprecation window.
- **`cosmon-mcp` is NOT deleted.** An audit (C14) found the deprecation premise
  had inverted: since 2026-04-11 the crate became the transport substrate for
  `cosmon-rpp-adapter`'s remote-tenant Streamable-HTTP MCP endpoint
  (`streamable_http_service()`). It is reclassified from "deprecated, awaiting
  deletion" to "active transport-only library, one consumer." The
  `cosmon-cli → cosmon-mcp` path dependency (used only by `cs mcp`) is dropped;
  the crate is now pulled in transitively by `cosmon-rpp-adapter`.
### Added: `cs peek` TUI — per-molecule ADAPTER column with honest, persisted dispatch attribution (task-20260712-6609)

- **New `ADAPTER` column in the `cs peek` fleet table.** Every molecule row
  now shows the adapter that *actually* dispatched it, folded from the durable
  `events.jsonl` record (`AdapterSelected` / `ModelSelected`), not the current
  config. Compact shape `adapter/model [source]` — e.g.
  `claude/claude-opus-4-8 [cli]` — where `source` is the honest origin of the
  choice (`cli`, `formula`, `env`, `config`, `global`, `default`). The
  attribution also appears as an `adapter` field in the expanded-row detail.
- **Honesty rule — reasoning/thinking effort is never inferred.** The column
  surfaces a reasoning effort *only* when a past event honestly recorded it.
  Cosmon persists no effort on any spawn-time event today, so the marker is
  silent — it is **never** back-filled from the live `.cosmon/config.toml` or a
  current `ModelSpec`, which would attribute today's setting to yesterday's run.
- **New shared, zero-I/O projection `cosmon_core::adapter_attribution`** —
  `AdapterAttribution::fold` (events → attribution) plus `compact_cell` /
  `detail_line` renderers are the single source of truth both `cs peek` and any
  future HTTP surface render through, so the two cannot drift. The canonical
  120-column `cs peek --snapshot` byte raster and its anti-drift tests are
  untouched.

### Added: P3 per-provider judgment-quality calibration probe — seed-corpus + P1–P4 grid + `calibration-probe` formula (delib-20260711-f62a C5/D-3, task-20260711-83bd)

- **New labelled seed-corpus `evidence/calibration-corpus/`** — the first
  *versioned ground-truth DATA artifact* in cosmon (formulas and code had a
  home; a labelled dataset did not — feynman, D-3). Each entry is a known-root
  debugging bug: `{bug_input, known_root, known_minimal_fix,
  known_tautological_trap, clean_verdict, pathology_traps[P1–P4]}`, contracted
  by `schema.json`. Row 1 is `pack-4` (the `pack(4)` case); a second entry
  `singular-cov` seeds a distinct domain.
- **New pure-core executable spec `cosmon_core::calibration`** — the P1–P4
  `JudgmentPathology` grid (anchoring / overconfidence / confirmation /
  sycophancy, each cited to an L0-audited arXiv source), the `Corpus` /
  `CorpusEntry` Rust mirror with `validate()`, per-adapter scoring, and a
  baseline `regressions()` diff. The turing point is enforced at the **type
  level**: `LivenessBit` and `JudgmentScore` are inconvertible newtypes, so an
  oracle-canary liveness bit can never be used as a judgment score. Snapshots
  carry a mandatory Rice-flavored disclaimer (lower bound per model-version, not
  a certificate).
- **New `calibration-probe` formula** — replays one corpus entry under every
  wired adapter at a byte-identical system-prompt, classifies each verdict
  against the grid, and diffs against a stable baseline
  (`.cosmon/state/calibration/last-snapshot.json`). Reuses the `oracle-canary`
  loop and the `cross-provider-committee` Path-A adapter pin; **measures
  judgment quality, never liveness**; a regression is a finding, never a merge
  veto (§8b). This probe is the only empirical police on the S-3
  stake-self-classification residual the add-only committee schema cannot close.

### Added: `[provider_bias]` add-only committee baseline + `cs reconcile --check` diversity lint (ADR-147 tier a, task-20260711-e542)

- **New `[provider_bias]` config section** — the exogenous, add-only baseline
  for cross-provider reading committees (ADR-147 / C3). It declares
  `additional_readers`, `additional_falsifiers`, and a floor
  `min_distinct_provider_endpoints`, plus named `[provider_bias.profiles.*]`.
  The **effective** requirement-set is the monotone union
  `baseline ∪ ⋃ profiles`: reader/falsifier ids are set-unioned, the floor is
  joined by `max`. There is **no** subtract/override field, so a *downgrade is
  inexpressible in the type* — the same "cap-négatif-absent" trick that makes
  `[model_budget]` unable to configure extra credit burn. Absent (the default)
  is byte-identical to a galaxy that predates the knob. This is the schema that
  makes buterin's S-1 hold: a diversity constraint is collusion-resistant only
  when it lives where the audited worker cannot lower it.
- **New `cs reconcile --check` lint — `check_no_profile_requirement_downgrade`.**
  Sibling of the Ghost-A `check_no_strong_config_default` lint, same
  `Vec<String>` shape and same fail-closed-under-`--check` contract (`exit 1`).
  It resolves each committee seat to its `(provider, base_url, model-family)`
  endpoint tuple and reddens when two seats collapse onto the same tuple (an
  echo, not an independent reader) or when the distinct-endpoint count falls
  below the floor. Distinctness is measured on the **resolved endpoint, never
  the adapter name** (ADR-147): an `[adapters.openai]` seat whose `base_url`
  fronts Claude is unmasked, not blessed by its label.
- **Correction to the cosmon-mechanisms survey (feynman).** The survey's claim
  that add-only *"maps exactly onto model_budget"* is **false**:
  `config_default_is_strong` is a fail-**open** value predicate over one field;
  the add-only guarantee is a subset/monotonicity relation between two
  *requirement-sets* — an object that did not exist in cosmon until this change
  introduced [`ProviderRequirementSet`].
- **§8b ceiling, explicit.** The lint is a CI dry-run, bypassable by
  `--no-verify`; the `model-family` label is *derived from config, not
  attested*. It makes a mono-family committee **loud and attributable, not
  impossible** — the attested tier (b) `SameFamilyRefusal` is the ADR-grade
  follow-on. Any endpoint-diversity floor values are low-confidence hypotheses
  measured A/B on our own workload, never from a leaderboard.

### Fixed: the resident runtime parks a briefless molecule instead of busy-looping its dispatch (task-20260711-4310)

- **`cs run` no longer re-attempts a briefless molecule every tick.** The
  sibling guard (task-20260711-919a) made `cs tackle` *refuse* a briefless
  molecule with a distinct exit code, but the resident runtime treated every
  non-zero `cs tackle` exit as **transient** — retracting its optimistic
  dispatch mark and re-emitting the dispatch next tick. A briefless molecule
  can never satisfy the guard, so this was an infinite busy-loop: `cs tackle`
  spawned each poll interval, the trace flooded, and — because every tick then
  "produced decisions" — the phantom-running stall gate perpetually reset,
  starving the reap sweep. The runtime now classifies the briefless exit code
  as a **permanent** refusal and *parks* the molecule (attempts it exactly
  once, records the refusal on the decision trace, then leaves it alone). The
  well-formed rest of the DAG drains normally.
- **The briefless-dispatch exit code is now a shared cross-crate contract**
  (`cosmon_core::dispatch_refusal::BRIEFLESS_DISPATCH`), aliased by the CLI
  guard that emits it and read by the runtime that parks on it — single source
  of truth, pinned by a test so the emitter and reader cannot drift.
- **`cs run` reports parked briefless molecules.** New `briefless_parked`
  count in the `--json` output and the human summary (shown only when
  non-zero). A non-zero value means the operator has molecules that need a
  brief restored (from `prompt.md` frontmatter) or a collapse.

### Fixed: a briefless molecule can no longer be nucleated or dispatched (task-20260711-919a)

- **`cs nucleate` rejects a required variable supplied blank.** A `--var
  topic=""` (or whitespace-only) on a formula that declares `topic` as a
  required, default-free variable now fails fast instead of birthing a
  molecule with no operator intent. New typed error `empty-variable` (exit
  path mirrors `missing-variable`; HTTP 400 on the RPP nucleate route).
- **`cs tackle` refuses to dispatch a briefless molecule** — one whose
  formula declares required, default-free variables that are now missing or
  blank. This is the load-bearing half for the observed pathology:
  empty-topic `task-work` molecules the runtime dispatched **after** a
  `cs reconcile` cleared `state.json` variables, spawning workers with an
  empty Mission. New refusal `GuardError::BrieflessDispatch` (exit code 16).
  Corollary of the frontier stuck-frozen fix (task-20260711-9b86): a DAG
  frontier reporting "ready" is necessary, not sufficient, for dispatch.
- **`task-work` now declares `topic` as a required, default-free variable**,
  so the guard fires for the formula where the pathology was observed.
  Formulas with no required-and-default-free variable (e.g. `temp-review`)
  are unaffected. Recover a lost brief from the molecule's `prompt.md`
  frontmatter and restore the variable, or collapse the molecule.
### Added: generated command Reference in the mdBook, CI-enforced against the clap tree (task-20260711-47e5, doc-modernization B1′ P2)

- **New `Reference` section in the docs book** (`docs/book/src/reference/*.md`):
  a CLI overview plus one page per command group — Molecule lifecycle, Fleet
  management, Execution, Project, **Observability**, **Integrity & audit**, and
  Tools — each generated from the live clap tree, plus hand-written
  `exit-codes.md` and `formulas.md`. Three renderers now share one source of
  truth: `cs --help`, `man/cs.1`, and the book Reference.
- **~19 internal/experimental verbs hidden** from `cs --help` and the book
  (`events, ask, mur, motion, resurrect, security, sensorium, tokens, note,
  stitch, heartbeat, replay, test, presence, inspect, artifacts, cluster,
  apps, vllm-mlx`). They still parse and run — visibility is a documentation
  decision, not removal. `cs help` now groups commands into 7 role-based
  sections (the old catch-all "Tools" split into Observability and
  Integrity & audit).
- **Anti-drift CI**: the generated pages are golden-checked against the clap
  signature surface (`REFERENCE_UPDATE=1` to refresh); a command-name grep and
  an internal-link check cover the hand-written and prose surfaces.
- **Confidentiality**: operator-identity tokens that leaked into `--help` /
  `man/cs.1` example text were scrubbed at source.

### Fixed: silent refresh no longer resurrects a spent refresh token on a rotating provider (task-20260710-128e, review a6ae F6)

- **`cosmon-remote` silent refresh against Forgejo (`InvalidateRefreshTokens=true`)
  no longer forces a spurious re-login.** When a rotating provider's refresh
  grant omits the new `refresh_token`, the presented token has already been
  invalidated by that very grant; the old fallback reused it, so the *next*
  refresh failed `invalid_grant`. `RefreshConfig` now carries a
  `RefreshRotation` policy (`Rotating`, the safe default, / `Static`): an omitted
  refresh token is reused only on a `Static` provider and surfaces a clean
  `RefreshExpired` (→ re-login) on a `Rotating` one. Internal library change to
  `cosmon-remote`; no `cs` CLI surface change.

### Decided: operational-class RPP routes stay unthrottled at the app layer — edge-delegated (task-20260710-4364, review df19 F3)

- **The unauthenticated operational class** (`/healthz`, `/`, `/install.sh`,
  `/dist/*`, `/metrics`, `/diagnostics`, `/.well-known/cosmon-oauth-clients`,
  `/mcp` discovery) **carries no application-layer rate limit, by recorded
  decision.** §8j clause (c)'s per-`sub` leaky bucket is scoped to the
  JWT-authenticated admission boundary; DoS control for the read-only
  operational class is delegated to the network edge (reverse proxy /
  tailnet ACL), the only layer that sees the real peer behind the
  `127.0.0.1` TLS terminator. An app-layer per-IP bucket self-DoSes via IP
  rotation and a global one starves the allocation-free `/healthz` probe.
  Documentation-only change (invariants §8j rider + inline route/router
  docs); no runtime behaviour changed. See
  `docs/architectural-invariants.md` §8j.
### Added: `cosmon-remote login` — real OAuth2-PKCE against Forgejo + silent refresh (delib-20260710-33b7 C2/C7, task-20260710-2565)

- **New `cosmon-remote login` / `cosmon-remote logout` commands.** `login` runs
  a real OAuth 2.0 authorization-code + PKCE (S256) browser flow against the
  deployment's Forgejo identity provider, captures the code on a loopback
  redirect (`http://127.0.0.1:7777/callback`), exchanges it, and persists the
  `{access, refresh}` pair via the credential-store (OS keyring, or a 0600 file
  on a headless box). This is **distinct** from `auth login`, which remains the
  Claude/Anthropic device flow — the two use separate modules and error types.
- **Silent refresh on every command.** For a profile that has completed a real
  login, `client_for` now reads the persisted credential and refreshes the
  15-minute access token silently (zero network when valid), so the operator
  re-authenticates only when the ~monthly refresh token lapses. The refresh is
  single-writer per credential key (advisory lock + compare-and-swap +
  adopt-winner + persist-before-use), so two parallel invocations never
  invalidate each other's rotated token.
- **New `oidc` module** in `cosmon-remote`: `discovery` (OIDC metadata + a
  cosmon-namespaced `client_id` reverse-discovery document), `pkce_s256`,
  `loopback`, `exchange`, and the `flow` orchestration
  (`login`/`ensure_token`/`refresh_credential`/`force_refresh`/`logout`).
  `OidcError` is an own `#[non_exhaustive]` enum folded into `Error`.
- **`Profile` gains additive optional `issuer` + `client_id` fields** recorded
  by `login`, so subsequent commands rebuild the credential key offline. Mock
  deployments (no real login) keep the legacy `oidc_url/issue` mint behaviour
  unchanged.

### Deprecated: mode-C string-match tool-parse recovery demoted to a non-streaming fallback (delib-20260707-df9b M4, task-20260708-f068)

- **The string-match tool-call-parse recovery is now a deprecated fallback,
  not the primary path.** With M2's own-side streaming extraction landed
  (`stream:true` is always requested), ollama performs no server-side
  tool-call parse and can no longer emit the mode-C HTTP 500. The recovery
  arm — `is_tool_parse_error_signal`, `tool_parse_correction_message`, the
  spliced `user` turn in `OpenAIProvider::one_turn`, and the
  `OpenAiError::ToolCallParse` variant — survives only for other `/v1` shims
  that ignore `stream:true` and parse server-side.
- **Deprecated-in-comment with a scheduled removal**, per tolnay's staged
  retreat: all four sites are marked for deletion **one release after M2
  ships**, once the shim inventory is confirmed. Removing the
  `#[non_exhaustive]` `ToolCallParse` variant is a semver-MAJOR event, so it
  is deleted deliberately on that schedule rather than smuggled into a patch.
- **No behaviour change this release** — the fallback still fires for a
  server-side-parsing shim that 500s. Divergences (c) *user-turn-not-
  tool_result* and (d) *whole-body-not-streaming* were one gap: the `user`
  turn was the shadow of server-side parsing.

### Changed: sovereignty-gate resolver — round-13 closes the two heuristic accept-doors (delib-20260707-3b7e, task-20260708-b669)

- **The round-12 DENY-BY-DEFAULT inversion held, but had left two pre-existing
  heuristic `ok` short-circuits upstream of the `:457` deny terminal.** Round-13
  closes both, so **every resolver `ok` is now backed by a positive, exactly-
  enumerated referent; the only unmatched fall-through is `:457 = deny`.**
  - **Door A (non-path-char → prose exemption) is deleted.** A token carrying a
    char outside `[A-Za-z0-9._/-]` was waved through as "prose" — but
    `~/tenant-demo-secrets/cap-table` is an ordinary home path (only non-path char `~`)
    with a private tail, and any exotic-char dressing (`~ % # &`) escaped the same
    way. Once a token has a `/` it is a path and must resolve positively or DENY.
    The three genuine sed/regex/query fragments the bundle's own scripts embed
    (`s/^`, `\1/p`, `api/v1/users/search?limit`) are enumerated EXACTLY in
    `resolves_path_allow` (spec §R10.allow).
  - **Door B (dotted-hostname → public-URL exemption) is narrowed to a host
    whitelist.** Any label-with-a-dot used to resolve as a public URL, so
    `vault.tenant-demo-internal/master-key`, `internal.corp/tenant-secrets`,
    `whispers.backup/inbox`, `noyau-vault.io/dump` passed as if reachable. A
    host-shaped token now resolves **only if** its host segment ∈ the documented
    public-host set `RESOLV_PUBLIC_HOST` (`codeberg.org`,
    `registry.vendor.tenant-demo.io`; spec §R10.host). A bare dot is never enough.
- **Verified:** 0 over-denial on all 438 path-like/citation tokens the 19-file
  bundle ships; 37/37 falsification canaries hold (Door A+B exact turing/karpathy
  forms + a generational probe: private forms invented without an `http(s)://`
  scheme and without a referent all DENY); self-test non-vacuous (a mutated canary
  flips the gate to exit 2); gate clean (exit 0) in 0.60 s. 16 round-13 canaries
  wired into the pre-scan self-test so closure is proven every run.

### Changed: sovereignty-gate resolver — DENY-BY-DEFAULT polarity inversion (delib-20260707-8eca, task-20260707-ecd6)

- **`scripts/sovereignty-gate.sh` resolver is inverted from allow-by-default to
  deny-by-default.** The two trusted-lead whitelists (`RESOLV_ABS_ROOTS`,
  `RESOLV_REL_ROOTS`) that short-circuited a path to `ok` on its *lead segment*
  before ever consulting the tail are **deleted**. A path with a directory
  component now resolves `ok` **only if** it points positively at an authorised
  referent — a declared mount, a bundle file, a public URL, or an **exact** entry
  in the enumerated positive whole-path ALLOW (`resolves_path_allow`,
  externalised to `sovereignty-spec.md` §R10). Everything else DENYs.
- **This closes the CLASS, not one more shape.** Rounds 3–11 each added denials
  to an open lead-whitelist and each was beaten by the next unknown private name
  under a trusted lead. With deny-by-default, an invented private form
  (`/opt/client-financials`, `state/tenant-secrets`, `noogram/client-roster`,
  `/opt/keys/master.age`, `usr/local/bin/exfil-tenant-db`) resolves positively
  nowhere → denied by construction, without being enumerated. The private-motif /
  secret-extension / secret-basename lists are demoted to commented
  defense-in-depth (redundant with the positive predicate, never the closure).
- **Verified:** 0 over-denial on all 435 path-like tokens the 19-file bundle
  ships; all historical + generative canaries DENY; the generational probe finds
  nothing; gate stays clean (exit 0) in <0.9 s. 25 round-12 canaries wired into
  the pre-scan self-test so closure is proven every run.

### Added: `cs run --affinity` — model-affinity ordering of the frontier drain (ADR-145, task-20260707-9833)

- **`cs run --affinity`** reorders each dispatch batch so molecules bound to
  the same model run contiguously, and the model already resident in the
  oracle's VRAM drains first. On a single-GPU local oracle (`ollama-g5`: one
  ~120 B model resident, a second forces a ~40 GB disk swap) this turns an
  alternating frontier's reload-every-turn into one load per model.
- **`cs run --resident-model <id>`** seeds the model already warm at runtime
  start, so its bucket drains with no reload.
- Off by default: without `--affinity`, dispatch order is byte-identical to
  before (pure critical-path). The reorder is a permutation — the set of
  molecules dispatched and the DAG semantics are unchanged; only the order
  within a ready batch differs. The per-molecule model is pre-resolved from
  each molecule's formula-step `model =` pin (the ADR-142 Incarnation model).
- Wires the previously-uncalled `cosmon_graph::affinity_order` +
  `model_switch_count` primitives (merged `task-20260705-c843`) into the
  runtime, restoring the *merged primitive = wired primitive* invariant.
  `keep_alive` stays off the dispatch path (floor runs the OpenAI-compat `/v1`
  endpoint, not the native Ollama adapter); interim mitigation is daemon-side
  `OLLAMA_KEEP_ALIVE=-1` + a one-model-per-fleet pin. See
  [ADR-145](docs/adr/145-model-affinity-frontier-drain.md).

### Changed: avatar-tenant-demo round-9 — whole-path sovereignty resolver + disclosure strips + witnessed deploy (task-20260706-b286)

- **`scripts/sovereignty-gate.sh` resolves the WHOLE path, never the head.**
  The `RESOLV_RUNTIME_DIRS` accept-list is deleted; a path with directories
  resolves only as bundle self-reference or when the entire path (no `..`
  segments) sits under a mount the bundle's own `volumes-*.csv` declares
  (tmpfs excluded). Kills the round-8 falsification where a one-segment
  `/tmp/` prefix smuggled any private tail past the gate (spec §R9,
  delib-20260706-2042 B1). New canaries: runtime-prefixed private tail,
  prefix-dressed S1, `..`-traversal. Gate shrinks 521 → 515 lines while
  getting stronger; DENY-class 3 now also catches bare `tailscale|tailnet`.
- **The disclosure review (task-20260705-059e) is APPLIED**, verdict by
  verdict: the bundle no longer advertises its own leak-scan, names Claude /
  `.claude.json` (supply-chain), internal binary rosters, retired components,
  parc incidents, distribution repo paths, tailscale exposure tech, or
  doctrine labels. `oidc-identity.toml.example` neutralized (Phase taxonomy +
  drain DAG vocabulary → plain-language values). Travel allowlist re-frozen:
  −58 tokens / +17. Forgejo scripts now install under their shipped basenames.
- **The deploy is witnessed, not asserted**: handoff archive → `cp
  .env.example .env` → staged `up --wait` (forgejo Healthy → cosmon-server
  Healthy) → `/api/healthz` → `{"ok":true}` HTTP 200, trust bootstrap
  converged from the handoff, auth fail-closed 401. Found in the process:
  the vendor registry carries no v3.0 tags (its `latest` is a pre-v3.0
  image) — the round-10 push is named in the molecule report.

- **New `scripts/lpthe/` bundle** ships a fully-static
  `x86_64-unknown-linux-musl` `cs` to an invited-guest host with an unknown,
  unmodifiable glibc and no container runtime (delib-20260705-7288 C2, the
  "container-less avatar" of ADR-141's boot contract minus crypto/containers):
  `build-cs-musl.sh` (cross-compile + pin BLAKE3/toolchain into `MANIFEST.txt`),
  `ship-lpthe.sh` (versioned tarball via `scp -J tycho`, with a far-side seal
  check), the idempotent `provision.sh` (local-state symlink, formula wiring,
  ollama health-check, `cs init`, NFS cold-copy mirror, smoke-test), and
  `cosmon-state-backup.sh` (the rsync cold-copy pass).
- **Workspace TLS backend is now rustls (ring), not native-tls/openssl.** The
  root `reqwest` dependency dropped `default-tls` for `rustls-tls`, removing
  `openssl-sys` from the entire tree so the musl cross-build links no C OpenSSL.
  No code used any native-tls-specific API; behaviour is unchanged bar the TLS
  provider. This aligns the workspace default with the per-crate `rustls-tls`
  overrides that `cosmon-cli`/`cosmon-remote`/`cosmon-provider` already carried.

### Fixed: cost-aware model fallback — silence never escalates to strong (task-20260705-ba98)

- **The silent-fallback leak is closed.** The probe-fallback chain
  (`task-20260614-3116`) was cost-inverted: the first fallback from the cheap
  floor `claude-fable-5` was the *strongest, most expensive* model
  `claude-opus-4-8`, so a transient fable outage silently escalated a worker to
  strong, expensive credits **with no positive operator act** — violating the
  unanimous `delib-20260704-b476` invariant #3, *"strong is never inherited;
  silence resolves to the weakest safe model."* (Diagnosed by
  `task-20260705-1ad9`.)
- **`DEFAULT_MODEL_CHAIN` is now cost-ascending** (`claude-fable-5` →
  `claude-sonnet-4-6` → `claude-opus-4-8`), so the first fallback is the
  next-cheapest model, never the strongest.
- **`build_chain` / `decide_worker_model` exclude strong models from a cheap
  pin's fallback tail.** A strong default joins the tail **only** when the pin
  itself is strong (a positive per-molecule act already honoured by the C4
  `strong_gate`). A cheap pin falls through only to cheaper-or-equal models; if
  none answer, `cs tackle` **fails closed** (`NoModelAvailable`, refuse to
  spawn) rather than silently spending on strong. The strong cost class is
  cosmon's intrinsic `DEFAULT_STRONG_MODELS` union the operator's per-adapter
  `[adapters.<name>].strong` set (b476 T1), threaded from `cs tackle` into the
  probe layer via the new `extra_strong` argument.
- **Behaviour-flip test.** `cosmon-core::model_chain`'s reproduction test
  (`silent_fallback_reproduces_…`) is now the guard
  `silent_fallback_guards_against_cheap_pin_escalating_to_strong_opus`: a cheap
  pin whose model is down resolves to the mid model and never probes opus.

### Added: `cs observe` / `cs ensemble` surface the resolved model + its source (delib-20260704-b476 C3)

- **Model observability** — `cs observe <id>` now prints a **Model** block and
  `cs ensemble` appends a `⟦model · source⟧` badge to each worker's molecule
  cell, so an operator sees *which model is running where, and why* at a
  glance. Both fold the typed `ModelSelected` event (C2) off `events.jsonl`
  into a per-molecule attribution — the resolved model id (or `default` at the
  von-neumann floor) plus its selection source (`--model` flag / formula-pin /
  env / config / global / floor). "Latest wins": a re-tackled molecule shows
  its most recent selection.
- **`--json` fields** — `cs observe --json` gains `model`, `model_source`, and
  `model_adapter`; `cs ensemble --json` worker rows gain `model` and
  `model_source`. A floor selection carries `model_source: "default"` with a
  null/absent `model`; a molecule with no recorded selection omits the fields
  entirely — the two are distinguishable.
- **`cosmon_state::ops::model_attribution`** — new read-side projection
  (`model_selections` batch fold + `latest_model_selection` single-molecule)
  over the events log, with a byte-substring pre-filter so the scan skips
  non-`ModelSelected` lines before any parse. Advisory read (trace-not-lock):
  a missing or unreadable log yields no attribution rather than an error.

### Added: typed `ModelSelected` event — model attribution on the wire (delib-20260704-b476 C2)

- **`EventV2::ModelSelected`** — `cs tackle` now co-mints a typed event with
  every spawn recording *which* model was pinned (`None` at the floor) and
  *where* the choice came from (`ModelSelectionSource`: flag / formula-pin /
  env / config / global-config / the `None` floor). The model sibling of
  `AdapterSelected`, emitted ex-ante (before the availability probe) so the
  attribution is deterministic. This promotes the old `model-selection.json`
  sidecar onto `events.jsonl`: the ceiling guard (C4) can fold strong-dispatch
  counts over the log rather than a mutable counter file, and `cs ensemble` /
  `cs observe` can surface model + source without parsing a sidecar. Emitted by
  the new `emit_model_selected` helper in `cosmon-state`.

### Added: auto-provisioning images — the seed init-container is retired (ADR-141)

- **`cosmon-rpp-adapter` trust bootstrap** — at boot, before arming the JWKS
  fetch, the server now converges `security/trusted-issuers.toml` **itself**
  from three declaration sources: `IdP` handoff files (`[trust_bootstrap]
  handoff_dir` in `rpp.toml`), the `TRUSTED_ISS`/`TRUSTED_JWKS_URI`/
  `TRUSTED_AUDIENCES` env trio, and static `[[trust_bootstrap.issuer]]`
  entries. Merge-preserving (foreign `[[issuer]]` blocks on the volume survive
  verbatim), fail-closed parse-back (a degenerate result refuses the boot),
  `TRUSTED_FORCE=1` full-rewrite reset, bounded first-boot wait for the
  handoff. Handoff-declared nucleon bindings are rendered through the same
  audited `nucleon_map` renderer as the operator path. New operator one-shot:
  `cosmon-rpp-adapter trust converge`.
- **`cosmon-forgejo` self-provisioning IdP image**
  (`dist/avatar-tenant-demo/forgejo/`) — wraps the upstream rootless Forgejo
  entrypoint; at boot it creates the admin via the internal CLI (the reserved
  username `admin` is refused loudly — the 2026-07-02 parc incident class),
  creates the OAuth2 app, and publishes issuer + `client_id` + binding `sub`
  as a handoff file. *Healthy = provisioned.* Proven against a real virgin
  Forgejo by `forgejo/test-provision-local.sh`, including the reserved-`admin`
  negative test.
- **v3.0 recipe** — the `seed` init-container (`cosmon-seed-trusted-issuers`),
  `seed/init-seed.sh`, and `volumes-seed.csv` are deleted (absorbed); the
  compose gains the `forgejo` service and the `provision-handoff` volume
  (rw forgejo / ro cosmon-server — the `client_id` never crosses containers
  via env). `TRUSTED_ISSUERS_FILE` is retired in favour of
  `[[trust_bootstrap.issuer]]` + `TRUSTED_FORCE=1`.
### Added: `cs patrol --dialogue-scan` — blocking-dialogue detection, money-safe

- **New `cs patrol --dialogue-scan` sweep** — captures each running worker's
  pane and classifies any blocking dialogue sitting in it. Motivating incident:
  ten showroom workers blocked ~30h on the Claude Code spend-limit dialog with
  no human to press Enter, propelled by hand. The sweep separates two worlds:
  a **tool-permission prompt** (cheap keystroke, no stake) from a
  **money-stake dialog** (spend limit, usage credit, plan upgrade).
  - `money_stake` and unrecognised blocks **always page the operator** via
    `cs notify` and are **never** auto-confirmed — that refusal is encoded in
    the pure classifier (`cosmon-core::dialogue`), not in a flag.
  - A safe `permission` prompt is auto-confirmed (default-accept Enter) **only**
    when `--auto-confirm-safe` is also passed; the default is surface-to-human.
  - A molecule still blocked past `--dialogue-blocked-after` (default 900s)
    escalates to a **canary-RED** operator page — the heartbeat half of the ask.
- **New flags** on `cs patrol`: `--dialogue-scan`, `--auto-confirm-safe`,
  `--dialogue-lines` (default 40), `--dialogue-blocked-after` (default 900).
  `--json` gains a `dialogue_scan` block (per-finding class / action /
  blocked_seconds / evidence).
- **New event** `EventV2::BlockingDialogueDetected` — append-only audit record
  of every detection and the action taken (`alerted` / `auto_confirmed` /
  `reported` / `canary_red`).
- **Discipline (be1e / ADR-137 §2).** Pane text is an adversarial channel read
  only to *surface* a finding; the sole autonomous keystroke is the opt-in
  default-accept on a `permission`-class prompt. Money stakes are refused in
  pure code. See [`docs/guides/worker-propulsion-patrol.md`](docs/guides/worker-propulsion-patrol.md)
  for the declarative per-galaxy patrol template (`patrols.toml`).

### Added: blocking `[hooks] pre_done` gate — `cs done` can now refuse a DONE

- **New `[hooks] pre_done` config field** — a shell command run *before*
  `cs done` merges a worker branch. Invoked as `sh -c '<pre_done>' -- <mol-id>`
  (the molecule id is `$1`). **A non-zero exit ABORTS the whole teardown**:
  no merge, no `merged_at` stamp, no worktree removal, no branch delete, no
  tmux kill — and `cs done` returns a hard error carrying the script's stderr
  as the reason (`pre_done_refused` in `--json`). This closes the structural
  hole surfaced cosmon-ward from showroom (`delib-20260701-bfdf`, torvalds
  D1): `post_merge` runs *after* the irreversible merge and can only warn, so
  until now nothing in the molecule cycle could refuse a DONE — a falsifiable
  Definition-of-Done could only live in GitHub branch-protection, outside the
  molecule cycle. The gate runs before the trunk lock, so a refused DONE
  touches nothing and the operator (or worker) fixes the gap and reruns.
- **Operator kill-switch** — `cs done --skip-pre-done-hook`, or the
  `COSMON_SKIP_PRE_DONE_HOOK` environment variable (any non-empty value).
  For a deliverable the operator knows is good but the script cannot see.
- **Ships absent by default** — every existing project is unaffected;
  `post_merge` semantics are unchanged (still advisory).

### Fixed: `cs spore export` always emits the RO-Crate (ADR-140 D6, N7)

- **`cs spore export` no longer no-ops on a spore without a `[spore.astra]`
  stanza.** Emission was gated on an opt-in `emit` flag, so an explicit
  `cs spore export` could silently write nothing: an export verb that does
  not export. Export is the *share-time* emit (ADR-140 D6): it now always
  writes `ro-crate-metadata.json` to the `--out` dir, with the
  `[spore.astra].output` path only customizing the location. The seal is
  still marked present-but-unverified, never "verified".
- **End-to-end spore fixture.** Wired the public workshop
  `grace-business-analysis` bundle as a citation-only e2e test
  (`spore_e2e_fixture.rs`): `cs spore validate` / `run` / `export` against
  the live bundle assert the node set germinates, the seal gate fails closed
  without `--allow-unchecked-seal`, and the ASTRA crate is emitted. The
  fixture is referenced where it lives (not copied); the test skips honestly
  when the workshop galaxy is not checked out.

### Changed — renamed internal layer `almanac` → `almanac` (typo fix, 2026-06-27)

- **Typo correction.** The internal Zotero/MCP substrate layer was accidentally
  named `almanac` (missing the `l`) instead of `almanac`. Renamed consistently
  across all docs, ADRs, code comments, crate references, and lore files.
  The git-remote-blocklist entries (`github.com:noogram/almanac`,
  `github.com/noogram/almanac`) were already correct and are unchanged.
  Files renamed: `docs/adr/076-almanac-internalisation.md` →
  `076-almanac-internalisation.md`; `086`/`087`/`089`/`090`/`091-almanac-*` →
  `086`/`087`/`089`/`090`/`091-almanac-*`;
  `docs/lore/2026-04-26-almanac-internalisation.md` →
  `2026-04-26-almanac-internalisation.md`. Running-service rename
  (`~/.config/almanac/`) handled separately by the operator.

### Added — `cs patrol --heal`: the Deacon for the safe reversible anomaly classes (ADR-137 P3, `task-20260626-53f3`)

- **New `cs patrol --heal` mode** — the L2 *remediate* layer of the
  molecule-health primitive (ADR-137 §11 P3). Runs one stateless
  detect → §5-guard → remediate pass that mutates **only the low-risk,
  reversible anomaly classes**, each behind the P2 no-interference guard:
  **A1** unsent-paste (delegates to the transport's robust submit-retry —
  a bare Enter, never a pane re-grep), **A4/A8** idle-after-complete /
  completed-unharvested (`cs done` harvest from the orchestrator — a worker
  never self-`cs done`s), **A5** idle-no-progress (nudge referencing
  `briefing.md`), **A6** overloaded (a backoff hold, never a collapse).
  The collapse / integrity classes (A3/A7/A9) are *reported* but never
  auto-collapsed here (deferred to P4).
- **`cs patrol --heal --dry-run`** — zero-mutation preview of the health report
  + the guarded actions the Deacon would take. The safe default for earning
  operator trust before a scheduled heal pass.
- **Control-plane-keyed throughout** — detection and guarding read only typed
  state (molecule status, liveness lease, presence registry, whisper log, tags,
  kill-switches), **never a pane glyph**. The seven `delib-20260625-be1e`
  defects are structurally foreclosed (the SEV-1 `grep 'cs done'` use/mention
  bug cannot recur; no collapse-on-kill orphan; suffix-not-title mapping).
- **Idempotent + guarded + logged** — a per-molecule backoff ledger
  (`heal-state.json`, disposable sediment) enforces per-class cooldowns and the
  three-strikes stop; applied actions append to `heal-actions.jsonl`.
- **Retired** `scripts/drainage-tick.sh` lines 94–135 — the bespoke pane-grep
  health-pass the be1e panel flagged DO-NOT-SHIP. The drainage script keeps only
  its dispatch half (the separate Autonomous-regime concern).

### Added — Harbor auto-upgrade discipline (P8) doctrine + reference scripts (`task-20260625-b365`)

- **New doctrine [`docs/release/harbor-auto-upgrade-discipline.md`](docs/release/harbor-auto-upgrade-discipline.md).**
  The federation-wide rule for how a *running* cosmon guest instance (Dave's,
  Tenant-Demo's) pulls a new `cosmon-server` image from Harbor. Three rules: (1) pin
  to a STABLE channel, **never `:latest`** — the instance reads a tag the
  operator moves on purpose, with `pull_policy: never`; (2) **deliberate
  post-smoke promotion** — `edge → smoke → stable` is a human gesture (re-tag of
  the exact smoke-passed digest, never a rebuild, no `--auto`); (3)
  **drain-aware restart / live-session freeze** — never restart while live
  worker sessions exist. Migrated from `chancery:task-20260605-bf7a`.
- **`scripts/release/harbor-promote.sh`** — the deliberate promotion gesture.
  Re-tags `cosmon-server:edge` (or a named `--digest`) onto the `:stable`
  channel, gated behind a mandatory `--smoke-passed` signature. Promotion moves
  a registry pointer to the already-pushed digest — no pull, no rebuild.
- **`scripts/release/harbor-drain-aware-restart.sh`** — the only sanctioned
  restart path. Reads `cs status --json` `.sessions.active[]` (the existing
  worker-liveness surface, ADR-116) as the drain primitive; **freezes with exit
  75 (`EX_TEMPFAIL`)** when live sessions exist so a supervising scheduler
  retries until the instance idles. `--force` evicts, but only with an
  attributable `--force-reason`. Adds no new state, daemon, or `cs` verb —
  doctrine + two shell scripts reading a surface cosmon already projects.
### Added — `cosmon-remote run`: `do` + attributed cost delta (GATE Q1, `task-20260625-ba34`)

- **New top-level verb `cosmon-remote run`.** A thin client-side wrapper over
  the existing `do` flow (nucleate → credit guard → tackle → follow) that
  brackets the work with two `GET /v1/quota` reads and reports the **quota
  delta this run charged against the caller's bucket** — the "delta de coût
  attribué" the GATE Q1 onboarding test measures. The only cost plane the
  frozen v1 API exposes is the leaky-bucket rate-limit snapshot, so `run`
  attributes *that*, honestly: bucket level before → after, head-room consumed,
  and a one-line caveat that the bucket leaks continuously (a long follow can
  net-drain, so the delta is a net figure, not a request count). **Zero new
  routes** — same composition discipline as `do` (§5.1 untouched, §8p surface
  unchanged). The quota bracket is best-effort: a failed snapshot (older
  adapter / transient error) degrades the cost line to `unavailable` but never
  fails the run. `--json` emits the delta under `cost_delta`; `--yes` + `--json`
  give a reproducible, archivable test run. `do` stays available for callers
  who don't want the price.
- **Recipe.** [`docs/guides/cosmon-remote-recette-dave.md`](docs/guides/cosmon-remote-recette-dave.md)
  — a non-expert, chronometered, end-to-end recipe (install → doctor → auth
  login → run → result) with a fill-in timing sheet, written for the
  dave-noyau onboarding test.
- **Goldens re-blessed (conscious choice).** `run` is a 5th additive root verb;
  `tests/goldens/run.help.txt` is new, `root.help.txt` and `man/cosmon-remote.1`
  re-rendered from the live clap tree. The `fusion_diff` catalogue test now
  blesses five additive verbs (avatar, do, doctor, converse, run). Additive ⇒
  minor; no existing verb's surface changed.

### Added — `cs doctor supervision`: detect double-supervised binaries (`task-20260623-a2db`)

- **New read-only probe `cs doctor supervision`.** Cross-references the cosmon
  supervision roster (`~/.config/cosmon/patrols.toml` + `daemons.toml` — the
  single source of truth) against installed macOS LaunchAgents
  (`~/Library/LaunchAgents/com.you.*.plist` and `/Library/LaunchAgents`),
  and flags as a blocking error any binary supervised twice. This is the
  cosmon-side, DRY guard against the "retired-but-resurrected plist": a binary
  migrated to a patrol/daemon must not also carry a LaunchAgent. Shared
  interpreters (`bash`, `python`, …) are excluded from binary matching to avoid
  false positives; the `com.you.<name>` label still counts. Folded into the
  `cs doctor security` umbrella so the security patrol/CI catches the drift
  automatically. Forensic origin: `mailroom-sync` survived its 2026-04-19
  patrol migration (the live plist was never `launchctl unload`ed) and went
  unnoticed for two months — nothing cross-referenced the two supervisors. The
  probe found a second live instance (`mailroom-mural-build`) on its first
  run. Full causal report in the molecule directory.
- **Workspace build unblock (stop-gap).** `cosmon-transport/Cargo.toml` now
  enables `cosmon-core`'s `test-harness` feature, which holds the *production*
  `CommandRunner`/`Clock` ports it implements. Commit `494999bd4` had gated the
  whole `harness` module behind that feature, breaking `cargo check --workspace`
  fleet-wide. Mirrors the existing `cosmon-runtime` pattern; the proper fix
  (splitting production ports out of the test-gated module) belongs to the
  `task-20260622-da94` seam-lifting.
### Added — federation gitleaks baseline unblocks `cs done` harvests (`task-20260623-e9f0`)

- **`cs init` now scaffolds a repo-root `.gitleaks.toml`** from the canonical
  shared baseline (`assets/gitleaks/cosmon-baseline.gitleaks.toml`), and
  `cs init --upgrade` backfills it into galaxies already in flight. Both are
  customization-preserving (never overwrite an existing config). This closes a
  cross-galaxy invariant breach surfaced as a signal from mailroom: gitleaks'
  entropy-based `generic-api-key` rule structurally false-positives on the
  free-text `reason` prose in `.cosmon/state/events.jsonl` (e.g.
  `artefact=knowledge`), so every `cs done` that flushed state failed the
  pre-commit hook and **aborted the merge** until a human intervened. The
  baseline silences *only* that rule on *only* state-journal paths while keeping
  every high-confidence rule — plus a dedicated AWS `AKIA…` rule that gitleaks'
  default set lacks — scanning those journals, so a real secret pasted into a
  `reason` (cf. the Wasabi incident) is still caught at commit time. Rejected
  alternatives (sanitising the hash-sealed source-of-truth journal at write
  time; gitignoring it) are documented in
  [`docs/guides/gitleaks-state-journals.md`](docs/guides/gitleaks-state-journals.md).
  Complements the native `cs doctor leaks --corpus` scanner (same
  high-confidence posture, no entropy FP).

### Changed — hexagonal hardening of the CLI: state-store port + publish hygiene (`task-20260622-7072`, delib-20260622-187a)

- **CLI handlers route through the `StateStore` port.** The hexagonal story
  ("core holds `dyn StateStore`, adapters swappable") was previously honored
  in exactly one command (`cs run`); every other command imported the concrete
  `cosmon_filestore::FileStore`. Persistence now flows through a single seam:
  `Context::store()` / `Context::store_at()` build the `Box<dyn StateStore>`,
  and the high-traffic commands (`cs collapse`, `cs purge`, `cs review`,
  `cs witness`, `cs ensemble`, `cs observe`, `cs harvest`, `cs reconcile`) call
  the port — so swapping the JSON backend for the planned SQLite/Dolt adapter
  means changing one method, not ~30 call sites. `molecule_dir` is promoted to
  the `StateStore` trait. The lock-/path-coupled long tail
  (`cs evolve`/`complete`/`done`/`tackle`/…) is tracked in `task-20260623-5621`.
- **Long-tail commands routed through the port; `project_root` promoted**
  (`task-20260623-5621`, [ADR-131](docs/adr/131-statestore-port-locking-paths.md)).
  `project_root` joins `molecule_dir` on the `StateStore` trait — "where is the
  store rooted" is a storage concern every backend answers, not a filesystem
  detail — unwelding `cs thaw` and `cs patrol`. Every remaining command that
  constructed `FileStore` but called *only* port methods now builds through the
  seam (`cs status`, `freeze`, `stuck`, `resume`, `teardown`, `quench`, `note`,
  `interaction`, `migrate`, `notarize`, `deps`, `verify`, `verify-graph`,
  `await-operator`, plus the cross-galaxy/`diverge` foreign-store reads via a new
  Context-free `open_store` helper). The `cosmon_filestore::FileStore` name now
  survives in production only in the single construction seam (`cmd/mod.rs`) and
  the deferred lock-coupled core. ADR-131 specifies the object-safe RAII-guard
  **locking port** that closes that last gap and defers its ~23-call-site
  conversion to a dedicated PR (the crash-recovery core stays un-churned here).
- **`cargo publish` default-deny is now audited.** The workspace already sets
  `publish = false` for every library crate (only the reserved `cosmon`
  name-holder publishes); `scripts/architecture-audit.sh` gains a seventh
  invariant **INV-PUBLISH-DEFAULT-DENY** that enumerates workspace members via
  `cargo metadata` and FAILs if more than one crate is registry-publishable, so
  a stray `cargo publish` can never push an internal lib to crates.io from the
  public repo. Audit contract version bumped 1 → 2.
- **Reconcile idempotency is now proven at the CLI level.** A new end-to-end
  integration test (`tests/reconcile_idempotent_cli.rs`) runs `cs reconcile`
  twice against a multi-surface fixture (`STATUS.md` + `ISSUES.md`) and asserts
  every declared surface file is byte-identical on the second pass — closing the
  gap behind CLAUDE.md's "enforced by tests" claim, which previously held only
  at the renderer level (`cosmon-surface`).
### Removed — pre-publication repo scope trim: non-product crates git-rm'd (`task-20260622-eeb9`, delib-20260622-187a B1)

- **The published `cosmon` repo is now trimmed to the actual product.** 28
  non-product crate directories (≈1180 tracked files) were `git rm`'d so the
  on-disk `crates/` set equals cargo's resolved product closure (verified by
  `git ls-files crates/ | cut -d/ -f2 | sort -u` matching `cargo metadata`).
  Previously these were only dropped from `[workspace] members` — they stayed
  git-tracked and would have published verbatim in the AGPL release. Removed:
  the Zotero/reference stack and **Sci-Hub DOI index** (`almanac-*`), the
  operator voice stack (`mailroom-voice-*`), the Lean prover (`foundry-*`),
  the genetic-algorithm proof search (`ga-*`), sibling-galaxy MCP servers
  (`neurion-mcp`, `topon-mcp`), `schedulerd`, `noogram-mycelial-monitor`,
  `cosmon-bridge-gastown`, the operator-feature crates (`cosmon-saas`,
  `cosmon-matrix-tick`, `cosmon-voice-bridge`), and the vendored llama.cpp
  chain (`cosmon-llama`, `cosmon-llama-sys` + `vendor/matrix-sdk`).
- **`cs tackle --adapter llama-cpp` (in-process llama.cpp loop) was removed.**
  The `llama` / `mock-ffi` cargo features and the `cosmon-provider::llama`
  adapter are gone; the `llama-cpp` adapter row stays registered and now fails
  loudly with a typed `FeatureNotCompiled` error rather than dispatching. The
  `ProviderId::LlamaCpp` enum variant is kept so existing `state.json` files
  still deserialize. A Rust-native local-model path for local-first autonomy
  will be reconsidered separately.

### Added — `archived ⇒ status.is_terminal()` invariant: detect + heal (`task-20260618-35f2`, idea-20260618-1b10)

- **`cs verify --invariants`** enforces the structural invariant
  `archived ⇒ status.is_terminal()`: an archived molecule must carry a
  terminal status (`completed`/`collapsed`). A row with
  `{archived: true, status: running}` is a *ghost* — torn down out-of-band
  (e.g. `cs done --force` on a never-completed molecule) without terminalizing
  its status, so it keeps rendering as live work. Fleet-wide when no molecule
  id is given (the galaxy-wide audit), per-molecule when one is. Detect-only:
  the check never mutates state and exits non-zero on any violation. Composes
  with `--federation` in the fleet-wide audit.
- **`cs reconcile --heal-invariants`** opts into a one-shot on-disk migration:
  every archived-but-alive ghost is rewritten to `status = collapsed` (reason
  `archived-but-alive heal`) with a durable `MoleculeStatusChanged` +
  `MoleculeCollapsed` event pair so the heal survives a cache rebuild from
  `events.jsonl`. Idempotent; default `cs reconcile` stays a pure projection
  and never mutates molecule state. After a heal pass, the galaxy-wide
  `cs verify --invariants` reports zero violations.
### Fixed — `archived ⇒ status.is_terminal()` invariant in `cs done --force` (`task-20260618-abb7`, idea-20260618-1b10)

- **`cs done --force` on a molecule that never reached a terminal state (worker
  died before any `cs evolve`, or never tackled) now terminalizes its status**
  instead of leaving `{archived: true, status: Running}` on disk. Such a row was
  a permanent `👻 unnamed-merge` ghost: archived physically, yet `Running` to
  every `status`-keyed reader (`cs observe`, `detect_ghost`), and un-killable —
  a repeat `cs done` short-circuited on `archived` and `cs reconcile` re-derived
  it. The `--force` teardown now stamps `status = Collapsed`
  (cause `Manual`, reason `forced-teardown`) in the same save that writes
  `merged_at` / `archived`. The terminus reuses the existing `Collapsed` variant
  (no new status, no ADR) — semantically honest since no work completed, and the
  guard makes it a no-op on the normal path where the molecule is already
  `Completed`.
- **Defense-in-depth at the readers.** `detect_ghost` now returns `None` for any
  archived molecule (archived ⇒ off the shelf ⇒ never a live ghost), and the
  default `cs observe` list view drops archived rows (`--all` / `--status` still
  surface them). This heals every legacy on-disk ghost of this shape (e.g.
  `task-20260418-d0c4` in `sandbox`) with zero state migration —
  the row stays as written but no longer renders. Reported cosmon-ward from the
  `sandbox` galaxy (the reactor learns from what it burns).

### Added — D7 publish-identity gate in `cs done` (`task-20260617-4bce`, ADR-128 §V1)

- **`cs done` now scans the git author/committer identity of the commits a
  merge would publish** (`<base>..<branch>`) and aborts before merging if a
  confidential identity rides them. This widens the D7 publish-content guard
  beyond file content to the git-identity channel — the operator email is
  stamped into every commit and is invisible to any content grep. Configured
  per-project in `.cosmon/config.toml` under a new `[publish_identity]` block
  with two layers: `allowed_emails` (closed-codebook whitelist — any
  author/committer email outside the codebook is a violation by construction,
  recall → 1 on the git-identity slot) and `forbidden_substrings`
  (defense-in-depth blacklist over names and commit messages). **Ships empty
  by default** — backward-compatible for every project (cosmon itself is
  internal, where the operator identity is legitimate). The abort message
  carries a mandatory residual-risk statement: the gate is syntactic and does
  not detect paraphrase, implication, or composed disclosure (undecidable).

### Changed — release membrane flipped to deny-by-default allowlist (`task-20260617-4847`, ADR-127)

- **`cs release-audit` is now a deny-by-default allowlist, not a frozen
  denylist.** The old gate asked "does this match a known-bad pattern?" — a
  monotone-decreasing filter on a monotone-increasing set of confidential
  tokens, so a brand-new client name / domain / subsystem shipped **silently**
  (the 2026-06-10 failure class). The new primary verdict is: *is every
  shipping path positively cleared?* Every tracked, non-purged path must carry
  a per-path permit in `.cosmon/release-allowlist.toml` (never a glob) or it is
  a `path-not-permitted` regression. New confidential file → no permit →
  RED **by construction**. This generalises Gate G's binary deny-by-default
  polarity to the whole text tree.
- **Content-bound permits (`seal = "blake3:…"`)** go `permit-stale` on any
  edit — *cleanliness-now*, not freshness-at-t0. Path-level permits (no seal)
  clear the path and survive ordinary edits; the legacy token/structural
  detectors demote to a **content backstop** on permitted files.
- **Migration is incremental (ADR-127 §7).** The membrane is **armed by the
  presence of the allowlist file**. Absent it, the audit behaves as before but
  emits a **loud warning** (`membrane: legacy-denylist`) — an absent control
  can never masquerade as a clean tree. Bootstrap the allowlist with the new
  `scripts/release/bless-allowlist.sh` (a **separate** tool; the audit stays
  read-only — write-read asymmetry preserved).
- **Bucket-3: the detector stopped being its own leak.** The confidential
  denylist literals (client tokens, private domains, private-infra crate names,
  the purge lists) moved OUT of `crates/cosmon-cli/src/cmd/release_audit.rs` — a source
  file that ships in the public binary — INTO the private, purged-from-release
  `.cosmon/release-rules.toml`, loaded at runtime. The shipped source now
  carries **zero** client names (tests use synthetic tokens). A foreign clone
  with no rules file runs with an inert backstop and says so.
- New report fields under `--json`: `membrane_mode` (`allowlist` |
  `legacy-denylist`) and `warnings`. New detectors: `path-not-permitted`,
  `permit-stale`, `permit-orphan`.

### Fixed — README CLI Reference table no longer lies (`task-20260616-8f4a`)

- **The README `## CLI Reference` table advertised four phantom verbs**
  (`cs spawn`, `cs stop`, `cs mail`, `cs nudge` — none exist in the clap
  tree) and omitted the real flagship verbs (`tackle`, `done`, `peek`,
  `wait`, `demo`, `doctor`, `init`). A reader who copy-pasted from the table
  got "no such subcommand". The table is now regenerated from the actual
  subcommand surface and covers the real pilot cycle + monitoring portal +
  first-contact verbs.
- **`crates/cosmon-cli/tests/readme_cli_table.rs` is a phantom-verb gate**
  (karpathy): it reads the live subcommand list from `cs __help-tree` and
  asserts (1) every `cs <verb>` named in the README table is a real
  subcommand, and (2) the load-bearing flagship verbs are never silently
  dropped again. The table can no longer rot away from the binary.
- **Project-structure block** now marks `cosmon-mcp` as DEPRECATED /
  out-of-default-workspace, matching the CLI-first invariant (it had been
  listed as a live "MCP server for agent orchestration").
### Added — the contribution path is now open (`task-20260616-0e75`)

- **Root [`CONTRIBUTING.md`](CONTRIBUTING.md)** is the discoverable front door
  every host (GitHub, editors) looks for. It links the full
  [`docs/CONTRIBUTING.md`](docs/CONTRIBUTING.md) guide, states the four-gate
  Definition of Done, and points contributors at the real backlog surface
  (`ISSUES.md`) instead of a private issue tracker.
- **README "Contributing" section** now links `CONTRIBUTING.md` and replaces
  the dead "Check open issues" step (which sent contributors to a private,
  404-ing GitHub issues page) with a pointer to the local `ISSUES.md` surface.

### Changed — `just install` is public-safe; private federation split out (`task-20260616-0e75`)

- **`just install` no longer installs the private federation tooling.** It
  now builds and installs only the public cosmon product binaries (`cs`,
  `cs-api`, `cosmon-remote`, `cosmon-daemon-supervisor`) plus the `cs` man
  page. Because this recipe is the `cs done` post-merge hook, a contributor's
  `cs done` is now decoupled from the federation — it never installs
  `neurion`, `topon-mcp`, or `almanac`.
- **New `just install-federation`** installs the private federation tooling
  (`neurion`, `topon-mcp`, `almanac`) — operator-workstation only.
- **New `just install-all`** = `install` + `install-federation`, the
  historical full-install behaviour for a federated workstation.

### Added — `install.sh` drops a non-destructive pilot-pack (`task-20260615-6310`)

- **`curl <host>/install.sh | sh` now makes the avatar pilotable by any
  harness out of the box.** After fetching the `cosmon-remote` binary and
  persisting the profile, the installer drops a **pilot-pack**: a managed,
  idempotent, never-clobbering block of NL piloting instructions so codex,
  opencode, gemini-cli, and Claude Code on the box all learn to drive
  `cosmon-remote` with zero per-project setup. Implements the ADR-125
  (Valence/Aperture) pilot-pack design from the `pilot-portability` and
  `piloting-cosmon-from-any-harness` guides.
- **Three artifacts, all idempotent and non-destructive:** (1)
  `~/.config/cosmon/pilot.AGENTS.md` — the canonical content cosmon owns;
  (2) a fenced *managed block* (`# >>> cosmon pilot-pack >>>` … `<<<`)
  inside `~/AGENTS.md`, the AAIF/Linux-Foundation standard — replaced only
  between its markers, the rest of the user's file byte-preserved (conda/rbenv
  pattern); (3) `~/CLAUDE.md` and `~/GEMINI.md` symlinked to `AGENTS.md` (one
  file, every harness) — never clobbering a real file.
- **Speaks the REMOTE surface** (`do`/`result`/`events`/`converse`, no `done`)
  because an avatar box usually carries only `cosmon-remote`.
- **Announced + opt-out + standalone refresh.** The drop prints what it did;
  skip it with `--no-pilot-pack` or `COSMON_SKIP_PILOT_PACK=1`; refresh it later
  with `sh install.sh --pilot-pack` (no binary fetch, no host needed — the same
  function the install-time path calls, so the two never drift).

### Added — `codex` adapter now dispatches (Gap#5, `task-20260615-df30`)

- **`cs tackle --adapter codex <id>` now spawns a real worker.** codex was
  already advertised (`cs --help`, `man cs`), exit-classified, preflight-probed,
  and tmux-supervised, but was missing from the two places that matter — the
  dispatch registry (`declared_names`) and the `spawn_and_prompt` match — so it
  died at `validate_adapter_name` with *"not declared."* Both gaps are now
  closed: codex joins `claude`/`aider` as the third external-CLI subprocess
  adapter, invoked as `codex exec '<prompt>'` in a tmux pane.
- **New `CodexProbe`** (`cosmon-transport::readiness`) asserts liveness from
  codex's `exec` preamble — the same anti-surface-lie `LiveProbe` contract the
  claude/aider paths use — so an `[exited]` carcass pane (binary missing on
  PATH, crash on launch) is caught instead of the prompt firing into a dead
  pane.
- `spawn_codex_session` now invokes `codex exec` (codex's non-interactive
  automation subcommand, matching the exit-classifier's existing assumption)
  rather than the never-reached `codex --workdir` form; the pane's cwd is
  supplied by tmux (`new-session -c <worktree>`).

### Added — OpenAI adapter: client-side rate-limit pacing (`task-20260615-b9ce`)

- **The `openai` adapter now paces transient HTTP 429s instead of aborting.**
  `OpenAIProvider::one_turn` retries a transient `RateLimited` response with a
  bounded, `Retry-After`-aware back-off (new `RetryPolicy`, default 4 retries
  honouring the server header, capped at 60 s, exponential fallback). Quota
  breaches (`QuotaExceeded`), transport, and decode failures still surface on
  the first response — only the transient tier-throttle is paced. The retry
  count and per-wait cap keep `one_turn` finite, preserving the harness
  spine's `O(K)` termination proof. Tune or disable per-provider via
  `OpenAIProvider::with_retry_policy` (`RetryPolicy::DISABLED` delegates pacing
  to an external scheduler). Motivated by the measured Mistral Large
  4-requests-per-minute billing tier
  (`docs/measurements/parity-cliff-mistral-leg-2026-06-15.md`, §C): the model
  is Claude-class on quality, and this removes the one operational wall to a
  fast multi-turn agentic loop without an account upgrade.

### Changed — cosmon-remote surface: one language, one name (P3+P4, `task-20260614-d482`)

- **Tenant CLI surface is now English throughout** (operator verdict
  2026-06-14: the French was internal culture that had leaked). Translated
  every user-facing string in `doctor`, the `--help` golden-path epilogue
  (`root_help`), runtime command output (`config`, `molecule nucleate`
  truth, `auth me` worker line), the actionable error hints (`hints`), and
  the phone-home one-liner. No i18n layer added — a single target language
  needs no channel capacity it will not use; the co-located source strings
  are the future i18n branch-point, not opened by anticipation.
- **The displayed binary name follows `argv[0]`, never hand-pinned** (P4).
  The copy-paste remediation lines and the `--help`/usage epilogue now
  render under the *invoked* name (`cosmon` alias vs `cosmon-remote`) via
  the already-existing `invoked_name()` source — the 6 literals shannon
  flagged (`main.rs` config-init / no-profiles / nucleate-tackle) plus the
  `auth me` worker line, and the root epilogue now built dynamically at
  runtime. The man page and committed goldens keep the canonical
  `cosmon-remote` (the man-page filename `man cosmon-remote` is a real
  artifact name, name-independent). Re-blessing of `tests/goldens/root.help.txt`
  and `man/cosmon-remote.1` is the conscious gesture for the epilogue
  translation — the only golden bytes that moved. `cargo test -p
  cosmon-remote` 94 green; clippy clean (no new warnings).
- **Scoped out (deliberate, see `result.md`):** the canonical
  `~/.config/cosmon-remote/` directory (data, not argv); the cross-crate
  effect markers `[coûteux]/[irréversible]` (owned by `cosmon_surface_canon`,
  ripple into smithy's generated API-ref — separate molecule); and the
  in-library `doctor`/`hints` remediation commands' name token (lib layer
  has no argv; `hints` name-routing is C4's passage).

### Added — cosmon-remote 0.3.0 (avatar-surface B2: run + do)

- **`molecule run <root>`** — dials the new `POST /v1/molecules/{id}/run`
  (B2 bounded drain, ADR-124, `task-20260610-56c4`): the client REQUESTS
  a drain of the DAG rooted at `<root>`; the resident `cs run` loop in
  the tenant container DECIDES what to tackle, under the binding-sealed
  B1/B2/B3 bounds (read them via `quota`; never client-writable). 202 on
  spawn; `drain.started` / `drain.terminated` (named reason tokens
  mirroring `cs run` exits 0/90/91/92/124) on the events stream. `cs run`
  exits the ADR-080 §5.1 operator-only list via the §5.2 successor path
  (ADR-124) — the operator semantics (unbounded, local flags) stay
  unexposed.
- **`do "<topic>"`** — one gesture: nucleate + credit guard + tackle +
  follow (observe poll + best-effort events tail). PURELY client-side
  composition of existing routes — zero new routes, doctrine §5.1
  untouched; `molecule nucleate` stays available as the advanced path.
  The golden first hour becomes `login → do → result` (4 gestures).
  The **credit guard** (« this LAUNCHES AN AGENT and BURNS CREDIT —
  continue? ») displays before the FIRST spend (the tackle; nucleate is
  free), once: a confirmed interactive yes persists
  `credit_guard_acknowledged = true` in `config.toml`; `--yes` skips for
  one run WITHOUT persisting (a script's yes is not the operator's).
  Declining leaves the molecule pending and names the manual gesture.
  Gates pinned by `tests/do_flow.rs`: a `do` produces a recoverable
  `result` end-to-end; a declined guard hits the tackle route zero times.
- `config.toml` grows the optional `credit_guard_acknowledged` key —
  additive, omitted when unset: existing files round-trip byte-identical
  (fixture-pinned).
- Help surface: root gains the `do` line, `molecule` gains the `run`
  line — both additive, pinned exactly by `tests/fusion_diff.rs`
  alongside the 0.2.0 blessings. Minor, non-breaking.
### Added — cosmon-remote (avatar-surface A4: top-level `converse`)

- **Top-level `converse` verb** (`POST /v1/avatar/converse`, canal (b))
  — send a typed message (`request`/`announce`) to a bound
  avatar-tiers. Deliberately the LAST command in `--help` (off the
  golden path) and never an `avatar` subcommand: « avatar est un mot de
  doctrine, jamais un nom d'API » (tenant guide §12.2). The route's
  gating is unchanged server-side: on-by-binding,
  refused `503 no_binding` without an explicit operator binding. The
  canon line's exposure flipped adapter-only → tenant-verb; the verb
  joined both bijection gates (14/14). Additive ⇒ minor.
- **L3 anti-cycle bound (server-side).** Synchronous `request`
  conversations carry a `hop` relay counter (additive body field,
  default 0); chains at or beyond the binding's bound are refused with
  the stable code `409 max_hops_exceeded`. The bound is read from the
  binding (`max_hops` key, default 8) — readable, never writable by the
  client. `announce` (fire-and-forget) is exempt: no mutual wait, no
  cycle (godel L3 — the runtime analogue of the TLA+ circular-wait
  finding).
### Added — cosmon-remote 0.3.0 (avatar-surface A3: man + doc-gen parity)

- **`man cosmon-remote`.** The proven `cs __man-page` pattern is
  transposed: a hidden `__man-page` subcommand renders the man page from
  the live clap tree via `clap_mangen`; the committed
  `man/cosmon-remote.1` is golden-checked byte-for-byte
  (`tests/help_goldens.rs::man_page_matches_committed`, `MAN_UPDATE=1`
  to refresh). One snapshot family: the man is a deterministic
  projection of the same tree the help goldens pin — never written
  beside it (shannon G3').
- **Pedagogical blocks live in the clap tree.** The hand-written
  cs-thin `help.rs` blocks (TYPICAL WORKFLOW, AUTHENTICATION, EXIT
  CODES) are drained into `after_long_help` on the root, `auth login`
  (the three-step PKCE flow) and `molecule nucleate` (nucleate → tackle
  → result) — rendered in `--help` AND the man page from one source
  (tolnay §4.2). Conscious golden re-bless: the affected pages flip to
  clap's long-form rendering (options reflow; catalogue lines intact,
  pinned by `fusion_diff.rs`).
- **`[coûteux]` / `[irréversible]` markers derived from scope.** Every
  route-backed `about` appends `CanonRoute::effect_suffix()`, which
  delegates to the ONE map `cosmon_surface_canon::effect_annotation`
  (godel C5: `cosmon:worker:spawn` ⇒ `[coûteux]`; the reserved
  `cosmon:worker:terminate` ⇒ `[irréversible]`). Today exactly
  `molecule tackle` renders a marker — derived from the canon's scope
  column, never hand prose.
- **Formula semantics stay OUT of the binary** (godel C2/L4, tolnay
  §4.3): help and man state explicitly that `--formula` is opaque and
  that a formula's meaning is deployment content, not frozen surface.
  A discovery route/catalogue endpoint is a named follow-up — it would
  grow the §8p canon and needs its own molecule.
- **`xtask gen-api-ref`.** New workspace tool projecting the §8p route
  tables (catalogue + bijection summary) from `surface_events.txt` into
  marker-delimited blocks of smithy's
  `docs/specs/cosmon-rpp-api-reference.md` (`--check` mode for CI/gates;
  golden-checked in `xtask/tests/`). Fixes drift M3: the generated doc
  carries the full canon — `GET /v1/molecules/{id}/result` included —
  with computed counts, no hand-bumped literals.
### Added

- `cs patrol --abandon` — patrouille-abandon (avatar-surface C3):
  folds traces an instance has already emitted
  (audit envelopes, phone-home reports, PKCE sessions, instance
  ledgers) into five named abandonment motifs per tenant;
  `decroissance-de-signalement` carries gravity HIGH.
  Read-only; `--abandon-root` and `--abandon-quiet-hours` knobs.
- `cosmon-remote`: passive opt-out remontée — on an
  abandonment-predicting failure (503, 502, write-4xx burst) one line
  offers to send `request_id + error code` (never artifact content,
  never the raw sub) on the next successful request via
  `X-Cosmon-Phone-Home`; disable with `config set phone-home off`.
  The adapter materialises reports under `<inbox>/phone-home/` via a
  middleware (no new route, §8p untouched).

### Changed — cosmon-remote 0.2.0 (avatar-surface A2: the tenant-CLI fusion)

- **One tenant binary.** `cs-thin` (the second, operator-built tenant CLI)
  is deleted; `cosmon-remote` is the single delivered surface and now
  carries the engine discipline under its hood (shannon's M2_code=1
  verdict: the binary tenants install was
  covered by no bijection test). NOT breaking for installed tenants: the
  binary name, profiles (`config.toml` byte round-trip pinned by test),
  JSON shapes (`MoleculeKindWire::Unknown(raw)` skew tolerance intact)
  and exit codes are unchanged. 28 of 35 pre-fusion `--help` pages are
  byte-identical (golden-checked); the 7 conscious text diffs are pinned
  exactly by `tests/fusion_diff.rs` and argued below.
- **Routes are projections, not prose.** Every `/v1/` route the binary
  dials is a build-time const folded from the §8p surface canon
  (`surface_events.txt`); the clap `about` strings embed the same consts.
  No clap struct re-declares a route; removing a canon line is a compile
  error in the tenant binary. `routes_and_verbs_are_bijective` now runs
  delivered-binary-side, closing the canon ↔ `#[verb]` registry ↔
  installed-binary triangle.
- Artifact help placeholders aligned with the canon (`{mol_id}`→`{id}`,
  `{name}`→`{token}`) — description text only, args unchanged.

### Added — cosmon-remote 0.2.0

- **`cosmon` alias.** `install.sh` poses a `cosmon` symlink next to
  `cosmon-remote` (additive; never clobbers a foreign `cosmon`); help and
  usage render under the invoked name (delib T1: the long name is the
  contract, the short one is the product face).
- **`avatar status|incarnate|grant|audit|mould-info`** drained from
  cs-thin — the delivered binary now covers all 13 §8p tenant verbs.
  Scopes are minted per route from the canon's scope column.

### Fixed — cosmon-remote 0.2.0

- **`molecule freeze` worked on no adapter since v1.0.0-rc** — it posted
  `{reason}` without the mandatory `state` discriminator (400). It now
  sends `{state: "frozen", reason}` per the fused-route contract.
- **`molecule thaw` dialled the removed `/thaw` route (410 Gone).** It
  now rides `POST /v1/molecules/{id}/freeze` with `{state: "active"}`;
  its help text says so (conscious golden re-bless — the old text
  advertised a dead route).
- **`molecule tackle` under-minted its token** (`molecule:write` only,
  where the adapter's authorise grid demands `write+worker:spawn`) —
  the composed scope now comes from the canon line.

### Fixed

## [0.1.0] — 2026-06-10

The first tagged release of Cosmon: a **stateless CLI that gives AI coding
agents a persistent identity, a typed lifecycle, and crash-recovery** — so you
can run several Claude (or other adapter) sessions in parallel on one codebase
without losing track of who is doing what.

This is the inaugural public version. There is no prior release; everything
Cosmon does today ships in `0.1.0`. The section below describes what the
release **is**, not how it was built.

### Added

- **The pilot cycle — `nucleate → tackle → wait → done`.** The core loop:
  `cs nucleate <formula>` creates a typed unit of work (a *molecule*),
  `cs tackle <id>` spawns a worker for it in an isolated git worktree + tmux
  session, `cs wait <id>` blocks (backgroundable) until the worker reaches a
  terminal state, and `cs done <id>` merges the branch and tears the session
  down. One decision per invocation, git-composable, no orchestrator process
  required.

- **Stateless by design — no daemon, no database server, no scheduler.** JSON
  files under `.cosmon/state/` are the single source of truth. Every command
  is a one-shot, idempotent invocation; the system is composable with any
  external scheduler and survives crashes because nothing lives only in RAM.

- **Crash-recovery and lifecycle management for agents.** Molecules carry a
  compile-time-checked typestate lifecycle (pending → active → completed, with
  collapse / freeze / thaw / decay transitions). A worker that dies mid-flight
  leaves its state on disk; `cs reconcile` rebuilds every projected surface as
  a pure function of that state, and a molecule in motion can be resumed rather
  than restarted from zero.

- **`cs demo` — one-command first contact.** A self-contained walkthrough that
  runs the full `nucleate → tackle → wait → render` cycle on a fresh temp
  directory with no pre-seeded state, so a newcomer can see the pilot cycle
  work end-to-end before reading a line of doctrine. A clean-machine preflight
  in `cs tackle` checks git / tmux / adapter on `PATH` *before any side effect*
  and fails fast with one actionable line per missing prerequisite (run
  `cs doctor` for a fuller check).

- **Molecules + formulas as the only extension point.** Everything Cosmon
  tracks is a molecule (six kinds: 💡 idea, 🔧 task, 📐 decision, 🐛 issue,
  ⚡ signal, 🧠 deliberation); every workflow is a declarative TOML *formula*
  over molecules. You extend the system by writing a formula, not by adding a
  command, a daemon, or a plugin interface. Per-step git commits and
  BLAKE3-sealed `prompt.md` / `briefing.md` artifacts give every molecule a
  durable proof-of-work trail.

- **DAG orchestration — `cs run`.** Typed links (`Blocks`, `Refines`,
  `Entangled`, `DecayProduct`, …) form a dependency graph; `cs run <root>`
  walks it, dispatching ready molecules and merging each predecessor before its
  dependents are tackled (merge-before-dispatch). The DAG carries ordering;
  content flows through the filesystem and git branch lineage, never through
  mailboxes or a message broker.

- **The monitoring portal — `cs peek`.** A recursive TUI that descends from a
  fleet overview down to a single molecule's tmux pane, briefing, log, events,
  and artifacts — one keystroke per fractal descent. `cs peek --all` aggregates
  across every galaxy on the machine. `cs ensemble` gives an actionable backlog
  snapshot; `cs observe` dumps a single molecule's state for scripts.

- **Energy accounting.** `EnergyBudget` and `Temperature` track token
  consumption and cost per molecule — a secondary lens on the fleet, not the
  reason to adopt it.

- **Surface sync.** Internal state is projected onto plain files that
  non-participants can read (`STATUS.md`, `ISSUES.md`, `docs/adr/INDEX.md`, and
  optionally GitHub Issues) via `cs reconcile`, with a CI `--check` gate that
  flags drift.

- **Agent-first interface.** Every command supports `--json` (NDJSON) output.
  Workers interact with the state store through the same `cs` CLI a human uses
  (walk-up discovery from the worktree), mirroring the git model.

- **Rust workspace foundation.** A zero-I/O domain core (`cosmon-core`:
  typestate molecules, newtype IDs, physics vocabulary, an exhaustive
  `thiserror` hierarchy) with all I/O behind traits in separate crates
  (`cosmon-state`, `cosmon-filestore`, `cosmon-transport`, `cosmon-graph`,
  `cosmon-surface`, …). `#![forbid(unsafe_code)]` across the workspace,
  `#![deny(missing_docs)]` on the core, and CI gates on build, test, clippy,
  and fmt.

[Unreleased]: https://github.com/noogram/cosmon/compare/v0.13.0...HEAD
[0.13.0]: https://github.com/noogram/cosmon/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/noogram/cosmon/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/noogram/cosmon/compare/v0.10.1...v0.11.0
[0.10.1]: https://github.com/noogram/cosmon/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/noogram/cosmon/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/noogram/cosmon/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/noogram/cosmon/compare/v0.7.3...v0.8.0
[0.7.3]: https://github.com/noogram/cosmon/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/noogram/cosmon/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/noogram/cosmon/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/noogram/cosmon/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/noogram/cosmon/releases/tag/v0.6.0
[0.1.0]: https://github.com/noogram/cosmon/releases/tag/v0.1.0

# The life of a molecule: from intent to harvesting

A molecule is a durable unit of work with more state than a prompt sent to an agent.
It has an identity, a live record on disk, a worker when it is being tackled,
and a final harvesting pass that removes the temporary machinery without
discarding the evidence. This page explains that journey; the [lifecycle
reference](../reference/lifecycle.md) describes the commands themselves.

The important distinction is between **completion** and **harvesting**. A
worker can finish its formula and leave a molecule `Completed`. Its worktree,
tmux session, fleet entry, and feature branch can still exist. `cs done` is the
separate harvesting operation that integrates any same-galaxy branch and tears
that apparatus down. Without it, a completed molecule is not yet cleaned up.

```mermaid
flowchart LR
    N[cs nucleate\nPending + live state] --> T[cs tackle\nworker, worktree, feat/id]
    T --> E[cs evolve\nsteps and proof of work]
    E --> C[cs complete\nCompleted]
    C --> D[cs done / harvesting]
    D --> M{feat/id ahead\nof base?}
    M -->|yes| G[merge --no-ff]
    M -->|no| S[skip merge\nempty branch]
    G --> X[teardown + archive]
    S --> X
    X --> A[archived snapshot\nstate/archive/YYYY/MM/id]
```

## 1. Nucleation gives the work an address

`cs nucleate` creates the live molecule directory:

```text
.cosmon/state/fleets/<fleet>/molecules/<id>/
  state.json
  briefing.md
  prompt.md
```

`state.json` is the authoritative machine-readable record: identity, status,
formula data, links, timestamps, and eventually worker/process information.
`prompt.md` preserves the operator's original intent in a human-readable form.
`briefing.md` renders the formula's steps so a worker and later reviewer share
the same contract. Formula-specific work can add `frame.md`, `synthesis.md`,
`responses/`, and `log.md` in this same molecule directory.

The accompanying event stream records transitions as an append-only history.
Events provide evidence of what happened. The current state remains in
`state.json`; the event stream is not a second mutable status store. This split is why an interrupted command or
restarted worker can resume from disk instead of depending on an agent's lost
context.

The `.cosmon/state/` tree is gitignored, except `state/archive/` (section 5). It is the live source of truth
on that machine. It does not mirror Git. Do not infer from the ignore rule that it is
disposable: it is where Cosmon reads and writes the running molecule.

## 2. Tackling creates temporary execution machinery

When an operator runs `cs tackle <id>`, Cosmon turns the pending molecule into
a dispatched worker. In the normal same-galaxy case it creates:

- a Git worktree at `.worktrees/<id>`;
- a branch named `feat/<id>` for that worktree; and
- a tmux session running the selected adapter, plus a worker entry in the
  fleet record.

The adapter is the harness that actually performs the work; Cosmon supplies the
identity, worktree, prompt, and lifecycle around it. The worker reads its
briefing and writes its cognitive artifacts, such as `synthesis.md`, `frame.md`,
and `log.md`, to the molecule directory in `.cosmon/state`. These artifacts do
not go in the worktree. That separation matters: `.worktrees/<id>` is temporary and will be
removed by harvesting.

For ordinary code work in this galaxy, the **worker** makes the code commits on
`feat/<id>`. `cs done` later integrates those commits; it is not the author of
the worker's code changes.

### The cross-galaxy case: an intentionally empty feature branch

Some assignments change another galaxy. For example, a Cosmon worker might edit a
`knowledge/` repository. The worker commits directly in that target galaxy.
The local Cosmon `feat/<id>` branch therefore has no commits ahead of its base.
This is the expected result for this case; it does not indicate a failed task or
a missing commit.

The distinction is decisive at harvesting time:

| Where the worker made the change | Who commits the work | What `cs done` does to local `feat/<id>` |
|---|---|---|
| This galaxy's worktree | The worker, on `feat/<id>` | Merges its commits into the base branch |
| A target galaxy | The worker, directly in that target galaxy | Detects no commits ahead and skips the local merge |

`cs done` never manufactures a cross-galaxy commit. The proof of that work is
the worker's commit in the target galaxy and the Cosmon molecule's artifacts;
the local feature branch is merely an empty execution shell.

## 3. Evolution records progress; completion precedes merging

As the worker satisfies formula steps, `cs evolve` advances the molecule and
updates the briefing seals and event trail. Formula artifacts accumulate in the
molecule directory. A successful worker then uses `cs complete`, which marks
the molecule `Completed`.

`Completed` is a terminal status. It does **not** mean “merged into the base
branch” and does not destroy anything. At this point the temporary
tmux session, fleet registration, worktree, and `feat/<id>` may still be
present. This explicit gap is intentional: the worker may declare the work
complete, while only the human/operator-side harvesting boundary is allowed to
merge and self-destruct the worker's environment. ADR-052 calls out completed
but unharvested work as a lifecycle failure to be detected rather than silently
forgotten.

## 4. `cs done` harvests the completed molecule

`cs done <id>` closes the loop. It first checks that the molecule is terminal
and inspects the feature branch against the base branch.

1. If `feat/<id>` contains commits that are not yet reachable from the base,
   it integrates them with `git merge --no-ff` (the default strategy). A merge
   conflict is a loud failure: the branch remains the copy of the work and is
   not deleted.
2. If the branch has no commits ahead of the base, as is typical for a cross-galaxy
   assignment, Cosmon reports **`skip merge (empty branch — no commits ahead of
   base)`**. It does not commit or merge the target galaxy's work.
3. After a successful merge, or after the valid empty-branch path, Cosmon kills
   the tmux session, purges the worker from the fleet record, removes
   `.worktrees/<id>`, and deletes `feat/<id>` once Git confirms the branch is
   reachable from the base. Guards preserve a branch whose committed work did
   not land.
   The files git ignores in the worktree are first copied to `rescued-ignored/`
   in the molecule's directory, except caches and environments that can be
   rebuilt. When they are too large (200 MiB or 10 000 files), hold another
   repository, or cannot be listed or copied, Cosmon keeps the worktree and the
   branch and says so in a warning. Save or delete the files, then run
   `cs done <id>` again.
   One worker is not torn down this way: a supervised one
   (`worker_exit_receipts = true`) that could not be stopped. It may still be
   writing, so Cosmon keeps its session, its fleet entry, its worktree and its
   branch, and says so in a warning. The merge and the archive entry stand. Once the worker has exited,
   run `cs done <id>` again: it finds the exit receipt and finishes the teardown.
   If the worker's supervisor was killed, no receipt will come. Check that no
   process of the worker is left, then run `cs done <id> --no-kill`.
4. Cosmon then makes a best-effort auto-commit of molecule artifacts when
   there are eligible changes. This evidence convenience does not substitute
   for the worker's code commit, and it does not turn a cross-galaxy empty
   branch into a commit.

Before teardown, the post-merge integrity gate checks the merged tree. If the
gate refuses it, `cs done` rolls the merge back and exits with code **1**. The
action list in text and `--json` output reports
`merge rolled back by post-merge gate (NOT merged)`, including when the merge
succeeded after escalations. The text footer reads
`base branch restored to its pre-merge revision.`

The rollback undoes the merge and nothing else. Uncommitted edits in the base
checkout stay, staged or not. So does the `chore(state): flush before merge`
commit that `cs done` may write just before merging to record pending files
under `.cosmon/state/`, which often belong to other molecules. The base then
ends one commit ahead of where it was before `cs done`.

If a file the merge wrote was edited while the gate ran, undoing the merge
would lose that edit. `cs done` then moves nothing: the merge stays on the
base, the report says `NOT rolled back`, names the files, and gives the two
commands that finish the rollback by hand (`git stash push`, then
`git reset --keep`). You can also put the edits aside and rerun
`cs done <id>`: it runs the gate again and undoes the merge if the gate refuses.
The report does not offer that rerun when a tracked event journal is among the
files: every run appends to it, so the rerun would be stopped too.

A merge made by `cs done` is never closed without its gate. If `cs done` is
killed while the gate runs, its merge stays on the base. The next
`cs done <id>` recognizes that merge, runs the shell-surface check and the gate
over what it brought, and then closes the molecule or undoes the merge. The
action list names the merge as `merged_by_an_earlier_cs_done`. If somebody
committed on top of it meanwhile, a refusal leaves the base as it is and says
so. A branch that somebody else landed still gets no gate.

Only a passed gate settles a merge. If the gate refused a merge, `cs done` undid
it, and somebody brings it back with `git pull` or `git merge --ff-only`, the
next `cs done <id>` runs the gate again. If the branch has new commits on top of
an unverified merge, the gate covers both; a refusal undoes the new merge and
says that the earlier one is still on the base.

Such a gate can cover files of other molecules that nothing checks, and `cs done`
then refuses every time. If nothing is wrong with those files, declare a command
that checks the whole tree as `[gates].integrity_command`, run `cs trust`, and
rerun `cs done <id>`.

With a `[confidential_blocklist]`, `cs done` then scans the published files the
landing brought. If one holds a listed term, `cs done` names it and exits with
code **1**. The merge stays on the local base, so do not push it; the molecule is
not marked as merged and the `post_merge` hook does not run. Remove the term on
the branch or on the base and rerun `cs done <id>`: the gate and the scan run
again over the same files, then the hook.

If git merges the files but cannot write the commit, because a hook or a
signature refused, `cs done` aborts that merge. Git refuses to abort when a file
the merge wrote was changed since, for example by the hook. `cs done` then says
so: copy the file elsewhere, run `git restore -- <file>`, and run
`git merge --abort` again. If a merge is already in
progress in the base checkout, `cs done` names it, changes nothing and exits
with code **1**. Only commits present when `cs done` made its checks are merged:
a commit added to the branch later stays there, `cs done` exits with code **1**,
and a rerun checks and merges it. The commits `cs done` adds to the branch itself
(artifact relocation, ADR renumbering) are merged too; it knows them by their
ids, whatever their subject says.

The molecule stays harvestable: its status is unchanged, and its branch,
worktree, and tmux session are preserved. Fix the cause of the gate refusal on
the worker's branch, then rerun `cs done <id>`. Use
`cs peek --phase harvestable` to see molecules awaiting harvesting.

The ordering prevents both common misconceptions: a worker's same-galaxy code
is committed before harvesting, and a cross-galaxy worker's code has already
been committed in its target galaxy. Harvesting integrates only the former.

## 5. Archive the terminal evidence before the live apparatus disappears

During `cs done`, Cosmon snapshots the molecule under:

```text
.cosmon/state/archive/YYYY/MM/<id>/
  molecule.json
  edges.json
  manifest.json
  events.jsonl
  synthesis.md                 # when present
  responses/                   # when present
```

`molecule.json` is a canonical terminal-state snapshot; `edges.json` preserves
the molecule's typed links; `manifest.json` records the formula pin and
artifact hashes; and the per-molecule `events.jsonl` is append-only. A
fleet-level monthly event stream is also appended under
`.cosmon/state/archive/events/`. The archive writer marks the live molecule as
archived only after the snapshot succeeds. Its write is best-effort so an
archive I/O failure is surfaced as a warning rather than rewriting history or
pretending the terminal transition did not happen.

The archive is on by default (`[archive] enabled = true` in `.cosmon/config.toml`;
retention defaults to `keep_all`, so nothing is deleted later). Turning it on is
not retroactive: molecules that ended while it was off left no snapshot. A galaxy
that wrote `enabled = false` keeps it off. `.cosmon/.gitignore` tracks
`state/archive/` while ignoring the rest of `state/`; `cs doctor gitignore`
checks with real git that this still holds, and `cs init --upgrade` repairs the
managed block of that file.

This archive is what survives the loss of the worktree and the feature branch.
It is a durable on-disk record, tracked by git unlike the rest of the state tree.
Its purpose is to preserve the molecule's causal and narrative trace. It does
not make the temporary worktree permanent. The append-only event logs are especially
important: later readers can distinguish a `Completed` transition from the
separate `Done` harvesting transition instead of collapsing them into one
fictional instant.

## One concrete pair of outcomes

For `task-20260715-alpha`, a worker edits Rust in
`.worktrees/task-20260715-alpha`, commits the code to
`feat/task-20260715-alpha`, completes the formula, and `cs done` merges that
branch into the base. The branch and worktree are then removed; the molecule's
state and archive retain the evidence.

For `edit-20260715-beta`, a worker uses its Cosmon worktree as a control point
but edits and commits documentation in a separate `knowledge` galaxy. Its local
`feat/edit-20260715-beta` has no commits ahead. Once completed, `cs done` logs
the empty-branch merge skip, tears down the local worker shell, and archives the
molecule. The documentation commit remains where the worker made it: in
`knowledge`; Cosmon's base branch remains unchanged.

## Sources and related reading

- [Archive reference](../reference/tools.md#cs-archive) describes the terminal
  archive and its preservation invariants.
- [`cs done` reference](../reference/execution.md#cs-done) explains the separate
  completion and harvesting boundary.
- [Agent adapters: a harness over harnesses](./adapter.md) explains what is
  launched inside the tmux worker session.
- [Crash recovery through state on disk](./crash-recovery.md) explains why
  the live state directory is authoritative during a run.

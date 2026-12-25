# Your first molecule

In this tutorial you will create one piece of tracked work, hand it to an AI
worker, wait for it to finish, and close the loop: the full `nucleate → tackle →
wait → done` cycle that every piece of work in cosmon goes through. By the end
you will have watched a molecule go from nothing to a merged result.

**Before you start:** finish [Set up cosmon](./setup.md). You need `cs`, tmux, an
agent adapter, git, and a project where you have run `cs init`.

> The commands below use physics-inspired names. Each one is glossed the first
> time it appears; the full story is in
> [The physics vocabulary](../explanation/physics-vocabulary.md).

## The four verbs, in one picture

Cosmon runs every piece of work through the same four-step loop:

```
cs nucleate   →   cs tackle   →   cs wait   →   cs done
  create          start a         block until    merge the
  the work        worker on it    it finishes    result, clean up
```

You will run each verb once.

## Step 1: Nucleate a molecule

From your project root:

```sh
cs nucleate task-work --var topic="Add a --version flag to the CLI"
```

Two new words here:

- A **molecule** is cosmon's unit of tracked work: one running instance of a
  recipe, bound to a task. It has a state, a current step, and a durable trace on
  disk. Think of it as a single job with a memory.
- A **formula** is that recipe: `task-work` is a formula, a small TOML template
  of ordered steps ("implement", then "verify"). The molecule is one *run* of
  that formula, the way an object is one instance of a class.

**Nucleate** means *create the molecule from the formula*: pure creation,
nothing executes yet. The command prints the new molecule's id:

```
Nucleated molecule task-20260711-a1b2 from formula task-work
  Steps: 2
```

`Steps: 2` describes the formula's shape: `task-work` has an implement step and a
verify step. It does not report progress; nothing has run yet. Copy the id; you will use it in
the next three steps. (Your id will differ; substitute it everywhere you see
`task-20260711-a1b2` below.)

Confirm it exists and is `pending`:

```sh
cs observe task-20260711-a1b2
```

`cs observe` is a one-shot read of a single molecule's state. It reports
`pending`: the molecule exists on disk but no one is working on it yet.

## Step 2: Tackle it

```sh
cs tackle task-20260711-a1b2
```

**Tackle** is the verb that puts a molecule into motion. In one command cosmon:

1. creates a git worktree and a branch for this molecule,
2. opens a tmux session, and
3. launches your agent adapter inside it, with the molecule's briefing injected.

The agent is now a **worker**: a live process, in its own pane, driving this one
molecule. It reads the formula's steps and executes them, recording its progress
as it goes.

`cs tackle` returns immediately; it does **not** wait for the work to finish. The
worker runs in the background tmux session while your shell stays free.

## Step 3: Wait for it

Wait for the molecule to reach the state required for review.

```sh
cs wait task-20260711-a1b2 --for completed
```

By default, `cs wait` succeeds on either `completed` or `collapsed`. The
explicit target here allows only `completed`. On success, review the work
on the worker's branch before moving to step 4.

If the command fails, **stop before `cs done`**. Check
`cs observe task-20260711-a1b2`. Exit 95 means the worker disappeared before
reaching the target. See [Recover a crashed agent](../how-to/recover-crashed-agent.md).
Exit 124 means the wait timed out. If the worker is still progressing, wait
again. Exit 125 means the molecule collapsed: the wait ends at once and prints
the recorded reason. Waiting again is pointless; review the reason and any
partial work.

To keep your shell free, you can background the wait
(`cs wait <id> --for completed &`); confirm `completed` with `cs observe`
before `cs done`.

If you want to watch it work while you wait, open a second terminal and run
`cs peek`, the fleet portal shown in the next tutorial.

## Step 4: Done

```sh
cs done task-20260711-a1b2
```

**Done** closes the loop. It merges the worker's branch back into `main`, kills
the tmux session, and removes the worktree. After it returns, the work is in your
main branch and nothing is left running.

`cs done` is the *only* verb that merges and tears down; a worker can finish its
own steps, but it cannot merge itself. That is a human's call, which is why you
run `cs done`; the worker cannot make that decision.

Confirm the loop is closed:

```sh
cs status
```

The molecule now shows as completed, and the ensemble has no running workers.

## What just happened

You ran one molecule through its whole life:

| Verb | What it did | State after |
|------|-------------|-------------|
| `cs nucleate` | Created the molecule from the `task-work` formula | pending |
| `cs tackle` | Spawned a worker to drive it | running |
| `cs wait` | Blocked until the worker finished its steps | completed |
| `cs done` | Merged the branch and cleaned up | completed + merged |

The molecule's full trace (every step, every commit) is on disk in
`.cosmon/state/`, and survives long after the worker's tmux pane is gone. That
on-disk trace is the whole point: see
[Crash recovery](../explanation/crash-recovery.md) for why a worker dying never
loses your work.

## Next

- Run several molecules at once and watch them live:
  [Running a fleet of agents](./first-fleet.md).
- Wire molecules into a dependency graph: [Composing a DAG](./first-dag.md).
- See every verb grouped by role: the
  [Molecule lifecycle reference](../reference/lifecycle.md).

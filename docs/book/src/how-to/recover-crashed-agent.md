# Recover a crashed agent

Start in the project that owns the molecule. Its state is on disk in
`.cosmon/state/`, so a crash does not lose it. Replace the example ID with
your own. Check the recorded state and the worker before starting a replacement.

## 1. Diagnose the interruption

```sh
cs health
cs observe task-20260711-a1b2
cs peek
```

`cs health` reports anomalies without changing state. A dead worker can leave
a molecule `Running`. A plain `cs patrol` scan reports stalled workers and
orphaned molecules but does not freeze or collapse a molecule.
Check the recorded worktree for uncommitted changes and inspect the last step
for effects that might already have happened.

## 2. Choose a recovery path

- **Live but idle.** Check the pane for a pending question. To nudge one worker,
  use `cs resume --agent <worker-id>`. Use the worker ID from the fleet.
- **Running with a dead tmux worker.** Confirm the session is dead. Check the
  adapter and model you intend to use before starting another paid turn.
  For example, to restart a Codex worker using the same model,
  set `model` to its original model ID and run the command below.
  `--force` can replace a live session, so do not use it to diagnose a slow worker.

  ```sh
  cs tackle task-20260711-a1b2 --force --adapter codex --model "${model:?Set the original model ID}"
  ```

- **Frozen with a dead session.** `cs resurrect <id>` starts a **Claude**
  worker. Use it only if you intend to launch Claude, the molecule has both
  `prompt.md` and `briefing.md` in its state directory, and the transport
  is not pinned to Exec. A frozen status alone does not guarantee these
  prerequisites. To resume a worker parked with `cs freeze`, see
  [`cs thaw`](../reference/lifecycle.md#cs-thaw), which takes a worker ID.
- **Blocked or abandoned.** To record a blocker on active work and
  freeze the molecule, use `cs stuck <id> --reason "..."`. To abandon it, use
  `cs collapse <id> --reason "..."` and record what happened to any partial work.

## 3. Check progress

Run `cs observe task-20260711-a1b2` again and check the current step.
For a tmux worker, select the molecule in `cs peek` and press `p` to inspect
the live pane. If the restart failed, read the diagnostic before retrying.

## See also

- [Crash recovery](../explanation/crash-recovery.md): what survives a restart.
- [The three regimes](../explanation/regimes.md): who is entitled to move a
  molecule forward.
- [Fleet commands](../reference/fleet.md) and [execution commands](../reference/execution.md).

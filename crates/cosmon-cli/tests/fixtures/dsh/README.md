# dsh `--json` run-event fixtures

Constructed by hand for issue #244 from the `--json` projection in DeepSeek
Harness 0.2.3-alpha.3 (`packages/bundle/headless/src/json-stream.ts`,
deepseek-harness commit `841f76d3`). They are not recordings of a live dsh
run: dsh was not installed and no provider quota was spent.

The fake `dsh` in `tests/dsh_pane.rs` prints a `session` event first, then one
of these files with `SID` replaced by the Session id.

- `turn.jsonl` — a completed turn: a tool call and result, two steps with
  usage (`totalTokens` present, no reasoning count), committed text.
- `quota.jsonl` — a turn refused for an exhausted balance (`QUOTA`, HTTP 402
  on the DeepSeek route): the step reports no usage sample, the turn and the
  run end in error.

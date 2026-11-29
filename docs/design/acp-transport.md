# Design note: an ACP transport for harnesses that ship the Agent Client Protocol

**Status:** proposal, no implementation. Answers the question of issue #257.
**Observed:** 2026-11-29. Every claim about a third party carries its source and
the date it was read; every claim about cosmon carries its file. Third-party
documentation and registries change, so re-read the sources before acting on a
version number.

## Question

Cosmon starts each worker in a tmux pane and learns its state by reading the
pane (`crates/cosmon-transport/src/readiness.rs`). Would a transport that runs
the harness as a subprocess speaking the Agent Client Protocol (ACP) over stdio
give cosmon typed readiness, completion and permission events, and remove some
of those pane heuristics? Which of the harnesses cosmon drives speak ACP, at
which versions, and where would such a transport sit in ADR-079's adapter
contract?

Neither `crates/` nor `docs/` mentioned ACP before this note.

## 1. Which harnesses cosmon drives speak ACP

Cosmon's built-in adapter names are listed in
`crates/cosmon-core/src/spawn_seam.rs` (`axes_for_built_in`, with test
assertions for `claude`, `aider`, `codex`, `opencode`, `agy` and `dsh`; the
in-process adapters `openai`, `anthropic`, `llama-cpp`, `llama` and `local` have
no external harness). Versions below are the ones installed on the machine that
produced this note, read with `--version` on 2026-11-29. ACP versions come from
the ACP registry snapshot
[`registry/v1/latest/registry.json`](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json)
(`last-modified` 2026-11-28 19:00 UTC, read 2026-11-29) and from the agents page
[agentclientprotocol.com/get-started/agents](https://agentclientprotocol.com/get-started/agents.md)
(read 2026-11-29).

| Cosmon adapter | Installed here | ACP status | Source |
|---|---|---|---|
| `claude` | Claude Code 2.1.332 | Not by the `claude` binary cosmon drives. The registry lists `claude-acp` 0.113.0, an adapter that "implements an ACP agent by using the official Claude Agent SDK". | registry entry `claude-acp`; [claude-agent-acp README](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/README.md), read 2026-11-29 |
| `codex` | codex-cli 0.172.0 | Not by the `codex` TUI. The registry lists `codex-acp` 2.12.1 (npm `@agentclientprotocol/codex-acp`); it "starts the Codex App Server, translates ACP requests into Codex operations". | registry entry `codex-acp`; [codex-acp README](https://github.com/agentclientprotocol/codex-acp/blob/main/README.md), read 2026-11-29 |
| `opencode` | opencode v2.2.5 | Native: `opencode acp` starts an ACP agent on stdio. Registry lists `opencode` 2.4.2 with `args: ["acp"]`. `opencode acp --help` on the installed v2.2.5 prints "Start an Agent Client Protocol server" (run locally 2026-11-29). | [opencode.ai/docs/acp](https://opencode.ai/docs/acp/), read 2026-11-29; registry entry `opencode` |
| `agy` | agy 1.5.19 | Unclear. The registry lists `antigravity-acp` 1.5.2, a separate download whose command is `./agy_acp_server.par`, not the `agy` CLI. Whether the `agy` binary itself speaks ACP was not checked. | registry entry `antigravity-acp` |
| `aider` | aider 0.86.2 | No ACP entry found on the agents page or in the registry. One open upstream issue asks for Zed support: [Aider-AI/aider#851](https://github.com/Aider-AI/aider/issues/851), read 2026-11-29 through the GitHub search API. | agents page; registry |
| `dsh` | not installed | No ACP entry found; not otherwise checked. | agents page; registry |

Two consequences follow from the table.

1. For `claude` and `codex`, "the harness speaks ACP" means a different program
   speaks it. `claude-agent-acp` drives the Claude Agent SDK and `codex-acp`
   drives the Codex App Server. Neither is the TUI process whose pane cosmon
   reads today. An ACP transport for these two is a new worker implementation
   behind the same vendor name, not a new wire for the existing one. Behaviour
   cosmon depends on in the TUI (trust prompt, `CLAUDE.md` handling, session
   JSONL read by `claudion`, settings, hooks) may or may not be reproduced by the
   SDK or App Server path. This was not measured.
2. Only `opencode` ships ACP in the binary cosmon already launches. It is the
   only candidate for a first spike without a second program in the chain.

The issue cites Barbaste et al., *Harness Engineering*
([arXiv:2609.00006](https://arxiv.org/abs/2609.00006), submitted 2026-07-15 per
the abstract page's `citation_date`) for "ACP ships in six of eleven". The
abstract page was read to confirm title and date. The paper's text, and the count
of six, were not read for this note.

ACP has two protocol versions in the public documentation. v1 negotiates
`protocolVersion: 1` in `initialize`; v2 is documented as a Preview
("ready to build on, and it is not frozen") and requires `protocolVersion: 2`
([migration guide](https://agentclientprotocol.com/protocol/v2/migration.md),
read 2026-11-29). Agents are expected to serve both and negotiate per
connection. Which version each registry entry negotiates was not measured.

## 2. What the protocol exposes that the pane does not

From the protocol pages read on 2026-11-29
([overview](https://agentclientprotocol.com/protocol/overview.md),
[prompt turn](https://agentclientprotocol.com/protocol/v1/prompt-turn.md),
[tool calls](https://agentclientprotocol.com/protocol/v1/tool-calls.md),
[security](https://agentclientprotocol.com/protocol/v1/security.md)), all v1
unless stated:

| Need | Pane today (cosmon) | ACP |
|---|---|---|
| Submission landed | Text pasted into the composer, then a submit keystroke; a dropped Enter leaves the brief stranded (`crates/cosmon-transport/src/briefing_delivery.rs`, issue #40) | `session/prompt` is a request with a response; the agent either accepts it or returns a JSON-RPC error |
| Turn finished | Inferred from the pane going back to a composer (`SessionStatus::Ready` after `Working`, `readiness.rs`) | v1: the `session/prompt` response carries a `stopReason` (`end_turn`, `max_tokens`, `max_turn_requests`, `refusal`, `cancelled`). v2: the response only acknowledges acceptance; completion and stop reason arrive in `state_update` notifications |
| Typed progress | Glyph and string matching (`markers::TOOL_USE`, `SPINNER_GLYPHS`, `INTERRUPT_HINT`), documented in `readiness.rs` as version-coupled to the TUI | `session/update` notifications: message and thought chunks, tool calls and their updates, plans, available commands, mode changes |
| Permission request | `SessionStatus::Blocked` from the strings `Do you want to proceed?` and `Esc to cancel` (`markers::TOOL_PERMISSION`, `YES_NO_PROMPT`); the answer is a keystroke | `session/request_permission`, a request from agent to client carrying a tool call and options of kind `allow_once`, `allow_always`, `reject_once`, `reject_always`; the client answers with an option id or `cancelled` |
| Cancellation | Escape or kill | `session/cancel` notification; the client must answer pending permission requests with `cancelled`; the agent must finish with stop reason `cancelled` |
| Usage | `claudion` parses Claude Code's session JSONL after the fact (`crates/claudion/src/lib.rs`) | `usage_update` with `used`, `size` and optional `cost`; stabilised 2026-06-05 (usage announcement, listed under Sources) |
| Process death | tmux `pane-died` hook | Not an ACP concept; the client owns the child process and sees EOF or exit status |

Things the pane gives that ACP does not:

- An operator can attach to the pane and type. `crates/cosmon-transport/src/agy.rs`
  documents this as a deliberate property ("the operator can type into the pane and
  `cs whisper` delivers a continuation", issue #240).
- Mid-turn input. The baseline protocol has no steering method; `codex-acp`
  offers a `_session/steering` extension (README, read 2026-11-29), which is
  adapter-specific.
- A dependable permission boundary. The security page states that "permission
  requests are advisory: the Agent performs its own operations and is responsible
  for honoring the user's decision", and that ACP does not sandbox the agent. A
  permission event is information, not enforcement.

Typed readiness is the weakest claim. ACP has no "ready" notification:
`initialize` and `session/new` succeeding is the readiness fact. That replaces
`classify_output` for startup, which is real, but it says nothing about the model
being reachable or authenticated beyond what the agent reports as an
`auth_required` error (OpenCode documents that behaviour on its ACP page).

## 3. Where a transport `acp` sits in cosmon

### What it replaces and what it does not

The pane heuristics in `readiness.rs` (`classify_output`, `detect_status`,
`wait_ready`, the per-harness `*_output_is_live` functions and probes) exist
because the pane is the only observable. For an ACP worker, readiness, turn end,
blocked-on-permission and cancellation come from messages. The probes for
that worker would not exist. The heuristics for the harnesses that stay on the
pane (`aider`, `agy`, `dsh`, and `claude`/`codex` if they keep the TUI path) stay
as they are; this is an additional transport, not a migration.

### ADR-079's four obligations

[ADR-079](../adr/079-worker-spawn-port-and-adapter-contract.md) §5 binds every
Adapter to four things. For an ACP Adapter:

1. **Reads `briefing.md`.** The client sends the briefing as the content of
   `session/prompt`. ADR-079 §5a requires delivery "without elision, weakening,
   or hidden override", and the briefing is sealed
   (`MoleculeData.briefing_seals`). The Adapter has to send the sealed bytes
   verbatim and record a receipt, as `briefing_receipt.rs` does for panes. ACP
   makes the receipt easier (the request completed) but does not remove the need
   to compare the delivered bytes with the seal.
2. **Writable `MOLECULE_DIR`.** `session/new` takes a working directory, and
   the OpenCode and `codex-acp` documentation both mention additional workspace
   directories. The writable-root set that `claude.rs` computes
   (`writable_roots`) would be passed there. All paths in ACP must be absolute
   (overview page). Whether each harness enforces the extra directories as a
   write boundary was not tested.
3. **Runs in the worktree with `cs` on PATH.** The Adapter spawns the ACP
   subprocess with the worktree as cwd and the environment `cs tackle` assembles
   (for `claude` workers, `crates/cosmon-cli/src/tackle_env.rs` shows how it is
   propagated). Unchanged in kind. Invariant §3e
   (workers use the `cs` CLI, not MCP) is not affected: ACP lets a client offer
   MCP servers to the agent, and cosmon would offer none.
4. **Eventually terminates, idempotently.** ACP has no process-termination
   method. `session/cancel` ends a turn, not the agent. Termination is the
   client closing stdin and killing the process group. `worker_supervisor.rs`
   already implements one waiting parent per launch with `SIGTERM` then `SIGKILL`
   on the group, behind `WorkerControlPort`, so the primitive exists.

ADR-119 adds a fifth obligation, a five-class exit contract. ACP's
`stopReason` and JSON-RPC errors map onto it more directly than a pane does,
for example `refusal` and `auth_required` versus `max_tokens` and `cancelled`.
The mapping table belongs in the implementing ADR, not here, because the
classes are defined there.

### Supervision mode and the process owner

`SupervisionMode` (`crates/cosmon-core/src/spawn_seam.rs`) has two variants:
`TmuxPane` (the `pane-died` hook supervises) and `InProcess` (the agent-loop
return supervises). An ACP subprocess is neither: there is no pane, and the
agent loop is not in `cs tackle`'s address space. ADR-101 made supervision a
type on the validated adapter name, so a third variant is the type-level
expression of the change and needs an ADR before code.

The larger consequence is who holds the pipe. A pane survives `cs tackle`
returning because tmux owns the process. An ACP client must stay alive for the
whole session to read notifications and answer permission requests. So an `acp`
worker needs a long-lived client process per worker, which is a resident
component, not a function call from `cs tackle`. Whether that is the
`worker_supervisor.rs` parent extended with a JSON-RPC loop, or a separate
process, is the main design decision. ADR-016 reserves the word *runtime* for
the Resident Runtime; the note uses "client process" to avoid it.

### Permission requests and the ADR-075 envelope

Today clearance is a launch-time flag set: `claude.rs` maps `Clearance` to a
`--permission-mode` (`permission_mode: clearance.into()`). With ACP the agent
asks per tool call and cosmon must answer. The answer has to be derived from the
ADR-075 envelope inherited at `cs tackle`, never improvised in the Adapter
(ADR-079 §4: the Port "does not synthesise authority of its own"). The safe
default is `reject_once` or `cancelled` for anything the envelope does not
name. Because permission requests are advisory, the launch-time restriction
(sandbox, flags, egress policy) stays necessary; the per-call answer is an
additional audit record, not a replacement.

### Port contract and the I/O-free core

The domain core is I/O-free (`docs/architectural-invariants.md`, `CLAUDE.md`).
JSON-RPC framing, the child process and the stdio pipes belong in
`cosmon-transport`. What crosses into the core is a closed typed value, for
example a liveness or turn-state enum like `Liveness` and `SessionStatus`, so
the core never sees an ACP message. This is the same split as
`LiveProbe` today. `THESIS.md` ("Transport and Cognition") places spawning,
routing and health checking on the transport side; ACP stays on that side. The
agent's messages are cognition output and are persisted, not interpreted.

Whether ACP agent-to-client requests count as an ingress binding in the sense
of invariant §8j is not decided here; the ADR should answer it after reading the
invariant against the permission flow.

## 4. Risks

- **Same name, different worker.** `claude` and `codex` over ACP run the Agent
  SDK and the Codex App Server. If they were registered under the existing
  adapter names, events and cost records would mix two behaviours (compare the
  ADR-099 invariant `adapter_selected == worker_spawned`, cited in
  `crates/cosmon-transport/src/spawn.rs`). They need distinct adapter names.
- **Version coupling moves, it does not vanish.** The pane parsers break when a
  TUI redraws (`readiness.rs` documents this for Claude Code 2.1.220). ACP
  breaks when an adapter or protocol version changes: v2 changes where turn
  completion is reported, and the registry versions in section 1 move weekly.
  Cosmon would need a version pin and a conformance fixture per harness, as
  `codex.rs` and `dsh.rs` do for their own pins.
- **Loss of the attachable pane.** Operators and `cs whisper` use the pane.
  An ACP worker has no screen to attach to, so the observation surfaces
  (`cs peek`, cockpit) would need a rendering of the update stream.
- **Advisory permissions.** A client that answers `allow_once` has not
  contained the agent. The security page says so explicitly.
- **Auth.** ACP agents authenticate through their own flows (OpenCode offers
  `opencode-login`; `codex-acp` lists ChatGPT, API key and custom gateway).
  A headless worker cannot complete a terminal login. This interacts with the
  fleet's credential rules for Codex and Claude and was not examined.
- **Lock-in to one client library.** No ACP client library was evaluated.
  Writing the JSON-RPC client in `cosmon-transport` costs dependencies that
  must go in the root `Cargo.toml`; using a published crate is a supply-chain
  decision.

## 5. Recommended smallest increment

A measurement, not an adapter. Nothing is added to the spawn path.

Write a test-only ACP client (an example or an ignored integration test in
`cosmon-transport`, no change to `cs`) that launches `opencode acp` in a scratch
directory, performs `initialize`, `session/new` and one `session/prompt` with a
fixed one-line task, and records the full message stream to a fixture. It then
answers three questions with data:

1. Which `protocolVersion` does installed OpenCode negotiate, and what
   `agentCapabilities` does it advertise?
2. Does the stream contain, for a prompt that triggers a tool call that needs
   permission, a `session/request_permission` request, and does
   `session/cancel` end the turn with stop reason `cancelled`?
3. Does `usage_update` arrive, and with what fields?

If the answers are yes, the next plan is an ADR for the third `SupervisionMode`
variant and the client-process owner, then a `LiveProbe`-shaped read of the
stream. If OpenCode's ACP surface is thinner than its documentation, the note's
case is weaker than section 2 suggests and the work stops there. The same spike
repeated against `codex-acp` and `claude-agent-acp` would measure the "same name,
different worker" risk directly, but needs Node and credentials and belongs in
a second increment.

## 6. Not verified

- The count of six ACP harnesses among eleven in arXiv:2609.00006.
- Whether the `agy` binary speaks ACP, and whether `dsh` does.
- The `protocolVersion` each registry agent negotiates, and the behaviour of any
  agent beyond what its documentation or README states. No ACP session was run.
- Whether `opencode acp` on installed v2.2.5 behaves as its current
  documentation describes; only `--help` was run.
- Parity between the TUI and the SDK or App Server paths for `claude` and
  `codex`.

## Sources (read 2026-11-29)

- ACP overview, v1 prompt turn, tool calls, security, initialization, and v2
  migration: <https://agentclientprotocol.com/protocol/overview.md>,
  <https://agentclientprotocol.com/protocol/v1/prompt-turn.md>,
  <https://agentclientprotocol.com/protocol/v1/tool-calls.md>,
  <https://agentclientprotocol.com/protocol/v1/security.md>,
  <https://agentclientprotocol.com/protocol/v1/initialization.md>,
  <https://agentclientprotocol.com/protocol/v2/migration.md>
- ACP announcement that `usage_update` is stable (published 2026-06-05), page
  `announcements/session-usage-stabilized.md` on agentclientprotocol.com
- Agents page and registry:
  <https://agentclientprotocol.com/get-started/agents.md>,
  <https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json>
- Adapters: <https://github.com/agentclientprotocol/claude-agent-acp>,
  <https://github.com/agentclientprotocol/codex-acp>
- OpenCode ACP: <https://opencode.ai/docs/acp/>
- Aider issue: <https://github.com/Aider-AI/aider/issues/851>
- Harness study: <https://arxiv.org/abs/2609.00006>

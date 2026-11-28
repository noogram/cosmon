# API ↔ CLI coverage audit

**Status:** v0 (snapshot of 2026-04-27) — companion to
[ADR-080](../adr/080-remote-pilot-port-https-oidc.md).

This document is the canonical registry of every user-facing `cs` verb
and its **Remote Pilot Port** (RPP, the `cosmon-rpp-adapter` HTTPS+JWT
ingress) exposure. It is the audit instrument for invariant
[`§8p` — *API surface ⊊ CLI surface (subset strict)*](../architectural-invariants.md#8p-api-surface-cli-surface-proposed--adr-080).

**Read this file like a coverage report.** Most rows are `NO` —
that is the point. §8p is a *subset strict*: the RPP exposes a
deliberately small set of network-reachable verbs, and every other
CLI verb stays reachable only from the operator's keyboard or from
inside a worker's worktree. The reverse rule (every CLI verb has a
UI counterpart) is [`§8l` (UX ↔ CLI parity)](ux-cli-parity-audit.md)
— a **different** invariant for a **different** surface.

> **Recallic.** §8l is a *bijection* (CLI ↔ UX). §8p is a *subset*
> (CLI ⊋ API). Same alphabet, opposite asymmetry. ADR-080 §4.1.

---

## How this guide relates to its siblings

| File | Surface | Invariant | Relationship |
|---|---|---|---|
| [`docs/guides/ux-cli-parity-audit.md`](ux-cli-parity-audit.md) | CLI ↔ pilot apps | §8l (bijection) | every row has a UI counterpart, even if `❌ TBD` |
| **this file** (`api-cli-coverage.md`) | CLI ↔ RPP | §8p (subset strict) | most rows are `NO`, by design |
| [`crates/cosmon-rpp-adapter/openapi/v1.yaml`](../../crates/cosmon-rpp-adapter/openapi/v1.yaml) | RPP wire format | ADR-080 §4 | hand-written; lands with V0 |

The three artifacts are kept in sync by the CI gate (see *§ Drift
test*, below). A PR that adds a CLI verb without updating this guide,
or adds an RPP route without updating either this guide or the
freeze snapshot, fails the gate.

### Observer binding preset

A read-only dashboard grant is the existing four-scope bundle
`cosmon:molecule:read`, `cosmon:artifact:read`, `cosmon:worker:read`, and
`cosmon:events:subscribe`. It can list and read molecules, poll status, read
artifacts, and resume the durable ledger. Add `cosmon:logs:subscribe` only when
the dashboard must read worker transcripts. The bundle does not include
`cosmon:world:observe`: that scope writes into an avatar perception log and is
not an observation grant.

---

## Audit table

Legend for the **Exposed via API?** column:

| Symbol | Meaning |
|---|---|
| `V0` | currently shipped in the V0 RPP (axum route exists in `cosmon-rpp-adapter`). |
| `V0 (TBD)` | planned for V0 but not yet shipped on this branch. Promotion to `V0` is the PR that lands the axum route. |
| `V1` | currently shipped in the V1 RPP (V1 mutations land 12–23 May 2026 — ADR-080 §10.2). |
| `V1 (TBD)` | candidate for V1; re-evaluate when V1 mutations stabilise. |
| `V2 (TBD)` | candidate for V2; conditional on tenant_auditor-track-A friction (ADR-080 §10.3). |
| `NO` | not exposed; reason in the rightmost column. Adding a route requires a successor ADR. |
| `**NO (NEVER)**` | structurally never exposable (operator-only or worker-only verb, ADR-080 §5.1). |

A `**NO (NEVER)**` verb is refused **twice**: the adapter will not route
to it (`OPERATOR_ONLY_VERBS` in `cosmon-rpp-adapter::admission`), and `cs`
itself refuses to run it under the request envelope
`COSMON_API_REQUEST=1`, at parse time, with exit code 17
(`cosmon_core::api_envelope`, ADR-080 §3.5 / §3.5.1). The second lock
existed only on paper until 2026-09-01; a mis-wired route used to
traverse the whole defence. Since issue #54 U6 the adapter itself spawns
no `cs` at all (ADR-080 §3.5.3) — every route is a typed library call
where an operator-only verb cannot be expressed; the parse-time lock
stays armed for any residual producer of the marker.

Verbs are ordered roughly by lifecycle: capture → nucleate → observe →
advance → terminate → infrastructure → introspection.

| `cs` verb | Exposed via API? | API path | Reason if not exposed (or notes) |
|---|---|---|---|
| `cs spark` | NO | — | Pilot-session inbox gesture; routes via `cs nucleate spark` internally. No demonstrated remote use case. |
| `cs drop` | NO | — | Pilot-session interne (ADR-073). No demonstrated external need. |
| `cs listen` | NO | — | Local voice→whisper.cpp→`cs nucleate spark` MVP. Hardware-bound, not a remote act. |
| `cs ask` | NO | — | Local-shell developer aid; no tenant_auditor use case. `--execute` refuses to dispatch while `~/.cosmon/ask.off` or `~/.cosmon/stand-down.lock` exists (issue #108). |
| `cs pilot` | NO | — | Interactive cognitive-pilot REPL over a client-side model (`task-20260531-c3f6`, ADR-115). `cs pilot --remote` (increment 2, `task-20260601-4997`) is a *second* `cosmon-ops-tools` backend over `cosmon-rpp-adapter`: it **reuses** the existing `GET /v1/molecules/:id` (observe), `GET /v1/molecules` (ensemble), `POST /v1/molecules` (nucleate), `POST /v1/molecules/:id/tackle` (tackle) §8p routes — **it adds no new route**, so the freeze test is unchanged. `peek` is absent remotely (no RPP route); `done`/`evolve`/`complete` are never on the wire (§5). The REPL itself is never an HTTP verb. |
| `cs nucleate` | V0 | `POST /v1/molecules` | V1-mutation cut promoted into V0 (T-V1-MUTATIONS-NUCLEATE 2026-05-04 — tenant_auditor peut donner une mission). Read-write subset; `cs tackle` was promoted at V2 and `cs done` at V1 (issue #51, ADR-080 §5.4). The durable pins `--adapter` and `--base` (issue #69: the integration base stamped at birth, validated against the operator's local branches) are **not** on the wire — a tenant sees no repository and does not choose where work lands; both are allowlisted in `cosmon-thin-cli`'s flag parity with that reason. The local worker-only `COSMON_PARENT_MOL_ID` auto-link is also not wire state: it is synthesized only when the inherited parent exists in the target galaxy; explicit local edge flags stay strict. `--protect` (issue #94: reference inputs the worker must not modify, enforced by `cs done`) is not on the wire either, for the same reason: a tenant names no repository path. It is also deliberately refused with `--from`: declaration files have no per-molecule protected-path field, so accepting the combination would discard an operator safety requirement. |
| `cs observe` | V0 | `GET /v1/molecules/:id` | The first V0 route (ADR-080 §10.1, T-RPP-V0). The shared projection carries persisted `base_branch` when present and the server-computed `branch` (persisted `originating_branch`, else `feat/<id>`), so CLI and RPP consumers use one rule. Its `api_tokens` field is populated after RPP harvest from an observed, lower-bound provider-transcript snapshot; it is absent before harvest or when no attributable transcript exists, and is not billing evidence. Now joined by `POST /v1/molecules` for the V1-mutation cut. |
| `cs ensemble` | V1 | `GET /v1/molecules` | List view; ordered by `(created_at, id)`, with opt-in paging (`limit` at most 200 and an opaque `cursor`), a weak collection `ETag`, and a `ledger_cursor` watermark. The state-only row includes phase, timestamps, kind, fleet, typed links, integration facts and base branch; token, model and energy folds stay on the single-molecule read. The local `cs --json ensemble` machine projection carries the same additive state facts. The route landed in the V1-mutation cut (`task-20260504-af6b`, 2026-05-04) alongside nucleate. The local CLI's live worker-energy columns remain local, as does `--cluster` host observation: a remote tenant reads molecules, not the operator's machine. |
| `cs inbox` | NO (V1 TBD) | — | Subset of `cs ensemble --tag temp:hot`; re-evaluate V1 if tenant_auditor asks. |
| `cs work` | PARTIAL | `GET /v1/work/{owner}`, `POST /v1/work/{owner}/messages`, `GET /v1/work/{owner}/inbox`, `POST /v1/work/{owner}/inbox`, `POST /v1/work/{owner}/messages/{key}/ack` | W4 (issue #147): remote `work list/send/inbox/ack` uses explicit attachment proof and a binding-derived seat. W-LIST preserves roster visibility and returns message metadata only when the admitted seat sent or received the message; it has no owner or unrelated-member exception. Filter messages before pagination; offset/limit page independently sorted seats and visible messages, and `next_offset` continues while either the unchanged roster count or visible message count has more entries. Each visible message has derived `delivery_state` (`pending` or `exhausted`). Exhaustion uses the envelope's frozen attempt maximum per adapter, not summed counts, and remains visible after ack or expiry. Local `cs work list` requires current member identity even with an explicit owner and is limited to that member's declared work and sent or received messages, without payload. Peek is read-only; pull records bounded delivery observations. Send and acknowledgment are advisory writes; ack remains idempotent and does not reopen delivery. Declaration, binding provisioning and revocation stay host-local. Work scopes confer no lifecycle, worker or lease authority; session routes remain W7. |
| `cs init` | NO | — | Bootstrap of a new galaxy; operator-only, hardware/filesystem-bound. |
| `cs trust` | NO | — | Per-repo, human trust grant for repo-supplied shell (B5, RCE-by-clone). The `direnv allow` of cosmon; a local operator gesture recorded outside the repo. Never on the wire — a remote tenant granting trust would defeat the gate. |
| `cs tackle` | V1 | `POST /v1/molecules/:id/tackle` | Operator → propelled, shipped 2026-05-12 (`task-20260512-c6de`); scopes `cosmon:molecule:write` **and** `cosmon:worker:spawn`, because it burns Anthropic credit. The row read `V1 (TBD)` at `POST /v1/molecules/:id/transitions` — a generic transition endpoint that was never built — for four months after the real route went live; corrected 2026-09-22 (`task-20260922-45cd`). Its local `--force` is a boolean session-reclaim and respawn request, not a value-bearing remote mode; issue #89 additionally pins the local pre-spawn refusal for a decidably incoherent named-vendor adapter/model pair, while unknown/self-hosted pairs remain opaque. For a refused `local` adapter, both surfaces lead with configuring an already-running OpenAI-compatible server and link the local-model guide; neither tells a pilot to start a server or download a model without asking the user. The `--harness <KEY>=<VALUE>` flag (ADR-177 / issue #65) has **no wire counterpart** and is not a gap: the RPP tackle route dispatches through the in-process executor, whose `DispatchPin::harness` carries the run's rung-1 directive when the embedder sets one — the tenant HTTP route does not, so every remote dispatch resolves harness settings from the executing step's own `[steps.harness]` pin alone (rung 2). Since COSMON-DEV #75 that pin **is carried** to codex and claude, its native override channels; it is refused, not silently dropped, only for an adapter with no channel at all — `501 tackle_unsupported_harness`, a label distinct from `tackle_unsupported_step` because the remedy differs (drop the pin or change the adapter, versus wait for the U6 cut-over). Exposing the flag remotely would mean minting a wire vocabulary for a map cosmon deliberately does not interpret; that needs its own decision, not a pass-through. `--reclaim-derived` (the pre-spawn disk-pressure check, ADR-178 / issue #61) is likewise cs-only and allowlisted in `crates/cosmon-thin-cli/tests/cli-flag-allowlist.toml`: it reclaims bytes in a local `.worktrees/` tree a remote tenant does not have. |
| `cs evolve` | V1 | `POST /v1/molecules/:id/evolve` | Advance a molecule past its current formula step with `--evidence`. Left the closed list on 2026-10-28 (ADR-080 §5.6, pilot plan 0001 lot E1, requested by Leanear): the route calls `cosmon_state::ops::evolve`, an operation over the molecule that touches no worker process. A step that declares a shell verification command is refused `501 evolve_unsupported_step`; the auto-commit, inline gate step and bootstrap seal of the local verb are not run. Scope `cosmon:molecule:write`. `cs complete` stays NEVER. |
| `cs complete` | NO | — | Worker-internal (CLAUDE.md *Command perimeters*; ADR-080 §5.1). NEVER exposed. |
| `cs collapse` | V1 | `POST /v1/molecules/:id/collapse` | Terminal transition, shipped in the T-CST-EXPAND cut (`task-20260504-af6b`, 2026-05-04). The row named `POST /v1/molecules/:id/transitions` (`transition=collapse`) — a *design* for a generic transition endpoint that was never built; each transition got its own path instead. Corrected 2026-09-22 (`task-20260922-45cd`) when the drift gate started reading the real route set. |
| `cs collapse --key --expect-status --expect-revision` | V1 | `PUT /v1/molecules/:id/collapse-receipts/:key` | Nine-outcome ADR-187 contract. Strict keyed body; verified JWT actor and tenant lease guard. No old-server fallback. |
| `cs collapse-receipt` | V1 | `GET /v1/molecules/:id/collapse-receipts/:key` | Tenant-scoped lock-free durable lookup (issue #207 B2, ADR-187); read or write scope required before key lookup. |
| `cs decay` | V1 | `POST /v1/molecules/:id/decay` | Decomposition: an idea, issue or deliberation completes and one product molecule is nucleated from the named formula. Calls `cosmon_state::ops::decay`, the operation `cs decay` calls. The wire creates exactly one product, which is all the f4e1 guard lets `cs decay` create (`--count` above one would make byte-identical children), so `--count` and `--chain` have no wire counterpart; `--blocks` is `blocks`. Every refusal is checked before the first write (a missing `blocks` target no longer leaves the product behind, for `cs` too). Scope `cosmon:molecule:write`; bounded as `POST /v1/molecules` (nucleate) is, which is by the admission every route crosses and by nothing of its own. Pilot plan 0001 lot E2 (2026-10-28), requested by Leanear. |
| `cs merge` | V1 | `POST /v1/molecules/merge` | Synthesis: the sources complete and one synthesis molecule is nucleated, carrying their variables. Calls `cosmon_state::ops::merge`. All or nothing: every source is looked up in the caller's own tenant before anything is written; a source the tenant does not hold (nonexistent, or another binding's) refuses the whole merge with the `404 not_found` a nonexistent molecule gets, with no identifier in it, and writes nothing (no synthesis, no source change, no event). A held source whose kind cannot merge is named (`409 source_not_mergeable`). Scope `cosmon:molecule:write`; bounded as nucleate is. Pilot plan 0001 lot E2 (2026-10-28). |
| `cs transform` | V1 | `POST /v1/molecules/:id/transform` | Kind change along an edge of the kind graph; the molecule keeps its identity. Calls `cosmon_state::ops::transform`. Scope `cosmon:molecule:write`. Pilot plan 0001 lot E2 (2026-10-28). |
| `cs done` | V1 | `POST /v1/molecules/:id/done` | One synchronous lifecycle and integration transaction via the shared library (ADR-080 §5.4, ADR-176). An absent `remote` setting preserves legacy behavior: `required = true` needs write or harvest scope plus a valid seal, while `required = false` stays disabled. Explicit `scoped` and `sealed` profiles require the binding-granted `cosmon:molecule:harvest` scope; `sealed` also needs an installed operator-signed grant. The scope is rechecked at the effect boundary (OQ-1), and a bearer claim alone cannot supply it. Explicit profiles refuse `force`, `skip_pre_done_hook`, and `deploy_off_trunk` until exact-override ratification exists; legacy option parity remains. `reason` is mandatory on the wire. Auto-propel additionally requires spawn scope; after a conflict, a remote attempt refuses the retry so a fresh admission and gate pass can cover the repaired head. A 200 may report `merged: false`; an explicitly selected `cs` binary effect refuses `harvest_effect_unsupported`. See the [remote harvest contract](../specs/remote-harvest-contract.md). |
| `cs land-train` | **NO (NEVER)** | — | Operator-only, for the reason `cs stitch` is: it moves the trunk for several molecules at once. It fast-forwards the base to an operator-built, operator-gated train under the trunk lock, by compare-and-swap, after checking the train's shape, its members and the shell surface, then closes each member through `cs done --expect-head` (ADR-190 D3). The members' own closures stay reachable remotely through `POST /v1/molecules/:id/done`. |
| `cs stitch` | **NO (NEVER)** | — | Operator-only (ADR-110 single-writer-trunk). Merges a mission's DAG closure onto `main` in topological order under the trunk lock — the canonical trunk writer. A trunk-writing gesture over a *mission's whole DAG closure*, which is what keeps it operator-only where `cs done` — a single molecule's own last lifecycle step — is not (ADR-080 §5.4, 2026-09-07). ADR-080 §5.1. |
| `cs gates` | **NO (NEVER)** | — | Operator-only (ADR-190 D1). `cs gates slot` runs a command while holding a machine-local gate slot — a kernel `flock` on a file under the main checkout's state directory, held by the running process; a tenant over HTTP has no such process or filesystem to hold it on. Same operator-side family as `cs run` and `cs stitch`. |
| `cs stuck` | V1 | `POST /v1/molecules/:id/stuck` | Records a blocker on a molecule the tenant owns — shipped in the T-CST-EXPAND cut (`task-20260504-af6b`, 2026-05-04), i.e. the V1 mutations the row was waiting to see stabilise. Corrected 2026-09-22 (`task-20260922-45cd`). |
| `cs await-operator` | NO | — | Worker-internal block-on-operator (ADR-123). Emitted by a live worker inside its worktree at an irreversibility boundary; same NEVER-on-the-wire class as `cs evolve` / `cs complete`. No remote use case. |
| `cs freeze` | V1 | `POST /v1/molecules/:id/freeze` | Suspend or resume one molecule — the **fusion route** (`task-20260522-b538`, 2026-05-22): the `state` field in the body dispatches between `ops::freeze` (`"frozen"`) and `ops::thaw` (`"active"`), which is why `cs thaw` below names the same path. The row read `NO — infrastructure operation, ADR-080 §5.1` for four months after the route shipped; §5.1 governs the *worker process* gestures (`cs kill`, `cs resurrect`, `cs teardown`), not pausing a molecule's own lifecycle, which is the tenant's to pause. Corrected 2026-09-22 (`task-20260922-45cd`). |
| `cs thaw` | V1 | `POST /v1/molecules/:id/freeze` (`state=active`) | Resume a frozen molecule. Same route as `cs freeze` by construction — the standalone `POST /v1/molecules/:id/thaw` was **removed** in v1.0.0-rc and answers `410 Gone` with a pointer to the fused form (`thaw_gone_handler`). Two client verbs, one wire operation, one body field; the surface canon carries one line. Corrected 2026-09-22 (`task-20260922-45cd`). |
| `cs resume` | NO | — | Resume an Inert worker (alias of `cs tackle --resume`); operator-driven. |
| `cs claim` | NO | — | Pilot claims a molecule; the runtime defers to the human until it is released. Operator/pilot coordination gesture, not a remote act. |
| `cs release` | NO | — | Releases a pilot claim, returning the molecule to the runtime frontier. Mirror of `cs claim`; operator/pilot-driven. |
| `cs resurrect` | V1 | `POST /v1/molecules/:id/resurrect` | Revive a `Frozen` wreck with a fresh worker (`dry_run` composes the prompt only). Shared preconditions and record (`cosmon_runtime::resurrect`) and the library executor `tackle` spawns through. Bounded like `tackle`: `cosmon:molecule:write` AND `cosmon:worker:spawn`, and the per-noyau live-worker ceiling (`429 tackle_ceiling`). Pilot plan 0001 lot E1 (2026-10-28). |
| `cs teardown` | NO | — | Infrastructure teardown; operator-only. |
| `cs purge` | **NO (NEVER)** | — | Destroys cosmon state. Catastrophic, irreversible. Operator-only by definition. ADR-080 §5.1. Its `--worktrees` reclamation pass and `--dry-run` (issue 61) add no route and change nothing here: the pass acquires a local `flock` and deletes local build output, which a remote tenant has neither of. It removes no worktree under any flag ([ADR-178](../adr/178-no-automatic-path-removes-a-worktree.md)). |
| `cs prime` | V1 | `GET /v1/molecules/:id/prime` | Re-inject the current step context of a live molecule: a READ returning what `cs prime` prints (`reminder`) and its structure (`context`). A terminal molecule answers `terminal: true`. Scope `cosmon:molecule:read`. Pilot plan 0001 lot E1 (2026-10-28). The help text previously described a config self-check the code never did; it was corrected in the same change. |
| `cs migrate` | NO | — | Schema/state migration; operator-only. |
| `cs harvest` | NO | — | Scheduler-only (cron-driven); not a remote act. |
| `cs worker-supervise` | NO | — | Hidden local transport helper invoked by `cs tackle`: waits for its direct child and publishes a launch-bound receipt using the local claim, cwd and terminal. No RPP route; callers dispatch through `cs tackle`. |
| `cs agy-pane` | NO | — | Hidden pane driver of an agy worker, run inside its tmux pane by `cs tackle --adapter agy`: forwards terminal lines to agy as turns, appends the receipt, renders the pane, exits with agy's status (#240). No remote act; callers dispatch through `cs tackle` and steer with `cs whisper`. |
| `cs dsh-pane` | NO | — | Hidden pane driver of a dsh worker, run inside its tmux pane by `cs tackle --adapter dsh`: runs one headless dsh run per turn, resuming the first run's dsh Session for each terminal line, appends the receipt, renders the pane, exits with dsh's status (#244). No remote act; callers dispatch through `cs tackle` and steer with `cs whisper`. |
| `cs collaboration` | NO | — | Host-local provisioning, inspection and revocation of collaboration bindings (issue #147 W2). A request must never create, widen or revoke its own binding, so no route will expose it; the bindings are consumed by the W4/W7 collaboration routes. |
| `cs harvest-authority` | NO | — | Local parent command; configure, status, challenge and import have separate classifications and routes below. |
| `cs harvest-authority configure` | ADMIN | `PUT /v1/admin/noyaux/{noyau}/harvest-authority` | Local root recovery uses `--local-reset` and leaves a durable record; API rotation needs the current-key signature in addition to the host admin credential. No tenant scope can administer trust. |
| `cs harvest-authority status` | V1 | `GET /v1/harvest/status` | Tenant status requires read or harvest scope and reports effective policy and provenance. |
| `cs harvest-authority challenge` | V1 | `POST /v1/harvest/challenge` | Builds current canonical grant bytes, without signing or installation. |
| `cs harvest-authority import` | V1 | `POST /v1/harvest/grants` | Verifies an external signature against current locked facts and installs without spending. |
| `cs reconcile` | **NO (NEVER)** | — | Idempotent projection across STATUS.md, ISSUES.md, GitHub Issues. Long-running. Not a human act on the network — operator only. ADR-080 §5.1. |
| `cs project` | NO | — | Alias of `cs reconcile`; same answer. |
| `cs verify` | NO (V2 candidate) | (TBD) `GET /v1/molecules/:id/verify` | Read-only seal audit; conditional V2 exposure if turing's oracle-side-channel constraints met (ADR-080 §5.3). |
| `cs verify-trace` | NO | — | Local audit tool; not a remote act. |
| `cs verify-graph` | NO | — | Read-only Tarjan SCC check on a typed-relation subgraph (substrate primitive, task-20260509-75cc). Local audit; the operator runs it before adding new typed relations or in CI. No remote use case. |
| `cs paths` | NO | — | Pure projection of the `cosmon_core::paths::CosmonPath` write-path taxonomy (B7 collapse, `task-20260607-7f58`). Reads nothing, keeps no on-disk index; local audit/generator surface (gitignore stanza, ADR-030 archive manifest). No remote act. |
| `cs spec-audit` | NO | — | Local audit tool. |
| `cs validate` | NO | — | Deliberate heavyweight project-milestone gate; local audit, operator-run. No remote use case. |
| `cs release-audit` | NO | — | Local release-tooling drift detector (dry-run analogue of `reconcile --check`). **Legacy** live-tree analogue of the retired `release-resync` chain (idea-20260531-dc7c); under the one-repo model (ADR-133) the membrane referee is the exogenous `scripts/artifact-map-audit.py` + `scripts/release-checklist.sh`, not this command. No remote act. |
| `cs status` | PARTIAL | `GET /v1/molecules/:id/status` | The DAG-wide pulse stays local — it is a view over the operator's whole galaxy, not one tenant's molecules. The **one-molecule** form `cs status <id>` (issue #51 follow-up, task-20260907-b25f) *is* exposed: status, phase, `updated_at`, terminal, from `state.json` alone, with a weak `ETag` and a bodiless `304`. It exists so a client can implement `wait` by polling something cheap; both sides project `cosmon_state::ops::molecule_status`, so the local and remote answers cannot diverge. The DAG-wide form additionally carries staleness — backlog age (`backlog.count` / `stale` / `oldest_id`, the `cosmon_core::staleness` arithmetic `cs peek` also renders), reconcile freshness as a field of its own beside the hash tick, and an unresolved-branch delta against a local sample. Its `contributions` rows classify molecule branches from existing lifecycle state as `active`, `retained-audited`, or `unresolved`; only the last class counts against `hygiene.clean`, while human output names every unresolved row and shows retained dispositions. These are facts about the operator's galaxy and its working copy, so none of them is route-bound, as is the `kill_switches` array (which `~/.cosmon/` switch files are active, issue #108) — a fact about the operator's machine. A pilot-lease mission is excluded from every backlog counter; `molecules.alive` is unchanged for existing readers and `molecules.alive_excluding_leases` is the honest one. |
| `cs tag` | V1 | `POST /v1/molecules/:id/tags` | V1-mutation cut promoted in T-CST-V0 (`task-20260504-f0f4`, 2026-05-04). Required scope: `cosmon:molecule:write`. Wired into the `cs-thin` mechanical client alongside `observe` and `nucleate`. |
| `cs terminal` | NO | — | Client integrations v1 is host-local: exact project/fleet/process witnesses, kernel launch fingerprints and an output-only tmux control view in a local PTY. No remote attach route or cs-thin verb is introduced; remote logs/session reads remain separate capabilities. ADR-080 §8p strict subset. |
| `cs tail` | NO | — | Local log tail. Its remote analogue **exists** and is not this row: `GET /v1/molecules/{id}/logs` (`task-20260523-ad25`, 2026-05-23) SSE-tails the worker's live tmux pane under `cosmon:logs:subscribe` with live admission rechecks, and `GET /v1/molecules/{id}/session` reads the same thread after the worker exits. Both are *adapter-only* — they have no `cs` verb and participate in no §8p bijection — so `cs tail` itself stays local. The row previously said the SSE alternative was "V2", eight months after it shipped; corrected 2026-09-22 (`task-20260922-45cd`). |
| `cs tokens` | NO | — | Read-only IFBDD aggregator over the local `tokens.jsonl` sink (T-V1-IFBDD-METER). Per-molecule transcript totals are already exposed through `GET /v1/molecules/:id`; no tenant aggregate route is added. Re-evaluate only if the partner needs a total that cannot be reconstructed from molecule reads. |
| `cs note` | NO (V1 TBD) | — | Append-only molecule note; re-evaluate at V1 if tenant_auditor asks. |
| `cs deps` | V1 | `GET /v1/molecules/:id/deps` | Blocking, lineage and citation links, direct or `?transitive=true`. Cross-galaxy links are listed and not resolved. Scope `cosmon:molecule:read`. Pilot plan 0001 lot E1 (2026-10-28). |
| `cs mission` | NO | — | Read-only DAG view joining the ledger's blocked_by edges to completion merge commits (delib-20260720-cff4 Phase 1). Local git+ledger read; the payload it renders is already covered by `GET /v1/molecules/:id`. |
| `cs sync` | NO | — | Worktree-side base-sync (`git merge main`) stamping a `Base-Sync` trailer (delib-20260720-cff4 Phase 1). Runs inside the worker's local worktree before `cs done`; no remote act of its own (the fold that crosses into main is `cs done`, exposed since issue #51 behind the operator's harvest seal). |
| `cs diverge` | NO | — | Local diff tool. |
| `cs heartbeat` | NO | — | Worker liveness pulse; worker-internal. |
| `cs run` | V0 | `POST /v1/molecules/:id/run` | Bounded drain (ADR-124, `task-20260610-56c4`): the client REQUESTS a drain of its own DAG; the resident loop runs in the tenant container under operator-declared B1/B2/B3 binding bounds (never unbounded, B3 obligatory). 202-detached, lifecycle on the events bus. The *operator* `cs run` semantics (unbounded, local flags — including the resident run-wide directives `--adapter`, `--base` (issue #69) and `--harness` (issue #86)) are NOT exposed — the route forwards only the root id. |
| `cs spore` | NO | — | Germinate a polymer from a `spore.toml` template (ADR-140 N5: `install`/`validate`/`run`/`export`). `run` is a local-orchestration verb (it nucleates a whole DAG against the operator's store, like `cs run`'s operator semantics); `validate`/`export` are local dry-run/share tooling, and `install` writes into the operator's own checkout and formula registry. No remote use case yet — a tenant-facing germination route would be a future RPP increment, not a V0 act. |
| `cs wait` | CLIENT-SIDE | — (`cosmon-remote wait`, over `GET /v1/molecules/:id/status`) | Block-until-state, and deliberately NOT a route: a blocking route would hold one server thread, one connection and one piece of state ("who waits on what") per waiting client, and the waiter is the one who owns its patience. `cosmon-remote wait <id>` is the verb; it polls the status route with the same `--for` / `--timeout` / `--poll-interval` / `--quiet` / `--json` contract as `cs wait`, exits 0 on reach, 124 on timeout (mirroring `timeout(1)` and `cs wait`), and 125 when the molecule ended terminally in a status nobody asked for — a distinction a script needs, because one says wait longer and the other says stop. `cosmon-remote do` runs on the same poller; there is one polling loop in the client. `--timeout` is an **absolute deadline** that bounds the in-flight status request, not only the sleep between two of them: a response that arrives after the budget is reported as `timeout` (124) even when it carries a completion, because the caller's contract is its own clock and a script that set a budget cannot tell a late success from a fast one. The profile's transport timeout is independent and bounds one request against a dead peer; whichever is shorter wins. |
| `cs realized-watch` | NO | — | Hidden dispatch plumbing: first-turn realized-model watcher, detached by `cs tackle` for session-log adapters (D4 / COND-1). Speaks only through `events.jsonl`; never operator- or tenant-invoked. Same NEVER-on-the-wire class as `cs heartbeat`. |
| `cs briefing-backstop` | NO | — | Hidden dispatch plumbing: the durable briefing-submit backstop, detached by `cs tackle` when its in-band window closes on a composer that still holds the unsubmitted briefing (COSMON #26-B). Presses Enter at a *local tmux pane* and speaks only through the molecule's `briefing-pending.json`; never operator- or tenant-invoked. Same NEVER-on-the-wire class as `cs realized-watch` — a remote principal has no tmux server to nudge. |
| `cs kill` | **NO (NEVER)** | — | Force-terminates a worker process tree. Side effects on disk and tmux. Operator gesture. ADR-080 §5.1. |
| `cs whisper` | **NO (NEVER for `--to-session`)** | — | Cross-session text injection (ADR-038). Bypasses the DAG. Operator-only. ADR-080 §5.1. |
| `cs presence` | PARTIAL | `PUT /v1/pilot/{mission}/attachments/{attachment}/heartbeat`, `DELETE /v1/pilot/{mission}/attachments/{attachment}` | Session-presence registry; pilot-session interne. W7a (issue #212): `cosmon-remote pilot heartbeat/detach` act on the remote presence record of a bound pilot attachment (server-timed heartbeat at most once per 10 seconds; detach safe to repeat). Local `ping`, `ls`, `gc`, `poll`, `send` and `inbox` stay local. |
| `cs journal` | NO | — | Operator carnet (start/note/end/promote/route/review); local append-only files under `.cosmon/state/journals/`. |
| `cs session` | NO | — | Hidden deprecated alias for `cs journal` (ADR-175). Same handler, same verdict; it exists only until the installed mac-pilot app is rebuilt, and is deleted with the alias. |
| `cs sessions` | NO | — | Co-pilotage cockpit over *provider* sessions (mission co-pilotage M5, ADR-168): discover/list/show/attach/peers/send/inbox/checkpoint/evidence/drift/takeover/hook (mission co-pilotage M6). Every verb reads or writes local state — provider session logs under `$HOME`, the presence registry, the pilot mailbox, the checkpoint store and the lease ledger — for pilots sharing one host. A remote principal has no provider log to observe and no seat to take; `takeover grant` in particular is the operator gesture ADR-168 §D6 refuses to automate, so exposing it would hand a JWT bearer the authority the whole invariant exists to keep human. `hook` is local for a second, independent reason: it edits a provider's own settings file on this host and is invoked *by* that provider, so there is no remote caller it could mean anything to. W7a (issue #212) adds remote presence: `cosmon-remote pilot attach/peers` reach `POST`/`GET /v1/pilot/{mission}/attachments` for an operator-bound pilot attachment, with no seat role, lease or provider log. W7b adds the remote counterparts of `send`, `inbox --peek` and `ack`: `cosmon-remote pilot send/inbox/ack` reach `POST`/`GET /v1/pilot/{mission}/messages` and `POST /v1/pilot/{mission}/messages/{key}/ack` on the same pilot mailbox, authored by the proven attachment. The local verbs above are unchanged. |
| `cs security` | NO | — | Parent verb; sub-verbs each have their own row below. |
| `cs sensorium` | NO | — | Local five-organ vital-strip reader (ADR-109). Powers `cs peek --snapshot`'s in-raster glyphs; the wire-shape (`peau / coeur / visage / carnet / voix / autopilot_off`) is published only to local viewports for UX↔CLI parity (ADR-068). Remote exposure would replicate the body of one operator's galaxy onto another principal — a category error. |
| `cs security activate` | **NO (NEVER)** | — | Switches cosmon-wide security posture (ADR-076). Affects every subsequent operation across all tenants. Operator-only. ADR-080 §5.1. |
| `cs security status` | NO (V1 TBD) | — | Could be safely exposed; re-evaluate. |
| `cs security oidc kill / revoke / unrevoke` | **NO (NEVER)** | — | Self-revocation paradox: a JWT-bearer revoking its own kill-switch is the attack scenario this protects against. Operator-only. |
| `cs notarize` | NO | — | Out-of-band notarisation (ADR-056); operator-only. |
| `cs panel` | **NO (NEVER)** | — | Constitutional-amendment gate: hash-pinned supermajority panel over a DNA-bullet change (mailroom `task-20260527-5fb6`). Exposing convocation/tally over the RPP would let a single remote caller drive the very ratchet whose point is to deny single-party control. Operator-only, on the record. |
| `cs witness` | **NO (NEVER)** | — | Layer-2 witness-quorum seal (ADR-085 §3). The whole point is structural independence from the molecule's tackler — exposing the seal over the RPP would re-couple it to the operator's session and dilute the audit value. Operator-only. |
| `cs notify` | NO | — | Local notification dispatch. |
| `cs key` | NO | — | Notary key generation; hardware-bound (YubiKey). |
| `cs scheduler` | NO | — | LaunchAgent / cron management; operator-only. |
| `cs daemons` | NO | — | HTTP-on-Tailscale daemon supervision; operator-only. |
| `cs apps` | NO | — | Operator view over the daemon health; operator-only. |
| `cs config` | NO | — | Resolved-config view (`show adapters`) and registry-projection enumeration (`adapters`, envelope `cs.adapters.list/v1`); local-only diagnostic. Exposing it would leak `[adapters.*]` env-var bindings and API key presence to a remote principal — a tenant-scoped subset would need its own ADR. |
| `cs vllm-mlx` | NO | — | Pre-flight + diagnostics for the vllm-mlx local-inference sidecar (Path B of `delib-20260519-f6c3`, ship 2026-06-15). `health` probes `127.0.0.1:8000/v1/models` over loopback — the endpoint binds to localhost only, so remote exposure would be a category error. |
| `cs local-worker` | NO | — | Local Ollama worker diagnostics and dispatch are bound to the operator's machine and its confined worktree; no remote act exists. |
| `cs galaxies` | NO | — | Meta-cosmon registry, not tenant-scoped. The RPP is *per-tenant* by construction (ADR-080 §8.1) — exposing the meta-list would breach tenant isolation. |
| `cs cluster` | NO | — | Machine-level topology (ADR-066). Operator-only. |
| `cs mur` | NO | — | Operator-override pin (mur du matin). Operator-only. |
| `cs motion` | NO | — | Local TUI surface. |
| `cs peek` | NO (V2 TBD) | (TBD) `GET /v1/molecules/:id/peek` | Wheat-paste byte raster (ADR-066). Re-evaluate need at V2. The *thread* half of what `peek` shows a human — who said what, in order, and whether the worker is sitting on an unanswered prompt — is exposed separately and read-only by `GET /v1/molecules/:id/session` (issue #51 follow-up, task-20260907-e376), which is adapter-only and needs no `cs` verb: an operator at the host attaches to the pane. The local raster's worker-energy cell reads adapter session logs and renders token counters, API-equivalent coverage, account windows, freshness/reset status, and worker attribution on separate lines; at narrow widths secondary columns collapse so these labels remain visible. That host-local join adds no API field. The raster itself stays local because it is a byte-exact rendering for one terminal, not a projection a remote principal can use. |
| `cs topology` | NO | — | Topon-driven structural map; local. |
| `cs replay` | NO | — | Event-log replay; local debug tool. |
| `cs archive` | NO | — | Cold-storage of completed molecules; operator-only. Written by every terminal transition since `[archive] enabled` defaults to `true` (issue #60); a fresh galaxy that has run no molecule to a terminal state still returns nothing from `cs archive list`, which is emptiness, not a fault. |
| `cs opt-in-share` | NO | — | Opt-in fleet-stats sharing; operator-only. |
| `cs inspect` | NO | — | Low-level state inspector; local debug. |
| `cs artifacts` | NO | — | Operator audit over the artifact map (ADR-057); local. |
| `cs fleet` | NO | — | Fleet template / init management; operator-only. |
| `cs patrol` | NO | — | Patrol sweep dispatch; scheduler-only (cron-driven). Its `--nudge` boot-stall observation shares the core grace with `cs health`, so the local command surfaces cannot disagree during startup. The whole sweep is a no-op while `~/.cosmon/stand-down.lock` exists (issue #108, `docs/guides/kill-switches.md`). |
| `cs health` | NO | — | Read-only molecule-health Witness (ADR-137 P1): the anomaly catalog over local `.cosmon/` state, federation-wide. Local operator/CI snapshot; mutates nothing. Its boot-stall grace is the same core policy used by `cs patrol --nudge`; the remote health surface, if ever needed, rides the ADR-068 pilot-app health panel over the existing `peek` raster, not a new route. |
| `cs pulse` | NO | — | Runtime-vitality reading (ADR-138 P1): RPM tachometer + six-voyant strip. Zero-mutation local observer over `events.jsonl` + state store. The pilot-app surface (P2 peek `v`-key tab) reads the same `Pulse` struct over the existing wheat-paste raster (ADR-066) — no new remote endpoint. |
| `cs events` | NO | — | Read-only local event stream. SSE **was** approved and landed as `GET /v1/events` (`task-20260522-c46a`, 2026-05-22) under `cosmon:events:subscribe` — a noyau-wide lifecycle stream with live admission rechecks, *adapter-only*, with no `cs` verb and no row of its own. The per-molecule `GET /v1/molecules/:id/events` this row promised at V2 was never built and is not planned: a subscriber filters the one stream. The row still read `NO (V2 TBD) — lands when SSE is approved` four months later; corrected 2026-09-22 (`task-20260922-45cd`). |
| `cs errors` | NO | — | Read-only IFBDD aggregator over local `events.jsonl` for `MoleculeCollapsed`. Tenant-scoped views ride the same path as `cs tokens` — re-evaluate at V2 if tenant_auditor asks. |
| `cs quench` | NO | — | Energy-budget injection; operator-only. |
| `cs help` | NO | — | Documentation, not a remote act. The RPP serves a hand-written OpenAPI document under `openapi/v1.yaml` instead. (`man cs` is the same row, different surface.) |
| `cs doctor` | NO | — | Local diagnostic tool. `cs doctor gitignore` (issue #60) shells out to the local `git` to decide whether `.cosmon/state/archive/` is ignored — a verdict about this checkout's working tree that no remote principal can act on. |
| `cs test` | NO | — | Local test harness. |
| `cs demo` | NO | — | Local demo runner. |

---

## Remote harvest route audit (issue #120)

These additive routes are classified in the live surface canon. The first
three are tenant `adapter-only` routes rather than new `cs` verbs; their local
counterparts are under `cs harvest-authority`. The last is host administration
and requires the independent admin credential.

| Route | Authority | Operator command | Local counterpart |
|---|---|---|---|
| `GET /v1/harvest/status` | tenant read or binding-granted harvest scope | `cosmon-remote harvest status` | `cs harvest-authority status` |
| `POST /v1/harvest/challenge` | binding-granted harvest scope, or legacy sealed write | `cosmon-remote harvest grant` / `--export` | `cs harvest-authority challenge` |
| `POST /v1/harvest/grants` | same as challenge; verified grant installation only | `cosmon-remote harvest grant` / `--import` | `cs harvest-authority import` |
| `PUT /v1/admin/noyaux/{noyau}/harvest-authority` | host admin seal only | `cosmon-remote harvest configure` / `init` | `cs harvest-authority configure` |

`cosmon-remote harvest grant --sign` is local to the operator device and has no
service route. None of these routes carries a private signing key. OQ-1 in the
[contract](../specs/remote-harvest-contract.md#13-decision-oq-1--the-harvest-scopes-grant-source)
requires the harvest scope in the exact tenant binding at route and effect
admission; a token's own scope claim is insufficient.

## How to promote a `cs` verb to the API

A new RPP route is **never** added by accident. The PR that adds it
must touch all of the following in a single change:

1. Identify a **tenant_auditor-réel use case** (not anticipation). ADR-080
   §10 places the user-evidence bar before code: track-A (signed
   binary + YubiKey to tenant_auditor) is the 15-minute test. Promote a verb
   only when the binary path has demonstrably failed for that verb.
2. **Open a successor ADR** (or amend ADR-080) with rationale, blast
   radius, and `delegate_for` analysis if the verb is in §5.1
   (operator-only or worker-only).
3. **Update this table** with the API path and a short justification.
4. **Land the route** in `cosmon-rpp-adapter` in the **same PR**.
5. **Update the freeze snapshot** at
   `crates/cosmon-rpp-adapter/tests/api_surface_freeze.rs`.
6. **Update the OpenAPI document** `openapi/v1.yaml`. No
   auto-generation from internal Rust types — the document and the
   types are intentionally decoupled (ADR-080 §1.4 R6).
7. **Document the semver impact**: `/v1/` extension is non-breaking;
   any breaking change cohabits `/v2/` and `/v1/` for at least six
   months.

If any of the seven steps is missing, the CI gate fails the PR.

---

## How to verify a verb stays out of the API

A verb that has no business on the network is *also* tracked here —
explicitly. The mechanism:

1. Add the row to the audit table with `Exposed via API? = NO` (or
   `**NO (NEVER)**` for verbs in ADR-080 §5.1).
2. Spell out the reason in the rightmost column. Cite the governing
   ADR or invariant clause.
3. The CI gate (next section) will fail any PR that adds an axum
   route for a verb whose row says `NO`. The breach is structural,
   not stylistic — file a bead, do not patch the registry to make
   the breach pass.

---

## Drift test (CI gate)

A test in `crates/cosmon-cli/tests/api_cli_coverage.rs` enforces the
following invariants on every CI run. It compares this table against
the **live route set**, folded from
`crates/cosmon-rpp-adapter/data/surface_events.txt` — the same
append-only canon `cosmon-rpp-adapter/build.rs` folds into
`frozen_api_surface()` and builds the router from. Withdrawn routes are
subtracted, so a route taken back (issue #51 retired
`POST /v1/molecules/{id}/land`) is absent from the comparison exactly
as it is absent from the server.

1. **Every user-facing CLI verb has a row in this table**
   (`every_cli_verb_has_a_registry_row`), and every row names a verb the
   CLI still has (`registry_does_not_invent_unknown_verbs`).

2. **Every row that claims a *shipped* exposure names a live route**
   (`every_shipped_row_names_a_live_route`). "Shipped" means `V0`, `V1`,
   `V2` or `PARTIAL` with no `TBD` qualifier: a `TBD` marks a plan, and
   everything else is a claim about today that the adapter must back.
   The row must name at least one path, and every path it names must be
   on the canon.

3. **Every live route in the `cs` alphabet is declared shipped**
   (`every_cs_alphabet_route_is_declared_shipped`). A route that lands
   without a promoted row fails here.

4. **No row whose verdict begins with `NO` names a live route**
   (`no_refused_row_names_a_live_route`) — the §8p breach this registry
   exists to catch. File a bead; do not patch the row to make it pass.

### What rule 3 does not cover, and why

Rule 3 runs over the routes the canon classes `tenant-verb`. Two kinds
of live route are outside it, both deliberately:

- **`adapter-only` routes** — artifact I/O, the Claude PKCE flow, the
  SSE streams, noyau/worker discovery, the operator admin plane, and
  `GET /v1/vitals` and `GET /v1/ledger`. The ledger stream (issue #184) is
  the replayable counterpart of `GET /v1/events`: it reads the tenant's
  durable event log from an opaque cursor, so a consumer that was
  disconnected loses nothing; it carries no `cs` verb because `cs` reads
  the same file locally. Vitals is the per-tenant molecule-keyed fleet view
  from issue #78 / ADR-180: stored lifecycle status stays separate from
  observed worker health, and no operator-wide `cs peek` sensorium crosses
  the tenant boundary. These routes
  have no `cs` verb by construction, so a `cs`-verb registry carries no
  row for them. Requiring one would mean inventing verbs.
- **The six D-AVATAR canal routes** (`POST /v1/avatar/converse` and
  the five `/v1/avatar/{instance_id}/…` lifecycle routes). They are
  tenant verbs of the *thin* client — `cosmon-remote` carries them and
  `cosmon-thin-cli::verbs` declares their `#[verb]` stubs — but `cs` has
  no `avatar` subcommand and will not grow one. They are enumerated one
  by one in `TENANT_VERB_ROUTES_OUTSIDE_THE_CS_ALPHABET`, not skipped by
  a `/v1/avatar/` prefix rule, and a companion test fails if an entry
  stops describing a live tenant-verb route. A blind spot somebody had
  to write down is one a reviewer can see.

### The repair of 2026-09-22

Until `task-20260922-45cd` the gate was green over eight wrong rows.
`list_axum_routes()` was a **hand-written array of three entries**
standing for a surface of forty-two, and the reverse check fired only
for rows marked exactly `V0` — a condition written when V0 was the only
shipped version and never revisited through the V1 cut. So the
instrument compared three routes against the subset of rows that named
the version it had stopped being, and reported no drift while
`cs tackle` and `cs collapse` pointed at
`POST /v1/molecules/{id}/transitions` — a generic endpoint nobody ever
built — and `cs freeze`, `cs thaw`, `cs stuck`, `cs ensemble`,
`cs events` and `cs tail` denied or deferred routes that had been live
for months. An instrument that compares 3/42 of a surface reads present
and is not.

---

## Worker-only and operator-only verbs — the two NEVER classes

Two clusters of verbs are flagged `**NO (NEVER)**` in the table.
They are the structural hard-floor of §8p and ADR-080 §5.1; the
test refuses to admit any axum route for them:

**Worker-only (CLAUDE.md *Command perimeters*).** `cs complete`.
Workers run inside their own worktree with their own `cs` binary; the
RPP must not reach into a worker's process. A network-bearing principal
is by definition not a worker. (`cs evolve` left this cluster on
2026-10-28, ADR-080 §5.6: the route advances the molecule's state and
touches no worker process.)

**Operator-only (ADR-080 §5.1).** `cs purge`,
`cs reconcile`, `cs verify`, `cs whisper --to-session`, `cs drop`,
`cs security activate`, `cs kill`. These verbs' authority chain
ends at the operator's keyboard. Extending the list — i.e.
*shrinking* the NEVER class — requires a successor ADR with an
explicit `delegate_for` claim model (ADR-080 §5.2).

Until that successor lands, the CI gate refuses any axum route
whose `cs` counterpart is in either NEVER class.

---

## Reaching the API: `cosmon-remote login` (the tenant's front door)

Every `V0`/`V1` row above needs a bearer, and `cosmon-remote login` is
where a tenant gets one: OAuth 2.0 authorization-code + PKCE against the
deployment's IdP, persisted in the OS keyring (or a `0600` file), then
silently refreshed. It opens **no route** — it is a client of the IdP,
not of the RPP — so it has no row in the table above. It is recorded here
because a reader who cannot authenticate cannot exercise a single row.

**Headless logins.** The default opens the system browser. Set
`COSMON_REMOTE_BROWSER` to a command and `login` runs that command with
the sign-in URL appended as its **last argument** instead. The value is
split on whitespace and executed directly — there is no shell, so no
quoting, globbing, or `$VAR` expansion. Setting it to an empty value is
an error, not a fallback: a `login` that quietly opened a browser instead
would sit on the loopback callback until the five-minute timeout with
nothing on screen to explain why.

```sh
COSMON_REMOTE_BROWSER=xdg-open cosmon-remote login
COSMON_REMOTE_BROWSER='curl -sS -L -o /dev/null' cosmon-remote login
```

The second form is the container smoke (GitHub issue #53). Against the
`cs-oidc-mock` IdP — which since #53 serves
`/.well-known/openid-configuration`, an auto-approving `/authorize`, and
a PKCE-checking `/token` alongside its V0 `/jwks` and `/issue` — `curl`
follows the redirect straight into the loopback callback `login` is
already listening on, and the flow completes with no display attached.
`crates/cosmon-remote/tests/login_headless.rs` drives exactly that, in
process, against the shipped IdP router.

The redirect catcher's *listener* is moved by `cosmon-remote login
--bind <IP>` (issue #52) when the browser lives outside the container;
the advertised `redirect_uri` never moves.

---

## Re-snapshot cadence

This audit is regenerated **on every CLI verb change** (mirrors the
[ADR-068](../adr/068-ux-cli-equivalence.md) §1 *Alphabet-Closure*
discipline applied to the API surface). A worker who adds a new
`cs` verb adds a row here in the same PR, default `NO` with a
reason. A worker who adds a new RPP route adds the API path here,
amends ADR-080 (or files a successor), and updates the freeze
snapshot — all in the same PR.

The audit serves as the v0 detection instrument; once the freeze
snapshot lands with the V0 cosmon-rpp-adapter, the round-trip is
mechanically enforced (this guide ↔ axum router ↔ OpenAPI).

---

## How to use this guide

- **As a contributor adding a `cs` verb.** Read the table; pick a
  posture (`NO` is the default); write a one-sentence justification.
  If your verb might warrant an RPP route in V1 or V2, mark it
  `V1 (TBD)` or `V2 (TBD)` and link the bead that re-evaluates.
- **As a reviewer.** Any PR adding a `cs` verb MUST update this
  table. A PR that does not is a §8p breach on the *closure* side
  (the symmetric breach is opening a route without a row).
- **As an operator demoing the RPP to tenant_auditor.** Use the V0 row as
  the entry point; `GET /v1/molecules/:id` is the demo path.
  Everything else is either *future* (V1+) or *deliberately
  off-network* — and that is a feature, not a gap.

The audit is the operational instrument for §8p; ADR-080 is the
principle. Read both together.

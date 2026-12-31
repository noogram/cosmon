<!-- SPDX-License-Identifier: AGPL-3.0-only -->

# ADR-194 — Workers start with account connectors off

**Status** Accepted on 2026-12-31

## Context

Claude and Codex can expose the signed-in account's connectors to a worker.
Those tools can change records or send messages. Workers run unattended with
approvals bypassed, so nobody would see a warning in time to review a call
prompted by untrusted content.

## Decision

Disable account connectors by default on dispatch and respawn. Claude receives
`disableClaudeAiConnectors: true` in its receipt settings or inline when there
is no receipt. Codex receives `--disable apps` in interactive and exec modes.

Set `pass_account_connectors = true` under `[adapters.claude]` or
`[adapters.codex]` to inherit that login's connector settings in one galaxy.
For a single Codex dispatch, use `cs tackle <id> --adapter codex --harness features.apps=true`.
An explicit apps choice in harness settings or `extra_args` suppresses the
default because Codex gives `--disable apps` precedence over a config override
in either order. Operator arguments keep their original values (ADR-177).

## Options considered

A warning leaves the tools available. An environment variable misses the
in-process executor, whose launch port carries arguments and a working directory.
The shared argument builder covers both shell and direct launches.

## Limits

This changes which tools the harness offers. It leaves local MCP configuration,
Codex plugins and sandbox permissions unchanged. The worker retains a shell
with the user's rights and can still use installed commands that access the
same accounts.

Claude Code reads one `--settings` value and the last one wins. A dispatch that
passes its own `--harness settings=...` therefore replaces this default, along
with the briefing receipt, and must set `disableClaudeAiConnectors` itself.

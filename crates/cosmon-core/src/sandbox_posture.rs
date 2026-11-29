// SPDX-License-Identifier: AGPL-3.0-only

//! The **sandbox posture** a worker adapter launches its harness under
//! (issue #256).
//!
//! # Why this module exists
//!
//! Four adapters turn off their harness's own approval and sandbox layer:
//! claude (`--permission-mode bypassPermissions`), codex
//! (`--dangerously-bypass-approvals-and-sandbox`), agy
//! (`--dangerously-skip-permissions`) and dsh
//! (`--permission-mode danger-full-access`). The reason is the same each time:
//! a worker runs in a supervised git worktree and tmux pane, and a sandboxed
//! worker could not commit (codex's `workspace-write` keeps `.git` read-only)
//! or write the galaxy state store outside its worktree. The choice was spread
//! over four adapters and absent from `events.jsonl`, so nobody could tell from
//! a molecule's events what the worker was allowed to do.
//!
//! This module names the choice. [`SandboxPosture`] has two values, each with a
//! stable name that goes on the wire, and [`SandboxPosture::realize`] reads the
//! posture back from the argv words an adapter actually carried.
//!
//! # Requested and realized
//!
//! *Requested* is what cosmon's adapter asks for by default
//! ([`SandboxPosture::requested`]). *Realized* is what the launch argv says
//! ([`SandboxPosture::realize`]). They differ when an operator replaces an
//! adapter's flags through `[adapters.<name>].extra_args` (codex, dsh) or
//! chooses another permission mode: the receipt then records the departure
//! instead of repeating the default. Like every receipt of this family it is
//! **dispatched**, never "ran": it reads the argv cosmon sent, not the
//! harness's behaviour.
//!
//! # What the boundary contains
//!
//! With the harness layer off, the boundary is the git worktree and the tmux
//! pane. Per adapter, what that boundary does and does not contain is tabulated
//! in `docs/book/src/explanation/adapter.md` (section "Sandbox posture").
//!
//! # Zero-I/O
//!
//! Pure functions over already-read values.

use serde::{Deserialize, Serialize};

/// The sandbox posture of a launched worker harness.
///
/// Two values only: cosmon either turned the harness's own approval and
/// sandbox layer off and relies on the worktree-and-pane boundary, or it did
/// not, and the harness applies whatever it applies. The second says nothing
/// about *which* sandbox that is: cosmon does not read the harness's config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxPosture {
    /// The harness's own approval and sandbox layer is off; the containment
    /// is the supervised git worktree plus tmux pane.
    #[serde(rename = "harness-sandbox-off/worktree-boundary")]
    HarnessSandboxOffWorktreeBoundary,
    /// cosmon passed no flag that disables the harness's layer, so the
    /// harness applies its own approval and sandbox behaviour.
    #[serde(rename = "harness-own")]
    HarnessOwn,
}

/// Argv words that mark the harness layer as off, per adapter.
///
/// Exact word matches: `bypassPermissions` is the value after claude's
/// `--permission-mode`; the `danger-full-access` forms are codex's sandbox
/// mode in its three spellings and dsh's permission-mode value.
fn off_markers(adapter: &str) -> &'static [&'static str] {
    match adapter {
        "claude" => &["bypassPermissions"],
        "codex" => &[
            "--dangerously-bypass-approvals-and-sandbox",
            "danger-full-access",
            "--sandbox=danger-full-access",
            "sandbox_mode=danger-full-access",
        ],
        "agy" => &["--dangerously-skip-permissions"],
        "dsh" => &["danger-full-access"],
        _ => &[],
    }
}

impl SandboxPosture {
    /// The stable name written on `events.jsonl`. Never reworded: spores and
    /// audit tooling match on it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::HarnessSandboxOffWorktreeBoundary => "harness-sandbox-off/worktree-boundary",
            Self::HarnessOwn => "harness-own",
        }
    }

    /// Whether `adapter` is one of the four that carry a sandbox posture.
    ///
    /// The other adapters either run in-process (`local`, `openai`,
    /// `anthropic`) or pass no flag of this kind (`aider`, `opencode`), so no
    /// posture receipt is written for them.
    #[must_use]
    pub fn is_declared_for(adapter: &str) -> bool {
        !off_markers(adapter).is_empty()
    }

    /// The posture cosmon asks `adapter` for by default, or `None` when the
    /// adapter declares none.
    #[must_use]
    pub fn requested(adapter: &str) -> Option<Self> {
        Self::is_declared_for(adapter).then_some(Self::HarnessSandboxOffWorktreeBoundary)
    }

    /// The posture the launch argv realizes: [`Self::HarnessSandboxOffWorktreeBoundary`]
    /// when any of `words` is one of `adapter`'s off markers, else
    /// [`Self::HarnessOwn`].
    ///
    /// `words` is the permission-carrying part of the argv as the adapter
    /// built it, not a reconstruction from config.
    #[must_use]
    pub fn realize(adapter: &str, words: &[String]) -> Self {
        let markers = off_markers(adapter);
        if words.iter().any(|w| markers.contains(&w.as_str())) {
            Self::HarnessSandboxOffWorktreeBoundary
        } else {
            Self::HarnessOwn
        }
    }

    /// The override surface that carries the posture for `adapter`
    /// (`claude:--permission-mode`), the sibling of a harness setting's
    /// `channel`. `None` for an adapter that declares no posture.
    #[must_use]
    pub fn channel(adapter: &str) -> Option<&'static str> {
        match adapter {
            "claude" => Some("claude:--permission-mode"),
            "codex" => Some("codex:flag"),
            "agy" => Some("agy:flag"),
            "dsh" => Some("dsh:--permission-mode"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(ws: &[&str]) -> Vec<String> {
        ws.iter().map(|w| (*w).to_owned()).collect()
    }

    /// The four adapters, and only them, declare a posture; the default asks
    /// for the worktree boundary.
    #[test]
    fn four_adapters_declare_the_worktree_boundary() {
        for adapter in ["claude", "codex", "agy", "dsh"] {
            assert_eq!(
                SandboxPosture::requested(adapter),
                Some(SandboxPosture::HarnessSandboxOffWorktreeBoundary),
                "{adapter}"
            );
            assert!(SandboxPosture::channel(adapter).is_some(), "{adapter}");
        }
        for adapter in ["local", "openai", "aider", "opencode", "nope"] {
            assert_eq!(SandboxPosture::requested(adapter), None, "{adapter}");
            assert_eq!(SandboxPosture::channel(adapter), None, "{adapter}");
        }
    }

    /// Each adapter's own default argv realizes the posture it requests.
    #[test]
    fn each_default_argv_realizes_the_off_posture() {
        let off = SandboxPosture::HarnessSandboxOffWorktreeBoundary;
        assert_eq!(
            SandboxPosture::realize(
                "claude",
                &words(&["--permission-mode", "bypassPermissions"])
            ),
            off
        );
        assert_eq!(
            SandboxPosture::realize(
                "codex",
                &words(&[
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--no-alt-screen"
                ])
            ),
            off
        );
        assert_eq!(
            SandboxPosture::realize("agy", &words(&["--dangerously-skip-permissions"])),
            off
        );
        assert_eq!(
            SandboxPosture::realize("dsh", &words(&["--permission-mode", "danger-full-access"])),
            off
        );
    }

    /// An operator who picks another mode is recorded as having done so.
    #[test]
    fn an_operator_chosen_mode_realizes_the_harness_own_posture() {
        let own = SandboxPosture::HarnessOwn;
        assert_eq!(
            SandboxPosture::realize("claude", &words(&["--permission-mode", "plan"])),
            own
        );
        assert_eq!(
            SandboxPosture::realize("codex", &words(&["--sandbox", "workspace-write"])),
            own
        );
        assert_eq!(
            SandboxPosture::realize("dsh", &words(&["--permission-mode", "workspace-write"])),
            own
        );
        assert_eq!(SandboxPosture::realize("codex", &[]), own);
    }

    /// A marker of one adapter is not a marker of another.
    #[test]
    fn markers_are_per_adapter() {
        assert_eq!(
            SandboxPosture::realize("agy", &words(&["bypassPermissions"])),
            SandboxPosture::HarnessOwn
        );
    }

    /// codex's `danger-full-access` sandbox is the same posture in either
    /// spelling an operator may use.
    #[test]
    fn codex_danger_full_access_spellings_are_off() {
        for spelling in [
            words(&["--sandbox", "danger-full-access"]),
            words(&["--sandbox=danger-full-access"]),
            words(&["-c", "sandbox_mode=danger-full-access"]),
        ] {
            assert_eq!(
                SandboxPosture::realize("codex", &spelling),
                SandboxPosture::HarnessSandboxOffWorktreeBoundary,
                "{spelling:?}"
            );
        }
    }

    /// The names are the wire format.
    #[test]
    fn names_are_stable_on_the_wire() {
        let json =
            serde_json::to_string(&SandboxPosture::HarnessSandboxOffWorktreeBoundary).unwrap();
        assert_eq!(json, "\"harness-sandbox-off/worktree-boundary\"");
        assert_eq!(
            SandboxPosture::HarnessSandboxOffWorktreeBoundary.name(),
            "harness-sandbox-off/worktree-boundary"
        );
        assert_eq!(SandboxPosture::HarnessOwn.name(), "harness-own");
        let back: SandboxPosture = serde_json::from_str("\"harness-own\"").unwrap();
        assert_eq!(back, SandboxPosture::HarnessOwn);
    }
}

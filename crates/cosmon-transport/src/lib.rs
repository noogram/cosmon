// SPDX-License-Identifier: AGPL-3.0-only

//! Transport backend adapters for Cosmon.
//!
//! Provides concrete implementations of [`cosmon_core::transport::TransportBackend`]:
//! - [`TmuxBackend`] — spawns agents in tmux sessions
//! - `MockBackend` — in-memory fake for unit tests of higher layers
//!
//! Plus standalone functions for adapter-driven worker sessions,
//! beads CLI, and dispatch:
//! - [`claude`] — spawn/kill/check Claude Code sessions via tmux
//! - [`aider`] — spawn/kill/check Aider (`aider-chat`) sessions via tmux
//! - [`codex`] — spawn/kill/check `OpenAI` `Codex` CLI sessions via tmux,
//!   with a load-bearing version pin
//! - [`opencode`] — spawn/kill/check `opencode` (sst/opencode) CLI sessions
//!   via tmux — the external-CLI sibling of [`codex`] (ADR-125)
//! - [`beads`] — shell out to `bd` for issue tracking
//! - [`dispatch`] — create beads and nudge targets for task dispatch
//! - [`spawn`] — the `Spawn` trait extracted against
//!   both Adapters (ADR-097 / PR-4)
//! - [`locale`] — the UTF-8 floor every tmux-backed worker pane needs so its
//!   TUI is legible in a container that declares no locale
//! - [`machine_probe`] — the platform reader behind
//!   [`cosmon_core::admission::MachineProbe`], so the domain core decides from
//!   a host reading it never takes itself (noogram/cosmon #58)

#![forbid(unsafe_code)]

pub mod agy;
pub mod agy_pane;
pub mod aider;
pub mod beads;
pub mod briefing_delivery;
pub mod briefing_receipt;
pub mod briefing_submit;
pub mod claude;
pub mod claude_login;
pub mod claude_trust;
pub mod codex;
pub mod command_runner;
pub mod demote_provisioning;
pub mod dispatch;
pub mod dsh;
pub mod dsh_pane;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tests/harness/executable_script.rs"]
mod executable_script;
#[cfg(unix)]
pub mod herdr;
pub mod locale;
pub mod machine_probe;
#[cfg(any(test, feature = "test-support"))]
pub mod mock;
pub mod opencode;
pub mod presence_sensor;
pub mod readiness;
pub mod readiness_trace;
pub mod registry;
pub mod spawn;
pub mod terminal;
pub mod tmux;
pub mod worker_control;
pub mod worker_host;
#[cfg(unix)]
pub mod worker_supervisor;

#[cfg(any(test, feature = "test-support"))]
pub use mock::MockBackend;
pub use tmux::TmuxBackend;
mod process_transport;
pub use process_transport::ProcessTransport;

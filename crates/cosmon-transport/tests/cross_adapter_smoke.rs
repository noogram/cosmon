// SPDX-License-Identifier: AGPL-3.0-only

//! Cross-Adapter smoke test (ADR-098 / C8 Tier-2).
//!
//! Requires the `claude` and `aider` binaries on PATH plus a real
//! `tmux`. Gated with `#[ignore]`; CI nightly runs with
//! `continue-on-error: true` (ADR-098 §6 / C9 — the 90-day forensic
//! gate consumes the resulting `events.jsonl`, not the per-run pass).
//!
//! Invocation:
//!
//! ```bash
//! which claude aider tmux
//! cargo test -p cosmon-transport -- --ignored cross_adapter
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cosmon_core::event_v2::{
    AdapterHandleState, AdapterProbeResult, Envelope, EventV2, PerturbationChannel,
};
use cosmon_core::id::{MoleculeId, WorkerId};
use cosmon_transport::aider::{self, AiderPermissionFlags, AiderSessionConfig};
use cosmon_transport::claude::{self, ClaudeSessionConfig, PermissionMode};
use cosmon_transport::registry::{default_registry, pane_current_command};
use cosmon_transport::spawn::AdapterTelemetry;
use tempfile::tempdir;

// Both ignored tests run concurrently in nightly. A process-local counter also
// separates repeated tests in one binary; Drop cleans only this test's socket,
// including when an assertion panics.
static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0);

struct TestSocket(String);

impl TestSocket {
    fn new() -> Self {
        Self(format!(
            "cosmon-cross-{}-{}",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ))
    }
}

impl Drop for TestSocket {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.0, "kill-server"])
            .output();
    }
}

/// Wait for CLI startup before making the single audited signature check.
/// A session existing alone does not prove that its foreground CLI is ready.
fn check_signature(socket: &str, session: &str, adapter: &str, t: &AdapterTelemetry) {
    let registry = default_registry();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if pane_current_command(socket, session).is_some_and(|cmd| registry.matches(adapter, &cmd))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        registry.check_pane_signature(socket, session, adapter, t, PerturbationChannel::Propulsion),
        "{adapter}: foreground pane must match its registered signature"
    );
}

/// The flag each required binary answers a version query with.
///
/// Not every tool spells it `--version`: `tmux` accepts only `-V` and
/// answers `--version` with a usage message on exit code 1. Probing it
/// with `--version` therefore reported "tmux missing" on a host where
/// tmux was installed and on PATH — a false negative that made the
/// Tier-2 job unpassable everywhere rather than merely unprovisioned.
/// Keep the flag next to the name so the probe cannot drift again.
fn version_flag(name: &str) -> &'static str {
    match name {
        "tmux" => "-V",
        _ => "--version",
    }
}

/// Assert that `name` is a runnable binary on PATH.
///
/// Presence is decided by a successful version query, which is the
/// cheapest invocation that distinguishes "on PATH and executable" from
/// "absent" without starting a session.
fn require_binary(name: &str) {
    let ok = Command::new(name)
        .arg(version_flag(name))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(ok, "Tier-2 smoke requires `{name}` on PATH");
}

/// Set in the re-executed child so it runs the test body instead of re-executing.
const ISOLATED_MARK: &str = "COSMON_XADAPTER_ISOLATED";

/// Re-run the calling test in a child process that holds a placeholder Claude
/// credential, and return its verdict. Returns `None` inside that child, which
/// then runs the test body.
///
/// An interactive spawn (`prompt: None`) is refused unless the process
/// environment holds a Claude credential, and the preflight reads that
/// environment from the process itself. A nightly runner provisions none, and a
/// developer machine holds a real one in its keychain, so the same test would
/// pass locally and fail in CI. Setting the variables in this process with
/// `std::env::set_var` would race the sibling test, so the child gets them
/// through `Command::env` instead.
///
/// Measured on `claude` 2.1.311: a placeholder `CLAUDE_CODE_OAUTH_TOKEN` keeps
/// the TUI in the foreground (it waits at its first-run screen), which is all
/// WS-2..WS-4 observe. The placeholder authenticates nothing, `HOME` and
/// `CLAUDE_CONFIG_DIR` point at a temporary directory so the real `~/.claude`
/// and keychain item are never read or written, and the API-key variables are
/// removed. The production preflight is unchanged.
fn rerun_with_placeholder_credential(test: &str) -> Option<Result<(), Box<dyn std::error::Error>>> {
    if std::env::var_os(ISOLATED_MARK).is_some() {
        return None;
    }
    Some((|| {
        let home = tempdir()?;
        let config = home.path().join("claude-config");
        fs::create_dir_all(&config)?;
        let out = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                test,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ISOLATED_MARK, "1")
            .env("HOME", home.path())
            .env("CLAUDE_CONFIG_DIR", &config)
            .env(
                "CLAUDE_CODE_OAUTH_TOKEN",
                "cosmon-smoke-placeholder-not-a-credential",
            )
            .env_remove("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .output()?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!(
            "{test} failed in its placeholder-credential child ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
        .into())
    })())
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trivial_briefing.md")
}

fn envelopes(state_dir: &Path) -> Vec<Envelope> {
    let raw = fs::read_to_string(state_dir.join("events.jsonl")).unwrap_or_default();
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| Envelope::from_line(l).expect("envelope must parse"))
        .collect()
}

/// **Artefact equivalence** (galileo §8.1 Trigger #1) — pin the
/// fixture's structural contract. The driven-agent loop (C5/C6)
/// consumes this fixture to produce `output.md`; until that loop
/// lands the contract regression is what this test catches. Model
/// output is intentionally not asserted (non-deterministic by design).
#[test]
#[ignore = "requires real claude+aider binaries + tmux"]
fn same_briefing_both_adapters_produce_structurally_equivalent_artefacts() {
    let content =
        fs::read_to_string(fixture_path()).expect("trivial_briefing.md fixture must ship in tree");
    assert!(content.contains("hello from"), "structural contract token");
    assert!(content.contains("$MOLECULE_DIR/output.md"), "artefact path");
    assert!(content.contains("`cs evolve`"), "cs evolve obligation");
}

/// **Event-lineage equivalence modulo `adapter_name`** (galileo §8.3
/// Trigger #3) — both Adapters walk a real spawn-then-kill cycle; the
/// resulting Worker-Spawn Port `EventV2` sequence on
/// `state_dir/events.jsonl` carries the full happy-path WS-1..WS-5
/// lineage for each Adapter.
///
/// **`⊇ {ws1..ws5}`.** An earlier
/// check only asserted `["ws1", "ws5"]` were *contained* in
/// the trail. A worker that segfaulted between spawn and probe emitted
/// exactly those two events for both Adapters and silently passed.
/// The tightened check pins the
/// full FSM-prescribed superset: WS-1, WS-2, WS-3, WS-4, WS-5 must
/// all be present, in FSM order. The driver explicitly invokes the live
/// liveness/signature probes and the adapters' sealed-file reader; spawn and
/// kill alone cannot produce WS-2..WS-4. WS-4 witnesses the adapter-side read,
/// not model comprehension or generated output. Sessions start without a
/// prompt so the headless `noop` cannot exit before the probes run. The
/// early-kill skeleton-run case
/// lives in [`cross_adapter_event_lineage_early_kill_emits_terminal_without_consume`]
/// below.
#[test]
#[ignore = "requires real claude+aider binaries + tmux"]
fn cross_adapter_event_lineage_equivalence_modulo_adapter_name(
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(verdict) = rerun_with_placeholder_credential(
        "cross_adapter_event_lineage_equivalence_modulo_adapter_name",
    ) {
        return verdict;
    }
    require_binary("tmux");
    require_binary("claude");
    require_binary("aider");

    let dir = tempdir()?;
    let socket = TestSocket::new();
    let state = dir.path();
    let workdir = dir.path().to_string_lossy().into_owned();
    let mol_id = MoleculeId::new("task-20260517-4f15").unwrap();

    let wc = WorkerId::new("smoke-claude").unwrap();
    let tc = AdapterTelemetry::new(mol_id.clone(), wc.clone(), state.to_owned(), "uuid-c");
    claude::spawn_claude_session(&ClaudeSessionConfig {
        socket: socket.0.clone(),
        session_name: wc.as_str().into(),
        work_dir: workdir.clone(),
        permission_mode: PermissionMode::Plan,
        prompt: None,
        telemetry: Some(tc.clone()),
        pre_existing_worker: None,
        writable_roots: vec![],
        settings: cosmon_core::worker_argv::WorkerSettings::default(),
    })?;
    assert!(
        claude::check_alive(&socket.0, wc.as_str(), Some(&tc))?,
        "claude: spawned session must be alive"
    );
    check_signature(&socket.0, wc.as_str(), "claude", &tc);
    let briefing = fs::read(fixture_path())?;
    let seal = blake3::hash(&briefing).to_hex().to_string();
    assert_eq!(
        claude::consume_briefing(&fixture_path(), &seal, Some(&tc))?,
        briefing
    );
    claude::kill_session(&socket.0, wc.as_str(), Some(&tc))?;

    let wa = WorkerId::new("smoke-aider").unwrap();
    let ta = AdapterTelemetry::new(mol_id, wa.clone(), state.to_owned(), "uuid-a");
    aider::spawn_aider_session(&AiderSessionConfig {
        socket: socket.0.clone(),
        session_name: wa.as_str().into(),
        work_dir: workdir,
        permission_flags: AiderPermissionFlags::Plan,
        model: "kimi-k2.6".into(),
        prompt: None,
        extra_args: Vec::new(),
        telemetry: Some(ta.clone()),
        pre_existing_worker: None,
        environment: Vec::new(),
    })?;
    assert!(
        aider::check_alive(&socket.0, wa.as_str(), Some(&ta))?,
        "aider: spawned session must be alive"
    );
    check_signature(&socket.0, wa.as_str(), "aider", &ta);
    assert_eq!(
        aider::consume_briefing(&fixture_path(), &seal, Some(&ta))?,
        briefing
    );
    aider::kill_session(&socket.0, wa.as_str(), Some(&ta))?;

    let events = envelopes(state);
    let kinds_for = |adapter: &str| -> Vec<&'static str> {
        events
            .iter()
            .filter_map(|e| match &e.event {
                EventV2::WorkerSpawnAttempted { adapter_name, .. } if adapter_name == adapter => {
                    Some("ws1")
                }
                EventV2::AdapterLivenessProbed { adapter_name, .. } if adapter_name == adapter => {
                    Some("ws2")
                }
                EventV2::AdapterPaneSignatureChecked { adapter_name, .. }
                    if adapter_name == adapter =>
                {
                    Some("ws3")
                }
                EventV2::AdapterBriefingConsumed { adapter_name, .. }
                    if adapter_name == adapter =>
                {
                    Some("ws4")
                }
                EventV2::AdapterHandleReconciled { adapter_name, .. }
                    if adapter_name == adapter =>
                {
                    Some("ws5")
                }
                _ => None,
            })
            .collect()
    };
    let expected: &[&str] = &["ws1", "ws2", "ws3", "ws4", "ws5"];
    for adapter in ["claude", "aider"] {
        let seq = kinds_for(adapter);
        for ws in expected {
            assert!(
                seq.contains(ws),
                "{adapter}: happy-path lineage must contain {ws}; observed {seq:?}",
            );
        }
        // Order check: the FSM-prescribed sequence WS-1..WS-5 must
        // appear as a subsequence of the observed events. Catches the
        // adversary F1.1 failure where the four were present but
        // out-of-order (e.g. WS-5 before WS-4 = release-before-consume).
        let observed: Vec<&str> = seq
            .iter()
            .filter(|k| expected.contains(k))
            .copied()
            .collect();
        let mut idx = 0;
        for k in &observed {
            if *k == expected[idx] {
                idx += 1;
                if idx == expected.len() {
                    break;
                }
            }
        }
        assert_eq!(
            idx,
            expected.len(),
            "{adapter}: WS-1..WS-5 must appear in FSM order; observed {observed:?}"
        );
    }
    assert_eq!(kinds_for("claude"), kinds_for("aider"));
    // Event presence alone would accept failed probes, signature mismatches,
    // stale seals, or an orphan release as a happy path. Pin the verdicts too.
    for envelope in &events {
        match &envelope.event {
            EventV2::AdapterLivenessProbed { probe_result, .. } => {
                assert!(matches!(probe_result, AdapterProbeResult::Alive { .. }))
            }
            EventV2::AdapterPaneSignatureChecked { matched, .. } => assert!(*matched),
            EventV2::AdapterBriefingConsumed {
                briefing_seal_observed,
                briefing_seal_recorded,
                bytes_read,
                ..
            } => {
                assert_eq!(briefing_seal_observed, &seal);
                assert_eq!(briefing_seal_recorded, &seal);
                assert_eq!(*bytes_read, briefing.len() as u64);
            }
            EventV2::AdapterHandleReconciled { handle_state, .. } => {
                assert_eq!(*handle_state, AdapterHandleState::ReleasedClean)
            }
            _ => {}
        }
    }
    Ok(())
}

/// **Skeleton-run shape.**
///
/// Driven complement to the happy-path assertion above: when a
/// spawn-then-immediate-kill cycle never reaches probe / briefing
/// consumption, the trail must still close cleanly. WS-1 + WS-5 are
/// present; WS-4 is **absent**. The pre-W3 contains-check accepted
/// this shape as success because it only required WS-1 and WS-5; now
/// we name the shape explicitly so a future regression where the kill
/// races the consume-briefing path stays diagnosable.
#[test]
#[ignore = "requires real claude+aider binaries + tmux"]
fn cross_adapter_event_lineage_early_kill_emits_terminal_without_consume(
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(verdict) = rerun_with_placeholder_credential(
        "cross_adapter_event_lineage_early_kill_emits_terminal_without_consume",
    ) {
        return verdict;
    }
    require_binary("tmux");
    require_binary("claude");

    let dir = tempdir()?;
    let socket = TestSocket::new();
    let state = dir.path();
    let workdir = dir.path().to_string_lossy().into_owned();
    let mol_id = MoleculeId::new("task-20260517-4f15").unwrap();

    let w = WorkerId::new("smoke-early-kill").unwrap();
    let t = AdapterTelemetry::new(mol_id, w.clone(), state.to_owned(), "uuid-early");
    claude::spawn_claude_session(&ClaudeSessionConfig {
        socket: socket.0.clone(),
        session_name: w.as_str().into(),
        work_dir: workdir,
        permission_mode: PermissionMode::Plan,
        prompt: None,
        telemetry: Some(t.clone()),
        pre_existing_worker: None,
        writable_roots: vec![],
        settings: cosmon_core::worker_argv::WorkerSettings::default(),
    })?;
    // Immediate kill — no probe, no consume_briefing.
    claude::kill_session(&socket.0, w.as_str(), Some(&t))?;

    let events = envelopes(state);
    let has = |pred: fn(&EventV2) -> bool| -> bool { events.iter().any(|e| pred(&e.event)) };
    assert!(
        has(|e| matches!(e, EventV2::WorkerSpawnAttempted { .. })),
        "early-kill must still emit WS-1"
    );
    assert!(
        has(|e| matches!(e, EventV2::AdapterHandleReconciled { .. })),
        "early-kill must still emit WS-5"
    );
    assert!(
        !has(|e| matches!(e, EventV2::AdapterBriefingConsumed { .. })),
        "early-kill must NOT emit WS-4 — that would mean the adapter \
         consumed briefing.md before the kill, which the test never \
         triggered"
    );
    Ok(())
}

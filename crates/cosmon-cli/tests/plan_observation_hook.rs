// SPDX-License-Identifier: AGPL-3.0-only

use cosmon_core::{
    id::WorkerId,
    plan_observation::{PlanObservationStore, PlanSource},
};
use cosmon_state::plan_observation::{claude_statusline_overlay, FilePlanObservationStore};
use serde_json::json;
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn hook_preserves_existing_display_and_input_even_if_storage_fails() {
    let temp = tempfile::tempdir().expect("temp");
    let blocked = temp.path().join("not-directory");
    std::fs::write(&blocked, "block").expect("seed");
    for root in [temp.path().join("samples"), blocked] {
        let collector = format!(
            "'{}' plan-observation-hook '{}' witness",
            env!("CARGO_BIN_EXE_cs"),
            root.display()
        );
        let settings = json!({"statusLine":{"type":"command","command":"cat; printf 'original-output' # preserve comment","padding":2}});
        let overlay = claude_statusline_overlay(Some(&settings), &collector).expect("compose");
        let input = br#"{"rate_limits":{"five_hour":{"used_percentage":42}},"private":"keep-only-in-pipe"}"#;
        let mut child = Command::new("sh")
            .args([
                "-c",
                overlay["statusLine"]["command"].as_str().expect("command"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("write");
        let output = child.wait_with_output().expect("wait");
        assert!(output.status.success());
        assert!(output.stderr.is_empty(), "{:?}", output.stderr);
        assert_eq!(
            output.stdout,
            [input.as_slice(), b"original-output"].concat()
        );
        if root.is_dir() {
            let sample = FilePlanObservationStore::new(root)
                .load(
                    &WorkerId::new("witness").expect("worker"),
                    PlanSource::ClaudeStatusLine,
                )
                .expect("load")
                .expect("sample");
            assert_eq!(sample.plan.windows[0].utilization.get(), 0.42);
            assert!(!serde_json::to_string(&sample)
                .expect("json")
                .contains("keep-only-in-pipe"));
        }
    }
}

/// Synthetic hook inputs stay isolated by account and retain the worker copy.
#[test]
#[cfg(unix)]
fn hook_writes_private_machine_samples_per_account() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attempt");
    let first = "a".repeat(64);
    let second = "b".repeat(64);
    let invoke = |key: Option<&str>, percentage: u8| -> Result<(), Box<dyn std::error::Error>> {
        let input = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{percentage}}}}},"private":"synthetic-only"}}"#
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_cs"));
        command
            .env("HOME", temp.path())
            .arg("plan-observation-hook")
            .arg(&root)
            .arg("witness");
        if let Some(key) = key {
            command.arg(key);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("missing stdin")?
            .write_all(input.as_bytes())?;
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        assert_eq!(output.stdout, input.as_bytes());
        assert!(output.stderr.is_empty());
        Ok(())
    };
    let machine = temp.path().join(".cosmon/plan-observations/claude");
    invoke(None, 11)?;
    assert!(!machine.exists(), "unkeyed hook must stay attempt-local");
    invoke(Some(&first), 23)?;
    let path = machine
        .join(&first)
        .join("account-claude.statusline.rate_limits.v1.json");
    let before = std::fs::read(&path)?;
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(machine.join(&first))?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    invoke(Some(&second), 67)?;
    assert_eq!(
        std::fs::read(&path)?,
        before,
        "another account cannot replace this sample"
    );
    assert!(machine
        .join(&second)
        .join("account-claude.statusline.rate_limits.v1.json")
        .is_file());
    assert!(!String::from_utf8(before)?.contains("synthetic-only"));
    let sample = FilePlanObservationStore::new(root.clone())
        .load(&WorkerId::new("witness")?, PlanSource::ClaudeStatusLine)?
        .ok_or("missing attempt sample")?;
    assert_eq!(sample.plan.windows[0].utilization.get(), 0.67);
    // Invalid keys cannot escape the machine store, but retain local sensing.
    invoke(Some("../escape"), 31)?;
    assert!(!temp.path().join(".cosmon/escape").exists());
    let local = FilePlanObservationStore::new(root.clone())
        .load(&WorkerId::new("witness")?, PlanSource::ClaudeStatusLine)?
        .ok_or("missing sample after invalid key")?;
    assert_eq!(local.plan.windows[0].utilization.get(), 0.31);
    Ok(())
}

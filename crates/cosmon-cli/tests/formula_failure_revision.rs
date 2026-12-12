// SPDX-License-Identifier: AGPL-3.0-only

//! Failed executors preserve writes made through the CLI during execution.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn command(root: &Path, args: &[&str]) -> Output {
    Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/no-pilot-env.sh"))
        .arg(env!("CARGO_BIN_EXE_cs"))
        .args(args)
        .env_remove("COSMON_CONFIG")
        .env_remove("COSMON_STATE_DIR")
        .env("COSMON_TRUST_DIR", root.join("trust"))
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .env("TEST_CS", env!("CARGO_BIN_EXE_cs"))
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(root.join("bin")).chain(std::env::split_paths(
                    &std::env::var_os("PATH").unwrap_or_default(),
                )),
            )
            .unwrap(),
        )
        .current_dir(root)
        .output()
        .unwrap()
}

fn cs(root: &Path, args: &[&str]) -> String {
    let output = command(root, args);
    assert!(
        output.status.success(),
        "cs {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn assert_failure_preserves_write(native: bool, complete: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "fixture",
        ],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }
    cs(root, &["init"]);
    fs::create_dir(root.join("bin")).unwrap();
    // Gate commands inherit the environment but receive no molecule id.
    // The generated id is supplied in a fixture file after nucleation.
    // Native smoke functions already execute cargo through PATH: this test
    // executable exercises their failure route without running real Cargo.
    let transition = if complete {
        "\"$TEST_CS\" complete \"$id\" --ignore-mindguard --reason concurrent-completion"
    } else {
        "\"$TEST_CS\" tag \"$id\" --add concurrent-marker"
    };
    let script = root.join("bin/cargo");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -eu\nid=$(cat molecule-id)\n\"$TEST_CS\" tag \"$id\" --add concurrent-marker\n{transition}\necho executor-failed >&2\nexit 17\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let executor = if native {
        "native = 'cosmon::smoke::cargo_check'"
    } else {
        "command = 'sh bin/cargo'"
    };
    fs::write(
        root.join(".cosmon/formulas/revision.formula.toml"),
        format!(
            "formula = 'revision'\nversion = 1\nid_prefix = 'task'\n\n\
             [[steps]]\nid = 'check'\ntitle = 'Fail after writing'\n\
             description = 'Preserve concurrent state.'\n{executor}\n"
        ),
    )
    .unwrap();
    cs(root, &["trust"]);
    let created: serde_json::Value =
        serde_json::from_str(&cs(root, &["--json", "nucleate", "revision"])).unwrap();
    let id = created["id"].as_str().unwrap();
    fs::write(root.join("molecule-id"), id).unwrap();
    let output = command(root, &["--json", "tackle", id]);
    assert_eq!(output.status.success(), !native);
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let reported = if native { "error" } else { "reason" };
    assert!(response[reported]
        .as_str()
        .unwrap()
        .contains("executor-failed"));
    let state: serde_json::Value = serde_json::from_slice(
        &fs::read(
            root.join(".cosmon/state/fleets/default/molecules")
                .join(id)
                .join("state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(state["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tag| tag == "concurrent-marker"));
    let expected = if complete { "completed" } else { "collapsed" };
    assert_eq!(state["status"], expected);
    assert_eq!(response["result"], expected);
    if !complete {
        assert!(state["collapse_reason"]
            .as_str()
            .unwrap()
            .contains("executor-failed"));
    }
    let events = fs::read_to_string(root.join(".cosmon/state/events.jsonl")).unwrap();
    let failure = if native {
        "native_failed"
    } else {
        "gate_failed"
    };
    assert!(events.lines().any(|line| {
        line.contains(failure) && line.contains(id) && line.contains("executor-failed")
    }));
}

#[test]
fn gate_failure_preserves_concurrent_tag() {
    assert_failure_preserves_write(false, false);
}

#[test]
fn gate_failure_preserves_concurrent_completion() {
    assert_failure_preserves_write(false, true);
}

#[test]
fn native_failure_preserves_concurrent_tag() {
    assert_failure_preserves_write(true, false);
}

#[test]
fn native_failure_preserves_concurrent_completion() {
    assert_failure_preserves_write(true, true);
}

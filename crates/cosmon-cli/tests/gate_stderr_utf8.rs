// SPDX-License-Identifier: AGPL-3.0-only

//! Failed formula gates must report Unicode stderr and persist their failure.

use std::fs;
use std::path::Path;
use std::process::Command;

fn cs(root: &Path, args: &[&str]) -> String {
    let output =
        Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/no-pilot-env.sh"))
            .arg(env!("CARGO_BIN_EXE_cs"))
            .args(args)
            .env_remove("COSMON_CONFIG")
            .env_remove("COSMON_STATE_DIR")
            .env("COSMON_TRUST_DIR", root.join("trust"))
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .current_dir(root)
            .output()
            .unwrap();
    assert!(
        output.status.success(),
        "cs {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn failed_gate_reports_unicode_tail_through_cs() {
    for leading in ["é", "👻"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(git.status.success());
        let commit = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "fixture",
            ])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(commit.status.success());
        cs(root, &["init"]);
        fs::write(
            root.join(".cosmon/formulas/utf8-gate.formula.toml"),
            "formula = 'utf8-gate'\nversion = 1\nid_prefix = 'task'\n\
             [[steps]]\nid = 'check'\ntitle = 'Check stderr'\n\
             description = 'Report a failing command.'\n\
             command = 'cat gate-stderr.txt >&2; exit 7'\n",
        )
        .unwrap();
        let ending = "a".repeat(499);
        fs::write(root.join("gate-stderr.txt"), format!("{leading}{ending}")).unwrap();
        cs(root, &["trust"]);
        let created = cs(root, &["--json", "nucleate", "utf8-gate"]);
        let created: serde_json::Value = serde_json::from_str(&created).unwrap();
        let id = created["id"].as_str().unwrap();
        let response = cs(root, &["--json", "tackle", id]);
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"], "collapsed");
        assert_eq!(
            response["reason"],
            format!("gate failed (exit 7): {ending}")
        );
        let state = root
            .join(".cosmon/state/fleets/default/molecules")
            .join(id)
            .join("state.json");
        let state: serde_json::Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        assert_eq!(state["status"], "collapsed");
        let events =
            cosmon_state::event_log::read_all(root.join(".cosmon/state/events.jsonl")).unwrap();
        let tail = events.iter().find_map(|envelope| match &envelope.event {
            cosmon_core::event_v2::EventV2::GateFailed { stderr_tail, .. } => {
                Some(stderr_tail.as_str())
            }
            _ => None,
        });
        assert_eq!(tail, Some(ending.as_str()));
        assert!(tail.is_some_and(|s| s.len() <= 500 && s.ends_with("aaa")));
    }
}

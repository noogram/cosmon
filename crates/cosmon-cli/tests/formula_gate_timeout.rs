// SPDX-License-Identifier: AGPL-3.0-only

//! Formula gate deadlines stop the command through both CLI entry points.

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

fn timeout_fixture(root: &Path, evolve: bool, tree: bool) -> (String, std::path::PathBuf) {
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
    let formula = root.join(".cosmon/formulas/deadline.formula.toml");
    let first = if evolve {
        "[[steps]]\nid = 'prepare'\ntitle = 'Prepare'\ndescription = 'Prepare the gate.'\n\n"
    } else {
        ""
    };
    let needs = if evolve { "needs = ['prepare']\n" } else { "" };
    // The tree case lets the shell reap its child on TERM. The exec case
    // ignores TERM and requires the supervisor's KILL escalation.
    let command = if tree {
        "echo $$ > gate.pid; trap 'wait; exit 0' TERM; sleep 30 & echo $! > child.pid; echo captured-stdout; echo captured-stderr >&2; wait"
    } else {
        "echo $$ > gate.pid; echo captured-stdout; echo captured-stderr >&2; trap '' TERM; exec sleep 30"
    };
    fs::write(
        &formula,
        format!(
            "formula = 'deadline'\nversion = 1\nid_prefix = 'task'\n\n{first}\
             [[steps]]\nid = 'check'\n{needs}title = 'Bounded gate'\n\
             description = 'Stop at the deadline.'\ntimeout = 2\ncommand = \"{command}\"\n"
        ),
    )
    .unwrap();
    cs(root, &["trust"]);
    let created: serde_json::Value =
        serde_json::from_str(&cs(root, &["--json", "nucleate", "deadline"])).unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    if evolve {
        // Isolate step advancement without launching a paid worker, as in
        // briefing_edits.rs. The generated id and all other state stay intact.
        let state_path = molecule_dir(root, &id).join("state.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        state["status"] = "running".into();
        fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    (id, formula)
}

fn molecule_dir(root: &Path, id: &str) -> std::path::PathBuf {
    root.join(".cosmon/state/fleets/default/molecules").join(id)
}

fn assert_deadline(evolve: bool) {
    for tree in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, formula) = timeout_fixture(root, evolve, tree);
        let started = std::time::Instant::now();
        if evolve {
            let response = cs(
                root,
                &[
                    "--json",
                    "evolve",
                    &id,
                    "--evidence",
                    "prepared",
                    "--formula",
                    formula.to_str().unwrap(),
                ],
            );
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["completed_step"], "prepare");
        } else {
            let response: serde_json::Value =
                serde_json::from_str(&cs(root, &["--json", "tackle", &id])).unwrap();
            assert_eq!(response["result"], "collapsed");
            assert!(response["reason"].as_str().unwrap().contains("timed out"));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "gate timeout did not stop the command: {:?}",
            started.elapsed()
        );
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(molecule_dir(root, &id).join("state.json")).unwrap())
                .unwrap();
        assert_eq!(state["status"], "collapsed");
        assert!(state["collapse_reason"]
            .as_str()
            .unwrap()
            .contains("timed out"));
        let pid: i32 = fs::read_to_string(root.join("gate.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
            "gate process group survived the deadline"
        );
        if tree {
            let child: i32 = fs::read_to_string(root.join("child.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(child), None),
                Err(nix::errno::Errno::ESRCH),
                "gate descendant survived the deadline"
            );
        }
        let log = fs::read_to_string(molecule_dir(root, &id).join("gate-output.log")).unwrap();
        assert!(log.contains("--- stdout ---\ncaptured-stdout\n"));
        assert!(log.contains("--- stderr ---\ncaptured-stderr\n"));
    }
}

#[test]
fn tackle_gate_timeout_stops_process_group() {
    assert_deadline(false);
}

#[test]
fn evolve_gate_timeout_stops_process_group() {
    assert_deadline(true);
}

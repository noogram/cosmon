// SPDX-License-Identifier: AGPL-3.0-only

//! `cs tackle --if-needed` (issue #217): re-running tackle on an
//! already-dispatched molecule succeeds when the recorded dispatch matches.
//!
//! One real dispatch through the `cs` binary, with a stub `claude` on `PATH`
//! (no model call) and a private tmux server, then the four cases the issue
//! names against that single worker.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const MODEL: &str = "claude-sonnet-4-6";

fn cs(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.current_dir(cwd)
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .env_remove("COSMON_DEFAULT_ADAPTER")
        .env("COSMON_CONFIG_HOME", cwd.join("isolated-config-home"));
    cmd
}

/// A `claude` that never talks to a model: it paints the composer line the
/// spawn postcondition looks for, then idles so the session stays alive.
fn install_stub_claude(dir: &Path, launched: &Path) -> std::path::PathBuf {
    let bin = dir.join("stub-bin");
    fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\n\
         case \"$1\" in --version|-v) echo 'stub-claude 0.0.0'; exit 0;; esac\n\
         for arg do [ \"$arg\" != '-p' ] || exit 0; done\n\
         : > '{}'\n\
         stty -echo 2>/dev/null\n\
         printf '\\342\\235\\257 Type your message\\n'\n\
         exec sleep 600\n",
        launched.display()
    );
    let path = bin.join("claude");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn wait_for(path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Number of tmux sessions on the test's private server (0 when it is down).
fn session_count(socket: &str) -> usize {
    let out = Command::new("tmux")
        .args(["-L", socket, "list-sessions", "-F", "#{session_name}"])
        .output()
        .unwrap();
    if !out.status.success() {
        return 0;
    }
    String::from_utf8_lossy(&out.stdout).lines().count()
}

#[test]
fn tackle_if_needed_succeeds_only_on_a_matching_live_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let state_dir = root.join("state");
    let formulas_dir = root.join("formulas");
    let launched = root.join("launched");
    fs::create_dir_all(&formulas_dir).unwrap();

    let formula = "formula = \"if-needed\"\nversion = 1\ndescription = \"one step\"\n\
                   id_prefix = \"in\"\n\n[[steps]]\nid = \"step-1\"\ntitle = \"Step 1\"\n\
                   description = \"work\"\nacceptance = \"done\"\n";
    fs::write(formulas_dir.join("if-needed.formula.toml"), formula).unwrap();

    let project_id = format!("if-needed-{}", std::process::id());
    fs::create_dir_all(root.join(".cosmon")).unwrap();
    fs::write(
        root.join(".cosmon/config.toml"),
        format!("[project]\nproject_id = \"{project_id}\"\n"),
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@cosmon.invalid"][..],
        &["config", "user.name", "cosmon-test"][..],
        &["add", ".cosmon/config.toml"][..],
        &["commit", "-q", "-m", "test: initialize fixture"][..],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }

    let nucleated = cs(root)
        .args([
            "--json",
            "nucleate",
            "if-needed",
            "--store-dir",
            state_dir.to_str().unwrap(),
            "--formulas-dir",
            formulas_dir.to_str().unwrap(),
        ])
        .output()
        .expect("nucleate");
    assert!(nucleated.status.success(), "{}", stderr(&nucleated));
    let molecule: serde_json::Value = serde_json::from_slice(&nucleated.stdout).unwrap();
    let mol_id = molecule["id"].as_str().unwrap().to_owned();

    let socket = project_id.clone();
    let stub_dir = install_stub_claude(root, &launched);
    let path = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let tackle = |extra: &[&str]| -> Output {
        cs(root)
            .env("PATH", &path)
            .env("COSMON_ALLOW_NO_WORKTREE", "1")
            .env(
                "CLAUDE_CODE_OAUTH_TOKEN",
                "test-placeholder-not-a-credential",
            )
            .args(["tackle", &mol_id, "--no-worktree", "--config"])
            .arg(&state_dir)
            .args(extra)
            .output()
            .expect("tackle")
    };
    let kill_server = || {
        let _ = Command::new("tmux")
            .args(["-L", &socket, "kill-server"])
            .output();
    };
    let state_json = || fs::read(find_state_json(&state_dir, &mol_id)).unwrap();

    let first = tackle(&["--adapter", "claude", "--model", MODEL]);
    let ran = wait_for(&launched);
    if !first.status.success() || !ran {
        kill_server();
        panic!("first dispatch failed: {}", stderr(&first));
    }
    assert_eq!(session_count(&socket), 1);
    let recorded = state_json();

    // Case 4 (unchanged default): a plain second tackle is the existing failure.
    let plain = tackle(&[]);
    assert!(!plain.status.success());
    assert!(
        stderr(&plain).contains("dispatch claim lost for"),
        "plain re-tackle changed its message: {}",
        stderr(&plain)
    );

    // Case 1: --if-needed on a matching live dispatch is a no-op success.
    let again = tackle(&["--if-needed"]);
    let line = stdout(&again);
    let accepted = again.status.success()
        && line.starts_with("already dispatched to ")
        && line
            .trim_end()
            .ends_with(&format!("(adapter claude, model {MODEL})"))
        && line.trim_end().lines().count() == 1;
    let explicit = tackle(&["--if-needed", "--adapter", "claude"]);
    let explicit_ok = explicit.status.success();
    let model_only = tackle(&["--json", "--if-needed", "--model", MODEL]);
    let workers = session_count(&socket);
    let unchanged = state_json() == recorded;

    // Case 2: a different explicit adapter or model keeps the failure.
    let other_adapter = tackle(&["--if-needed", "--adapter", "codex"]);
    let other_model = tackle(&["--if-needed", "--model", "claude-not-the-recorded-one"]);

    // `--if-needed` with `--force` is a usage error.
    let conflict = tackle(&["--if-needed", "--force"]);

    // Case 3: a dead worker keeps the failure and names `--force`.
    kill_server();
    let dead = tackle(&["--if-needed"]);
    kill_server();

    // A dispatch claim survives both worker death and an explicit purge.
    // Plain tackle keeps its claim-lost refusal; --force starts a new worker.
    for purge_worker in [false, true] {
        let before: serde_json::Value = serde_json::from_slice(&state_json()).unwrap();
        assert_eq!(before["status"], "running");
        if purge_worker {
            let worker = before["process"]["worker_id"].as_str().unwrap();
            let purged = cs(root)
                .args(["purge", worker, "--config"])
                .arg(&state_dir)
                .output()
                .unwrap();
            assert!(purged.status.success(), "{}", stderr(&purged));
            let after: serde_json::Value = serde_json::from_slice(&state_json()).unwrap();
            assert_eq!(after["status"], "running", "purge must not collapse");
            assert_eq!(
                after["process"], before["process"],
                "purge retains the claim"
            );
        }
        let refused = tackle(&[]);
        let after_refusal = state_json();
        fs::remove_file(&launched).unwrap();
        let forced = tackle(&["--force", "--adapter", "claude", "--model", MODEL]);
        let respawned = forced.status.success() && wait_for(&launched);
        let workers_after_force = session_count(&socket);
        kill_server();

        assert!(
            !refused.status.success(),
            "plain re-tackle unexpectedly dispatched (purged={purge_worker})"
        );
        assert!(
            stderr(&refused).contains("dispatch claim lost for"),
            "plain refusal (purged={purge_worker}): {}",
            stderr(&refused)
        );
        let after: serde_json::Value = serde_json::from_slice(&after_refusal).unwrap();
        assert_eq!(after["status"], "running");
        assert_eq!(after["process"], before["process"]);
        assert!(
            respawned,
            "forced re-tackle (purged={purge_worker}): {}",
            stderr(&forced)
        );
        assert_eq!(workers_after_force, 1, "--force must respawn one worker");
    }

    assert!(accepted, "--if-needed: {line:?} / {}", stderr(&again));
    assert!(explicit_ok, "{}", stderr(&explicit));
    assert!(model_only.status.success(), "{}", stderr(&model_only));
    let json: serde_json::Value = serde_json::from_slice(&model_only.stdout).unwrap();
    assert_eq!(json["already_dispatched"], true);
    assert_eq!(json["molecule_id"], mol_id);
    assert_eq!(json["adapter"], "claude");
    assert_eq!(json["model"], MODEL);
    assert_eq!(workers, 1, "--if-needed must not spawn a second worker");
    assert!(unchanged, "--if-needed must not change state.json");
    assert!(!other_adapter.status.success());
    assert!(stderr(&other_adapter).contains("dispatch claim lost for"));
    assert!(!other_model.status.success());
    assert!(stderr(&other_model).contains("dispatch claim lost for"));
    assert_eq!(conflict.status.code(), Some(2), "{}", stderr(&conflict));
    assert!(!dead.status.success());
    assert!(
        stderr(&dead).contains("--force"),
        "dead-worker failure must name --force: {}",
        stderr(&dead)
    );
}

/// Locate `<mol_id>/state.json` under the store, whatever the fleet layout.
fn find_state_json(state_dir: &Path, mol_id: &str) -> std::path::PathBuf {
    fn walk(dir: &Path, mol_id: &str) -> Option<std::path::PathBuf> {
        for entry in fs::read_dir(dir).ok()? {
            let p = entry.ok()?.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n == mol_id) && p.join("state.json").exists() {
                    return Some(p.join("state.json"));
                }
                if let Some(found) = walk(&p, mol_id) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(state_dir, mol_id).expect("state.json for the molecule")
}

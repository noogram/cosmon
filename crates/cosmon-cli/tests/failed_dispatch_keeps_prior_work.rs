// SPDX-License-Identifier: AGPL-3.0-only

//! A credential refusal after provisioning must leave earlier work recoverable.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const DRAFT: &[u8] = b"uncommitted\0bytes\n";
const NOTE: &str = "cs tackle: rollback preserved pre-existing ";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn cs(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    // Start empty to exclude pilot state, CLAUDE_CODE_OAUTH_TOKEN and
    // CLAUDE_SECURESTORAGE_CONFIG_DIR even when run outside the gate wrapper.
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .env("CLAUDE_CONFIG_DIR", root.join("claude-config"))
        .env("COSMON_CONFIG_HOME", root.join("cosmon-config"));
    cmd
}

fn galaxy() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("claude-config")).unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    for (name, code) in [("claude", 0), ("tmux", 1)] {
        let path = root.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(root, &["init", "-q", "-b", "main", "."]);
    git(root, &["config", "user.email", "test@noogram.org"]);
    git(root, &["config", "user.name", "Noogram"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["commit", "--allow-empty", "-m", "root"]);
    assert!(cs(root).arg("init").status().unwrap().success());
    let out = cs(root)
        .args([
            "--json",
            "nucleate",
            "task-work",
            "--kind",
            "task",
            "--var",
            "topic=failed dispatch",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let mol: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    (tmp, mol["id"].as_str().unwrap().to_owned())
}

fn refuse(root: &Path, id: &str, extra: &[&str]) -> String {
    let mut cmd = cs(root);
    if extra.contains(&"--no-worktree") {
        cmd.env("COSMON_ALLOW_NO_WORKTREE", "1");
    }
    let out = cmd
        .args(["tackle", id, "--adapter", "claude"])
        .args(extra)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("no usable Claude Code credential"),
        "{stderr}"
    );
    stderr
}

fn prior_work(root: &Path, path: &Path, branch: &str) -> String {
    git(
        root,
        &["worktree", "add", "-b", branch, path.to_str().unwrap()],
    );
    fs::write(path.join("saved"), "prior work").unwrap();
    git(path, &["add", "saved"]);
    git(path, &["commit", "-m", "prior work"]);
    fs::write(path.join("draft"), DRAFT).unwrap();
    git(path, &["rev-parse", "HEAD"])
}

fn check_retry(extra: &[&str]) {
    let (tmp, id) = galaxy();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.join(".worktrees").join(&id);
    let branch = format!("feat/{id}");
    let tip = prior_work(&root, &path, &branch);
    let stderr = refuse(&root, &id, extra);
    assert!(path.is_dir(), "{stderr}");
    assert_eq!(fs::read(path.join("draft")).unwrap(), DRAFT);
    assert_eq!(git(&root, &["rev-parse", &branch]), tip);
    let line = format!("{NOTE}worktree {} and branch {branch}", path.display());
    assert!(stderr.lines().any(|s| s == line), "{stderr}");
}

#[test]
fn retry_keeps_prior_work() {
    check_retry(&[]);
}

#[test]
fn forced_retry_keeps_prior_work() {
    check_retry(&["--force"]);
}

#[test]
fn branch_only_keeps_tip_and_removes_new_worktree() {
    let (tmp, id) = galaxy();
    let root = tmp.path();
    let path = root.join(".worktrees").join(&id);
    let branch = format!("feat/{id}");
    let tip = prior_work(root, &path, &branch);
    fs::remove_file(path.join("draft")).unwrap();
    git(root, &["worktree", "remove", path.to_str().unwrap()]);
    let stderr = refuse(root, &id, &[]);
    assert!(!path.exists());
    assert_eq!(git(root, &["rev-parse", &branch]), tip);
    let line = format!("{NOTE}branch {branch}");
    assert!(stderr.lines().any(|s| s == line), "{stderr}");
}

#[test]
fn fresh_dispatch_removes_both() {
    let (tmp, id) = galaxy();
    let root = tmp.path();
    let stderr = refuse(root, &id, &[]);
    assert!(!root.join(".worktrees").join(&id).exists());
    assert!(git(root, &["branch", "--list", &format!("feat/{id}")]).is_empty());
    assert!(!stderr.contains(NOTE));
}

#[test]
fn explicit_workdir_keeps_user_branch_and_draft() {
    let (tmp, id) = galaxy();
    let root = tmp.path();
    let path = root.join("custom");
    let tip = prior_work(root, &path, "custom-work");
    let stderr = refuse(root, &id, &["--workdir", path.to_str().unwrap()]);
    assert!(path.is_dir(), "{stderr}");
    assert_eq!(fs::read(path.join("draft")).unwrap(), DRAFT);
    assert_eq!(git(root, &["rev-parse", "custom-work"]), tip);
    let line = format!("{NOTE}worktree {}", path.display());
    assert!(stderr.lines().any(|s| s == line), "{stderr}");
    assert!(!stderr.contains(&format!("feat/{id}")), "{stderr}");
}

#[test]
fn no_worktree_leaves_checkout_alone_without_a_note() {
    let (tmp, id) = galaxy();
    let root = tmp.path();
    let tip = git(root, &["rev-parse", "HEAD"]);
    fs::write(root.join("draft"), DRAFT).unwrap();
    let stderr = refuse(root, &id, &["--no-worktree"]);
    assert_eq!(git(root, &["branch", "--show-current"]), "main");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), tip);
    assert_eq!(fs::read(root.join("draft")).unwrap(), DRAFT);
    assert!(!stderr.contains(NOTE));
}

#[test]
fn damaged_registry_refuses_dispatch_and_removes_new_worktree_and_branch() {
    let (tmp, id) = galaxy();
    let root = tmp.path();
    let registry = root.join(".cosmon/state/fleet.json");
    let damaged = br#"{"workers":{}"#;
    fs::write(&registry, damaged).unwrap();

    let out = cs(root)
        .args(["tackle", &id, "--adapter", "claude"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(code) if code != 0),
        "{stderr}"
    );
    assert!(stderr.contains("fleet.json"), "{stderr}");
    assert_eq!(fs::read(registry).unwrap(), damaged);
    assert!(!root.join(".worktrees").join(&id).exists());
    assert!(git(root, &["branch", "--list", &format!("feat/{id}")]).is_empty());
}

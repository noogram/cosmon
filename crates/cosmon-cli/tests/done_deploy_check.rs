// SPDX-License-Identifier: AGPL-3.0-only

//! When `cs done` compares the installed `cs` with the tree it has merged.
//!
//! After a `post_merge` hook the comparison answers "did the deploy refresh the
//! binary?". It has a meaning only in the repository `cs` is built from. In any
//! other one the two trees never match, and the warning came after every
//! landing, with the advice to run a recipe the repository does not have.
//!
//! Every test drives the real `cs` binary. The installed one is a script, first
//! on the `PATH`, that answers `__build-tree`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// What makes a repository the one `cs` is built from.
const CS_CRATE: (&str, &str) = (
    "crates/cosmon-cli/Cargo.toml",
    "[package]\nname = \"cosmon-cli\"\n\n[[bin]]\nname = \"cs\"\npath = \"src/main.rs\"\n",
);

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

struct Galaxy {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    home: PathBuf,
    bin: PathBuf,
}

impl Galaxy {
    /// A galaxy whose hook succeeds, with `files` on `main`. The installed `cs`
    /// says it was built from the tree that the shell command `tree` prints.
    fn new(files: &[(&str, &str)], tree: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let galaxy = Self {
            repo: tmp.path().join("repo"),
            home: tmp.path().join("home"),
            bin: tmp.path().join("bin"),
            _tmp: tmp,
        };
        fs::create_dir_all(galaxy.repo.join(".cosmon/state")).unwrap();
        fs::create_dir_all(galaxy.repo.join(".cosmon/formulas")).unwrap();
        fs::create_dir_all(&galaxy.home).unwrap();
        fs::create_dir_all(&galaxy.bin).unwrap();

        let installed = galaxy.bin.join("cs");
        let repo = galaxy.repo.display();
        fs::write(&installed, format!("#!/bin/sh\ncd '{repo}' && {tree}\n")).unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();

        galaxy.git(&["init", "-q", "-b", "main"]);
        galaxy.git(&["config", "user.email", "test@example.com"]);
        galaxy.git(&["config", "user.name", "Test"]);
        galaxy.git(&["config", "commit.gpgsign", "false"]);
        galaxy.write(
            ".cosmon/config.toml",
            "[project]\nproject_id = \"deploy-check\"\n\n[hooks]\npost_merge = \"true\"\n",
        );
        galaxy.write(".cosmon/state/fleet.json", "{}\n");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.cosmon/formulas/task-work.formula.toml"),
            galaxy.repo.join(".cosmon/formulas/task-work.formula.toml"),
        )
        .unwrap();
        galaxy.write(".gitignore", ".cosmon/state/\n.worktrees/\n");
        for (path, contents) in files {
            galaxy.write(path, contents);
        }
        galaxy.git(&["add", "-A"]);
        galaxy.git(&["commit", "-qm", "base"]);
        galaxy
    }

    fn cs(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_cs"))
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env_remove("COSMON_CONFIG_HOME")
            .env("HOME", &self.home)
            .env("PATH", path)
            .env("COSMON_STATE_DIR", self.repo.join(".cosmon/state"))
            .env("COSMON_CONFIG", self.repo.join(".cosmon/config.toml"))
            .env("COSMON_TRUST_DIR", self.home.join("trust"))
            .env("COSMON_ASSUME_TRUSTED", "1")
            .env("GIT_PAGER", "cat")
            .current_dir(self.repo.join(".cosmon/state"))
            .args(args)
            .output()
            .expect("spawn cs")
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {}", combined(&out));
    }

    fn write(&self, path: &str, contents: &str) {
        let full = self.repo.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, contents).unwrap();
    }

    /// Land one documentation file with `cs done`. Answers what it printed and
    /// what the journal says of the hook.
    fn land(&self) -> (String, serde_json::Value) {
        let out = self.cs(&["--json", "nucleate", "task-work", "--var", "topic=deploy"]);
        assert!(out.status.success(), "nucleate: {}", combined(&out));
        let said: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let id = said["id"].as_str().expect("nucleate id").to_owned();
        let out = self.cs(&["--json", "collapse", &id, "--reason", "fixture"]);
        assert!(out.status.success(), "collapse: {}", combined(&out));
        self.git(&["checkout", "-q", "-b", &format!("feat/{id}")]);
        self.write("docs/note.md", "note\n");
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "worker change"]);
        self.git(&["checkout", "-q", "main"]);

        let out = self.cs(&["done", &id, "--no-auto-propel"]);
        let text = combined(&out);
        assert_eq!(out.status.code(), Some(0), "{text}");
        let journal = fs::read_to_string(self.repo.join(".cosmon/state/events.jsonl")).unwrap();
        let hooks: Vec<serde_json::Value> = journal
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|event: &serde_json::Value| event["type"] == "post_merge_hook")
            .collect();
        assert_eq!(hooks.len(), 1, "{text}");
        (text, hooks[0]["result"].clone())
    }
}

/// A hook that succeeds in a galaxy of its own says nothing about `cs`: no
/// warning, no advice, and no field that reads as a failed deploy.
#[test]
fn a_galaxy_that_does_not_build_cs_gets_no_deploy_check() {
    let galaxy = Galaxy::new(&[("README.md", "a galaxy\n")], "echo 0123456789abcdef");
    let (text, hook) = galaxy.land();
    for said in ["DEPLOY GAP", "deploy unverified", "just install"] {
        assert!(!text.contains(said), "{said}:\n{text}");
    }
    assert_eq!(
        hook,
        serde_json::json!({ "disposition": "ran", "exit_code": 0 })
    );
}

/// The check still bites where it has a meaning, whatever the directory of the
/// clone is called.
#[test]
fn a_stale_cs_is_still_reported_where_cs_is_built() {
    let galaxy = Galaxy::new(&[CS_CRATE], "echo 0123456789abcdef");
    let (text, hook) = galaxy.land();
    assert!(text.contains("DEPLOY GAP"), "{text}");
    assert_eq!(hook["deploy_verified"], false, "{hook}");
}

/// And it still confirms a deploy that refreshed the binary.
#[test]
fn a_fresh_cs_is_still_confirmed_where_cs_is_built() {
    let galaxy = Galaxy::new(&[CS_CRATE], "git rev-parse 'HEAD^{tree}'");
    let (text, hook) = galaxy.land();
    assert!(!text.contains("DEPLOY GAP"), "{text}");
    assert_eq!(hook["deploy_verified"], true, "{hook}");
}

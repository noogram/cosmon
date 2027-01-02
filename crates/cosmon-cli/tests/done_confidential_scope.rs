// SPDX-License-Identifier: AGPL-3.0-only

//! What the confidentiality scan of `cs done` reads, and what its refusal
//! leaves behind (ADR-128).
//!
//! The scan answers for the files the landing brought. A listed term that is
//! on the base already is somebody else's, and must not block every later
//! landing. A refusal leaves the merge on the base and the molecule open: the
//! next `cs done` looks at the same files again and, once the term is gone,
//! runs the `post_merge` hook the refusal held back.
//!
//! Every test drives the real `cs` binary on a real repository, with a
//! throwaway home directory: a machine-wide list of terms would count too.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The listed term. `README*` and `docs/` are the published files.
const TERM: &str = "zorglub";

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
    /// One line per run of the `post_merge` hook.
    hook_runs: PathBuf,
}

impl Galaxy {
    /// A galaxy with one commit on `main`, whose README holds `readme`.
    fn new(readme: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        let hook_runs = tmp.path().join("hook-runs");
        fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        fs::create_dir_all(repo.join(".cosmon/formulas")).unwrap();
        fs::create_dir_all(&home).unwrap();
        let galaxy = Self {
            _tmp: tmp,
            repo,
            home,
            hook_runs,
        };
        galaxy.git(&["init", "-q", "-b", "main"]);
        galaxy.git(&["config", "user.email", "test@example.com"]);
        galaxy.git(&["config", "user.name", "Test"]);
        galaxy.git(&["config", "commit.gpgsign", "false"]);
        let config = format!(
            "[project]\nproject_id = \"confidential-scope\"\n\n\
             [hooks]\npost_merge = \"echo ran >> '{}'\"\n\n\
             [confidential_blocklist]\nforbidden_substrings = [\"{TERM}\"]\n\
             publish_globs = [\"README*\", \"docs/**\"]\n",
            galaxy.hook_runs.display()
        );
        galaxy.write(".cosmon/config.toml", &config);
        galaxy.write(".cosmon/state/fleet.json", "{}\n");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.cosmon/formulas/task-work.formula.toml"),
            galaxy.repo.join(".cosmon/formulas/task-work.formula.toml"),
        )
        .unwrap();
        galaxy.write(".gitignore", ".cosmon/state/\n.worktrees/\n");
        galaxy.write("README.md", readme);
        galaxy.commit_all("base");
        galaxy
    }

    fn cs(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cs"))
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env_remove("COSMON_CONFIG_HOME")
            .env("HOME", &self.home)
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

    fn git_with(&self, reflog_action: Option<&str>, args: &[&str]) -> String {
        let mut git = Command::new("git");
        git.arg("-C").arg(&self.repo).args(args);
        if let Some(action) = reflog_action {
            git.env("GIT_REFLOG_ACTION", action);
        }
        let out = git.output().expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {}", combined(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_with(None, args)
    }

    fn write(&self, path: &str, contents: &str) {
        let full = self.repo.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, contents).unwrap();
    }

    fn commit_all(&self, subject: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", subject]);
    }

    /// A molecule whose branch, cut from `main`, adds `files`.
    fn mission(&self, files: &[(&str, &str)]) -> Mission<'_> {
        let out = self.cs(&["--json", "nucleate", "task-work", "--var", "topic=scope"]);
        assert!(out.status.success(), "nucleate: {}", combined(&out));
        let said: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let id = said["id"].as_str().expect("nucleate id").to_owned();
        let out = self.cs(&["--json", "collapse", &id, "--reason", "fixture"]);
        assert!(out.status.success(), "collapse: {}", combined(&out));
        let branch = format!("feat/{id}");
        self.git(&["branch", &branch, "main"]);
        let mission = Mission {
            galaxy: self,
            id,
            branch,
        };
        if !files.is_empty() {
            mission.worker_commits(files);
        }
        mission
    }

    fn hook_runs(&self) -> usize {
        fs::read_to_string(&self.hook_runs).map_or(0, |runs| runs.lines().count())
    }

    fn journal(&self) -> String {
        fs::read_to_string(self.repo.join(".cosmon/state/events.jsonl")).unwrap()
    }
}

struct Mission<'a> {
    galaxy: &'a Galaxy,
    id: String,
    branch: String,
}

impl Mission<'_> {
    fn worker_commits(&self, files: &[(&str, &str)]) {
        self.galaxy.git(&["checkout", "-q", &self.branch]);
        for (path, contents) in files {
            self.galaxy.write(path, contents);
        }
        self.galaxy.commit_all("worker change");
        self.galaxy.git(&["checkout", "-q", "main"]);
    }

    fn done(&self) -> Output {
        self.galaxy.cs(&["done", &self.id, "--no-auto-propel"])
    }

    fn stamped(&self) -> bool {
        let path = self
            .galaxy
            .repo
            .join(".cosmon/state/fleets/default/molecules")
            .join(&self.id)
            .join("state.json");
        let state: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        !state["merged_at"].is_null()
    }

    /// `cs done` closes the molecule, and the hook has run `hook_runs` times.
    fn assert_closed(&self, hook_runs: usize) -> String {
        let out = self.done();
        let text = combined(&out);
        assert_eq!(out.status.code(), Some(0), "{text}");
        assert!(self.stamped(), "{text}");
        assert_eq!(self.galaxy.hook_runs(), hook_runs, "hook runs:\n{text}");
        text
    }

    /// `cs done` refuses because of `file`, and the molecule is still open.
    fn assert_refused_for(&self, file: &str) -> String {
        let out = self.done();
        let text = combined(&out);
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains(&format!("file:      {file}")), "{text}");
        assert!(
            !self.stamped(),
            "a refused landing must not read as finished:\n{text}"
        );
        assert_eq!(self.galaxy.hook_runs(), 0, "nothing is published:\n{text}");
        text
    }

    /// What a `cs done` killed during its gate leaves: a dispatch without a
    /// verdict, and its merge.
    fn merge_by_a_killed_run(&self) {
        let galaxy = self.galaxy;
        let journal = galaxy.journal();
        let last: serde_json::Value =
            serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        let line = serde_json::json!({
            "seq": last["seq"].as_u64().unwrap() + 1,
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "type": "merge_dispatched",
            "molecule": self.id.as_str(),
            "branch": self.branch.as_str(),
        });
        fs::write(
            galaxy.repo.join(".cosmon/state/events.jsonl"),
            format!("{journal}{line}\n"),
        )
        .unwrap();
        let onto = galaxy.git(&["rev-parse", "main"]);
        galaxy.git_with(
            Some(&format!("cs done {} onto {onto}", self.id)),
            &["merge", "-q", "--no-ff", "--no-edit", &self.branch],
        );
    }
}

fn leak() -> String {
    format!("made for {TERM}\n")
}

/// The term is somebody else's: it was on the base before the branch landed.
#[test]
fn a_term_already_on_the_base_does_not_block_a_clean_branch() {
    let galaxy = Galaxy::new(&leak());
    galaxy
        .mission(&[("docs/note.md", "clean\n")])
        .assert_closed(1);
}

/// A branch without commits brings no file, so there is nothing to scan. That
/// is not the same as not knowing what it brings.
#[test]
fn a_branch_without_commits_does_not_answer_for_the_base() {
    let galaxy = Galaxy::new(&leak());
    galaxy.mission(&[]).assert_closed(0);
}

/// The merge stays on the base, as before. The molecule stays open, and a
/// rerun that changes nothing is refused for the same file.
#[test]
fn a_term_the_branch_brings_is_refused_until_it_is_gone() {
    let galaxy = Galaxy::new("clean\n");
    let mission = galaxy.mission(&[("docs/leak.md", &leak())]);
    mission.assert_refused_for("docs/leak.md");
    let merge = galaxy.git(&["rev-parse", "main"]);
    assert_eq!(
        galaxy.git(&["rev-parse", "main^2"]),
        galaxy.git(&["rev-parse", &mission.branch]),
        "the merge stays on the base"
    );

    mission.assert_refused_for("docs/leak.md");
    assert_eq!(galaxy.git(&["rev-parse", "main"]), merge);
    assert!(
        !galaxy.journal().contains(TERM),
        "a journal can be published too"
    );
}

/// Once the term is gone the molecule closes, and the hook runs once.
#[test]
fn a_refused_landing_closes_once_the_branch_drops_the_term() {
    let galaxy = Galaxy::new("clean\n");
    let mission = galaxy.mission(&[("docs/leak.md", &leak())]);
    mission.assert_refused_for("docs/leak.md");
    mission.worker_commits(&[("docs/leak.md", "clean\n")]);
    mission.assert_closed(1);
}

/// Same, when the operator cleans the base: nothing is left to merge, and the
/// hook is still owed.
#[test]
fn a_refused_landing_closes_once_the_base_drops_the_term() {
    let galaxy = Galaxy::new("clean\n");
    let mission = galaxy.mission(&[("docs/leak.md", &leak())]);
    mission.assert_refused_for("docs/leak.md");
    galaxy.write("docs/leak.md", "clean\n");
    galaxy.commit_all("operator: drop the term");
    mission.assert_closed(1);
}

/// The base's reflog proves whose merge it is. When that reflog is gone, only
/// the journal says that this landing is still owed its gate and its hook.
#[test]
fn a_refused_landing_is_still_owed_when_the_reflog_is_gone() {
    let galaxy = Galaxy::new("clean\n");
    let mission = galaxy.mission(&[("docs/leak.md", &leak())]);
    mission.assert_refused_for("docs/leak.md");
    fs::remove_file(galaxy.repo.join(".git/logs/refs/heads/main")).unwrap();
    mission.assert_refused_for("docs/leak.md");
    galaxy.write("docs/leak.md", "clean\n");
    galaxy.commit_all("operator: drop the term");
    mission.assert_closed(1);
}

/// The second merge brings one clean file. The other file of the first merge
/// is still there and no scan has passed on it.
#[test]
fn cleaning_one_file_does_not_clear_the_other() {
    let galaxy = Galaxy::new("clean\n");
    let mission = galaxy.mission(&[("docs/a.md", &leak()), ("docs/b.md", &leak())]);
    mission.assert_refused_for("docs/a.md");
    mission.worker_commits(&[("docs/a.md", "clean\n")]);
    let text = mission.assert_refused_for("docs/b.md");
    assert!(!text.contains("docs/a.md"), "{text}");
}

/// The scan covers what the gate covers: a merge by a run that was killed is
/// part of it, also when the worker has committed since.
#[test]
fn a_merge_by_a_killed_run_is_scanned_with_the_gate_it_owes() {
    let galaxy = Galaxy::new("clean\n");
    let mission = galaxy.mission(&[("docs/leak.md", &leak())]);
    mission.merge_by_a_killed_run();
    mission.worker_commits(&[("docs/note.md", "clean\n")]);
    mission.assert_refused_for("docs/leak.md");
}

/// That range does not reach what was on the base before the killed run.
#[test]
fn a_clean_merge_by_a_killed_run_does_not_answer_for_the_base() {
    let galaxy = Galaxy::new(&leak());
    let mission = galaxy.mission(&[("docs/note.md", "clean\n")]);
    mission.merge_by_a_killed_run();
    mission.assert_closed(1);
}

/// How somebody lands the branch by hand.
const BY_HAND: [&[&str]; 2] = [
    &["merge", "-q", "--no-ff", "--no-edit"],
    &["merge", "-q", "--ff-only"],
];

/// A branch landed by hand answers for its own files. With `--no-ff` the base
/// can have gained the term after the branch was cut.
#[test]
fn a_branch_landed_by_hand_does_not_answer_for_the_base() {
    for how in BY_HAND {
        let galaxy = Galaxy::new("clean\n");
        let fast_forward = how.contains(&"--ff-only");
        if fast_forward {
            galaxy.write("README.md", &leak());
            galaxy.commit_all("somebody else's term");
        }
        let mission = galaxy.mission(&[("docs/note.md", "clean\n")]);
        if !fast_forward {
            galaxy.write("README.md", &leak());
            galaxy.commit_all("somebody else's term");
        }
        galaxy.git(&[how, &[mission.branch.as_str()]].concat());
        let text = mission.assert_closed(0);
        assert!(text.contains("landed_outside_cs_done"), "{text}");
    }
}

/// A refusal does not turn a landing by hand into one by `cs done`: the next
/// run owes it no gate and no hook, as before.
#[test]
fn a_refused_landing_by_hand_is_still_a_landing_by_hand() {
    for how in BY_HAND {
        let galaxy = Galaxy::new("clean\n");
        let mission = galaxy.mission(&[("docs/leak.md", &leak())]);
        galaxy.git(&[how, &[mission.branch.as_str()]].concat());
        mission.assert_refused_for("docs/leak.md");
        galaxy.write("docs/leak.md", "clean\n");
        galaxy.commit_all("operator: drop the term");
        let text = mission.assert_closed(0);
        assert!(text.contains("landed_outside_cs_done"), "{text}");
    }
}

/// A fast-forward by hand of a branch without a reflog: nothing says what it
/// brought. Every published file is scanned, and the refusal says why.
#[test]
fn an_unknown_range_scans_every_file_and_says_so() {
    let galaxy = Galaxy::new(&leak());
    let mission = galaxy.mission(&[("docs/note.md", "clean\n")]);
    galaxy.git(&["merge", "-q", "--ff-only", &mission.branch]);
    let reflog = galaxy
        .repo
        .join(".git/logs/refs/heads")
        .join(&mission.branch);
    fs::remove_file(reflog).unwrap();
    let text = mission.assert_refused_for("README.md");
    assert!(
        text.contains("every published file was scanned"),
        "the refusal must say that the file may be somebody else's:\n{text}"
    );
}

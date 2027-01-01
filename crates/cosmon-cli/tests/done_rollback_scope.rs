// SPDX-License-Identifier: AGPL-3.0-only

//! A refused post-merge gate undoes the merge and nothing else.
//!
//! `cs done` merges, runs the gate, and puts the base back when the gate
//! refuses. What the merge did not bring — an uncommitted edit, the archive of
//! another molecule, a line in a tracked state file — must still be there.
//! Every test drives the built `cs` with a gate declared as
//! `[gates].integrity_command`, and checks through a marker file that this
//! gate is what refused.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Whether the galaxy tracks its `.cosmon/` directory.
enum State {
    /// `.cosmon/` is ignored: `cs done` has no state to commit, so the base
    /// must come back to the very revision it had.
    Ignored,
    /// `.cosmon/` is tracked under the ignore block `cs init` writes, which
    /// keeps `state/archive/` in git. `cs done` commits pending state first.
    DefaultBlock,
}

/// A galaxy with one collapsed molecule whose branch adds `worker.txt`,
/// modifies `shared.txt` and deletes `doomed.txt`.
struct Galaxy {
    tmp: tempfile::TempDir,
    repo: PathBuf,
    id: String,
}

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .output()
        .expect("spawn git")
}

/// Run git, require success, and return its trimmed standard output.
fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

impl Galaxy {
    /// `gate` runs from the repository root after the merge, leaves the marker
    /// and then fails. It must not contain a single quote (TOML literal).
    fn new(state: State, gate: &str) -> Self {
        let tmp = tempfile::tempdir().expect("temp dir");
        let repo = tmp.path().join("galaxy");
        let cosmon = repo.join(".cosmon");
        fs::create_dir_all(cosmon.join("state")).expect("state dir");
        fs::create_dir_all(cosmon.join("formulas")).expect("formula dir");
        fs::create_dir_all(tmp.path().join("tmux")).expect("private tmux dir");
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        git_ok(&repo, &["config", "user.name", "Test"]);
        git_ok(&repo, &["config", "user.email", "test@example.invalid"]);
        git_ok(&repo, &["config", "commit.gpgsign", "false"]);

        let marker = tmp.path().join("gate-ran");
        fs::write(
            cosmon.join("config.toml"),
            format!(
                "[project]\nproject_id = \"rollback-scope\"\n\n[gates]\nintegrity_command = '{gate}; touch \"{}\"; exit 7'\n",
                marker.display()
            ),
        )
        .expect("config");
        fs::write(
            cosmon.join("state/fleet.json"),
            "{\"repos\":{},\"workers\":{}}\n",
        )
        .expect("fleet");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.cosmon/formulas/task-work.formula.toml"),
            cosmon.join("formulas/task-work.formula.toml"),
        )
        .expect("formula");

        for (file, body) in [
            ("unrelated.txt", "base\n"),
            ("shared.txt", "base\n"),
            ("doomed.txt", "doomed\n"),
        ] {
            fs::write(repo.join(file), body).expect("base file");
        }
        match state {
            State::Ignored => {
                fs::write(repo.join(".gitignore"), ".cosmon/\n.worktrees/\n").expect("ignore");
            }
            State::DefaultBlock => {
                fs::write(repo.join(".gitignore"), ".worktrees/\n").expect("ignore");
                fs::write(
                    cosmon.join(".gitignore"),
                    cosmon_filestore::project_upgrade::COSMON_GITIGNORE_CONTENT,
                )
                .expect("default ignore block");
            }
        }
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-qm", "base"]);

        let mut galaxy = Self {
            tmp,
            repo,
            id: String::new(),
        };
        galaxy.id = galaxy.collapsed_molecule();
        let worktree = galaxy.repo.join(".worktrees").join(&galaxy.id);
        let worktree_arg = worktree.to_str().expect("utf-8 path");
        git_ok(
            &galaxy.repo,
            &["worktree", "add", "-qb", &galaxy.branch(), worktree_arg],
        );
        fs::write(worktree.join("worker.txt"), "worker\n").expect("added file");
        fs::write(worktree.join("shared.txt"), "worker\n").expect("modified file");
        fs::remove_file(worktree.join("doomed.txt")).expect("deleted file");
        git_ok(&worktree, &["add", "-A"]);
        git_ok(&worktree, &["commit", "-qm", "worker change"]);
        galaxy
    }

    fn cs(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cs"))
            .args(args)
            .current_dir(&self.repo)
            .env("COSMON_STATE_DIR", self.repo.join(".cosmon/state"))
            .env("COSMON_CONFIG", self.repo.join(".cosmon/config.toml"))
            .env("TMUX_TMPDIR", self.tmp.path().join("tmux"))
            // Without trust the gate is never run and the merge is rolled back
            // for that reason instead.
            .env("COSMON_ASSUME_TRUSTED", "1")
            .env_remove("TMUX")
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env_remove("COSMON_BASE_BRANCH")
            .env_remove("COSMON_EGRESS_POLICY")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .output()
            .expect("spawn cs")
    }

    /// Nucleate a molecule and collapse it, which also writes its archive.
    fn collapsed_molecule(&self) -> String {
        let born = self.cs(&[
            "--json",
            "nucleate",
            "task-work",
            "--var",
            "topic=rollback scope",
        ]);
        assert!(born.status.success(), "nucleate: {}", text(&born));
        let born: serde_json::Value = serde_json::from_slice(&born.stdout).expect("nucleate JSON");
        let id = born["id"].as_str().expect("molecule id").to_owned();
        let ended = self.cs(&["collapse", &id, "--reason", "fixture"]);
        assert!(ended.status.success(), "collapse: {}", text(&ended));
        id
    }

    fn branch(&self) -> String {
        format!("feat/{}", self.id)
    }

    fn head(&self) -> String {
        git_ok(&self.repo, &["rev-parse", "main"])
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.repo.join(file)).unwrap_or_else(|e| format!("<{file}: {e}>"))
    }

    /// Run `cs done` and require that the declared gate ran and refused it.
    fn refused_done(&self) -> String {
        let out = self.cs(&["done", &self.id, "--no-auto-propel"]);
        let report = text(&out);
        assert!(!out.status.success(), "the gate must refuse: {report}");
        assert!(
            self.tmp.path().join("gate-ran").exists(),
            "the declared gate must be what refused: {report}"
        );
        report
    }

    /// The worker's branch is off the base, in git and on disk: the file it
    /// added is gone, the one it modified and the one it deleted are back.
    fn assert_merge_undone(&self, report: &str) {
        assert!(
            !git(
                &self.repo,
                &["merge-base", "--is-ancestor", &self.branch(), "main"]
            )
            .status
            .success(),
            "the worker branch must not be on the base: {report}"
        );
        assert!(
            !self.repo.join("worker.txt").exists(),
            "a file the worker added must leave the checkout: {report}"
        );
        assert_eq!(self.read("shared.txt"), "base\n", "{report}");
        assert_eq!(self.read("doomed.txt"), "doomed\n", "{report}");
        assert_eq!(
            git_ok(
                &self.repo,
                &[
                    "status",
                    "--porcelain",
                    "--",
                    "worker.txt",
                    "shared.txt",
                    "doomed.txt"
                ]
            ),
            "",
            "index and checkout must agree with the base: {report}"
        );
    }
}

/// Every file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_refused_gate_removes_exactly_what_the_worker_brought() {
    let g = Galaxy::new(State::Ignored, "true");
    let before = g.head();
    let report = g.refused_done();
    assert_eq!(g.head(), before, "the base ref must be back: {report}");
    g.assert_merge_undone(&report);
    assert_eq!(
        git_ok(&g.repo, &["status", "--porcelain"]),
        "",
        "a checkout that was clean must be clean again: {report}"
    );
}

#[test]
fn a_refused_gate_keeps_an_unstaged_edit_of_an_unrelated_file() {
    let g = Galaxy::new(State::Ignored, "true");
    fs::write(g.repo.join("unrelated.txt"), "base\npilot edit\n").expect("pilot edit");
    let before = g.head();
    let report = g.refused_done();
    assert_eq!(g.head(), before, "the base ref must be back: {report}");
    g.assert_merge_undone(&report);
    assert_eq!(
        g.read("unrelated.txt"),
        "base\npilot edit\n",
        "the rollback erased an uncommitted edit the merge never touched: {report}"
    );
    assert_eq!(
        git_ok(&g.repo, &["diff", "--name-only"]),
        "unrelated.txt",
        "the edit must still be a local change: {report}"
    );
    assert_eq!(
        git_ok(&g.repo, &["diff", "--cached", "--name-only"]),
        "",
        "the edit must still be unstaged: {report}"
    );
}

#[test]
fn a_refused_gate_keeps_an_edit_staged_while_it_ran() {
    let g = Galaxy::new(
        State::Ignored,
        "echo staged-edit >> unrelated.txt; git add unrelated.txt",
    );
    let before = g.head();
    let report = g.refused_done();
    assert_eq!(g.head(), before, "the base ref must be back: {report}");
    g.assert_merge_undone(&report);
    assert_eq!(
        g.read("unrelated.txt"),
        "base\nstaged-edit\n",
        "the rollback erased a staged edit the merge never touched: {report}"
    );
    assert_eq!(
        git_ok(&g.repo, &["diff", "--cached", "--name-only"]),
        "unrelated.txt",
        "the edit must still be staged: {report}"
    );
}

#[test]
fn a_refused_gate_keeps_the_archive_of_another_molecule() {
    let g = Galaxy::new(State::DefaultBlock, "true");
    let other = g.collapsed_molecule();
    let archived: Vec<(PathBuf, Vec<u8>)> = files_under(&g.repo.join(".cosmon/state/archive"))
        .into_iter()
        .filter(|path| path.components().any(|c| c.as_os_str() == other.as_str()))
        .map(|path| {
            let body = fs::read(&path).expect("archive file");
            (path, body)
        })
        .collect();
    assert!(!archived.is_empty(), "collapse must archive the molecule");
    assert_eq!(
        git_ok(&g.repo, &["ls-files", "--", ".cosmon/state/archive"]),
        "",
        "the archive must still be uncommitted, so that cs done commits it"
    );

    let report = g.refused_done();
    g.assert_merge_undone(&report);
    for (path, body) in archived {
        assert!(
            fs::read(&path).is_ok_and(|now| now == body),
            "the rollback removed {} of an unrelated molecule: {report}",
            path.display()
        );
    }
}

#[test]
fn a_refused_gate_keeps_a_line_added_to_a_tracked_state_file() {
    let g = Galaxy::new(State::DefaultBlock, "true");
    // A state file `cs` itself never writes, tracked in spite of the block.
    let notes = ".cosmon/state/notes.md";
    fs::write(g.repo.join(notes), "first\n").expect("state file");
    git_ok(&g.repo, &["add", "-f", notes]);
    git_ok(&g.repo, &["commit", "-qm", "track notes"]);
    fs::write(g.repo.join(notes), "first\nsecond\n").expect("state line");

    let report = g.refused_done();
    g.assert_merge_undone(&report);
    assert_eq!(
        g.read(notes),
        "first\nsecond\n",
        "the rollback erased a line added to a tracked state file: {report}"
    );
}

/// The gate writes into a file the merge brought, then fails. Undoing the
/// merge would lose that edit, so nothing moves and the message says what to
/// put aside and how to finish by hand.
#[test]
fn an_edit_that_overlaps_the_merge_stops_the_rollback_before_anything_moves() {
    let g = Galaxy::new(State::Ignored, "echo gate-edit >> shared.txt");
    let before = g.head();
    let worker = git_ok(&g.repo, &["rev-parse", &g.branch()]);
    let report = g.refused_done();

    assert_eq!(
        git_ok(&g.repo, &["rev-parse", "main^1", "main^2"]),
        format!("{before}\n{worker}"),
        "the base ref must still name this merge: {report}"
    );
    assert_eq!(
        g.read("shared.txt"),
        "worker\ngate-edit\n",
        "the edit must be kept: {report}"
    );
    assert_eq!(g.read("worker.txt"), "worker\n", "{report}");
    assert!(!g.repo.join("doomed.txt").exists(), "{report}");
    assert_eq!(
        git_ok(&g.repo, &["diff", "--cached", "--name-only"]),
        "",
        "the index must still match the merge: {report}"
    );
    assert!(
        report.contains("\"shared.txt\"") && !report.contains("\"worker.txt\""),
        "the message must name the overlapping file and no other: {report}"
    );
    assert!(
        report.contains("NOT rolled back") && report.contains("base branch NOT restored"),
        "the report must say the merge is still on the base: {report}"
    );
    assert!(
        !report.contains("merge rolled back") && !report.contains("base branch restored"),
        "the report must not claim a rollback that did not happen: {report}"
    );

    // The prescribed recovery finishes the rollback and keeps the edit.
    let undo = format!("git reset --keep {before}");
    assert!(
        report.contains("git stash push --include-untracked --") && report.contains(&undo),
        "the message must say what to do by hand: {report}"
    );
    git_ok(
        &g.repo,
        &[
            "stash",
            "push",
            "-q",
            "--include-untracked",
            "--",
            "shared.txt",
        ],
    );
    git_ok(&g.repo, &["reset", "-q", "--keep", &before]);
    assert_eq!(g.head(), before);
    g.assert_merge_undone(&report);
    assert!(git_ok(&g.repo, &["stash", "show", "-p"]).contains("+gate-edit"));
}

#[test]
fn a_file_written_again_where_the_merge_deleted_one_also_stops_the_rollback() {
    let g = Galaxy::new(State::Ignored, "echo rewritten > doomed.txt");
    let before = g.head();
    let report = g.refused_done();
    assert_ne!(g.head(), before, "the base ref must not move: {report}");
    assert_eq!(
        g.read("doomed.txt"),
        "rewritten\n",
        "an untracked file must not be overwritten: {report}"
    );
    assert!(
        report.contains("\"doomed.txt\""),
        "the message must name the file in the way: {report}"
    );
}

/// A gate that regenerates a file with the same bytes changed nothing: git's
/// cached file times are stale, which is not a local edit.
#[test]
fn a_merged_file_rewritten_with_the_same_bytes_does_not_stop_the_rollback() {
    let g = Galaxy::new(
        State::Ignored,
        "cat shared.txt > copy.tmp && mv copy.tmp shared.txt",
    );
    let before = g.head();
    let report = g.refused_done();
    assert_eq!(g.head(), before, "the base ref must be back: {report}");
    g.assert_merge_undone(&report);
}

/// The refused rollback left the merge on the base. Once the edit is out of
/// the way, `cs done` runs the gate again and its refusal undoes the merge:
/// the molecule is never closed on a merge its gate refused.
#[test]
fn a_rerun_after_a_refused_rollback_runs_the_gate_again_and_undoes_the_merge() {
    // Only the first run of the gate edits the file the merge wrote.
    let g = Galaxy::new(
        State::Ignored,
        "test -e ../gate-ran || echo gate-edit >> shared.txt",
    );
    let before = g.head();
    let kept = g.refused_done();
    assert_ne!(g.head(), before, "fixture: the merge stays: {kept}");
    assert!(
        kept.contains("runs the gate again"),
        "the message must say what a rerun does: {kept}"
    );
    git_ok(&g.repo, &["stash", "push", "-q", "--", "shared.txt"]);

    let out = g.cs(&["done", &g.id, "--no-auto-propel"]);
    let report = text(&out);
    assert!(
        !out.status.success(),
        "a merge its gate refused was closed: {report}"
    );
    assert!(report.contains("GATE REFUSED"), "{report}");
    assert_eq!(g.head(), before, "the base ref must be back: {report}");
    g.assert_merge_undone(&report);
    assert!(
        !git_ok(&g.repo, &["rev-parse", "--verify", &g.branch()]).is_empty(),
        "the branch must stay: {report}"
    );
    assert!(git_ok(&g.repo, &["stash", "show", "-p"]).contains("+gate-edit"));
}

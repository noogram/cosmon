// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end CLI coverage for the `cs done` merge-conflict silent-integrity
//! fix.
//!
//! THE BUG: a feat branch whose files also changed on main produced a merge
//! conflict, yet `cs done` printed *"done with 1 warning"* and returned — the
//! work never merged, but the word "done" + an easy-to-miss warning made it
//! look like it had. An operator would ship a stale artifact.
//!
//! THE CONTRACT exercised here, against the **real `cs` binary** so the exit
//! code is the actual process exit (no in-process `run()` cwd mutation, which
//! is unsafe in a parallel test binary):
//!
//!   * conflict ⇒ **non-zero exit**, a loud `merge_conflict` outcome, the
//!     branch preserved, and nothing landed on main;
//!   * a clean merge ⇒ **zero exit** and teardown proceeds (branch deleted).
//!
//! The hermetic unit tests in `cmd::done` cover the merge-decision layer
//! (`try_merge_with_escalation`); this file proves the command-level wiring.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

fn cs() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR");
    cmd
}

/// `cs` invocation pinned to an isolated state dir and run from inside the
/// project repo (so `find_repo_root()` resolves to the temp git repo).
fn cs_isolated(repo: &Path) -> Command {
    let state_dir = repo.join(".cosmon/state");
    let config_path = repo.join(".cosmon/config.toml");
    let mut cmd = cs();
    cmd.env("COSMON_STATE_DIR", &state_dir)
        .env("COSMON_CONFIG", &config_path)
        // cwd inside the repo → `git rev-parse --show-toplevel` returns `repo`.
        .current_dir(&state_dir);
    cmd
}

fn git(repo: &Path, args: &[&str]) -> std::process::Output {
    let mut full: Vec<&str> = vec!["-C", repo.to_str().unwrap()];
    full.extend_from_slice(args);
    Command::new("git")
        .args(&full)
        .output()
        .expect("git spawn failed")
}

fn git_ok(repo: &Path, args: &[&str]) {
    let out = git(repo, args);
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rev(repo: &Path, spec: &str) -> String {
    let out = git(repo, &["rev-parse", "--verify", spec]);
    assert!(out.status.success(), "no revision {spec}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn status(repo: &Path) -> String {
    String::from_utf8_lossy(&git(repo, &["status", "--porcelain"]).stdout)
        .trim_end()
        .to_owned()
}

/// Write an executable shell script.
fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn done(repo: &Path, mol_id: &str) -> (bool, String) {
    let out = cs_isolated(repo)
        .args(["done", mol_id, "--no-auto-propel"])
        // The gate declared by a fixture is its own; without trust it never runs.
        .env("COSMON_ASSUME_TRUSTED", "1")
        .output()
        .expect("cs done");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// Init a git repo with a `.cosmon` project whose state is **gitignored** —
/// so `cs done`'s pre-merge state flush has nothing tracked to commit, and the
/// only thing that can move `main` is the merge itself.
fn setup_repo(tmp: &Path) {
    git_ok(tmp, &["init", "-q", "-b", "main"]);
    git_ok(tmp, &["config", "user.email", "test@example.com"]);
    git_ok(tmp, &["config", "user.name", "Test"]);
    git_ok(tmp, &["config", "commit.gpgsign", "false"]);

    let cosmon = tmp.join(".cosmon");
    fs::create_dir_all(cosmon.join("state")).unwrap();
    fs::create_dir_all(cosmon.join("formulas")).unwrap();
    fs::write(
        cosmon.join("config.toml"),
        "[project]\nproject_id = \"test-done-conflict\"\n",
    )
    .unwrap();
    fs::write(cosmon.join("state/fleet.json"), "{}\n").unwrap();
    let formula_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cosmon/formulas/task-work.formula.toml");
    fs::copy(&formula_src, cosmon.join("formulas/task-work.formula.toml")).unwrap();

    // Keep all cosmon state + worktrees out of git history.
    fs::write(tmp.join(".gitignore"), ".cosmon/\n.worktrees/\n").unwrap();
}

/// Nucleate a `task-work` molecule and drive it to a terminal state
/// (collapsed) so `cs done` will attempt the merge without `--force`.
fn nucleate_terminal(repo: &Path) -> String {
    let nuc = cs_isolated(repo)
        .args([
            "--json",
            "nucleate",
            "task-work",
            "--var",
            "topic=done-conflict integration test",
        ])
        .output()
        .expect("cs nucleate");
    assert!(
        nuc.status.success(),
        "nucleate failed: {}",
        String::from_utf8_lossy(&nuc.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&nuc.stdout).unwrap();
    let mol_id = v["id"].as_str().expect("nucleate id").to_owned();

    let col = cs_isolated(repo)
        .args([
            "--json",
            "collapse",
            &mol_id,
            "--reason",
            "integration test",
        ])
        .output()
        .expect("cs collapse");
    assert!(
        col.status.success(),
        "collapse failed: {}",
        String::from_utf8_lossy(&col.stderr)
    );
    mol_id
}

#[test]
fn cs_done_fails_loudly_on_merge_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);

    let mol_id = nucleate_terminal(repo);
    let branch = format!("feat/{mol_id}");

    // Base commit carries a shared file both sides will edit.
    fs::write(repo.join("shared.txt"), "base\n").unwrap();
    git_ok(repo, &["add", ".gitignore", "shared.txt"]);
    git_ok(repo, &["commit", "-q", "-m", "base"]);

    // Worker branch edits shared.txt.
    git_ok(repo, &["checkout", "-q", "-b", &branch]);
    fs::write(repo.join("shared.txt"), "from worker\n").unwrap();
    git_ok(repo, &["commit", "-qam", "worker edit"]);

    // main edits the same line — guarantees a textual conflict.
    git_ok(repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("shared.txt"), "from main\n").unwrap();
    git_ok(repo, &["commit", "-qam", "main edit"]);

    let main_before = String::from_utf8_lossy(&git(repo, &["rev-parse", "main"]).stdout)
        .trim()
        .to_owned();

    // The harvest. `--no-auto-propel` so the conflict surfaces immediately
    // (no 30s escalation backoff).
    let done = cs_isolated(repo)
        .args(["--json", "done", &mol_id, "--no-auto-propel"])
        .output()
        .expect("cs done");

    let stdout = String::from_utf8_lossy(&done.stdout);
    let stderr = String::from_utf8_lossy(&done.stderr);

    // 1. NON-ZERO EXIT — the heart of the fix. Pre-fix this was exit 0.
    assert!(
        !done.status.success(),
        "cs done MUST fail on a merge conflict (got success).\nstdout={stdout}\nstderr={stderr}"
    );

    // 2. Loud, typed conflict outcome — never "done with 1 warning".
    assert!(
        stdout.contains("merge_conflict") || stderr.contains("MERGE CONFLICT"),
        "expected a loud merge_conflict signal.\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !stdout.contains("\"ok\":true"),
        "JSON must not report ok:true on a conflict.\nstdout={stdout}"
    );

    // 3. Branch preserved — teardown did not delete the only copy of the work.
    let show_branch = git(repo, &["rev-parse", "--verify", &branch]);
    assert!(
        show_branch.status.success(),
        "the worker's branch must survive a failed merge"
    );

    // 4. Nothing landed on main: no merge commit, shared.txt still main's.
    let main_after = String::from_utf8_lossy(&git(repo, &["rev-parse", "main"]).stdout)
        .trim()
        .to_owned();
    assert_eq!(
        main_before, main_after,
        "main HEAD must NOT move on a merge conflict (no merge commit)"
    );
    let main_shared = String::from_utf8_lossy(&git(repo, &["show", "main:shared.txt"]).stdout)
        .trim()
        .to_owned();
    assert_eq!(
        main_shared, "from main",
        "the worker's content must NOT have landed on main"
    );

    // 5. Worktree clean — the conflict was rolled back (no MERGE_HEAD).
    assert!(
        !repo.join(".git/MERGE_HEAD").exists(),
        "working tree must be clean after a rolled-back conflict"
    );
}

#[test]
fn cs_done_clean_merge_tears_down() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);

    let mol_id = nucleate_terminal(repo);
    let branch = format!("feat/{mol_id}");

    fs::write(repo.join("base.txt"), "base\n").unwrap();
    git_ok(repo, &["add", ".gitignore", "base.txt"]);
    git_ok(repo, &["commit", "-q", "-m", "base"]);

    // Disjoint edits → clean 3-way merge.
    git_ok(repo, &["checkout", "-q", "-b", &branch]);
    fs::write(repo.join("worker.txt"), "worker\n").unwrap();
    git_ok(repo, &["add", "worker.txt"]);
    git_ok(repo, &["commit", "-qm", "worker file"]);

    git_ok(repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    git_ok(repo, &["add", "main.txt"]);
    git_ok(repo, &["commit", "-qm", "main advance"]);

    let done = cs_isolated(repo)
        .args(["--json", "done", &mol_id, "--no-auto-propel"])
        .output()
        .expect("cs done");

    let stdout = String::from_utf8_lossy(&done.stdout);
    let stderr = String::from_utf8_lossy(&done.stderr);

    // 1. ZERO EXIT — the happy path must not regress.
    assert!(
        done.status.success(),
        "clean merge must succeed.\nstdout={stdout}\nstderr={stderr}"
    );

    // 2. Merge landed: the worker's file is now on main.
    let worker_on_main = git(repo, &["cat-file", "-e", "main:worker.txt"]);
    assert!(
        worker_on_main.status.success(),
        "worker.txt must be present on main after a clean merge"
    );

    // 3. Teardown proceeded: the feat branch was deleted.
    let branch_gone = git(repo, &["rev-parse", "--verify", &branch]);
    assert!(
        !branch_gone.status.success(),
        "a clean merge must delete the feat branch (teardown proceeds)"
    );
}

#[test]
fn cs_done_reports_git_error_and_dirty_checkout_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let branch = format!("feat/{mol_id}");

    fs::write(repo.join("shared.txt"), "base\n").unwrap();
    git_ok(repo, &["add", ".gitignore", "shared.txt"]);
    git_ok(repo, &["commit", "-qm", "base"]);
    git_ok(repo, &["checkout", "-q", "-b", &branch]);
    fs::write(repo.join("shared.txt"), "worker\n").unwrap();
    git_ok(repo, &["commit", "-qam", "worker edit"]);
    git_ok(repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("shared.txt"), "local\n").unwrap();

    let done = cs_isolated(repo)
        .args(["--json", "done", &mol_id, "--no-auto-propel"])
        .output()
        .expect("cs done");
    assert!(!done.status.success(), "dirty merge must fail");
    let stdout = String::from_utf8_lossy(&done.stdout);
    let response: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(response["outcome"], "merge_failed");
    assert!(
        response["error"]
            .as_str()
            .unwrap_or("")
            .contains("local changes"),
        "underlying git error missing: {response}"
    );
    assert!(
        response["dirty_paths"].as_array().is_some_and(|paths| paths
            .iter()
            .any(|path| path.as_str().unwrap_or("").contains("shared.txt"))),
        "dirty checkout path missing: {response}"
    );
}

/// A base with `base.txt` and `unrelated.txt`, and a worker branch in its own
/// worktree that changes `base.txt` and adds `worker.txt`.
fn stage_worker(repo: &Path, mol_id: &str) -> std::path::PathBuf {
    fs::write(repo.join("base.txt"), "base\n").unwrap();
    fs::write(repo.join("unrelated.txt"), "base\n").unwrap();
    git_ok(repo, &["add", ".gitignore", "base.txt", "unrelated.txt"]);
    git_ok(repo, &["commit", "-qm", "base"]);
    let worktree = repo.join(".worktrees").join(mol_id);
    git_ok(
        repo,
        &[
            "worktree",
            "add",
            "-qb",
            &format!("feat/{mol_id}"),
            worktree.to_str().unwrap(),
        ],
    );
    fs::write(worktree.join("base.txt"), "worker\n").unwrap();
    fs::write(worktree.join("worker.txt"), "worker\n").unwrap();
    git_ok(&worktree, &["add", "-A"]);
    git_ok(&worktree, &["commit", "-qm", "worker change"]);
    worktree
}

/// Declare a post-merge gate that passes and leaves a marker. The marker is
/// under `.cosmon/`, which the fixture ignores.
fn declare_gate(repo: &Path) -> std::path::PathBuf {
    let marker = repo.join(".cosmon/gate-ran");
    fs::write(
        repo.join(".cosmon/config.toml"),
        format!(
            "[project]\nproject_id = \"test-done-conflict\"\n\n[gates]\nintegrity_command = 'touch \"{}\"'\n",
            marker.display()
        ),
    )
    .unwrap();
    marker
}

/// A `commit-msg` hook that exits 1 makes git stop after it merged the files
/// and before it wrote the commit. Nothing of that may stay behind: a later
/// `git commit` would complete the merge with no gate.
#[test]
fn a_merge_git_could_not_commit_is_taken_back_and_lands_on_a_rerun() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    stage_worker(repo, &mol_id);
    let marker = declare_gate(repo);
    let before = rev(repo, "main");
    fs::write(repo.join("unrelated.txt"), "base\npilot edit\n").unwrap();
    let hook = repo.join(".git/hooks/commit-msg");
    script(&hook, "#!/bin/sh\necho refused by the hook >&2\nexit 1\n");
    // A machine-wide `core.hooksPath` would hide the fixture's hook.
    let hooks = repo.join(".git/hooks");
    git_ok(repo, &["config", "core.hooksPath", hooks.to_str().unwrap()]);

    let (ok, text) = done(repo, &mol_id);
    assert!(!ok, "{text}");
    assert!(
        !repo.join(".git/MERGE_HEAD").exists(),
        "a half-done merge was left behind: {text}"
    );
    assert_eq!(
        status(repo),
        " M unrelated.txt",
        "only the edit that was there before may remain: {text}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("unrelated.txt")).unwrap(),
        "base\npilot edit\n"
    );
    assert_eq!(rev(repo, "main"), before, "{text}");
    assert!(text.contains("refused by the hook"), "{text}");
    assert!(
        !text.contains("git commit"),
        "git's advice to complete the merge must not reach the operator: {text}"
    );

    fs::remove_file(&hook).unwrap();
    assert!(!marker.exists(), "no gate for a merge that never was");
    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "{text}");
    assert!(marker.exists(), "the rerun must run the gate: {text}");
    assert_eq!(rev(repo, "main^1"), before, "{text}");
    assert_eq!(status(repo), " M unrelated.txt", "{text}");
}

/// Somebody is in the middle of a merge. `cs done` names it and leaves it
/// alone; telling the operator to commit would complete a merge nobody gated.
#[test]
fn a_merge_already_in_progress_is_refused_and_left_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    stage_worker(repo, &mol_id);
    let before = rev(repo, "main");
    // The worst case: the merge in progress is the worker's own branch.
    git_ok(
        repo,
        &["merge", "--no-ff", "--no-commit", &format!("feat/{mol_id}")],
    );
    let in_progress = rev(repo, "MERGE_HEAD");
    let checkout = status(repo);

    let (ok, text) = done(repo, &mol_id);
    assert!(!ok, "{text}");
    assert!(
        text.contains("already in progress") && text.contains(&in_progress),
        "the refusal must name the merge in progress: {text}"
    );
    assert!(
        !text.contains("commit or stash") && !text.contains("git commit"),
        "the refusal must not advise to commit: {text}"
    );
    assert_eq!(rev(repo, "MERGE_HEAD"), in_progress);
    assert_eq!(status(repo), checkout, "{text}");
    assert_eq!(rev(repo, "main"), before, "{text}");
}

/// Put a `git` first in the PATH of `cs done` that runs `late` once, just
/// before the real `git merge`, and answer the PATH to use.
fn git_with_a_step_before_merge(repo: &Path, late: &str) -> std::ffi::OsString {
    git_with_a_step_before(repo, "[ \"$3\" = merge ]", late)
}

/// Same, before the first git command for which the shell test `when` holds.
/// `cs done` calls `git -C <dir> <command> ...`, so `$3` is the command.
fn git_with_a_step_before(repo: &Path, when: &str, late: &str) -> std::ffi::OsString {
    let bin = repo.join(".cosmon/bin");
    let armed = bin.join("armed");
    script(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\n\
             export PATH=\"$DONE_REAL_PATH\"\n\
             if {when} && [ -e '{armed}' ]; then\n\
             \trm '{armed}'\n\
             \t{late}\n\
             fi\n\
             exec git \"$@\"\n",
            armed = armed.display()
        ),
    );
    fs::write(&armed, "").unwrap();
    let real = std::env::var_os("PATH").unwrap();
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&real))).unwrap()
}

/// What lands is the head `cs done` checked. A commit the worker adds between
/// the checks and `git merge` passed none of them.
#[test]
fn a_commit_added_after_the_checks_does_not_land() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    let branch = format!("feat/{mol_id}");
    let checked = rev(repo, &branch);
    let path = git_with_a_step_before_merge(
        repo,
        &format!(
            "(cd '{}' && echo late > late.txt && git add late.txt && git commit -qm late) >&2",
            worktree.display()
        ),
    );

    let out = cs_isolated(repo)
        .args(["done", &mol_id, "--no-auto-propel"])
        .env("DONE_REAL_PATH", std::env::var_os("PATH").unwrap())
        .env("PATH", path)
        .output()
        .expect("cs done");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_ne!(rev(repo, &branch), checked, "fixture: the late commit");
    assert!(
        !git(repo, &["cat-file", "-e", "main:late.txt"])
            .status
            .success(),
        "a commit nobody checked landed: {text}"
    );
    assert_eq!(rev(repo, "main^2"), checked, "{text}");
    assert_eq!(
        String::from_utf8_lossy(&git(repo, &["log", "-1", "--format=%s", "main"]).stdout).trim(),
        format!("Merge branch '{branch}'"),
        "the subject the provenance check reads must not change"
    );
    assert!(
        !out.status.success(),
        "work is left on the branch, so this is not a clean close: {text}"
    );
    assert!(
        text.contains("rerun `cs done") && !text.contains("git merge"),
        "the late commit must go through cs done, not be merged by hand: {text}"
    );
}

/// The commits `cs done` itself adds to the branch after the checks are part
/// of what it merges.
#[test]
fn the_relocation_and_renumbering_made_by_cs_done_still_land() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    for (dir, file, body) in [
        (
            worktree.as_path(),
            "docs/adr/001-worker.md",
            "# ADR-001 worker\n",
        ),
        (worktree.as_path(), "molecule/review.md", "review\n"),
        (repo, "docs/adr/001-base.md", "# ADR-001 base\n"),
    ] {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        git_ok(dir, &["add", file]);
        git_ok(dir, &["commit", "-qm", &format!("add {file}")]);
    }

    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "{text}");
    for path in [
        format!("molecule/{mol_id}/review.md"),
        "docs/adr/002-worker.md".to_owned(),
        "docs/adr/001-base.md".to_owned(),
        "worker.txt".to_owned(),
    ] {
        assert!(
            git(repo, &["cat-file", "-e", &format!("main:{path}")])
                .status
                .success(),
            "{path} must be on the base: {text}"
        );
    }
}

/// A worker's commit that copies the subject and the directory of one of
/// cosmon's own, made after the checks and before `cs done` picks what to
/// merge. It passed no check, so it does not land.
#[test]
fn a_commit_that_imitates_a_relocation_does_not_land() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    let branch = format!("feat/{mol_id}");
    let checked = rev(repo, &branch);
    // The relocation starts by listing `molecule/`.
    let path = git_with_a_step_before(
        repo,
        "[ \"$3\" = ls-files ] && [ \"$5\" = molecule/ ]",
        &format!(
            "(cd '{}' && mkdir -p molecule/{mol_id} && echo forged > molecule/{mol_id}/forged.md \
             && git add molecule && git commit -qm \
             'chore(done): relocate workspace artifacts to molecule/{mol_id}/') >&2",
            worktree.display()
        ),
    );

    let out = cs_isolated(repo)
        .args(["done", &mol_id, "--no-auto-propel"])
        .env("DONE_REAL_PATH", std::env::var_os("PATH").unwrap())
        .env("PATH", path)
        .output()
        .expect("cs done");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_ne!(rev(repo, &branch), checked, "fixture: the forged commit");
    assert_eq!(
        rev(repo, "main^2"),
        checked,
        "a commit nobody checked landed: {text}"
    );
    assert!(
        !out.status.success(),
        "work is left on the branch, so this is not a clean close: {text}"
    );
}

/// A `commit-msg` hook that puts a ticket in front of every subject does not
/// make the relocation `cs done` committed somebody else's.
#[test]
fn a_hook_that_rewrites_subjects_does_not_hide_the_relocation() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    fs::create_dir_all(worktree.join("molecule")).unwrap();
    fs::write(worktree.join("molecule/review.md"), "review\n").unwrap();
    git_ok(&worktree, &["add", "molecule"]);
    git_ok(&worktree, &["commit", "-qm", "add a review"]);
    let hooks = repo.join(".git/hooks");
    script(
        &hooks.join("commit-msg"),
        "#!/bin/sh\n{ printf '[PROJ-1] '; cat \"$1\"; } > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    );
    git_ok(repo, &["config", "core.hooksPath", hooks.to_str().unwrap()]);

    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "one run must be enough: {text}");
    assert!(
        git(
            repo,
            &[
                "cat-file",
                "-e",
                &format!("main:molecule/{mol_id}/review.md")
            ]
        )
        .status
        .success(),
        "the relocated file must be on the base: {text}"
    );
    assert!(
        !git(repo, &["cat-file", "-e", "main:molecule/review.md"])
            .status
            .success(),
        "the file must not land where every branch writes it: {text}"
    );
    let subject = git(repo, &["log", "-1", "--format=%s", "main^2"]);
    assert!(
        String::from_utf8_lossy(&subject.stdout).starts_with("[PROJ-1] chore(done): relocate"),
        "fixture: the hook must have rewritten the subject"
    );
}

/// A hook changes a file the merge wrote, then refuses the commit. Git then
/// refuses to abort too, and goes on refusing until that file is put back. Both
/// messages must say so, and what they say must work.
#[test]
fn an_abort_git_refuses_is_reported_with_a_way_out_that_works() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    stage_worker(repo, &mol_id);
    let before = rev(repo, "main");
    let hooks = repo.join(".git/hooks");
    script(
        &hooks.join("commit-msg"),
        "#!/bin/sh\necho late >> worker.txt\nexit 1\n",
    );
    git_ok(repo, &["config", "core.hooksPath", hooks.to_str().unwrap()]);

    for run in 1..=2 {
        let (ok, text) = done(repo, &mol_id);
        assert!(!ok, "run {run}: {text}");
        assert!(
            repo.join(".git/MERGE_HEAD").exists(),
            "fixture: git must have refused the abort: {text}"
        );
        assert!(
            text.contains("git restore -- <file>") && text.contains("git merge --abort"),
            "run {run}: the message must say how to abort: {text}"
        );
        assert!(
            !text.contains("git commit"),
            "run {run}: nothing may advise to complete the merge: {text}"
        );
    }

    assert!(
        !git(repo, &["merge", "--abort"]).status.success(),
        "fixture: the abort alone must fail"
    );
    git_ok(repo, &["restore", "--", "worker.txt"]);
    git_ok(repo, &["merge", "--abort"]);
    assert_eq!(status(repo), "");
    assert_eq!(rev(repo, "main"), before);
}

/// A letter that no file system decomposes: the name read back holds the bytes
/// written, on every platform.
const ACCENTED: &str = "\u{153}uvre";

fn commit_in(dir: &Path, file: &str, body: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    git_ok(dir, &["add", file]);
    git_ok(dir, &["commit", "-qm", &format!("change {file}")]);
}

fn on_base(repo: &Path, path: &str) -> bool {
    git(repo, &["cat-file", "-e", &format!("main:{path}")])
        .status
        .success()
}

/// Every branch writes `molecule/<name>`, so a file left there collides with
/// the next branch that uses the same name.
#[test]
fn an_accented_artifact_is_relocated_like_any_other() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    commit_in(&worktree, &format!("molecule/{ACCENTED}.md"), "review\n");

    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "{text}");
    assert!(
        on_base(repo, &format!("molecule/{mol_id}/{ACCENTED}.md")),
        "the artifact must be under its molecule: {text}"
    );
    assert!(!on_base(repo, &format!("molecule/{ACCENTED}.md")), "{text}");
}

#[test]
fn an_accented_adr_whose_number_is_taken_is_renumbered() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    commit_in(
        &worktree,
        &format!("docs/adr/001-{ACCENTED}.md"),
        "# ADR-001 worker\n",
    );
    commit_in(repo, "docs/adr/001-base.md", "# ADR-001 base\n");

    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "{text}");
    assert!(
        on_base(repo, &format!("docs/adr/002-{ACCENTED}.md")),
        "the second ADR-001 must get a free number: {text}"
    );
    assert!(
        !on_base(repo, &format!("docs/adr/001-{ACCENTED}.md")),
        "{text}"
    );
}

/// The base has the old title, so the new one is a rename, not a second ADR.
#[test]
fn an_adr_that_only_changes_title_keeps_its_number() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    git_ok(repo, &["config", "diff.renames", "true"]);
    fs::create_dir_all(repo.join("docs/adr")).unwrap();
    fs::write(repo.join("docs/adr/001-old.md"), "# ADR-001 title\n").unwrap();
    git_ok(repo, &["add", "docs"]);
    let worktree = stage_worker(repo, &mol_id);
    git_ok(
        &worktree,
        &["mv", "docs/adr/001-old.md", "docs/adr/001-new.md"],
    );
    git_ok(&worktree, &["commit", "-qm", "new title"]);

    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "{text}");
    assert!(
        on_base(repo, "docs/adr/001-new.md"),
        "the ADR must keep its number: {text}"
    );
}

/// Both sides appended to the same journal, which is not a real conflict.
#[test]
fn a_journal_in_an_accented_directory_is_still_merged_line_by_line() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    let journal = format!("{ACCENTED}/events.jsonl");
    let worker = "{\"timestamp\":\"1\",\"by\":\"worker\"}\n";
    let base = "{\"timestamp\":\"2\",\"by\":\"base\"}\n";
    commit_in(&worktree, &journal, worker);
    commit_in(repo, &journal, base);

    let (ok, text) = done(repo, &mol_id);
    assert!(ok, "two appends are not a conflict: {text}");
    assert_eq!(
        fs::read_to_string(repo.join(&journal)).unwrap(),
        format!("{worker}{base}")
    );
}

#[test]
fn an_accented_untracked_file_is_rescued_from_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = nucleate_terminal(repo);
    let worktree = stage_worker(repo, &mol_id);
    fs::write(worktree.join(format!("{ACCENTED}.txt")), "only copy\n").unwrap();

    let out = cs_isolated(repo)
        .args(["done", &mol_id, "--force", "--no-auto-propel"])
        .output()
        .expect("cs done --force");
    let rescued = repo
        .join(".cosmon/state/fleets/default/molecules")
        .join(&mol_id)
        .join("rescued")
        .join(format!("{ACCENTED}.txt"));
    assert_eq!(
        fs::read_to_string(rescued).ok().as_deref(),
        Some("only copy\n"),
        "the only copy must be in the molecule directory: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// SPDX-License-Identifier: AGPL-3.0-only

//! Issue #74, proposal (1): when `cs done`'s post-merge gate refuses because
//! **the merge itself** turned a trusted shell surface stale, the rollback
//! message must name the path that works — not `cs trust` alone, which loops.
//!
//! The four falsifiers, against the real `cs` binary and a real trust store:
//!
//! 1. trusted repo, branch adds a script to the shell surface → the refusal
//!    carries the manual sequence and names the added path;
//! 2. trusted repo, branch breaks the Rust build → the compile-failure
//!    message, never the trust sequence;
//! 3. never-trusted repo → the existing "not trusted" message, never the
//!    merge-staleness one;
//! 4. following the printed sequence verbatim lands the branch: `cs done`
//!    reports it already merged and tears down.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Marker line that opens the remedy block; its absence is the "no trust
/// sequence" verdict in falsifiers 2 and 3.
const REMEDY_MARKER: &str = "this merge changes the repository's trusted shell surface";

/// A `cs` command pinned to the fixture's state, config and trust store, with
/// the trust bypass REMOVED — the gate under test must really run.
fn cs(repo: &Path, trust_store: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    apply_env(&mut cmd, repo, trust_store);
    cmd.current_dir(repo.join(".cosmon/state"));
    cmd
}

fn apply_env(cmd: &mut Command, repo: &Path, trust_store: &Path) {
    cmd.env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .env_remove("COSMON_SKIP_PRE_DONE_HOOK")
        .env_remove("COSMON_ASSUME_TRUSTED")
        .env("COSMON_STATE_DIR", repo.join(".cosmon/state"))
        .env("COSMON_CONFIG", repo.join(".cosmon/config.toml"))
        .env("COSMON_TRUST_DIR", trust_store)
        .env("GIT_PAGER", "cat");
}

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git spawn failed")
}

fn git_ok(repo: &Path, args: &[&str]) {
    let out = git(repo, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn rev(repo: &Path, name: &str) -> String {
    String::from_utf8_lossy(&git(repo, &["rev-parse", name]).stdout)
        .trim()
        .to_owned()
}

/// A repository whose `.cosmon/config.toml` and formulas are TRACKED, so a
/// molecule branch can change the shell surface through an ordinary merge.
/// `config` is the whole config file; `files` are extra tracked files.
fn setup_repo(repo: &Path, config: &str, files: &[(&str, &str)]) {
    git_ok(repo, &["init", "-q", "-b", "main"]);
    git_ok(repo, &["config", "user.email", "test@example.com"]);
    git_ok(repo, &["config", "user.name", "Test"]);
    git_ok(repo, &["config", "commit.gpgsign", "false"]);
    let cosmon = repo.join(".cosmon");
    fs::create_dir_all(cosmon.join("state")).unwrap();
    fs::create_dir_all(cosmon.join("formulas")).unwrap();
    fs::write(cosmon.join("config.toml"), config).unwrap();
    fs::write(cosmon.join("state/fleet.json"), "{}\n").unwrap();
    let formula_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cosmon/formulas/task-work.formula.toml");
    fs::copy(&formula_src, cosmon.join("formulas/task-work.formula.toml")).unwrap();
    fs::write(repo.join(".gitignore"), ".cosmon/state/\n.worktrees/\n").unwrap();
    for (path, contents) in files {
        write_file(repo, path, contents);
    }
}

fn write_file(repo: &Path, path: &str, contents: &str) {
    let full = repo.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, contents).unwrap();
}

/// Nucleate a `task-work` molecule and collapse it, so `cs done` merges it.
fn nucleate_terminal(repo: &Path, trust_store: &Path) -> String {
    let nuc = cs(repo, trust_store)
        .args(["--json", "nucleate", "task-work", "--var", "topic=issue 74"])
        .output()
        .expect("cs nucleate");
    assert!(nuc.status.success(), "nucleate failed: {}", combined(&nuc));
    let v: serde_json::Value = serde_json::from_slice(&nuc.stdout).unwrap();
    let mol_id = v["id"].as_str().expect("nucleate id").to_owned();
    let col = cs(repo, trust_store)
        .args([
            "--json",
            "collapse",
            &mol_id,
            "--reason",
            "issue 74 fixture",
        ])
        .output()
        .expect("cs collapse");
    assert!(col.status.success(), "collapse failed: {}", combined(&col));
    mol_id
}

/// Commit everything on main as the base, then create `feat/<mol_id>` holding
/// `changes` (path, contents). Returns the branch name; main stays checked out.
fn stage_branch(repo: &Path, mol_id: &str, changes: &[(&str, &str)]) -> String {
    git_ok(repo, &["add", "-A"]);
    git_ok(repo, &["commit", "-qm", "base"]);
    let branch = format!("feat/{mol_id}");
    git_ok(repo, &["checkout", "-q", "-b", &branch]);
    for (path, contents) in changes {
        write_file(repo, path, contents);
    }
    git_ok(repo, &["add", "-A"]);
    git_ok(repo, &["commit", "-qm", "worker change"]);
    git_ok(repo, &["checkout", "-q", "main"]);
    branch
}

fn grant_trust(repo: &Path, trust_store: &Path) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    apply_env(&mut cmd, repo, trust_store);
    let out = cmd
        .current_dir(repo)
        .arg("trust")
        .output()
        .expect("cs trust");
    assert!(out.status.success(), "cs trust failed: {}", combined(&out));
}

fn done(repo: &Path, trust_store: &Path, mol_id: &str) -> Output {
    cs(repo, trust_store)
        .args(["done", mol_id, "--no-auto-propel"])
        .output()
        .expect("cs done")
}

/// Give the review gesture through stdin, as an operator at the prompt would.
fn reviewed_done(repo: &Path, trust_store: &Path, mol_id: &str, answer: &str) -> Output {
    let mut child = cs(repo, trust_store)
        .args(["done", mol_id, "--review-shell", "--no-auto-propel"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cs done --review-shell");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(answer.as_bytes())
        .expect("answer");
    child.wait_with_output().expect("reviewed done result")
}

/// Proposal (2): the operator reviews the merged bytes, grants trust there,
/// then the declared post-merge gate runs and the branch lands in one command.
#[test]
fn reviewed_shell_merge_lands_and_grants_over_merged_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let (mol_id, branch) = surface_changing_fixture(repo, store.path(), true);
    let response = format!("trust {mol_id}\n");

    let result = reviewed_done(repo, store.path(), &mol_id, &response);
    let text = combined(&result);
    assert!(
        result.status.success(),
        "the reviewed merge must land.\n{text}"
    );
    assert!(
        text.contains("scripts/lint.sh") && text.contains("diff --git"),
        "the changed shell bytes must be shown.\n{text}"
    );
    assert!(
        text.contains("post_merge_compile_gate"),
        "the gate must run after trust.\n{text}"
    );
    assert!(git(repo, &["cat-file", "-e", "main:scripts/lint.sh"])
        .status
        .success());
    assert!(!git(repo, &["rev-parse", "--verify", &branch])
        .status
        .success());
    let trust = cs(repo, store.path())
        .args(["trust", "--status"])
        .output()
        .expect("trust status");
    assert!(
        combined(&trust).contains("trusted"),
        "the grant must cover merged bytes.\n{}",
        combined(&trust)
    );
}

/// Declining the gesture restores both the branch topology and original grant.
#[test]
fn declined_shell_review_rolls_back_without_changing_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let (mol_id, branch) = surface_changing_fixture(repo, store.path(), true);
    let before = rev(repo, "main");

    let result = reviewed_done(repo, store.path(), &mol_id, "no\n");
    assert!(
        !result.status.success(),
        "a decline must refuse.\n{}",
        combined(&result)
    );
    assert_eq!(
        rev(repo, "main"),
        before,
        "decline must roll back the merge"
    );
    assert!(git(repo, &["rev-parse", "--verify", &branch])
        .status
        .success());
    let trust = cs(repo, store.path())
        .args(["trust", "--status"])
        .output()
        .expect("trust status");
    assert!(
        combined(&trust).contains("trusted"),
        "the old grant must survive.\n{}",
        combined(&trust)
    );
}

/// A gate failure after the grant restores the original main and its trust.
#[test]
fn reviewed_shell_gate_failure_restores_original_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(
        repo,
        GATED_CONFIG,
        &[("scripts/gate.sh", "exit 7\n"), ("src/main.py", "pass\n")],
    );
    let mol_id = nucleate_terminal(repo, store.path());
    let branch = stage_branch(repo, &mol_id, &[("scripts/lint.sh", "exit 0\n"),
        (".cosmon/config.toml", "[project]\nproject_id = \"issue-74\"\n\n[gates]\nintegrity_command = 'sh scripts/gate.sh && sh scripts/lint.sh'\n")]);
    grant_trust(repo, store.path());
    let before = rev(repo, "main");

    let result = reviewed_done(repo, store.path(), &mol_id, &format!("trust {mol_id}\n"));
    let text = combined(&result);
    assert!(
        !result.status.success(),
        "the failed gate must refuse.\n{text}"
    );
    assert!(
        text.contains("[gates].integrity_command") && text.contains("exited 7"),
        "the declared gate must be reached.\n{text}"
    );
    assert_eq!(rev(repo, "main"), before);
    assert!(git(repo, &["rev-parse", "--verify", &branch])
        .status
        .success());
    let trust = cs(repo, store.path())
        .args(["trust", "--status"])
        .output()
        .expect("trust status");
    assert!(
        combined(&trust).contains("trusted"),
        "the pre-merge grant must be restored.\n{}",
        combined(&trust)
    );
}

/// The rollback keeps local edits, so it must not grant trust over them: a
/// shell file changed while the gate ran was reviewed by nobody.
#[test]
fn reviewed_shell_gate_failure_does_not_trust_an_edit_made_during_the_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let formula = ".cosmon/formulas/task-work.formula.toml";
    let gate = format!("echo '# edited during the gate' >> {formula}\nexit 7\n");
    setup_repo(
        repo,
        GATED_CONFIG,
        &[
            ("scripts/gate.sh", gate.as_str()),
            ("src/main.py", "pass\n"),
        ],
    );
    let mol_id = nucleate_terminal(repo, store.path());
    stage_branch(
        repo,
        &mol_id,
        &[
            ("scripts/lint.sh", "exit 0\n"),
            (
                ".cosmon/config.toml",
                "[project]\nproject_id = \"issue-74\"\n\n[gates]\nintegrity_command = 'sh scripts/gate.sh && sh scripts/lint.sh'\n",
            ),
        ],
    );
    grant_trust(repo, store.path());
    let before = rev(repo, "main");

    let result = reviewed_done(repo, store.path(), &mol_id, &format!("trust {mol_id}\n"));
    let text = combined(&result);
    assert!(text.contains("exited 7"), "the gate must run.\n{text}");
    assert_eq!(rev(repo, "main"), before, "{text}");
    assert!(
        fs::read_to_string(repo.join(formula))
            .unwrap()
            .ends_with("# edited during the gate\n"),
        "the edit must survive the rollback.\n{text}"
    );
    let trust = cs(repo, store.path())
        .args(["trust", "--status"])
        .output()
        .expect("trust status");
    assert!(
        combined(&trust).contains("stale"),
        "an edit nobody reviewed must not be trusted.\n{}",
        combined(&trust)
    );
}

/// The existing worker-self-harvest guard also covers the new review option.
#[test]
fn worker_cannot_review_own_shell_surface() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let (mol_id, branch) = surface_changing_fixture(repo, store.path(), true);
    let before = rev(repo, "main");
    let result = cs(repo, store.path())
        .env("COSMON_PARENT_MOL_ID", &mol_id)
        .args(["done", &mol_id, "--review-shell", "--no-auto-propel"])
        .output()
        .expect("worker done");
    assert!(!result.status.success());
    assert!(combined(&result).contains("harvest belongs to the pilot"));
    assert_eq!(rev(repo, "main"), before);
    assert!(git(repo, &["rev-parse", "--verify", &branch])
        .status
        .success());
}

/// The review option only repairs trust made stale by this merge; it cannot
/// grant trust to a repository the operator never trusted in the first place.
#[test]
fn review_option_does_not_grant_initial_repository_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let (mol_id, branch) = surface_changing_fixture(repo, store.path(), false);
    let before = rev(repo, "main");
    let result = reviewed_done(repo, store.path(), &mol_id, &format!("trust {mol_id}\n"));
    let text = combined(&result);
    assert!(!result.status.success());
    assert!(text.contains("repository not trusted"), "{text}");
    assert!(
        !text.contains("Type `trust"),
        "there must be no grant prompt.\n{text}"
    );
    assert_eq!(rev(repo, "main"), before);
    assert!(git(repo, &["rev-parse", "--verify", &branch])
        .status
        .success());
}

const GATED_CONFIG: &str =
    "[project]\nproject_id = \"issue-74\"\n\n[gates]\nintegrity_command = 'sh scripts/gate.sh'\n";

/// The shell-surface fixture: a polyglot repo whose declared integrity gate
/// delegates to `scripts/gate.sh`. The branch adds `scripts/lint.sh` and wires
/// it into the gate — exactly the shape of the 2026-09-14 observation.
fn surface_changing_fixture(repo: &Path, trust_store: &Path, trusted: bool) -> (String, String) {
    setup_repo(
        repo,
        GATED_CONFIG,
        &[
            ("scripts/gate.sh", "exit 0\n"),
            ("src/main.py", "print('hi')\n"),
        ],
    );
    let mol_id = nucleate_terminal(repo, trust_store);
    let branch = stage_branch(
        repo,
        &mol_id,
        &[
            ("scripts/lint.sh", "exit 0\n"),
            (
                ".cosmon/config.toml",
                "[project]\nproject_id = \"issue-74\"\n\n[gates]\nintegrity_command = 'sh scripts/gate.sh && sh scripts/lint.sh'\n",
            ),
        ],
    );
    if trusted {
        grant_trust(repo, trust_store);
    }
    (mol_id, branch)
}

/// Falsifier 1 + 4: the message names the added path and the sequence, and
/// running that sequence verbatim lands the branch through `already merged`.
#[test]
fn merge_that_invalidates_trust_prints_a_sequence_that_lands_the_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let (mol_id, branch) = surface_changing_fixture(repo, store.path(), true);
    let main_before = rev(repo, "main");

    let refused = done(repo, store.path(), &mol_id);
    let text = combined(&refused);
    assert!(!refused.status.success(), "the gate must refuse.\n{text}");
    assert_eq!(
        rev(repo, "main"),
        main_before,
        "the merge must be rolled back.\n{text}"
    );
    assert!(
        text.contains(REMEDY_MARKER),
        "the refusal must name the class.\n{text}"
    );
    assert!(
        text.contains(&format!("cs done {mol_id} --review-shell")),
        "the ordinary refusal must point to the review option.\n{text}"
    );
    assert!(
        text.contains("    • scripts/lint.sh"),
        "the refusal must name the shell-surface path the branch adds.\n{text}"
    );
    assert!(
        text.contains(&format!("$ cs done {mol_id}"))
            && text.contains(&format!("Merge branch '%s'\\n\" {branch}")),
        "the sequence must carry the molecule id and branch.\n{text}"
    );

    // Falsifier 4 — run the printed `$ ` lines as a script. The only edit is
    // dropping `-S`: the fixture has no signing key, and signing is not what
    // this test proves.
    let script: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("$ "))
        .map(|l| l.replace(" -S ", " "))
        .collect();
    assert_eq!(script.len(), 6, "six commands expected: {script:#?}");
    let bin_dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cs"), bin_dir.path().join("cs")).unwrap();
    let path: PathBuf = bin_dir.path().to_owned();
    let mut sh = Command::new("sh");
    apply_env(&mut sh, repo, store.path());
    let followed = sh
        .env(
            "PATH",
            format!(
                "{}:{}",
                path.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .arg("-ec")
        .arg(script.join("\n"))
        .output()
        .expect("sh");
    let followed_text = combined(&followed);
    assert!(
        followed.status.success(),
        "the printed sequence must run to completion.\nscript={script:#?}\n{followed_text}"
    );
    assert!(
        followed_text.contains("already_merged") && !followed_text.contains("empty_branch"),
        "the final `cs done` must see the branch already merged.\n{followed_text}"
    );
    assert!(
        !git(repo, &["rev-parse", "--verify", &branch])
            .status
            .success(),
        "`cs done` must tear the branch down.\n{followed_text}"
    );
    assert_eq!(
        String::from_utf8_lossy(&git(repo, &["log", "-1", "--format=%s", "main"]).stdout).trim(),
        format!("Merge branch '{branch}'"),
        "the hand merge must keep the provenance subject"
    );
    assert!(git(repo, &["cat-file", "-e", "main:scripts/lint.sh"])
        .status
        .success());
}

/// Falsifier 2: a trusted repo whose branch breaks the Rust build gets the
/// compile-failure message, not the trust sequence.
#[test]
fn compile_failure_keeps_its_own_message() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(
        repo,
        "[project]\nproject_id = \"issue-74\"\n",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname = \"issue-74-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("app/src/lib.rs", "pub fn healthy() {}\n"),
        ],
    );
    let mol_id = nucleate_terminal(repo, store.path());
    stage_branch(
        repo,
        &mol_id,
        &[("app/src/lib.rs", "pub fn healthy() -> u8 { \"no\" }\n")],
    );
    grant_trust(repo, store.path());

    let refused = done(repo, store.path(), &mol_id);
    let text = combined(&refused);
    assert!(
        !refused.status.success(),
        "a compile failure must refuse.\n{text}"
    );
    assert!(
        text.contains("POST-MERGE COMPILE GATE REFUSED") && text.contains("cargo check"),
        "the refusal must be the compile-failure one.\n{text}"
    );
    assert!(
        !text.contains(REMEDY_MARKER),
        "no trust sequence for a compile failure.\n{text}"
    );
    assert!(
        !text.contains("$ cs trust"),
        "no trust sequence for a compile failure.\n{text}"
    );
}

/// Falsifier 3: a repository never trusted keeps the "not trusted" message.
#[test]
fn never_trusted_repo_keeps_the_not_trusted_message() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let (mol_id, _branch) = surface_changing_fixture(repo, store.path(), false);

    let refused = done(repo, store.path(), &mol_id);
    let text = combined(&refused);
    assert!(
        !refused.status.success(),
        "an untrusted gate must refuse.\n{text}"
    );
    assert!(
        text.contains("repository not trusted"),
        "the refusal must be the existing not-trusted message.\n{text}"
    );
    assert!(!text.contains("repository trust is stale"), "{text}");
    assert!(
        !text.contains(REMEDY_MARKER),
        "no merge-staleness sequence.\n{text}"
    );
}

/// Issue #215 (B1), operator decision 2026-11-16: closing a branch that is
/// ALREADY on the base runs no post-merge gate and needs no shell trust.
///
/// Trust is granted, the branch lands outside `cs done`, then the shell surface
/// moves on the base (a push, a hand merge). `cs done` merges nothing, so there
/// is no tree for the gate to verify: it closes the molecule, leaves the trust
/// grant exactly as found, and never claims a rollback. This test replaces the
/// earlier characterisation of the refusal (`POST-MERGE COMPILE GATE REFUSED —
/// merge rolled back` over a no-op), which the amendment to ADR-158 retires.
/// The broader matrix lives in `done_already_landed_no_gate.rs`.
#[test]
fn done_of_already_merged_branch_after_base_surface_change_closes_without_gate_or_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(
        repo,
        GATED_CONFIG,
        &[
            ("scripts/gate.sh", "exit 0\n"),
            ("src/main.py", "print('hi')\n"),
        ],
    );
    let mol_id = nucleate_terminal(repo, store.path());
    let branch = stage_branch(repo, &mol_id, &[("src/work.py", "print('work')\n")]);
    grant_trust(repo, store.path());
    // The branch lands outside `cs done`, then the base's shell surface moves.
    git_ok(
        repo,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "land the branch by hand",
            &branch,
        ],
    );
    write_file(repo, "scripts/extra.sh", "exit 0\n");
    write_file(
        repo,
        ".cosmon/config.toml",
        "[project]\nproject_id = \"issue-74\"\n\n[gates]\nintegrity_command = 'sh scripts/gate.sh && sh scripts/extra.sh'\n",
    );
    git_ok(repo, &["add", "-A"]);
    git_ok(repo, &["commit", "-qm", "change the shell surface on main"]);
    let main_before = rev(repo, "main");

    let out = done(repo, store.path(), &mol_id);
    let text = combined(&out);
    eprintln!("exit={:?}\n{text}", out.status.code());
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("already_merged"), "{text}");
    assert!(
        !text.contains("GATE REFUSED") && !text.contains("rolled back"),
        "{text}"
    );
    assert_eq!(rev(repo, "main"), main_before, "{text}");
    assert!(!git(repo, &["rev-parse", "--verify", &branch])
        .status
        .success());
    // The closure never touched the grant: it is still stale, as found.
    let trust = cs(repo, store.path())
        .args(["trust", "--status"])
        .output()
        .unwrap();
    assert!(combined(&trust).contains("stale"), "{}", combined(&trust));
}

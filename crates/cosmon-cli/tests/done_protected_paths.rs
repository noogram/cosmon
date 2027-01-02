// SPDX-License-Identifier: AGPL-3.0-only

//! Protected reference inputs survive the harvest (issue #94).
//!
//! A worker handed reference data to validate a fix against proposed to
//! replace the reference with its own output because the two were "very
//! close". Nothing at `cs done` would have noticed. These tests run the real
//! `cs` binary and pin the contract that closes that gap:
//!
//! * `cs nucleate --protect <path>` persists the path on the molecule;
//! * a worker branch that changes a protected path is refused by `cs done`
//!   with exit code 78, the path named, and nothing merged;
//! * the same branch, once the protected path is restored, merges;
//! * the operator can override the refusal explicitly;
//! * a path that could never match (absolute, `..`) is refused at birth.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const REFERENCE: &str = "ref/expected.csv";

fn cs_isolated(repo: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .env_remove("COSMON_BASE_BRANCH")
        .env("COSMON_STATE_DIR", repo.join(".cosmon/state"))
        .env("COSMON_CONFIG", repo.join(".cosmon/config.toml"))
        .current_dir(repo.join(".cosmon/state"));
    cmd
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

fn rev(repo: &Path, refname: &str) -> String {
    String::from_utf8_lossy(&git(repo, &["rev-parse", refname]).stdout)
        .trim()
        .to_owned()
}

/// A repository whose `main` carries a reference dataset under `ref/`.
fn setup_repo(repo: &Path) {
    git_ok(repo, &["init", "-q", "-b", "main"]);
    git_ok(repo, &["config", "user.email", "test@example.com"]);
    git_ok(repo, &["config", "user.name", "Test"]);
    git_ok(repo, &["config", "commit.gpgsign", "false"]);

    let cosmon = repo.join(".cosmon");
    fs::create_dir_all(cosmon.join("state")).unwrap();
    fs::create_dir_all(cosmon.join("formulas")).unwrap();
    fs::write(
        cosmon.join("config.toml"),
        "[project]\nproject_id = \"test-protected-paths\"\n",
    )
    .unwrap();
    fs::write(cosmon.join("state/fleet.json"), "{}\n").unwrap();
    let formula_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cosmon/formulas/task-work.formula.toml");
    fs::copy(&formula_src, cosmon.join("formulas/task-work.formula.toml")).unwrap();

    fs::write(repo.join(".gitignore"), ".cosmon/\n.worktrees/\n").unwrap();
    fs::create_dir_all(repo.join("ref")).unwrap();
    fs::write(repo.join(REFERENCE), "x,y\n1,2.000\n").unwrap();
    git_ok(repo, &["add", ".gitignore", REFERENCE]);
    git_ok(repo, &["commit", "-q", "-m", "base with reference data"]);
}

/// Nucleate a `task-work` molecule with the given extra arguments.
fn nucleate(repo: &Path, extra: &[&str]) -> Output {
    cs_isolated(repo)
        .args([
            "--json",
            "nucleate",
            "task-work",
            "--var",
            "topic=validate a fix",
        ])
        .args(extra)
        .output()
        .expect("cs nucleate")
}

/// Nucleate a molecule, optionally protecting one path, and make it terminal.
fn terminal_molecule(repo: &Path, protected: Option<&str>) -> String {
    let extra = protected.map_or_else(Vec::new, |path| vec!["--protect", path]);
    let out = nucleate(repo, &extra);
    assert!(
        out.status.success(),
        "nucleate --protect failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mol_id = v["id"].as_str().expect("nucleate id").to_owned();

    let state: serde_json::Value = serde_json::from_slice(
        &fs::read(
            repo.join(".cosmon/state/fleets/default/molecules")
                .join(&mol_id)
                .join("state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    if let Some(path) = protected {
        let expected = path
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_owned();
        assert_eq!(state["protected_paths"], serde_json::json!([expected]));
    } else {
        assert!(
            state["protected_paths"].is_null(),
            "an undeclared protection remains absent from the persisted JSON"
        );
    }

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
    assert!(col.status.success(), "collapse failed");
    mol_id
}

/// Nucleate a molecule protecting `ref/` and bring it to a terminal state.
fn protected_molecule(repo: &Path) -> String {
    terminal_molecule(repo, Some("./ref/"))
}

/// The worker's branch: a legitimate change plus, when `overwrite_reference`,
/// the reference replaced by the worker's own output.
fn worker_branch(repo: &Path, mol_id: &str, overwrite_reference: bool) {
    git_ok(
        repo,
        &["checkout", "-q", "-b", &format!("feat/{mol_id}"), "main"],
    );
    fs::write(repo.join("fix.txt"), "the fix\n").unwrap();
    git_ok(repo, &["add", "fix.txt"]);
    git_ok(repo, &["commit", "-qm", "fix"]);
    if overwrite_reference {
        fs::write(repo.join(REFERENCE), "x,y\n1,2.003\n").unwrap();
        git_ok(
            repo,
            &["commit", "-qam", "reference is very close, use ours"],
        );
    }
    git_ok(repo, &["checkout", "-q", "main"]);
}

fn done(repo: &Path, mol_id: &str, extra: &[&str]) -> Output {
    cs_isolated(repo)
        .args(["done", mol_id, "--no-auto-propel"])
        .args(extra)
        .output()
        .expect("cs done")
}

/// The issue's reproduction: the branch that rewrites the reference is
/// refused, and the same branch without that change merges.
#[test]
fn done_refuses_a_branch_that_modifies_a_protected_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = protected_molecule(repo);
    worker_branch(repo, &mol_id, true);
    let main_before = rev(repo, "main");

    let refused = done(repo, &mol_id, &[]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(
        refused.status.code(),
        Some(78),
        "a branch changing a protected path must be refused with exit 78.\nstderr={stderr}"
    );
    assert!(
        stderr.contains("protected_path_modified") && stderr.contains(REFERENCE),
        "the refusal must carry its label and name the path: {stderr}"
    );
    assert_eq!(main_before, rev(repo, "main"), "nothing may merge");
    assert!(
        git(repo, &["rev-parse", "--verify", &format!("feat/{mol_id}")])
            .status
            .success(),
        "the branch must survive the refusal"
    );

    // Restore the reference on the same branch: now it merges.
    let branch = format!("feat/{mol_id}");
    git_ok(repo, &["checkout", "-q", &branch]);
    git_ok(repo, &["checkout", "main", "--", REFERENCE]);
    git_ok(repo, &["commit", "-qm", "restore the reference"]);
    git_ok(repo, &["checkout", "-q", "main"]);

    let merged = done(repo, &mol_id, &[]);
    assert!(
        merged.status.success(),
        "the same branch without the protected change must merge: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
    assert!(git(repo, &["cat-file", "-e", "main:fix.txt"])
        .status
        .success());
    assert_eq!(
        String::from_utf8_lossy(&git(repo, &["show", &format!("main:{REFERENCE}")]).stdout),
        "x,y\n1,2.000\n",
        "the reference on main must be the original"
    );
}

/// A branch that leaves the protected path alone merges on the first try.
#[test]
fn done_merges_a_branch_that_leaves_protected_paths_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = protected_molecule(repo);
    worker_branch(repo, &mol_id, false);

    let merged = done(repo, &mol_id, &[]);
    assert!(
        merged.status.success(),
        "an untouched reference must not block the merge: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
    assert!(git(repo, &["cat-file", "-e", "main:fix.txt"])
        .status
        .success());
}

/// The operator can land an intended change to the reference, explicitly.
#[test]
fn allow_protected_change_lets_the_operator_override() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = protected_molecule(repo);
    worker_branch(repo, &mol_id, true);

    let merged = done(repo, &mol_id, &["--allow-protected-change"]);
    assert!(
        merged.status.success(),
        "--allow-protected-change must lift the refusal: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&git(repo, &["show", &format!("main:{REFERENCE}")]).stdout),
        "x,y\n1,2.003\n"
    );
}

/// A protected path that can never match is refused before a molecule exists.
#[test]
fn nucleate_refuses_a_protected_path_outside_the_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    for bad in ["/etc/reference.csv", "../reference.csv"] {
        let out = nucleate(repo, &["--protect", bad]);
        assert!(!out.status.success(), "--protect {bad} must be refused");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--protect"),
            "the refusal must name the flag"
        );
    }
    assert!(
        !repo.join(".cosmon/state/fleets/default/molecules").exists()
            || fs::read_dir(repo.join(".cosmon/state/fleets/default/molecules"))
                .unwrap()
                .next()
                .is_none(),
        "no molecule may be created for a refused --protect"
    );
}

/// NUL-delimited Git output preserves every byte of unusual UTF-8 names.
#[cfg(unix)]
#[test]
fn done_refuses_exact_protected_paths_with_git_quoted_characters() {
    for path in [
        "ref/référence.csv",
        "ref/a \"quoted\" reference.csv",
        "ref/a reference\nwith two lines.csv",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        setup_repo(repo);
        fs::write(repo.join(path), "original\n").unwrap();
        git_ok(repo, &["add", path]);
        git_ok(repo, &["commit", "-qm", "add unusual reference name"]);

        let mol_id = terminal_molecule(repo, Some(path));
        git_ok(
            repo,
            &["checkout", "-q", "-b", &format!("feat/{mol_id}"), "main"],
        );
        fs::write(repo.join(path), "worker output\n").unwrap();
        git_ok(repo, &["commit", "-qam", "rewrite unusual reference"]);
        git_ok(repo, &["checkout", "-q", "main"]);

        let refused = done(repo, &mol_id, &[]);
        assert_eq!(
            refused.status.code(),
            Some(78),
            "{path:?} must be detected through the real command: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(path),
            "the refusal must name {path:?}: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }
}

/// Renaming a protected file changes its old path and must be refused.
#[test]
fn done_refuses_renaming_a_protected_file() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = terminal_molecule(repo, Some(REFERENCE));
    git_ok(
        repo,
        &["checkout", "-q", "-b", &format!("feat/{mol_id}"), "main"],
    );
    git_ok(repo, &["mv", REFERENCE, "renamed-reference.csv"]);
    git_ok(repo, &["commit", "-qm", "rename protected reference"]);
    git_ok(repo, &["checkout", "-q", "main"]);

    let refused = done(repo, &mol_id, &[]);
    assert_eq!(
        refused.status.code(),
        Some(78),
        "renaming the protected file must be refused: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

/// Molecules with no protection retain the pre-protection harvest behaviour.
#[test]
fn done_allows_changes_when_the_molecule_declared_no_protection() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = terminal_molecule(repo, None);
    worker_branch(repo, &mol_id, true);

    let merged = done(repo, &mol_id, &[]);
    assert!(
        merged.status.success(),
        "an unprotected molecule must remain unrestricted: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
}

/// Batch declarations cannot silently discard a command-line protection.
#[test]
fn nucleate_refuses_protect_with_from_before_creating_a_molecule() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let declarations = repo.join("declarations");
    fs::create_dir_all(&declarations).unwrap();
    fs::write(
        declarations.join("one.toml"),
        "id_prefix = \"batch\"\nformula = \"task-work\"\ndescription = \"one\"\n\n[variables]\ntopic = \"one\"\n",
    )
    .unwrap();

    let out = cs_isolated(repo)
        .args(["nucleate", "--from"])
        .arg(&declarations)
        .args(["--protect", REFERENCE])
        .output()
        .expect("cs nucleate --from --protect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "--protect must not be accepted and discarded with --from"
    );
    assert!(
        stderr.contains("--protect") && stderr.contains("--from"),
        "the refusal must name both incompatible flags: {stderr}"
    );
    assert!(
        !repo.join(".cosmon/state/fleets/default/molecules").exists()
            || fs::read_dir(repo.join(".cosmon/state/fleets/default/molecules"))
                .unwrap()
                .next()
                .is_none(),
        "the refused combination must not create a molecule"
    );
}

/// A strict scope guard and a collapsed molecule that may change `allowed`.
fn scoped_molecule(repo: &Path, allowed: &str) -> String {
    setup_repo(repo);
    let config = repo.join(".cosmon/config.toml");
    let declared = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{declared}\n[scope_guard]\nstrict = true\n"),
    )
    .unwrap();
    let out = nucleate(repo, &["--var", &format!("scope_allow={allowed}")]);
    assert!(
        out.status.success(),
        "nucleate: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let born: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mol_id = born["id"].as_str().expect("nucleate id").to_owned();
    let ended = cs_isolated(repo)
        .args(["collapse", &mol_id, "--reason", "fixture"])
        .output()
        .expect("cs collapse");
    assert!(ended.status.success(), "collapse failed");
    mol_id
}

/// Moving a file into the perimeter deletes it outside. Git reports such a
/// move under the new path alone unless it is told not to look for renames.
#[test]
fn a_file_moved_into_the_perimeter_is_refused_under_its_old_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let mol_id = scoped_molecule(repo, "docs/**");
    git_ok(repo, &["config", "diff.renames", "true"]);
    let branch = format!("feat/{mol_id}");
    git_ok(repo, &["checkout", "-q", "-b", &branch, "main"]);
    fs::create_dir(repo.join("docs")).unwrap();
    git_ok(repo, &["mv", REFERENCE, "docs/expected.csv"]);
    git_ok(repo, &["commit", "-qm", "move the reference"]);
    git_ok(repo, &["checkout", "-q", "main"]);
    let base = rev(repo, "main");

    let refused = done(repo, &mol_id, &[]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "a deletion outside the perimeter must be refused: {stderr}"
    );
    assert!(
        stderr.contains("scope-guard") && stderr.contains(REFERENCE),
        "the refusal must name the old path: {stderr}"
    );
    assert_eq!(rev(repo, "main"), base, "nothing may merge");
}

/// The directory name has a letter that no file system decomposes, so the
/// perimeter and the path hold the same bytes on every platform.
#[test]
fn a_change_inside_an_accented_perimeter_lands() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let mol_id = scoped_molecule(repo, "\u{153}uvres/**");
    let page = "\u{153}uvres/page.md";
    let branch = format!("feat/{mol_id}");
    git_ok(repo, &["checkout", "-q", "-b", &branch, "main"]);
    fs::create_dir(repo.join("\u{153}uvres")).unwrap();
    fs::write(repo.join(page), "page\n").unwrap();
    git_ok(repo, &["add", page]);
    git_ok(repo, &["commit", "-qm", "add a page"]);
    git_ok(repo, &["checkout", "-q", "main"]);

    let merged = done(repo, &mol_id, &[]);
    assert!(
        merged.status.success(),
        "a change inside the perimeter must land: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
    assert!(git(repo, &["cat-file", "-e", &format!("main:{page}")])
        .status
        .success());
}

/// `docs/caf<E9>.md` in Latin-1, as git stores it, and how a message shows it.
const LATIN1_PATH: &[u8] = b"docs/caf\xe9.md";
const LATIN1_SHOWN: &str = r"docs/caf\xe9.md";

/// Run git in `repo` on `index`, feed it `input`, and return what it prints.
fn git_with_input(repo: &Path, index: &Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git spawn failed");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Stage [`LATIN1_PATH`] with `contents` in `index`. Nothing is written to the
/// checkout, because some file systems refuse such a name.
fn stage_latin1_path(repo: &Path, index: &Path, contents: &[u8]) {
    let blob = git_with_input(repo, index, &["hash-object", "-w", "--stdin"], contents);
    let mut entry = format!("100644 {blob}\t").into_bytes();
    entry.extend_from_slice(LATIN1_PATH);
    entry.push(0);
    git_with_input(repo, index, &["update-index", "-z", "--index-info"], &entry);
}

/// The worker's branch adds [`LATIN1_PATH`].
fn latin1_branch(repo: &Path, mol_id: &str) {
    let index = repo.join(".git/worker-index");
    git_with_input(repo, &index, &["read-tree", "main"], b"");
    stage_latin1_path(repo, &index, b"worker\n");
    let tree = git_with_input(repo, &index, &["write-tree"], b"");
    let commit = git_with_input(
        repo,
        &index,
        &["commit-tree", &tree, "-p", "main", "-m", "add a file"],
        b"",
    );
    git_ok(repo, &["branch", &format!("feat/{mol_id}"), &commit]);
}

/// Protected paths are text, so a changed path that is not cannot be compared
/// with them. The harvest is refused and says which file is in the way.
#[test]
fn a_changed_path_that_is_not_utf8_is_refused_by_its_name() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = protected_molecule(repo);
    latin1_branch(repo, &mol_id);
    let base = rev(repo, "main");

    let refused = done(repo, &mol_id, &[]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(
        stderr.to_lowercase().contains(LATIN1_SHOWN),
        "the refusal must name the file: {stderr}"
    );
    assert_eq!(rev(repo, "main"), base, "nothing may merge");
}

/// The same name, staged in the base checkout and written by the merge.
#[test]
fn a_local_edit_whose_name_is_not_utf8_is_named_when_it_stops_the_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    setup_repo(repo);
    let mol_id = terminal_molecule(repo, None);
    latin1_branch(repo, &mol_id);
    stage_latin1_path(repo, &repo.join(".git/index"), b"operator\n");
    let base = rev(repo, "main");

    let refused = done(repo, &mol_id, &[]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(
        stderr.to_lowercase().contains(LATIN1_SHOWN),
        "the refusal must name the file: {stderr}"
    );
    assert_eq!(rev(repo, "main"), base, "nothing may merge");
}

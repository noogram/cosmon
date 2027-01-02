// SPDX-License-Identifier: AGPL-3.0-only

//! A tracked archive must not leave the next sibling harvest with a dirty index.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .output()
        .expect("spawn git")
}

fn git_ok(repo: &Path, args: &[&str]) {
    let out = git(repo, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn cs(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cs"))
        .args(args)
        .current_dir(repo)
        .env("COSMON_STATE_DIR", repo.join(".cosmon/state"))
        .env("COSMON_CONFIG", repo.join(".cosmon/config.toml"))
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .env_remove("COSMON_BASE_BRANCH")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .output()
        .expect("spawn cs")
}

fn nucleate(repo: &Path) -> String {
    let out = cs(
        repo,
        &[
            "--json",
            "nucleate",
            "task-work",
            "--var",
            "topic=tracked archive",
        ],
    );
    assert!(
        out.status.success(),
        "nucleate: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("nucleate JSON");
    value["id"].as_str().expect("molecule id").to_owned()
}

/// End a molecule with `cs complete` or `cs collapse`, which writes its archive.
fn end(repo: &Path, how: &str, id: &str) {
    let out = cs(repo, &[how, id, "--reason", "fixture"]);
    assert!(
        out.status.success(),
        "{how}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn terminal_molecule(repo: &Path) -> String {
    let id = nucleate(repo);
    end(repo, "collapse", &id);
    id
}

fn init_git(repo: &Path) {
    git_ok(repo, &["init", "-q", "-b", "main"]);
    git_ok(repo, &["config", "user.name", "cosmon"]);
    git_ok(repo, &["config", "user.email", "cosmon@example.invalid"]);
    git_ok(repo, &["config", "commit.gpgsign", "false"]);
}

/// Give a molecule a branch with one commit.
fn worker_commit(repo: &Path, id: &str, file: &str) {
    git_ok(
        repo,
        &["checkout", "-q", "-b", &format!("feat/{id}"), "main"],
    );
    fs::write(repo.join(file), id).expect("worker file");
    git_ok(repo, &["add", file]);
    git_ok(repo, &["commit", "-qm", "worker output"]);
    git_ok(repo, &["checkout", "-q", "main"]);
}

fn tracked_archive_fixture() -> (tempfile::TempDir, String, String) {
    let tmp = tempfile::tempdir().expect("temp repo");
    let repo = tmp.path();
    init_git(repo);

    let cosmon = repo.join(".cosmon");
    fs::create_dir_all(cosmon.join("state/archive/events")).expect("archive dir");
    fs::create_dir_all(cosmon.join("formulas")).expect("formula dir");
    fs::write(
        cosmon.join("config.toml"),
        "[project]\nproject_id = \"tracked-archive\"\n\n[archive]\nenabled = true\n",
    )
    .expect("config");
    fs::write(cosmon.join("state/fleet.json"), "{}\n").expect("fleet");
    fs::write(
        cosmon.join(".gitignore"),
        "state/*\n!state/archive/\n!state/frontier.json\n",
    )
    .expect("ignore");
    fs::write(cosmon.join("state/frontier.json"), "seed\n").expect("frontier seed");
    let archive_events = format!("events-{}.jsonl", chrono::Utc::now().format("%Y-%m"));
    fs::write(
        cosmon.join("state/archive/events").join(archive_events),
        "seed\n",
    )
    .expect("archive seed");
    fs::write(cosmon.join("state/events.jsonl"), "").expect("tracked events");
    fs::write(repo.join(".gitignore"), ".worktrees/\n").expect("root ignore");
    fs::write(repo.join("base.txt"), "base\n").expect("base");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cosmon/formulas/task-work.formula.toml"),
        cosmon.join("formulas/task-work.formula.toml"),
    )
    .expect("formula");
    git_ok(repo, &["add", ".gitignore", ".cosmon", "base.txt"]);
    git_ok(repo, &["add", "-f", ".cosmon/state/events.jsonl"]);
    git_ok(repo, &["commit", "-qm", "base"]);
    assert!(
        git(repo, &["check-ignore", ".cosmon/state/fleet.json"])
            .status
            .success(),
        "state/* must ignore runtime state"
    );
    assert!(
        !git(
            repo,
            &[
                "check-ignore",
                "--no-index",
                ".cosmon/state/archive/2026/09/example/edges.json"
            ]
        )
        .status
        .success(),
        "the archive subtree must remain trackable"
    );

    let a = terminal_molecule(repo);
    let b = terminal_molecule(repo);
    for (id, file) in [(&a, "a.txt"), (&b, "b.txt")] {
        worker_commit(repo, id, file);
    }

    (tmp, a, b)
}

#[test]
fn sibling_harvests_leave_tracked_archive_index_clean() {
    let (tmp, a, b) = tracked_archive_fixture();
    let repo = tmp.path();
    let mut dirty_after_done = Vec::new();

    for (id, file) in [(&a, "a.txt"), (&b, "b.txt")] {
        let done = cs(repo, &["--json", "done", id, "--no-auto-propel"]);
        assert!(
            done.status.success(),
            "done {id}: stdout={} stderr={}",
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr)
        );
        let stdout = String::from_utf8_lossy(&done.stdout);
        let result: serde_json::Value = serde_json::from_str(stdout.trim()).expect("done JSON");
        assert!(
            result["warnings"]
                .as_array()
                .is_some_and(|warnings| warnings.iter().all(|warning| {
                    !warning
                        .as_str()
                        .unwrap_or("")
                        .contains("artifact commit failed")
                })),
            "ignored molecule directory produced an artifact warning: {result}"
        );
        assert!(
            git(repo, &["cat-file", "-e", &format!("main:{file}")])
                .status
                .success(),
            "{file} did not merge"
        );
        let archived = git(
            repo,
            &[
                "ls-tree",
                "-r",
                "--name-only",
                "main",
                "--",
                ".cosmon/state/archive",
            ],
        );
        assert!(archived.status.success());
        assert!(
            String::from_utf8_lossy(&archived.stdout).contains(id.as_str()),
            "archive entry for {id} was not committed"
        );
        let staged = git(repo, &["diff", "--cached", "--name-only"]);
        assert!(staged.status.success());
        assert!(
            staged.stdout.is_empty(),
            "done {id} left staged paths: {}",
            String::from_utf8_lossy(&staged.stdout)
        );
        let dirty = git(
            repo,
            &["status", "--porcelain", "--", ".cosmon/state/archive"],
        );
        assert!(dirty.status.success());
        dirty_after_done.push(String::from_utf8_lossy(&dirty.stdout).into_owned());
    }
    assert!(
        dirty_after_done.iter().all(String::is_empty),
        "harvest left tracked or stageable archive changes: {dirty_after_done:?}"
    );
}

#[test]
fn sibling_harvest_cannot_enter_trunk_during_post_harvest_commit() {
    let (tmp, a, b) = tracked_archive_fixture();
    let repo = tmp.path();
    let entered = repo.join("post-commit-entered");
    let release = repo.join("release-post-commit");
    let hook = repo.join(".git/hooks/prepare-commit-msg");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncase \"$(cat \"$1\")\" in\n  *'record harvest state'*)\n    if mkdir \"{}\" 2>/dev/null; then\n      touch \"{}\"\n      while test ! -f \"{}\"; do sleep 0.05; done\n    fi\n    ;;\nesac\n",
            repo.join("post-commit-once").display(),
            entered.display(),
            release.display(),
        ),
    )
    .expect("hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("executable hook");
    }

    let first = Command::new(env!("CARGO_BIN_EXE_cs"))
        .args(["--json", "done", &a, "--no-auto-propel"])
        .current_dir(repo)
        .env("COSMON_STATE_DIR", repo.join(".cosmon/state"))
        .env("COSMON_CONFIG", repo.join(".cosmon/config.toml"))
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .env_remove("COSMON_BASE_BRANCH")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("first harvest");
    let started = Instant::now();
    while !entered.exists() && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !entered.exists() {
        let _ = fs::write(&release, "go");
        let output = first.wait_with_output().expect("first result");
        panic!("first harvest must reach the state commit: {output:?}");
    }

    let sibling = Command::new(env!("CARGO_BIN_EXE_cs"))
        .args(["--json", "done", &b, "--no-auto-propel"])
        .current_dir(repo)
        .env("COSMON_STATE_DIR", repo.join(".cosmon/state"))
        .env("COSMON_CONFIG", repo.join(".cosmon/config.toml"))
        .env("COSMON_TRUNK_LOCK_NONBLOCKING", "1")
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .env_remove("COSMON_BASE_BRANCH")
        .output()
        .expect("sibling harvest");
    fs::write(&release, "go").expect("release first harvest");
    let first_output = first.wait_with_output().expect("first result");
    assert!(
        first_output.status.success(),
        "first harvest: {first_output:?}"
    );
    assert!(
        !sibling.status.success() && String::from_utf8_lossy(&sibling.stderr).contains("trunk"),
        "sibling must be refused by the held trunk lock: {sibling:?}"
    );
    let retry = cs(repo, &["--json", "done", &b, "--no-auto-propel"]);
    assert!(retry.status.success(), "sibling retry: {retry:?}");
}

/// A galaxy as `cs init` makes it, with nothing configured, committed.
fn initialised_galaxy() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let repo = tmp.path().join("galaxy");
    fs::create_dir(&repo).expect("galaxy dir");
    init_git(&repo);
    let init = Command::new(env!("CARGO_BIN_EXE_cs"))
        .args(["--json", "init"])
        .arg(&repo)
        .arg("--yes")
        .current_dir(&repo)
        .env_remove("COSMON_STATE_DIR")
        .env_remove("COSMON_CONFIG")
        .env_remove("COSMON_PARENT_MOL_ID")
        .env_remove("COSMON_MOL_DIR")
        .output()
        .expect("spawn cs init");
    assert!(
        init.status.success(),
        "init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    git_ok(&repo, &["add", "-A"]);
    git_ok(&repo, &["commit", "-qm", "base"]);
    (tmp, repo)
}

fn land(repo: &Path, id: &str) {
    let done = cs(repo, &["done", id, "--no-auto-propel"]);
    assert!(
        done.status.success(),
        "done {id}: stdout={} stderr={}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
}

/// The first molecule answers in `réponse.md`, which its archive keeps. The
/// second must land, with that file committed and nothing left in the checkout.
fn a_molecule_lands_after_an_accented_response(first_is_harvested: bool) {
    let (_tmp, repo) = initialised_galaxy();
    let first = nucleate(&repo);
    let second = nucleate(&repo);
    worker_commit(&repo, &first, "a.txt");
    worker_commit(&repo, &second, "b.txt");
    let responses = repo
        .join(".cosmon/state/fleets/default/molecules")
        .join(&first)
        .join("responses");
    fs::create_dir_all(&responses).expect("responses dir");
    fs::write(responses.join("r\u{e9}ponse.md"), "oui\n").expect("response");

    if first_is_harvested {
        end(&repo, "complete", &first);
        land(&repo, &first);
    } else {
        end(&repo, "collapse", &first);
    }
    end(&repo, "complete", &second);
    land(&repo, &second);

    let listed = git(
        &repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            "main",
            "--",
            ".cosmon/state/archive",
        ],
    );
    assert!(listed.status.success());
    let listed = String::from_utf8(listed.stdout).expect("UTF-8 names");
    let archived: Vec<&str> = listed
        .split('\0')
        .filter(|path| path.contains("/responses/"))
        .collect();
    // A file system may store the accent in another form than the one written,
    // so the whole name is not compared.
    assert!(
        matches!(archived[..], [path] if path.ends_with("ponse.md") && !path.is_ascii()),
        "the accented response must be committed: {archived:?}"
    );
    let status = git(&repo, &["status", "--porcelain"]);
    assert!(status.status.success());
    assert_eq!(
        String::from_utf8_lossy(&status.stdout),
        "",
        "the checkout must be clean"
    );
}

#[test]
fn a_harvested_molecule_with_an_accented_response_does_not_block_the_next() {
    a_molecule_lands_after_an_accented_response(true);
}

#[test]
fn a_collapsed_molecule_with_an_accented_response_does_not_block_the_next() {
    a_molecule_lands_after_an_accented_response(false);
}

/// Everything the index records: mode, content and stage of each path.
fn index_of(repo: &Path) -> String {
    let out = git(repo, &["ls-files", "--stage", "-z"]);
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).replace('\0', "\n")
}

/// Make the state flush of `cs done` fail because of `cause`: the base has not
/// moved, and the index is the one the operator left.
fn a_refused_flush_leaves_the_index(cause: impl FnOnce(&Path)) {
    let (tmp, id, _) = tracked_archive_fixture();
    let repo = tmp.path();
    // The operator staged one change outside the state and one inside, then
    // went on editing the second: neither version of it may be lost.
    let note = ".cosmon/state/archive/note.md";
    fs::write(repo.join("base.txt"), "staged\n").expect("edit");
    fs::write(repo.join(note), "staged\n").expect("note");
    git_ok(repo, &["add", "base.txt", note]);
    fs::write(repo.join(note), "edited later\n").expect("later edit");
    cause(repo);
    let index = index_of(repo);
    let base = git(repo, &["rev-parse", "main"]).stdout;

    let done = cs(repo, &["done", &id, "--no-auto-propel"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(
        !done.status.success() && text.contains("flush state dir before merge failed"),
        "fixture: the flush must be what fails: {text}"
    );
    assert_eq!(index_of(repo), index, "the index moved: {text}");
    assert_eq!(
        git(repo, &["rev-parse", "main"]).stdout,
        base,
        "the base moved: {text}"
    );
    assert_eq!(
        fs::read_to_string(repo.join(note)).expect("note"),
        "edited later\n"
    );
}

/// The last of several new files cannot be added: git refuses a repository
/// without a commit, whoever runs it.
#[test]
fn a_flush_refused_on_its_last_file_leaves_the_index_as_it_was() {
    a_refused_flush_leaves_the_index(|repo| {
        let embedded = repo.join(".cosmon/state/archive/zz");
        fs::create_dir(&embedded).expect("embedded repository");
        git_ok(&embedded, &["init", "-q"]);
    });
}

/// Every file can be added and the commit is refused.
#[cfg(unix)]
#[test]
fn a_flush_refused_by_a_hook_leaves_the_index_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    a_refused_flush_leaves_the_index(|repo| {
        let hooks = repo.join(".git/refusing-hooks");
        fs::create_dir(&hooks).expect("hooks dir");
        let hook = hooks.join("pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("executable hook");
        let hooks = hooks.to_str().expect("UTF-8 path");
        git_ok(repo, &["config", "core.hooksPath", hooks]);
    });
}

/// Another git command holds the index. The flush must refuse before it
/// commits: afterwards it could not bring the index in line with its commit.
#[test]
fn a_flush_refused_by_an_index_lock_leaves_the_index_and_the_base() {
    a_refused_flush_leaves_the_index(|repo| {
        fs::write(repo.join(".git/index.lock"), "").expect("index lock");
    });
}

/// Ignored files may hold secrets. Their copies stay out of every commit, also
/// where the galaxy tracks the directories of its molecules, and whatever the
/// copied ignore rules say.
#[test]
fn a_copied_secret_reaches_no_commit_where_the_state_is_tracked() {
    let (tmp, a, b) = tracked_archive_fixture();
    let repo = tmp.path();
    fs::write(
        repo.join(".cosmon/.gitignore"),
        "state/*\n!state/archive/\n!state/frontier.json\n!state/fleets/\n",
    )
    .expect("track the molecules");
    git_ok(repo, &["commit", "-qam", "track the molecules"]);
    fs::write(repo.join(".git/info/exclude"), ".env\nprivate/\n").expect("ignore rules");
    let worktree = repo.join(".worktrees").join(&a);
    let path = worktree.to_str().expect("UTF-8 path");
    git_ok(repo, &["worktree", "add", "-q", path, &format!("feat/{a}")]);
    fs::create_dir(worktree.join("private")).expect("private dir");
    fs::write(worktree.join(".env"), "TOKEN=abc123\n").expect("secret");
    fs::write(worktree.join("private/key"), "TOKEN=abc123\n").expect("secret");
    fs::write(worktree.join("private/.gitignore"), "!*\n").expect("inner rules");

    land(repo, &a);
    land(repo, &b);

    let molecule = repo.join(".cosmon/state/fleets/default/molecules").join(&a);
    for file in [".env", "private/key", "private/.gitignore"] {
        assert!(
            molecule.join("rescued-ignored/1").join(file).is_file(),
            "{file} was not copied"
        );
    }
    let committed = git(repo, &["log", "--all", "--format=", "--name-only"]);
    let committed = String::from_utf8_lossy(&committed.stdout).into_owned();
    assert!(
        committed.contains(&format!("molecules/{a}/prompt.md")),
        "fixture: this galaxy must track its molecules: {committed}"
    );
    assert!(!committed.contains("rescued-ignored"), "{committed}");
    let holding = git(repo, &["log", "--all", "--oneline", "-S", "TOKEN=abc123"]);
    assert!(holding.status.success());
    assert_eq!(String::from_utf8_lossy(&holding.stdout), "");
    let status = git(repo, &["status", "--porcelain", "--untracked-files=all"]);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(!status.contains("rescued-ignored"), "{status}");
}

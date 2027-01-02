// SPDX-License-Identifier: AGPL-3.0-only

//! What `cs done` leaves in the records it closes.
//!
//! Closing a molecule takes time: an archive entry is written, git removes a
//! worktree. Another command may change the same record meanwhile, and that
//! change must survive the closure. The worker records `cs done` clears must
//! stay cleared, those of another molecule must stay, and those of a worker
//! that could not be stopped must stay until it is gone (ADR-188 §4).
//!
//! Every test drives the real `cs` on a real repository with a throwaway home
//! directory. The worker records are written by hand, in the shape `cs tackle`
//! gives them. `tmux` is a decoy that logs its arguments and answers 0, so
//! every session reads as alive and no real server is reached.

#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use cosmon_core::id::MoleculeId;
use cosmon_core::worker_exit::{
    LaunchRequest, LaunchToken, WorkerExitObservation, WorkerExitReceipt, WorkerExitStore as _,
};
use cosmon_state::worker_exit::FileWorkerExitStore;
use serde_json::{json, Value};

/// How long a test waits for something that is certain to happen. It only
/// bounds a failure; no result depends on it.
const PATIENCE: Duration = Duration::from_secs(60);

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A child of the test, killed and reaped when the test ends, also on failure.
struct Running(Child);

impl Running {
    fn is_alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    /// Wait for the child to end by itself; whether it succeeded.
    fn succeeds(&mut self) -> bool {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.success();
            }
            assert!(Instant::now() < deadline, "the child never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Galaxy {
    _tmp: tempfile::TempDir,
    /// Under `/tmp`: the stop channel's socket path starts with the home
    /// directory, and macOS limits it to 104 bytes.
    home: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
}

impl Galaxy {
    fn new(archive: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("galaxy");
        fs::create_dir_all(repo.join(".cosmon/state")).unwrap();
        fs::create_dir_all(repo.join(".cosmon/formulas")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        let galaxy = Self {
            _tmp: tmp,
            home: tempfile::tempdir_in("/tmp").unwrap(),
            root,
            repo,
        };
        let log = galaxy.tmux_log();
        write_script(
            &galaxy.root.join("bin/tmux"),
            &format!("echo \"$*\" >> '{}'\nexit 0\n", log.display()),
        );
        galaxy.git(&["init", "-q", "-b", "main"]);
        galaxy.git(&["config", "user.email", "test@example.com"]);
        galaxy.git(&["config", "user.name", "Test"]);
        galaxy.git(&["config", "commit.gpgsign", "false"]);
        fs::write(
            galaxy.repo.join(".cosmon/config.toml"),
            format!(
                "[project]\nproject_id = \"record-integrity\"\n\n[archive]\nenabled = {archive}\n"
            ),
        )
        .unwrap();
        fs::write(
            galaxy.fleet_path(),
            json!({"repos": {}, "workers": {}}).to_string(),
        )
        .unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.cosmon/formulas/task-work.formula.toml"),
            galaxy.repo.join(".cosmon/formulas/task-work.formula.toml"),
        )
        .unwrap();
        fs::write(galaxy.repo.join(".gitignore"), ".cosmon/\n.worktrees/\n").unwrap();
        galaxy.git(&["add", ".gitignore"]);
        galaxy.git(&["commit", "-qm", "base"]);
        galaxy
    }

    fn tmux_log(&self) -> PathBuf {
        self.root.join("tmux.log")
    }

    fn fleet_path(&self) -> PathBuf {
        self.repo.join(".cosmon/state/fleet.json")
    }

    fn archive_root(&self) -> PathBuf {
        self.repo.join(".cosmon/state/archive")
    }

    fn cs(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
        cmd.env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env_remove("COSMON_CONFIG_HOME")
            .env("HOME", self.home.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("COSMON_STATE_DIR", self.repo.join(".cosmon/state"))
            .env("COSMON_CONFIG", self.repo.join(".cosmon/config.toml"))
            .env("COSMON_TRUST_DIR", self.home.path().join("trust"))
            .env("COSMON_ASSUME_TRUSTED", "1")
            .env("GIT_PAGER", "cat")
            .current_dir(&self.repo);
        cmd
    }

    /// Run `cs`, which must succeed, and return all it printed.
    fn cs_ok(&self, args: &[&str]) -> String {
        let out = self.cs().args(args).output().expect("spawn cs");
        let text = combined(&out);
        assert!(out.status.success(), "cs {args:?}: {text}");
        text
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new("git")
            .env("HOME", self.home.path())
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git")
    }

    fn git(&self, args: &[&str]) {
        let out = self.git_in(&self.repo, args);
        assert!(out.status.success(), "git {args:?}: {}", combined(&out));
    }

    /// A completed molecule whose worktree holds one commit of its worker.
    fn mission(&self) -> Mission<'_> {
        let out = self
            .cs()
            .args(["--json", "nucleate", "task-work", "--var", "topic=records"])
            .output()
            .expect("spawn cs");
        assert!(out.status.success(), "nucleate: {}", combined(&out));
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        let id = said["id"].as_str().expect("nucleate id").to_owned();
        self.cs_ok(&["complete", &id, "--reason", "fixture", "--ignore-mindguard"]);
        let mission = Mission {
            worktree: self.repo.join(".worktrees").join(&id),
            dir: self
                .repo
                .join(".cosmon/state/fleets/default/molecules")
                .join(&id),
            branch: format!("feat/{id}"),
            galaxy: self,
            id,
        };
        self.git(&[
            "worktree",
            "add",
            "-qb",
            &mission.branch,
            mission.worktree.to_str().unwrap(),
        ]);
        // Its own content: a second mission starts from a base that holds the first.
        fs::write(mission.worktree.join("worker.txt"), &mission.id).unwrap();
        for args in [&["add", "worker.txt"][..], &["commit", "-qm", "worker"]] {
            let out = self.git_in(&mission.worktree, args);
            assert!(out.status.success(), "git {args:?}: {}", combined(&out));
        }
        mission
    }

    /// The molecule `worker` is registered for in the fleet, if it is there.
    fn fleet_owner(&self, worker: &str) -> Option<String> {
        read_json(&self.fleet_path())["workers"]
            .get(worker)
            .map(|entry| entry["current_molecule"].as_str().unwrap().to_owned())
    }

    /// Put a FIFO in place of this month's archive journal: a command that
    /// writes an archive entry stops there until somebody opens the other end.
    fn block_archive_journal(&self) -> PathBuf {
        let fifo = self.archive_root().join("events").join(format!(
            "events-{}.jsonl",
            chrono::Utc::now().format("%Y-%m")
        ));
        fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success(), "mkfifo");
        fifo
    }

    /// Replace `git` by a shim that runs `script` before a worktree removal.
    fn before_worktree_removal(&self, script: &str) {
        let real = Command::new("which").arg("git").output().unwrap();
        let real = String::from_utf8(real.stdout).unwrap();
        write_script(
            &self.root.join("bin/git"),
            &format!(
                "case \"$*\" in *'worktree remove'*) {script} ;; esac\nexec '{}' \"$@\"\n",
                real.trim()
            ),
        );
    }
}

struct Mission<'a> {
    galaxy: &'a Galaxy,
    id: String,
    branch: String,
    worktree: PathBuf,
    dir: PathBuf,
}

impl Mission<'_> {
    fn state(&self) -> Value {
        read_json(&self.dir.join("state.json"))
    }

    fn edit_state(&self, edit: impl FnOnce(&mut Value)) {
        let mut state = self.state();
        edit(&mut state);
        fs::write(self.dir.join("state.json"), state.to_string()).unwrap();
    }

    fn done(&self, flag: &str) -> String {
        self.galaxy.cs_ok(&["done", &self.id, flag])
    }

    /// Land the branch and stamp the molecule, as a `cs done` that stopped
    /// before its teardown leaves it: merged, not archived.
    fn landed_without_teardown(&self) {
        self.galaxy
            .git(&["merge", "-q", "--no-ff", "--no-edit", &self.branch]);
        self.edit_state(|state| state["merged_at"] = json!("2026-12-01T00:00:00Z"));
        assert_ne!(self.state()["archived"], json!(true), "premise");
    }

    /// Write what `cs tackle` records when it binds `worker`.
    fn bind(&self, worker: &str) {
        self.edit_state(|state| {
            state["session_name"] = json!(worker);
            state["assigned_worker"] = json!(worker);
            state["process"] = json!({
                "worker_id": worker,
                "tmux_session": worker,
                "started_at": "2026-12-01T00:00:00Z",
                "status": "active",
            });
        });
        let mut fleet = read_json(&self.galaxy.fleet_path());
        fleet["workers"][worker] = json!({
            "agent_id": "tackle",
            "clearance": "write",
            "current_molecule": self.id.as_str(),
            "desired": "running",
            "id": worker,
            "role": "implementation",
            "status": "active",
            "updated_at": "2026-12-01T00:00:00Z",
            "worker_role": "cognition",
        });
        fs::write(self.galaxy.fleet_path(), fleet.to_string()).unwrap();
    }

    /// Bind `worker` as a supervised launch, with the evidence directory the
    /// launch prepares. No supervisor answers for it.
    fn bind_supervised(&self, worker: &str) -> FileWorkerExitStore {
        self.bind(worker);
        let request = LaunchRequest::bind(
            MoleculeId::new(&self.id).unwrap(),
            LaunchToken::from_bytes([1; 16]),
            LaunchToken::from_bytes([2; 16]),
            "worker",
            &[],
            Path::new("/work"),
            &[],
        )
        .unwrap();
        let identity = serde_json::to_value(&request.identity).unwrap();
        self.edit_state(|state| state["process"]["worker_launch"] = identity);
        FileWorkerExitStore::prepare(&self.dir, request).unwrap()
    }

    /// A process that stands for the worker, running in the worktree.
    fn stand_in_worker(&self) -> Running {
        Running(
            Command::new("sleep")
                .arg("300")
                .current_dir(&self.worktree)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn tags(&self) -> String {
        self.state()["tags"].to_string()
    }

    fn branch_exists(&self) -> bool {
        self.galaxy
            .git_in(
                &self.galaxy.repo,
                &["rev-parse", "-q", "--verify", &self.branch],
            )
            .status
            .success()
    }

    /// Nothing of an unresolved launch is gone: its identity, its fleet entry,
    /// and the worktree and branch its worker may still write to.
    fn assert_kept(&self, worker: &str, text: &str) {
        let state = self.state();
        assert!(
            state["process"]["worker_launch"].is_object(),
            "the next `cs done` needs the launch identity:\n{text}"
        );
        assert_eq!(
            self.galaxy.fleet_owner(worker).as_deref(),
            Some(self.id.as_str()),
            "the fleet entry of a worker that may still run:\n{text}"
        );
        assert!(
            self.worktree.join("worker.txt").exists(),
            "the worktree of a worker that may still write:\n{text}"
        );
        assert!(self.branch_exists(), "its branch:\n{text}");
        assert!(
            !text.contains("branch delete failed"),
            "git refused a deletion that must not be tried:\n{text}"
        );
        for named in [
            self.worktree.to_str().unwrap(),
            &self.branch,
            &format!("cs done {}`", self.id),
            &format!("cs done {} --no-kill`", self.id),
        ] {
            assert!(text.contains(named), "`{named}` is not in:\n{text}");
        }
    }

    /// The closure is finished: nothing of the worker is left.
    fn assert_torn_down(&self, worker: &str, text: &str) {
        let state = self.state();
        assert!(state["process"].is_null(), "process record:\n{text}");
        assert_eq!(self.galaxy.fleet_owner(worker), None, "{text}");
        assert!(!self.worktree.exists(), "worktree:\n{text}");
        assert!(!self.branch_exists(), "branch:\n{text}");
        assert_eq!(state["archived"], json!(true), "{text}");
    }
}

/// Write the receipt a supervisor leaves when its worker has exited.
fn publish_exit(launch: &FileWorkerExitStore) {
    launch.claim(4001).unwrap();
    launch.record_birth(4001, 4002).unwrap();
    launch
        .publish(&WorkerExitReceipt {
            identity: launch.request().identity.clone(),
            supervisor_pid: 4001,
            child_pid: Some(4002),
            observation: WorkerExitObservation::Exited { code: 0 },
        })
        .unwrap();
}

// ---------------------------------------------------------------------------
// A change made while the molecule is being closed
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagAt {
    Before,
    During,
}

fn archive_entry_written(root: &Path, id: &str) -> bool {
    let now = chrono::Utc::now();
    root.join(now.format("%Y").to_string())
        .join(now.format("%m").to_string())
        .join(id)
        .join("molecule.json")
        .exists()
}

/// Close `mission` with `flag` while `cs tag` runs before the closure, or
/// between the load and the save of its archive step.
///
/// The order is forced. The archive entry on disk shows that the molecule has
/// been loaded; the journal is a FIFO nobody reads yet, so it has not been
/// saved. Opening the FIFO lets `cs done` go on.
fn close_with_a_tag(mission: &Mission<'_>, flag: &str, tag: TagAt) -> String {
    let galaxy = mission.galaxy;
    let fifo = galaxy.block_archive_journal();
    if tag == TagAt::Before {
        galaxy.cs_ok(&["tag", &mission.id, "--add", "urgent"]);
    }
    let log = galaxy.root.join("done.log");
    let out = File::create(&log).unwrap();
    let mut done = Running(
        galaxy
            .cs()
            .args(["done", &mission.id, flag])
            .stdin(Stdio::null())
            .stderr(out.try_clone().unwrap())
            .stdout(out)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + PATIENCE;
    while !archive_entry_written(&galaxy.archive_root(), &mission.id) {
        assert!(
            done.is_alive() && Instant::now() < deadline,
            "no archive entry: {}",
            fs::read_to_string(&log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    if tag == TagAt::During {
        galaxy.cs_ok(&["tag", &mission.id, "--add", "urgent"]);
        assert!(mission.tags().contains("urgent"), "premise");
        assert!(done.is_alive(), "premise: cs done waits at the journal");
    }
    // Kept open until `cs done` has ended, so that its write has a reader.
    let _reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    let succeeded = done.succeeds();
    let text = fs::read_to_string(&log).unwrap();
    assert!(succeeded, "{text}");
    text
}

fn assert_tagged_and_archived(mission: &Mission<'_>, text: &str) {
    assert!(
        mission.tags().contains("urgent"),
        "`cs tag` succeeded and its tag is lost: {}\n{text}",
        mission.tags()
    );
    assert_eq!(mission.state()["archived"], json!(true), "{text}");
}

#[test]
fn a_tag_added_while_the_archive_is_written_survives() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    let text = close_with_a_tag(&mission, "--no-auto-propel", TagAt::During);
    assert_tagged_and_archived(&mission, &text);
    assert!(!mission.state()["merged_at"].is_null(), "{text}");
}

/// Control: same FIFO, no overlap.
#[test]
fn a_tag_added_before_the_archive_is_written_survives() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    let text = close_with_a_tag(&mission, "--no-auto-propel", TagAt::Before);
    assert_tagged_and_archived(&mission, &text);
}

#[test]
fn a_tag_added_while_if_completed_writes_the_archive_survives() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.landed_without_teardown();
    let text = close_with_a_tag(&mission, "--if-completed", TagAt::During);
    assert_tagged_and_archived(&mission, &text);
}

/// `--if-completed` removes the worktree between its first look at the
/// molecule and its archive step, and that can take seconds.
#[test]
fn a_tag_added_while_if_completed_removes_the_worktree_survives() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.landed_without_teardown();
    let said = galaxy.root.join("tag.log");
    galaxy.before_worktree_removal(&format!(
        "'{}' tag {} --add urgent > '{}' 2>&1 && echo tagged >> '{2}'",
        env!("CARGO_BIN_EXE_cs"),
        mission.id,
        said.display()
    ));
    let text = mission.done("--if-completed");
    let said = fs::read_to_string(said).unwrap();
    assert!(said.contains("tagged"), "premise: cs tag succeeded: {said}");
    assert!(!mission.worktree.exists(), "{text}");
    assert_tagged_and_archived(&mission, &text);
}

/// Control: same route, `cs tag` before it.
#[test]
fn a_tag_added_before_if_completed_survives() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.landed_without_teardown();
    galaxy.cs_ok(&["tag", &mission.id, "--add", "urgent"]);
    let text = mission.done("--if-completed");
    assert_tagged_and_archived(&mission, &text);
}

// ---------------------------------------------------------------------------
// The worker records of `--if-completed`
// ---------------------------------------------------------------------------

#[test]
fn if_completed_does_not_restore_the_process_record_it_cleared() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.landed_without_teardown();
    mission.bind("worker-a");
    let text = mission.done("--if-completed");
    mission.assert_torn_down("worker-a", &text);
    assert!(mission.state()["session_name"].is_null(), "{text}");
}

/// Control: with the archive off there is no second write.
#[test]
fn if_completed_clears_the_process_record_without_an_archive() {
    let galaxy = Galaxy::new(false);
    let mission = galaxy.mission();
    mission.landed_without_teardown();
    mission.bind("worker-a");
    let text = mission.done("--if-completed");
    assert!(mission.state()["process"].is_null(), "{text}");
    assert_eq!(galaxy.fleet_owner("worker-a"), None, "{text}");
}

/// Close A, which ran as `worker-a`; run B as `name`; call `cs done A` again
/// with `flag`. B must keep its fleet entry.
fn assert_b_keeps_its_entry(name: &str, flag: &str) {
    let galaxy = Galaxy::new(true);
    let a = galaxy.mission();
    a.bind("worker-a");
    let text = a.done("--no-auto-propel");
    a.assert_torn_down("worker-a", &text);
    assert_eq!(a.state()["assigned_worker"], json!("worker-a"), "premise");

    let b = galaxy.mission();
    b.bind(name);
    let text = a.done(flag);
    assert_eq!(
        galaxy.fleet_owner(name).as_deref(),
        Some(b.id.as_str()),
        "the fleet entry belongs to the other molecule:\n{text}"
    );
    assert!(b.state()["process"].is_object(), "{text}");
}

#[test]
fn if_completed_keeps_the_fleet_entry_of_another_molecule() {
    assert_b_keeps_its_entry("worker-a", "--if-completed");
}

/// Control: the worker name was not reused.
#[test]
fn if_completed_keeps_a_worker_with_another_name() {
    assert_b_keeps_its_entry("worker-b", "--if-completed");
}

/// Control: plain `cs done` checks the owner.
#[test]
fn done_keeps_the_fleet_entry_of_another_molecule() {
    assert_b_keeps_its_entry("worker-a", "--no-auto-propel");
}

// ---------------------------------------------------------------------------
// A supervised worker that could not be stopped
// ---------------------------------------------------------------------------

#[test]
fn a_refused_stop_keeps_the_launch_until_the_worker_is_gone() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    let launch = mission.bind_supervised("worker-a");
    let mut worker = mission.stand_in_worker();

    let text = mission.done("--no-auto-propel");
    mission.assert_kept("worker-a", &text);
    assert!(!mission.state()["merged_at"].is_null(), "{text}");
    assert!(worker.is_alive(), "{text}");
    let asked = fs::read_to_string(galaxy.tmux_log()).unwrap_or_default();
    assert!(!asked.contains("kill-session"), "{asked}");

    // Nothing changed: the same answer, and still nothing lost.
    let text = mission.done("--no-auto-propel");
    mission.assert_kept("worker-a", &text);

    worker.stop();
    publish_exit(&launch);
    let text = mission.done("--no-auto-propel");
    mission.assert_torn_down("worker-a", &text);
}

/// The resident sweep and the `pane-died` hook come through here.
#[test]
fn if_completed_keeps_an_unresolved_launch_until_the_worker_is_gone() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.landed_without_teardown();
    let launch = mission.bind_supervised("worker-a");
    let mut worker = mission.stand_in_worker();

    let text = mission.done("--if-completed");
    mission.assert_kept("worker-a", &text);
    assert!(worker.is_alive(), "{text}");

    worker.stop();
    publish_exit(&launch);
    let text = mission.done("--if-completed");
    mission.assert_torn_down("worker-a", &text);
}

/// A supervisor that was killed leaves no receipt, ever. The output names
/// `--no-kill` for that case, and it must finish the closure.
#[test]
fn no_kill_finishes_a_closure_whose_receipt_cannot_come() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.bind_supervised("worker-a");
    let text = mission.done("--no-auto-propel");
    mission.assert_kept("worker-a", &text);

    let text = mission.done("--no-kill");
    mission.assert_torn_down("worker-a", &text);
}

/// Control: a worker that has its receipt is torn down at once.
#[test]
fn a_supervised_worker_with_a_receipt_is_torn_down() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    publish_exit(&mission.bind_supervised("worker-a"));
    let text = mission.done("--no-auto-propel");
    assert!(text.contains("stopped_supervised_worker"), "{text}");
    mission.assert_torn_down("worker-a", &text);
}

/// Control: an ordinary launch is killed by session name and torn down.
#[test]
fn an_ordinary_worker_is_killed_and_torn_down() {
    let galaxy = Galaxy::new(true);
    let mission = galaxy.mission();
    mission.bind("worker-a");
    let text = mission.done("--no-auto-propel");
    mission.assert_torn_down("worker-a", &text);
    let asked = fs::read_to_string(galaxy.tmux_log()).unwrap();
    assert!(asked.contains("kill-session -t =worker-a"), "{asked}");
}

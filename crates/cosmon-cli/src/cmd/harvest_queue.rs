// SPDX-License-Identifier: AGPL-3.0-only

//! Which `Completed` molecules still owe a harvest (issue #174).
//!
//! `archived` is written by `cs done` only, so a branch merged by hand, or by
//! a `cs done` that predates the field, leaves a `Completed` molecule looking
//! un-harvested after its work is on the trunk. Dropping it from the queue is
//! only right when nothing is left to tear down: a worktree, a live tmux
//! session or a worker roster entry would be hidden along with it. A molecule
//! therefore *settles* — leaves the queue — only when its work has landed
//! **and** it holds no residue.
//!
//! `cs status` and `cs peek --phase harvestable` both read [`assess`] and
//! [`effectively_archived`], so the two surfaces answer alike. The git and tmux
//! calls are made once per invocation, and any failure keeps the molecule
//! listed, the safe direction for a queue whose job is to be noisy.
//!
//! A molecule can also be *reopened* (issue #266): a whisper sends its worker
//! back to work while the status stays `Completed` (ADR-038). Such a molecule
//! leaves the queue while its pane is working or while its branch sits past
//! the head recorded at completion ([`record_completion_head`]), and both
//! surfaces name it with the reason
//! ([`cosmon_core::harvest_hold::reopened`]). A second `cs complete`
//! re-records the head and re-admits it. Here an unreadable pane counts as
//! idle, as in `cs wait`: holding every molecule whose pane cannot be
//! classified would empty the queue.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use cosmon_core::harvest_hold::Reopened;
use cosmon_core::id::{MoleculeId, WorkerId};
use cosmon_core::molecule::MoleculeStatus;
use cosmon_core::transport::TransportBackend;
use cosmon_filestore::FileStore;
use cosmon_state::work_location::molecule_branch;
use cosmon_state::{Fleet, MoleculeData, StateStore};

use super::work_location::WorkLocation;

/// What [`assess`] found about the `Completed`, un-archived molecules.
#[derive(Debug, Default)]
pub(crate) struct HarvestAssessment {
    /// Molecules whose work is on the trunk, settled or not.
    landed: HashSet<String>,
    /// Landed molecules with nothing left to tear down: not in the queue.
    settled: HashSet<String>,
    /// Unsettled molecules reopened since their completion: not in the queue
    /// until the correction is finished, listed with the reason instead.
    reopened: HashMap<String, Reopened>,
}

impl HarvestAssessment {
    /// This molecule has nothing left to harvest.
    #[must_use]
    pub(crate) fn is_settled(&self, id: &str) -> bool {
        self.settled.contains(id)
    }

    /// This molecule's work is already on the trunk.
    #[must_use]
    pub(crate) fn is_landed(&self, id: &str) -> bool {
        self.landed.contains(id)
    }

    /// Why this molecule is out of the queue although `Completed` and
    /// unsettled, if it was reopened since its completion.
    #[must_use]
    pub(crate) fn reopened(&self, id: &str) -> Option<&Reopened> {
        self.reopened.get(id)
    }

    /// Is this molecule in the harvest queue? The predicate `cs status` and
    /// `cs peek --phase harvestable` share: `Completed`, neither archived nor
    /// settled, and not reopened.
    #[must_use]
    pub(crate) fn is_harvestable(
        &self,
        molecule_id: &str,
        status: MoleculeStatus,
        archived: bool,
    ) -> bool {
        super::peek::PhaseFilter::is_harvestable(
            status,
            effectively_archived(archived, self.is_settled(molecule_id)),
        ) && self.reopened(molecule_id).is_none()
    }

    /// Where a queued molecule's work sits and the gesture that finishes it:
    /// plain `cs done <id>`, which merges it or, once it has landed, only closes it.
    #[must_use]
    pub(crate) fn location(
        &self,
        molecule: &MoleculeData,
        fleet: &Fleet,
        repo_root: &Path,
    ) -> WorkLocation {
        let location = WorkLocation::from_state(molecule, fleet, repo_root);
        if self.is_landed(molecule.id.as_str()) {
            location.already_merged()
        } else {
            location
        }
    }
}

/// The archive flag as the harvest queue reads it: a settled molecule counts
/// as finalized. Feed the result to `PhaseFilter::is_harvestable` or
/// `PhaseFilter::matches_molecule` in place of `MoleculeData::archived`.
#[must_use]
pub(crate) fn effectively_archived(archived: bool, settled: bool) -> bool {
    archived || settled
}

/// Classify every `Completed`, un-archived molecule. Calls git and tmux only
/// when there is at least one such molecule.
#[must_use]
pub(crate) fn assess(
    molecules: &[MoleculeData],
    fleet: &Fleet,
    repo_root: &Path,
    state_dir: &Path,
    tmux_socket: &str,
) -> HarvestAssessment {
    let candidates: Vec<&MoleculeData> = molecules
        .iter()
        .filter(|m| m.status == MoleculeStatus::Completed && !m.archived)
        .collect();
    if candidates.is_empty() {
        return HarvestAssessment::default();
    }
    let merged_and_gone = merged_and_deleted_molecules(repo_root);
    let live = LiveSessions::discover(state_dir, tmux_socket);
    let heads = branch_heads(repo_root);
    let store = FileStore::new(state_dir);
    let mut out = HarvestAssessment::default();
    for m in candidates {
        let id = m.id.as_str();
        let landed = m.merged_at.is_some() || merged_and_gone.contains(id);
        if landed {
            out.landed.insert(id.to_owned());
            if !holds_residue(m, fleet, repo_root, live.as_ref()) {
                out.settled.insert(id.to_owned());
                continue;
            }
        }
        let recorded = read_completion_head(&store.molecule_dir(&m.id));
        let current = heads.get(&molecule_branch(m)).map(String::as_str);
        let working = live.as_ref().is_some_and(|l| l.worker_working(m));
        if let Some(reason) =
            cosmon_core::harvest_hold::reopened(recorded.as_deref(), current, working)
        {
            out.reopened.insert(id.to_owned(), reason);
        }
    }
    out
}

/// One line naming why a reopened molecule is out of the harvest queue and
/// the gesture that brings it back, for `cs status` and `cs peek`.
#[must_use]
pub(crate) fn reopened_reason(id: &str, reason: &Reopened) -> String {
    match reason {
        Reopened::WorkerWorking => format!(
            "reopened: the worker pane is working; it returns once the worker is idle \
             and its branch is at the head `cs complete {id}` recorded"
        ),
        Reopened::BranchMoved { recorded, current } => format!(
            "reopened: branch moved since completion ({} -> {}); run `cs complete {id}` \
             once the correction is finished to harvest the new head",
            short_sha(recorded),
            short_sha(current),
        ),
    }
}

/// The first 12 characters of a commit id, for a readable reason line.
fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Something is left to tear down: the worktree is on disk, the tmux session
/// is alive, or the worker is still on the roster. Unknown session state
/// (`live == None`) counts as residue.
fn holds_residue(
    molecule: &MoleculeData,
    fleet: &Fleet,
    repo_root: &Path,
    live: Option<&LiveSessions>,
) -> bool {
    let worktree = WorkLocation::from_state(molecule, fleet, repo_root).worktree;
    Path::new(&worktree).exists()
        || live.is_none_or(|sessions| sessions.contains(&molecule.teardown_session()))
        || molecule
            .worker()
            .is_some_and(|w| fleet.workers.contains_key(w))
}

/// The live tmux sessions on every fleet socket, with the backend that owns
/// each, so a molecule's pane can be classified on the right socket.
struct LiveSessions {
    backends: Vec<cosmon_transport::TmuxBackend>,
    /// Session (and worker) name to its index in `backends`.
    owner: HashMap<String, usize>,
}

impl LiveSessions {
    /// List every fleet socket, or `None` when any socket could not be listed.
    fn discover(state_dir: &Path, tmux_socket: &str) -> Option<Self> {
        let backends = crate::energy_probe::discover_fleet_backends(state_dir, tmux_socket);
        let mut owner = HashMap::new();
        for (index, backend) in backends.iter().enumerate() {
            for info in backend.list_sessions().ok()? {
                owner.insert(info.worker_id.as_str().to_owned(), index);
                owner.insert(info.session_name, index);
            }
        }
        Some(Self { backends, owner })
    }

    fn contains(&self, session: &str) -> bool {
        self.owner.contains_key(session)
    }

    /// The molecule's pane reads as working (mid-turn, or loading), by the
    /// classifier `cs wait` uses for the same question. No live session, or
    /// a pane that cannot be read, is not working.
    fn worker_working(&self, molecule: &MoleculeData) -> bool {
        let session = molecule.teardown_session();
        let Some(&index) = self.owner.get(&session) else {
            return false;
        };
        let Ok(worker) = WorkerId::new(&session) else {
            return false;
        };
        cosmon_transport::readiness::detect_status(&self.backends[index], &worker)
            .is_ok_and(|status| super::wait::pane_is_working(&status))
    }
}

/// Name of the file, in the molecule directory, that holds the branch head
/// recorded at completion. A sidecar like `whispers.jsonl` rather than a
/// `state.json` field: it is an observation the harvest queue compares
/// against, read by nothing else, and its absence (molecules completed before
/// it existed) simply skips the comparison.
pub(crate) const COMPLETION_HEAD_FILE: &str = "completion-head";

/// Record the molecule's branch head as the head its completion vouches for.
///
/// Called by every CLI path that sets `Completed` (`cs complete`, including a
/// repeat on an already-completed molecule, and the formula tails of
/// `cs evolve` and `cs tackle`), before the status is visible where possible.
/// A branch that does not exist removes any earlier record, so a stale head
/// never outlives its branch. Best-effort: a git or filesystem failure leaves
/// the molecule judged on its pane alone, never blocks the completion.
pub(crate) fn record_completion_head(state_dir: &Path, mol_id: &MoleculeId) {
    let store = FileStore::new(state_dir);
    let Ok(molecule) = store.load_molecule(mol_id) else {
        return;
    };
    let config = cosmon_filestore::resolve_config_path_for_state_dir(state_dir);
    let Ok(repo) = cosmon_cli::target_repo::resolve_from_config(&config) else {
        return;
    };
    let path = store.molecule_dir(mol_id).join(COMPLETION_HEAD_FILE);
    match branch_head(&repo.root, &molecule_branch(&molecule)) {
        Some(head) => {
            let _ = std::fs::write(&path, format!("{head}\n"));
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The head recorded by the last completion, if any.
fn read_completion_head(mol_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(mol_dir.join(COMPLETION_HEAD_FILE)).ok()?;
    let head = text.trim();
    (!head.is_empty()).then(|| head.to_owned())
}

/// Commit id of `refs/heads/<branch>` in `repo`, if the branch exists.
fn branch_head(repo: &Path, branch: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}^{{commit}}"))
        .output()
        .ok()?;
    let head = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !head.is_empty()).then_some(head)
}

/// Every local branch and its head, from one `git for-each-ref`. Any git
/// failure yields an empty map: no head comparison, the molecule judged on
/// its pane alone.
fn branch_heads(repo_root: &Path) -> HashMap<String, String> {
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "for-each-ref",
            "--format=%(refname:short) %(objectname)",
            "refs/heads/",
        ])
        .output()
    else {
        return HashMap::new();
    };
    if !out.status.success() {
        return HashMap::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (branch, head) = line.rsplit_once(' ')?;
            Some((branch.to_owned(), head.to_owned()))
        })
        .collect()
}

/// Molecule ids whose `feat/<id>` branch was merged into `main` and no
/// longer exists.
///
/// A missing branch alone proves nothing (it may never have been created, or
/// been dropped unmerged), so the merge commit on `main` is required too. The
/// two git calls are made once per invocation, not once per molecule. Any git
/// failure yields an empty set: the molecule then stays listed, which is the
/// safe direction for a harvest queue.
fn merged_and_deleted_molecules(repo_root: &Path) -> HashSet<String> {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // First-parent only: a merge made on `main` itself. Merges reached through
    // another branch's history (a `Merge branch 'train' into feat/X` inside a
    // merged branch) were never this molecule landing on the trunk.
    let Some(subjects) = git(&["log", "main", "--first-parent", "--merges", "--format=%s"]) else {
        return HashSet::new();
    };
    let live =
        git(&["branch", "--list", "feat/*", "--format=%(refname:short)"]).unwrap_or_default();
    let live: HashSet<&str> = live.lines().map(str::trim).collect();
    merged_molecule_ids(&subjects)
        .into_iter()
        .filter(|id| !live.contains(format!("feat/{id}").as_str()))
        .collect()
}

/// Molecule ids named as `feat/<id>` in the merged-branch position of
/// merge-commit subjects, one subject per line (`Merge branch 'feat/<id>'`,
/// `Merge pull request … from …/feat/<id>`). Whatever follows ` into ` is the
/// branch merged *onto*, not the work merged, and is not read: a subject
/// `Merge branch 'train' into feat/<id>` says nothing about `<id>` landing.
fn merged_molecule_ids(subjects: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for subject in subjects.lines() {
        let subject = subject
            .rsplit_once(" into ")
            .map_or(subject, |(merged, _)| merged);
        for (at, _) in subject.match_indices("feat/") {
            let rest = &subject[at + "feat/".len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .unwrap_or(rest.len());
            if MoleculeId::new(&rest[..end]).is_ok() {
                ids.insert(rest[..end].to_owned());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `git` in `repo` with a throwaway identity, asserting success.
    fn run_git(repo: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Issue #174: merge subjects name the molecule branch in several shapes;
    /// non-molecule refs and unrelated text yield nothing.
    #[test]
    fn merged_molecule_ids_reads_every_merge_subject_shape() {
        let subjects = "Merge branch 'feat/task-20260101-aaaa'\n\
                        Merge pull request #9 from org/feat/task-20260101-bbbb\n\
                        Merge branch 'feat/issue-171' into main\n\
                        Merge branch 'backup/task-20260101-cccc'\n";
        let ids = merged_molecule_ids(subjects);
        assert!(ids.contains("task-20260101-aaaa"));
        assert!(ids.contains("task-20260101-bbbb"));
        assert!(!ids.contains("task-20260101-cccc"));
    }

    /// Issue #213: the branch a merge lands *onto* is not work that landed.
    #[test]
    fn merged_molecule_ids_ignores_the_branch_merged_onto() {
        let ids = merged_molecule_ids(
            "Merge branch 'train' into feat/task-20260101-dddd\n\
             Merge branch 'feat/task-20260101-eeee' into main\n",
        );
        assert!(!ids.contains("task-20260101-dddd"));
        assert!(ids.contains("task-20260101-eeee"));
    }

    /// Issue #213: a subject reaching `main` only through a merged branch's
    /// own history is not evidence; a first-parent merge of the branch is.
    #[test]
    fn landed_scan_counts_first_parent_merges_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path();
        let git = |args: &[&str]| run_git(repo, args);
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        git(&["branch", "train"]);
        git(&["checkout", "-q", "-b", "feat/task-20260101-bbbb"]);
        git(&["commit", "-q", "--allow-empty", "-m", "work"]);
        git(&["checkout", "-q", "train"]);
        git(&["commit", "-q", "--allow-empty", "-m", "train work"]);
        git(&["checkout", "-q", "feat/task-20260101-bbbb"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge branch 'train' into feat/task-20260101-aaaa",
            "train",
        ]);
        git(&["checkout", "-q", "main"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge branch 'feat/task-20260101-bbbb'",
            "feat/task-20260101-bbbb",
        ]);
        git(&["branch", "-q", "-D", "feat/task-20260101-bbbb"]);

        let landed = merged_and_deleted_molecules(repo);
        assert!(landed.contains("task-20260101-bbbb"), "{landed:?}");
        assert!(
            !landed.contains("task-20260101-aaaa"),
            "a subject reached through another molecule's history is not a landing: {landed:?}"
        );
    }

    /// Issue #213: the scan runs `git log --first-parent`. A molecule's
    /// `Merge branch 'feat/<id>'` commit that is reachable from `main` only
    /// through the second parent of another merge was never a landing on the
    /// trunk, so it must not count. Removing `--first-parent` makes B appear.
    #[test]
    fn scan_ignores_a_merge_reachable_only_through_a_second_parent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path();
        let git = |args: &[&str]| run_git(repo, args);
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);

        // (1) A merges straight onto main, then its branch is deleted.
        git(&["checkout", "-q", "-b", "feat/task-20260101-aaaa"]);
        git(&["commit", "-q", "--allow-empty", "-m", "work a"]);
        git(&["checkout", "-q", "main"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge branch 'feat/task-20260101-aaaa'",
            "feat/task-20260101-aaaa",
        ]);
        git(&["branch", "-q", "-D", "feat/task-20260101-aaaa"]);

        // (2) B merges onto a side branch, which then merges onto main.
        git(&["checkout", "-q", "-b", "side"]);
        git(&["checkout", "-q", "-b", "feat/task-20260101-bbbb"]);
        git(&["commit", "-q", "--allow-empty", "-m", "work b"]);
        git(&["checkout", "-q", "side"]);
        git(&["commit", "-q", "--allow-empty", "-m", "side work"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge branch 'feat/task-20260101-bbbb'",
            "feat/task-20260101-bbbb",
        ]);
        git(&["branch", "-q", "-D", "feat/task-20260101-bbbb"]);
        git(&["checkout", "-q", "main"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge branch 'side'",
            "side",
        ]);

        let landed = merged_and_deleted_molecules(repo);
        assert!(landed.contains("task-20260101-aaaa"), "{landed:?}");
        assert!(
            !landed.contains("task-20260101-bbbb"),
            "a merge reachable only via a second parent is not a landing: {landed:?}"
        );
    }

    /// A settled molecule is read as finalized; an unsettled one keeps its own flag.
    #[test]
    fn settled_counts_as_archived_and_nothing_else_does() {
        assert!(effectively_archived(true, false));
        assert!(effectively_archived(false, true));
        assert!(!effectively_archived(false, false));
    }
}

// SPDX-License-Identifier: AGPL-3.0-only

//! What an earlier `cs done` left unfinished on the base.
//!
//! `cs done` merges first and runs its gate on the merged tree. A run that
//! dies during the gate, or whose refused merge could not be undone, leaves a
//! merge nobody verified. The next run finds the branch on the base, which is
//! also what a landing by somebody else looks like, and that one gets no gate
//! (ADR-190 §1.1). This module tells the two apart.
//!
//! Two records are read, because each can be missing:
//!
//! - **the base's reflog**. `cs done` names itself, the molecule and the
//!   previous base there ([`reflog_action`]). Git writes that entry together
//!   with the ref, so no death can separate them, and a landing by hand never
//!   carries it. It also says what an undo must restore.
//! - **the event journal**. A `merge_dispatched` without its
//!   `merge_completed`, or a completion saying that the merge stayed, means
//!   the gate is still owed. It covers a pruned reflog and merges made before
//!   the reflog entry existed, but cannot prove whose merge is on the base.
//!
//! When the two do not settle the question, the answer is that the gate is
//! owed: running it once too often costs time, skipping it costs the base.
//!
//! Only a passed gate settles a merge. One that was refused and undone is off
//! the base; if it is there again, somebody brought it back unverified. The
//! confidentiality scan is the last part of the gate: a merge it refuses stays
//! on the base and stays owed, so the next run scans the same files.

use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::Command;

use chrono::{DateTime, Utc};
use cosmon_core::event_v2::{Envelope, EventV2, MergeResult};
use cosmon_core::id::MoleculeId;

/// In a refusal: the gate refused and the merge is still on the base.
pub(crate) const ROLLBACK_FAILED: &str = "CRITICAL: rollback of the base failed";

/// In a refusal: the gate refused and the merge is off the base.
pub(crate) const BASE_RESTORED: &str =
    "restored the base and its checkout to the pre-merge revision";

/// In a refusal that undid its own merge: an older one is still there.
pub(crate) const EARLIER_MERGE_REMAINS: &str =
    "an earlier merge of this molecule is still on the base and its gate has not passed";

/// In a merge error: git stopped half-way and the merge could not be aborted,
/// so a `git commit` by hand would still complete it.
pub(crate) const MERGE_LEFT_HALF_DONE: &str = "the half-done merge could not be taken back";

/// In a merge error: git stopped half-way and the merge was aborted.
pub(crate) const MERGE_TAKEN_BACK: &str = "the merge was taken back";

/// In a refusal by the confidentiality scan: the merge of `cs done` stays on
/// the base, and a later run must take it up again.
pub(crate) const NOT_CLEARED: &str = "the merge stays on the base until the string is removed";

/// What git prints when it leaves `MERGE_HEAD` behind without a conflict. Runs
/// older than [`MERGE_LEFT_HALF_DONE`] recorded this and aborted nothing.
const GIT_LEFT_HALF_DONE: [&str; 2] = [
    "to complete the merge",
    "fatal: failed to write commit object",
];

/// A merge `cs done` made, as the base's reflog records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnMerge {
    /// The revision the base moved to.
    pub(crate) merge: String,
    /// The base immediately before, which an undo restores.
    pub(crate) onto: String,
}

/// What earlier runs left for one molecule.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Unfinished {
    /// Merges of this molecule on the base whose gate has not passed, oldest
    /// first. Each is proved to be cosmon's own.
    pub(crate) unverified: Vec<OwnMerge>,
    /// The journal shows a run that merged, or may have, without a verdict.
    pub(crate) journal_owes: bool,
    /// What the journal owed before the oldest of `unverified` was made, or
    /// owes at all when there is none: merges the reflog does not prove.
    pub(crate) unproved: Debt,
    /// A merge of this molecule on the base whose gate passed, in a run that
    /// stopped before its `post_merge` hook.
    pub(crate) passed: Option<String>,
}

/// Whether the journal owes a gate, and since when.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Debt {
    pub(crate) owes: bool,
    /// The dispatch of the oldest run without a verdict: no merge that is owed
    /// its gate is older. `None` when the journal does not say.
    pub(crate) since: Option<DateTime<Utc>>,
}

impl Debt {
    /// Owed, by a run the journal does not date.
    const UNDATED: Self = Self {
        owes: true,
        since: None,
    };

    /// Add a run to what is owed already: the older one dates the debt.
    fn or(self, newer: Self) -> Self {
        if self.owes {
            self
        } else {
            newer
        }
    }
}

/// What the journal says about one molecule, read in order.
#[derive(Debug, Default, PartialEq, Eq)]
struct Journal {
    debt: Debt,
    /// When the gate last passed, which settles every earlier merge.
    settled_at: Option<DateTime<Utc>>,
    /// The gate passed and no `post_merge` outcome follows.
    hook_due: bool,
    /// The second of each dispatch, and what was owed just before it.
    dispatches: Vec<(i64, Debt)>,
}

/// The `GIT_REFLOG_ACTION` of a merge `cs done` makes for `branch`.
///
/// `onto` is part of it because the merge commit's first parent is not the
/// previous base after a fast-forward.
pub(crate) fn reflog_action(branch: &str, onto: &str) -> String {
    let molecule = branch.strip_prefix("feat/").unwrap_or(branch);
    format!("cs done {molecule} onto {onto}")
}

/// Read what earlier runs of `cs done` left for `molecule` on `base`.
///
/// Call it before this run writes its own `merge_dispatched`, which would read
/// as an unfinished run.
pub(crate) fn unfinished(
    repo_root: &Path,
    base: &str,
    events_path: &Path,
    molecule: &MoleculeId,
) -> Unfinished {
    let journal = read_journal(events_path, molecule);
    let settled = journal.settled_at.map_or(i64::MIN, |at| at.timestamp());
    let mut unverified = Vec::new();
    let mut passed = None;
    let mut unproved = journal.debt;
    for (at, own) in own_merges_on_base(repo_root, base, molecule) {
        // The reflog counts in seconds, so a merge and its verdict often share
        // one. A newer merge in that same second still has its open
        // `merge_dispatched`, and the journal then owes the gate.
        if at > settled {
            if unverified.is_empty() {
                unproved = journal.owed_before(at);
            }
            unverified.push(own);
        } else if journal.hook_due {
            passed = Some(own.merge);
        }
    }
    Unfinished {
        unverified,
        journal_owes: journal.debt.owes,
        unproved,
        passed,
    }
}

/// The merges `cs done` made for `molecule` that `base` still contains, oldest
/// first, with the time git recorded.
fn own_merges_on_base(repo_root: &Path, base: &str, molecule: &MoleculeId) -> Vec<(i64, OwnMerge)> {
    let Ok(log) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "reflog",
            "show",
            "--no-show-signature",
            "--date=unix",
            "--format=%H%x09%gd%x09%gs",
        ])
        .arg(format!("refs/heads/{base}"))
        .output()
    else {
        return Vec::new();
    };
    let mut merges: Vec<_> = String::from_utf8_lossy(&log.stdout)
        .lines()
        .filter_map(|line| parse_reflog_line(line, molecule))
        .filter(|(_, own)| {
            Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args(["merge-base", "--is-ancestor", &own.merge, base])
                .status()
                .is_ok_and(|status| status.success())
        })
        .collect();
    merges.reverse();
    merges
}

/// `<oid> TAB <ref>@{<unix time>} TAB cs done <molecule> onto <oid>: <detail>`
fn parse_reflog_line(line: &str, molecule: &MoleculeId) -> Option<(i64, OwnMerge)> {
    let mut fields = line.splitn(3, '\t');
    let merge = fields.next()?;
    let (_, at) = fields.next()?.rsplit_once("@{")?;
    let at = at.strip_suffix('}')?.parse().ok()?;
    let (onto, _) = fields
        .next()?
        .strip_prefix("cs done ")?
        .strip_prefix(molecule.as_str())?
        .strip_prefix(" onto ")?
        .split_once(':')?;
    Some((
        at,
        OwnMerge {
            merge: merge.to_owned(),
            onto: onto.to_owned(),
        },
    ))
}

/// Fold the journal. One that exists and cannot be read owes the gate; one
/// that does not exist records no run.
fn read_journal(events_path: &Path, molecule: &MoleculeId) -> Journal {
    let unreadable = Journal {
        debt: Debt::UNDATED,
        ..Journal::default()
    };
    let file = match std::fs::File::open(events_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Journal::default(),
        Err(_) => return unreadable,
    };
    let mut journal = Journal::default();
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else {
            return unreadable;
        };
        let line = String::from_utf8_lossy(&line);
        if line.contains(molecule.as_str()) {
            journal.read_line(&line, molecule);
        }
    }
    journal
}

impl Journal {
    fn read_line(&mut self, line: &str, molecule: &MoleculeId) {
        let Ok(envelope) = serde_json::from_str::<Envelope>(line) else {
            if may_hide_a_merge_event(line) {
                self.debt = self.debt.or(Debt::UNDATED);
            }
            return;
        };
        match envelope.event {
            EventV2::MergeDispatched { molecule: id, .. } if id == *molecule => {
                self.dispatches
                    .push((envelope.timestamp.timestamp(), self.debt));
                self.debt = self.debt.or(Debt {
                    owes: true,
                    since: Some(envelope.timestamp),
                });
            }
            EventV2::MergeCompleted {
                molecule: id,
                result,
                ..
            } if id == *molecule => match Verdict::of(&result) {
                Verdict::Passed => {
                    self.debt = Debt::default();
                    self.settled_at = Some(envelope.timestamp);
                    self.hook_due = true;
                }
                Verdict::Undone => {
                    self.debt = Debt::default();
                    self.hook_due = false;
                }
                Verdict::Kept => self.debt = self.debt.or(Debt::UNDATED),
                Verdict::NothingMerged => {
                    self.debt = self
                        .dispatches
                        .last()
                        .map_or_else(Debt::default, |(_, before)| *before);
                }
            },
            EventV2::PostMergeHook { molecule: id, .. } if id == *molecule => {
                self.hook_due = false;
            }
            _ => {}
        }
    }

    /// What was owed when the run that merged at the second `at` started. Two
    /// runs in one second are not told apart: the later one counts, because it
    /// owes what the earlier one left.
    fn owed_before(&self, at: i64) -> Debt {
        self.dispatches
            .iter()
            .rfind(|(sent, _)| *sent <= at)
            .map_or(self.debt, |(_, before)| *before)
    }
}

/// A line that is not JSON may be a merge event torn by a crash. A line that
/// is JSON of an unknown shape counts only when it calls itself one.
fn may_hide_a_merge_event(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).map_or(true, |value| {
        value["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("merge_"))
    })
}

/// What a `merge_completed` says about the base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The gate passed, or there was nothing for it to check.
    Passed,
    /// The gate refused and the merge was undone.
    Undone,
    /// A merge stayed without a passing gate, or can still be completed.
    Kept,
    /// The attempt put nothing on the base.
    NothingMerged,
}

impl Verdict {
    fn of(result: &MergeResult) -> Self {
        let detail = match result {
            MergeResult::Ok => return Self::Passed,
            MergeResult::Conflict => return Self::NothingMerged,
            MergeResult::Other(wire) if wire.starts_with("ok") => return Self::Passed,
            MergeResult::Error(detail) | MergeResult::Other(detail) => detail,
        };
        let says = |marker: &str| detail.contains(marker);
        if [
            ROLLBACK_FAILED,
            EARLIER_MERGE_REMAINS,
            MERGE_LEFT_HALF_DONE,
            NOT_CLEARED,
        ]
        .into_iter()
        .any(says)
        {
            Self::Kept
        } else if says(BASE_RESTORED) {
            Self::Undone
        } else if !says(MERGE_TAKEN_BACK) && GIT_LEFT_HALF_DONE.into_iter().any(says) {
            Self::Kept
        } else {
            Self::NothingMerged
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "task-20270101-aaaa";

    fn id() -> MoleculeId {
        MoleculeId::new(ID).expect("molecule id")
    }

    /// One journal line. `at` is the minute of its timestamp.
    fn line(at: u32, event: EventV2) -> String {
        let mut json = serde_json::to_value(event).expect("event");
        json["seq"] = at.into();
        json["timestamp"] = format!("2027-01-01T00:{at:02}:00Z").into();
        json.to_string()
    }

    fn dispatched(at: u32) -> String {
        line(
            at,
            EventV2::MergeDispatched {
                molecule: id(),
                branch: format!("feat/{ID}"),
                federation_provenance: None,
            },
        )
    }

    fn completed(at: u32, result: &str) -> String {
        line(
            at,
            EventV2::MergeCompleted {
                molecule: id(),
                branch: format!("feat/{ID}"),
                result: MergeResult::from(result.to_owned()),
                federation_provenance: None,
            },
        )
    }

    fn owes(lines: &[String]) -> bool {
        debt(lines).owes
    }

    fn debt(lines: &[String]) -> Debt {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, lines.join("\n") + "\n").expect("journal");
        read_journal(&path, &id()).debt
    }

    #[test]
    fn a_run_without_a_verdict_owes_the_gate() {
        assert!(!owes(&[]), "no run");
        assert!(owes(&[dispatched(1)]), "died after its dispatch");
        assert!(!owes(&[dispatched(1), completed(2, "ok")]));
        assert!(!owes(&[dispatched(1), completed(2, "ok:unverified")]));
        assert!(!owes(&[dispatched(1), completed(2, "ok:escalated(1)")]));
    }

    #[test]
    fn a_refusal_owes_the_gate_only_while_the_merge_stays() {
        let undone = format!("error:cause; {BASE_RESTORED}");
        let kept = format!("error:cause; {ROLLBACK_FAILED}: the base moved");
        let partly = format!("error:cause; {BASE_RESTORED}; {EARLIER_MERGE_REMAINS}");
        assert!(!owes(&[dispatched(1), completed(2, &undone)]));
        assert!(owes(&[dispatched(1), completed(2, &kept)]));
        assert!(owes(&[dispatched(1), completed(2, &partly)]));
    }

    /// A refusal by the confidentiality scan. Without the marker the branch was
    /// landed by somebody else, and the next run must still find it so.
    #[test]
    fn a_merge_the_scan_did_not_clear_is_still_owed() {
        let kept = format!("error:cause; {NOT_CLEARED}");
        assert!(owes(&[dispatched(1), completed(2, &kept)]));
        assert!(!owes(&[dispatched(1), completed(2, "error:cause")]));
        let cleared = [
            dispatched(1),
            completed(2, &kept),
            dispatched(3),
            completed(4, "ok"),
        ];
        assert!(!owes(&cleared));
    }

    #[test]
    fn an_attempt_that_merged_nothing_leaves_the_question_as_it_was() {
        assert!(!owes(&[dispatched(1), completed(2, "conflict")]));
        assert!(!owes(&[dispatched(1), completed(2, "error:local edits")]));
        assert!(
            owes(&[dispatched(1), dispatched(2), completed(3, "conflict")]),
            "the first run is still without a verdict"
        );
    }

    /// An older `cs done` left `MERGE_HEAD` behind, and git's advice was to
    /// commit: that merge is cosmon's, whoever typed the commit.
    #[test]
    fn a_merge_left_half_done_by_an_older_run_owes_the_gate() {
        for said in [
            "error:teardown aborted: merge error: Not committing merge; use 'git commit' to \
             complete the merge.",
            "error:teardown aborted: merge error: error: gpg failed to sign the data\n\
             fatal: failed to write commit object",
        ] {
            assert!(owes(&[dispatched(1), completed(2, said)]), "{said}");
            let aborted = format!("{said}\n{MERGE_TAKEN_BACK}");
            assert!(!owes(&[dispatched(1), completed(2, &aborted)]), "{said}");
        }
    }

    #[test]
    fn a_line_that_cannot_be_read_owes_the_gate_until_a_later_verdict() {
        let whole = completed(2, "ok");
        let torn = || whole[..whole.len() - 4].to_owned();
        assert!(owes(&[torn()]));
        assert!(owes(&[dispatched(1), torn()]));
        assert!(!owes(&[torn(), dispatched(3), completed(4, "ok")]));
        let unknown = format!("{{\"type\":\"from_the_future\",\"molecule\":\"{ID}\"}}");
        assert!(!owes(&[unknown]), "readable, and not about a merge");
    }

    #[test]
    fn a_journal_that_cannot_be_opened_owes_the_gate_and_a_missing_one_does_not() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(
            read_journal(dir.path(), &id()).debt.owes,
            "a directory is not readable as a journal"
        );
        assert!(!read_journal(&dir.path().join("absent"), &id()).debt.owes);
    }

    #[test]
    fn the_events_of_another_molecule_say_nothing() {
        let other = dispatched(1).replace(ID, "task-20270101-bbbb");
        assert!(!owes(&[other]));
    }

    #[test]
    fn a_reflog_line_is_read_back_as_it_was_written() {
        let action = reflog_action(&format!("feat/{ID}"), "0123");
        let line = format!("4567\tmain@{{1798761600}}\t{action}: Merge made by 'ort'.");
        let expected = OwnMerge {
            merge: "4567".to_owned(),
            onto: "0123".to_owned(),
        };
        assert_eq!(
            parse_reflog_line(&line, &id()),
            Some((1_798_761_600, expected))
        );
        let by_hand = format!("4567\tmain@{{1798761600}}\tmerge feat/{ID}: Fast-forward");
        assert_eq!(parse_reflog_line(&by_hand, &id()), None);
    }

    /// The minute `at` of the journal lines above, as git counts time.
    fn minute(at: i64) -> i64 {
        1_798_761_600 + 60 * at
    }

    /// Run git at a fixed time, cut off from the machine's configuration.
    fn git(repo: &Path, at: i64, action: &str, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_DATE", format!("{at} +0000"))
            .env("GIT_REFLOG_ACTION", action)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// What is unfinished when `cs done` merged at the second `merged_at` and
    /// the journal holds `lines`, with the merge itself.
    fn unfinished_after(merged_at: i64, lines: &[String]) -> (Unfinished, OwnMerge) {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path();
        let branch = format!("feat/{ID}");
        git(repo, minute(0), "", &["init", "-q", "-b", "main"]);
        let commit = ["commit", "-q", "--allow-empty", "-m", "commit"];
        git(repo, minute(0), "commit", &commit);
        git(repo, minute(0), "checkout", &["checkout", "-qb", &branch]);
        git(repo, minute(0), "commit", &commit);
        git(repo, minute(0), "checkout", &["checkout", "-q", "main"]);
        let head = || {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["rev-parse", "main"])
                .output()
                .expect("spawn git");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let onto = head();
        git(
            repo,
            merged_at,
            &reflog_action(&branch, &onto),
            &["merge", "-q", "--no-ff", "-m", "merge", &branch],
        );
        let own = OwnMerge {
            merge: head(),
            onto,
        };
        let events = dir.path().join("events.jsonl");
        std::fs::write(&events, lines.join("\n") + "\n").expect("journal");
        (unfinished(repo, "main", &events, &id()), own)
    }

    /// The reflog counts in seconds: a verdict written in the second of the
    /// merge is about that merge, a merge one second later is a newer one.
    #[test]
    fn a_passed_gate_settles_the_merges_up_to_its_own_second() {
        let passed = [dispatched(1), completed(2, "ok")];

        let (found, own) = unfinished_after(minute(2), &passed);
        assert!(
            found.unverified.is_empty(),
            "the verdict is about this merge"
        );
        assert_eq!(found.passed, Some(own.merge), "its hook has not run");
        assert!(!found.journal_owes);

        let (found, own) = unfinished_after(minute(2) + 1, &passed);
        assert_eq!(found.unverified, [own], "no verdict is about this merge");
        assert_eq!(found.passed, None);
    }

    /// When a newer merge shares the second of an older verdict, the reflog
    /// cannot tell them apart. The dispatch of the newer one is still open.
    #[test]
    fn a_newer_merge_in_the_second_of_an_older_verdict_still_owes_its_gate() {
        let lines = [dispatched(1), completed(2, "ok"), dispatched(2)];
        let (found, _) = unfinished_after(minute(2), &lines);
        assert!(found.journal_owes);
    }

    /// A refused merge that was undone is not on the base. When it is there
    /// again, somebody brought it back, and no gate has passed on it.
    #[test]
    fn an_undone_merge_that_is_back_on_the_base_is_unverified() {
        let undone = format!("error:cause; {BASE_RESTORED}");
        let lines = [dispatched(1), completed(3, &undone)];
        let (found, own) = unfinished_after(minute(2), &lines);
        assert_eq!(found.unverified, [own]);
        assert_eq!(found.passed, None);
    }

    /// The debt is dated by the oldest run without a verdict, and by none when
    /// a line that may hide an older one cannot be read.
    #[test]
    fn a_debt_is_as_old_as_the_first_run_without_a_verdict() {
        let since = |lines: &[String]| debt(lines).since.map(|since| since.timestamp());
        let kept = format!("error:cause; {BASE_RESTORED}; {EARLIER_MERGE_REMAINS}");
        let twice = [dispatched(1), dispatched(2), completed(3, &kept)];
        assert_eq!(since(&twice), Some(minute(1)));
        let settled = [dispatched(1), completed(2, "ok"), dispatched(3)];
        assert_eq!(since(&settled), Some(minute(3)));

        let mut torn = completed(1, "ok");
        torn.truncate(torn.len() - 4);
        let after_torn = [torn, dispatched(2)];
        assert!(owes(&after_torn));
        assert_eq!(since(&after_torn), None);
    }

    /// The reflog proves the merge of the second run. What the first one left
    /// is not explained by it.
    #[test]
    fn a_merge_the_reflog_proves_does_not_explain_an_older_run() {
        let lines = [dispatched(1), dispatched(3)];
        let (found, own) = unfinished_after(minute(4), &lines);
        assert_eq!(found.unverified, [own]);
        assert!(found.unproved.owes, "the first run is still unexplained");

        let (found, _) = unfinished_after(minute(2), &lines);
        assert!(!found.unproved.owes, "nothing came before the first run");
    }
}

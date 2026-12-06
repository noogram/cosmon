// SPDX-License-Identifier: AGPL-3.0-only

//! The harvest brake: which molecules an automatic path must leave for an
//! explicit landing (ADR-192 I9, one landing path per molecule).
//!
//! The predicate lives here, a pure function of a molecule's tags, so that
//! every automatic caller of `cs done` (the resident sweep, the legacy
//! runtime, the pane-died hook, `cs patrol --harvest`) asks the same question
//! of the same persisted fact. A restart or a stale process re-reads the tag
//! and cannot bypass the hold. An explicit `cs done <id>` and `cs land-train`'s
//! `cs done --expect-head` closures do not consult it: they are the gestures
//! the brake reserves the landing for.
//!
//! [`reopened`] is the second, independent question the harvest queue asks
//! (issue #266): has a `Completed` molecule been reopened since its
//! completion, so that its branch head is not yet the one to harvest?

/// The tag that reserves a molecule's merge as an operator (or train) gesture.
pub const NO_AUTO_HARVEST_TAG: &str = "no-auto-harvest";

/// Prefix of the routing intent naming a non-trunk merge target.
pub const HARVEST_TO_PREFIX: &str = "harvest_to:";

/// Whether an automatic path must leave this molecule's merge alone.
///
/// Two tags reserve it. `no-auto-harvest` is the explicit brake: the landing
/// is an operator gesture, typically `cs land-train`. `harvest_to:<branch>` is
/// a routing intent: automatic paths can only merge to the trunk, so any
/// `harvest_to:` tag, whatever branch it names, means the merge is not theirs
/// to make.
///
/// # Examples
///
/// ```
/// use cosmon_core::harvest_hold::harvest_reserved;
///
/// assert!(harvest_reserved(["kind:task", "no-auto-harvest"]));
/// assert!(harvest_reserved(["harvest_to:spore/math"]));
/// assert!(!harvest_reserved(["kind:task", "needs-review"]));
/// ```
#[must_use]
pub fn harvest_reserved(tags: impl IntoIterator<Item = impl AsRef<str>>) -> bool {
    tags.into_iter().any(|tag| {
        let tag = tag.as_ref();
        tag == NO_AUTO_HARVEST_TAG || tag.starts_with(HARVEST_TO_PREFIX)
    })
}

/// Why a `Completed` molecule is not harvestable right now: it was reopened
/// after completion (issue #266).
///
/// A whisper to a completed molecule is not a lifecycle transition
/// (ADR-038), so the status stays `Completed` while the worker corrects its
/// work. A harvester reading the status alone pins the branch head from
/// before the correction. This is the reason the harvest queue gives
/// instead of a new status: the molecule is still `Completed`, only not
/// harvestable until the correction is finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reopened {
    /// The worker pane is working: whatever the branch holds now may still move.
    WorkerWorking,
    /// The branch moved past the head recorded at completion; a second
    /// `cs complete` records the new head and re-admits the molecule.
    BranchMoved {
        /// Head recorded by the last completion.
        recorded: String,
        /// Head of the branch now.
        current: String,
    },
}

/// Whether a `Completed` molecule has been reopened since its completion.
///
/// `recorded` is the branch head stamped by the last `cs complete` (or
/// formula tail), `current` the branch head now, `worker_working` the pane
/// classifier's verdict. A molecule with no recorded head (completed before
/// the stamp existed, or without a branch) is judged on its pane alone, and
/// a branch that is gone (merged and deleted by `cs done`) has nothing left
/// to move.
///
/// # Examples
///
/// ```
/// use cosmon_core::harvest_hold::{reopened, Reopened};
///
/// assert_eq!(reopened(Some("a1"), Some("a1"), false), None);
/// assert_eq!(reopened(Some("a1"), Some("a1"), true), Some(Reopened::WorkerWorking));
/// assert_eq!(
///     reopened(Some("a1"), Some("b2"), false),
///     Some(Reopened::BranchMoved { recorded: "a1".into(), current: "b2".into() }),
/// );
/// ```
#[must_use]
pub fn reopened(
    recorded: Option<&str>,
    current: Option<&str>,
    worker_working: bool,
) -> Option<Reopened> {
    if worker_working {
        return Some(Reopened::WorkerWorking);
    }
    match (recorded, current) {
        (Some(recorded), Some(current)) if recorded != current => Some(Reopened::BranchMoved {
            recorded: recorded.to_owned(),
            current: current.to_owned(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmoved_branch_and_idle_worker_is_harvestable() {
        assert_eq!(reopened(Some("a1"), Some("a1"), false), None);
    }

    #[test]
    fn a_working_pane_reopens_even_on_an_unmoved_branch() {
        assert_eq!(
            reopened(Some("a1"), Some("a1"), true),
            Some(Reopened::WorkerWorking)
        );
    }

    #[test]
    fn a_branch_past_the_recorded_head_reopens() {
        assert_eq!(
            reopened(Some("a1"), Some("b2"), false),
            Some(Reopened::BranchMoved {
                recorded: "a1".to_owned(),
                current: "b2".to_owned(),
            })
        );
    }

    #[test]
    fn no_recorded_head_or_no_branch_is_judged_on_the_pane_alone() {
        assert_eq!(reopened(None, Some("b2"), false), None);
        assert_eq!(reopened(Some("a1"), None, false), None);
        assert_eq!(reopened(None, None, true), Some(Reopened::WorkerWorking));
    }

    #[test]
    fn no_auto_harvest_reserves_the_landing() {
        assert!(harvest_reserved(["no-auto-harvest"]));
    }

    #[test]
    fn any_harvest_to_branch_reserves_the_landing() {
        assert!(harvest_reserved(["harvest_to:spore/x"]));
        assert!(harvest_reserved(["harvest_to:main"]));
    }

    #[test]
    fn other_tags_and_near_misses_do_not() {
        assert!(!harvest_reserved(Vec::<String>::new()));
        assert!(!harvest_reserved([
            "hold:human",
            "needs-review",
            "security"
        ]));
        assert!(!harvest_reserved(["no-auto-harvest-not", "harvest_to"]));
    }
}

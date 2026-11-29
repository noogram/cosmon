// SPDX-License-Identifier: AGPL-3.0-only

//! `cs sessions checkpoint verify` — the off-host restore instrument
//! (issue #212, W8a; `docs/specs/cross-machine-collaboration.md` §9 and §10 row 7).
//!
//! After a restore of the host's state directory, the question is whether
//! every evidence reference of every stored checkpoint still resolves. The
//! S-CKGET route answers it one checkpoint at a time and only through a
//! mission binding; this module answers it for the whole store on the host,
//! with the library code the route uses: `CheckpointStore::resolve_evidence`
//! for the statuses, [`EvidenceStatus::as_str`] and
//! [`EvidenceCompleteness::as_str`] for their names. Nothing is written.
//!
//! The walk is I/O at the edge ([`verify`]); the verdict and its exit code are
//! plain data ([`Report`]) so they can be tested without a process.

use cosmon_pilot_checkpoint::{
    CheckpointStore, EvidenceBytes, EvidenceCitation, EvidenceCompleteness, EvidenceStatus,
    MissionId,
};
use serde_json::{json, Value};

/// One resolved reference of a checkpoint: a v2 citation carries its digest
/// and size, a v1 locator carries only a status.
pub(crate) struct ReferenceReport {
    /// The digest and declared size of a v2 citation, `None` for a v1 locator.
    pub(crate) cited: Option<(String, u64)>,
    /// What resolution found.
    pub(crate) status: EvidenceStatus,
}

/// The evidence of one stored checkpoint, resolved now.
pub(crate) struct CheckpointReport {
    /// The mission the record names.
    pub(crate) mission: String,
    /// The checkpoint id.
    pub(crate) id: String,
    /// The aggregate of the statuses.
    pub(crate) completeness: EvidenceCompleteness,
    /// One entry per citation, in checkpoint order.
    pub(crate) references: Vec<ReferenceReport>,
}

impl CheckpointReport {
    /// A checkpoint passes when it cites nothing or everything it cites is readable.
    fn passes(&self) -> bool {
        matches!(
            self.completeness,
            EvidenceCompleteness::Complete | EvidenceCompleteness::NoneCited
        )
    }
}

/// The verdict of one verification run.
pub(crate) enum Report {
    /// Every checkpoint is `complete` or `none_cited`.
    Verified(Vec<CheckpointReport>),
    /// At least one checkpoint is `incomplete`.
    Incomplete(Vec<CheckpointReport>),
    /// The store, or the requested mission, holds no checkpoint.
    Empty,
    /// The store could not be read. This is never a status of a reference.
    CustodyUnavailable(String),
}

impl Report {
    /// The process exit code: 0 verified, 1 incomplete, 2 empty, 3 custody unavailable.
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Self::Verified(_) => 0,
            Self::Incomplete(_) => 1,
            Self::Empty => 2,
            Self::CustodyUnavailable(_) => 3,
        }
    }

    fn outcome(&self) -> &'static str {
        match self {
            Self::Verified(_) => "verified",
            Self::Incomplete(_) => "incomplete",
            Self::Empty => "empty",
            Self::CustodyUnavailable(_) => "custody_unavailable",
        }
    }

    fn checkpoints(&self) -> &[CheckpointReport] {
        match self {
            Self::Verified(rows) | Self::Incomplete(rows) => rows,
            Self::Empty | Self::CustodyUnavailable(_) => &[],
        }
    }

    /// The failing checkpoints as `mission/id`, empty unless incomplete.
    pub(crate) fn failing(&self) -> Vec<String> {
        self.checkpoints()
            .iter()
            .filter(|row| !row.passes())
            .map(|row| format!("{}/{}", row.mission, row.id))
            .collect()
    }

    /// The one-line message for stderr when the run did not verify.
    pub(crate) fn failure_message(&self, mission: Option<&MissionId>) -> Option<String> {
        match self {
            Self::Verified(_) => None,
            Self::Incomplete(_) => Some(format!(
                "checkpoint verify: incomplete: {}",
                self.failing().join(", ")
            )),
            Self::Empty => Some(match mission {
                Some(mission) => format!("checkpoint verify: no checkpoint stored for {mission}"),
                None => "checkpoint verify: the store holds no checkpoint".to_owned(),
            }),
            Self::CustodyUnavailable(reason) => {
                Some(format!("checkpoint verify: custody_unavailable: {reason}"))
            }
        }
    }

    /// The machine-readable report.
    pub(crate) fn to_json(&self) -> Value {
        let checkpoints: Vec<Value> = self
            .checkpoints()
            .iter()
            .map(|row| {
                json!({
                    "mission": row.mission,
                    "id": row.id,
                    "completeness": row.completeness.as_str(),
                    "evidence": row.references.iter().map(|reference| match &reference.cited {
                        Some((sha256, size)) => json!({
                            "sha256": sha256,
                            "size": size,
                            "status": reference.status.as_str(),
                        }),
                        None => json!({"status": reference.status.as_str()}),
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        let mut out = json!({
            "outcome": self.outcome(),
            "exit_code": self.exit_code(),
            "checkpoints": checkpoints,
            "failing": self.failing(),
        });
        if let Self::CustodyUnavailable(reason) = self {
            out["error"] = json!(reason);
        }
        out
    }

    /// The report for a person: one block per checkpoint, then a verdict line.
    pub(crate) fn to_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        // Writing to a String cannot fail.
        for row in self.checkpoints() {
            let _ = writeln!(
                out,
                "{}  {}  {}",
                row.mission,
                row.id,
                row.completeness.as_str()
            );
            for reference in &row.references {
                let _ = match &reference.cited {
                    Some((sha256, size)) => writeln!(
                        out,
                        "  {:<12}  {sha256} ({size} bytes)",
                        reference.status.as_str()
                    ),
                    None => writeln!(out, "  {:<12}  (v1 locator)", reference.status.as_str()),
                };
            }
        }
        let verdict = match self {
            Self::Verified(rows) => format!("verified: {} checkpoint(s)", rows.len()),
            Self::Incomplete(rows) => format!(
                "incomplete: {} of {} checkpoint(s)",
                self.failing().len(),
                rows.len()
            ),
            Self::Empty => "empty: no checkpoint to verify".to_owned(),
            Self::CustodyUnavailable(reason) => format!("custody_unavailable: {reason}"),
        };
        let _ = writeln!(out, "{verdict}");
        out
    }
}

/// Resolve every evidence reference of every checkpoint of `store`, or of
/// `mission` only, against `bytes`. Reads only. A failure to read the store
/// ends the run as [`Report::CustodyUnavailable`] with no partial list.
pub(crate) fn verify(
    store: &CheckpointStore,
    bytes: &(impl EvidenceBytes + ?Sized),
    mission: Option<&MissionId>,
) -> Report {
    let stored = match mission {
        Some(mission) => store.list(mission),
        None => store.list_all(),
    };
    let stored = match stored {
        Ok(stored) => stored,
        Err(error) => return Report::CustodyUnavailable(error.to_string()),
    };
    if stored.is_empty() {
        return Report::Empty;
    }
    let mut rows = Vec::with_capacity(stored.len());
    for checkpoint in &stored {
        let resolution = match store.resolve_evidence(checkpoint, bytes) {
            Ok(resolution) => resolution,
            Err(error) => return Report::CustodyUnavailable(error.to_string()),
        };
        rows.push(CheckpointReport {
            mission: checkpoint.mission_id.to_string(),
            id: checkpoint.id.to_string(),
            completeness: resolution.completeness(),
            references: checkpoint
                .all_evidence()
                .zip(resolution.statuses())
                .map(|(citation, status)| ReferenceReport {
                    cited: match citation {
                        EvidenceCitation::V2(reference) => {
                            Some((reference.sha256().to_string(), reference.size()))
                        }
                        EvidenceCitation::Legacy(_) => None,
                    },
                    status: *status,
                })
                .collect(),
        });
    }
    if rows.iter().all(CheckpointReport::passes) {
        Report::Verified(rows)
    } else {
        Report::Incomplete(rows)
    }
}

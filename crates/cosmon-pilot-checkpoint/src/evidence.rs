// SPDX-License-Identifier: AGPL-3.0-only

//! The closed v2 reference format and the result of resolving checkpoint evidence.

use std::io;

use cosmon_core::cas::{CasStore, ContentHash};
use cosmon_core::error::CosmonError;
use cosmon_filestore::cas::FileCas;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CheckpointError, LegacyEvidenceRef, PilotCheckpoint};

/// The largest evidence blob the checkpoint store admits.
pub const MAX_EVIDENCE_BYTES: u64 = 1_048_576;

/// The maximum number of distinct admissions for one mission.
pub const MAX_MISSION_EVIDENCE_DIGESTS: usize = 1_000;

/// The maximum combined size of all admitted blobs for one mission.
pub const MAX_MISSION_EVIDENCE_BYTES: u64 = 104_857_600;

/// A v2 citation identifies the exact bytes by SHA-256 and their byte length.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "EvidenceObject")]
pub struct EvidenceRef {
    sha256: ContentHash,
    size: u64,
}

// An untagged struct variant requires a map. A separately derived struct
// deserializer would also accept a positional sequence.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum EvidenceObject {
    Fields { sha256: ContentHash, size: u64 },
}

impl TryFrom<EvidenceObject> for EvidenceRef {
    type Error = CheckpointError;

    fn try_from(value: EvidenceObject) -> Result<Self, Self::Error> {
        let EvidenceObject::Fields { sha256, size } = value;
        Self::new(sha256, size)
    }
}

impl EvidenceRef {
    /// Construct a reference from a validated SHA-256 address and byte length.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointError::InvalidEvidenceSize`] outside the allowed size interval.
    pub fn new(sha256: ContentHash, size: u64) -> Result<Self, CheckpointError> {
        if !(1..=MAX_EVIDENCE_BYTES).contains(&size) {
            return Err(CheckpointError::InvalidEvidenceSize { size });
        }
        Ok(Self { sha256, size })
    }

    /// The validated SHA-256 address.
    #[must_use]
    pub fn sha256(&self) -> &ContentHash {
        &self.sha256
    }

    /// The exact byte length declared by this reference.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn matches_digest(&self, bytes: &[u8]) -> bool {
        format!("{:x}", Sha256::digest(bytes)) == self.sha256.as_str()
    }
}

/// A citation in a stored checkpoint. The checkpoint schema determines its variant.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EvidenceCitation {
    /// A content address resolvable through mission evidence custody.
    V2(EvidenceRef),
    /// An opaque locator retained for v1 readers.
    Legacy(LegacyEvidenceRef),
}

impl From<EvidenceRef> for EvidenceCitation {
    fn from(reference: EvidenceRef) -> Self {
        Self::V2(reference)
    }
}

impl From<LegacyEvidenceRef> for EvidenceCitation {
    fn from(reference: LegacyEvidenceRef) -> Self {
        Self::Legacy(reference)
    }
}

impl EvidenceCitation {
    /// The address shown in the local cockpit, where v1 locators stay verbatim.
    #[must_use]
    pub fn address(&self) -> &str {
        match self {
            Self::V2(reference) => reference.sha256().as_str(),
            Self::Legacy(reference) => &reference.locator,
        }
    }
}

/// The current readability of one citation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    /// Admitted for this mission and verified against the citation.
    Readable,
    /// The mission has no admission for the digest.
    Unknown,
    /// The mission admitted the digest, but its bytes are absent.
    Missing,
    /// The stored bytes fail the length or SHA-256 check.
    Mismatched,
    /// A v1 citation has no resolvable content address.
    Unresolvable,
}

impl EvidenceStatus {
    /// The wire and CLI name of the status, the one spelling every reader
    /// (the S-CKGET route, `cs sessions checkpoint verify`) prints.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Readable => "readable",
            Self::Unknown => "unknown",
            Self::Missing => "missing",
            Self::Mismatched => "mismatched",
            Self::Unresolvable => "unresolvable",
        }
    }
}

/// The derived summary of a checkpoint's evidence statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCompleteness {
    /// At least one reference was cited and every one was readable.
    Complete,
    /// The checkpoint has no evidence references.
    NoneCited,
    /// At least one citation was not readable.
    Incomplete,
}

impl EvidenceCompleteness {
    /// The wire and CLI name of the completeness, shared by every reader.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::NoneCited => "none_cited",
            Self::Incomplete => "incomplete",
        }
    }
}

/// Derive completeness from the statuses at the time of resolution.
#[must_use]
pub fn completeness(statuses: &[EvidenceStatus]) -> EvidenceCompleteness {
    match statuses {
        [] => EvidenceCompleteness::NoneCited,
        statuses
            if statuses
                .iter()
                .all(|status| *status == EvidenceStatus::Readable) =>
        {
            EvidenceCompleteness::Complete
        }
        _ => EvidenceCompleteness::Incomplete,
    }
}

/// The statuses resolved together for one checkpoint, in its citation order.
pub struct EvidenceResolution<'a> {
    pub(crate) checkpoint: &'a PilotCheckpoint,
    pub(crate) statuses: Vec<EvidenceStatus>,
}

impl EvidenceResolution<'_> {
    /// One status per citation in [`PilotCheckpoint::all_evidence`] order.
    #[must_use]
    pub fn statuses(&self) -> &[EvidenceStatus] {
        &self.statuses
    }

    /// The aggregate of the statuses at the time they were resolved.
    #[must_use]
    pub fn completeness(&self) -> EvidenceCompleteness {
        completeness(self.statuses())
    }
}

/// The outcome of fetching one digest within a mission.
#[derive(Debug, PartialEq, Eq)]
pub enum EvidenceRead {
    /// Complete verified bytes.
    Readable(Vec<u8>),
    /// The mission never admitted this digest.
    Unknown,
    /// The digest was admitted but the bytes are absent.
    Missing,
    /// The bytes are present but do not match the address or declared length.
    Mismatched,
}

impl EvidenceRead {
    pub(crate) fn status(&self) -> EvidenceStatus {
        match self {
            Self::Readable(_) => EvidenceStatus::Readable,
            Self::Unknown => EvidenceStatus::Unknown,
            Self::Missing => EvidenceStatus::Missing,
            Self::Mismatched => EvidenceStatus::Mismatched,
        }
    }
}

/// Byte custody behind mission admissions. Implementations share no admission authority.
pub trait EvidenceBytes {
    /// Store bytes at their SHA-256 address. Verify any existing blob and
    /// replace it if corrupt. Success means the complete bytes are in custody.
    ///
    /// # Errors
    ///
    /// Returns the underlying custody failure.
    fn put(&self, bytes: &[u8]) -> io::Result<()>;

    /// Store bytes for a mission's first admission of their digest. Success
    /// means the complete bytes are in custody, and the work done must not
    /// depend on whether the store already held them, because a faster answer
    /// would tell the caller that another mission admitted the same bytes.
    /// The default is [`EvidenceBytes::put`], for stores with no such shortcut.
    ///
    /// # Errors
    ///
    /// Returns the underlying custody failure.
    fn put_first(&self, bytes: &[u8]) -> io::Result<()> {
        self.put(bytes)
    }

    /// Read at most `limit + 1` bytes at the given address.
    ///
    /// # Errors
    ///
    /// Use [`io::ErrorKind::NotFound`] for absence and [`io::ErrorKind::FileTooLarge`]
    /// if a byte beyond the limit exists. Propagate other I/O failures.
    fn read_bounded(&self, sha256: &ContentHash, limit: u64) -> io::Result<Vec<u8>>;
}

impl EvidenceBytes for FileCas {
    fn put(&self, bytes: &[u8]) -> io::Result<()> {
        CasStore::put(self, bytes).map(drop).map_err(cas_io)
    }

    fn put_first(&self, bytes: &[u8]) -> io::Result<()> {
        self.put_replacing(bytes).map(drop).map_err(cas_io)
    }

    fn read_bounded(&self, sha256: &ContentHash, limit: u64) -> io::Result<Vec<u8>> {
        self.get_bounded(sha256, limit).map_err(cas_io)
    }
}

fn cas_io(error: CosmonError) -> io::Error {
    match error {
        CosmonError::Io(source) => source,
        other => io::Error::other(other),
    }
}

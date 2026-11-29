// SPDX-License-Identifier: AGPL-3.0-only

//! W7c evidence references, checkpoint custody and drift.

use chrono::DateTime;
use cosmon_pilot_checkpoint::PilotCheckpoint;
use serde_json::json;

const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

fn checkpoint(id: &str) -> PilotCheckpoint {
    PilotCheckpoint::new(id, "task-1", "sess-a", 1, DateTime::UNIX_EPOCH).unwrap()
}

#[test]
fn a_v2_checkpoint_round_trips_content_addressed_references() {
    let mut record = serde_json::to_value(checkpoint("cp-a")).unwrap();
    record["schema"] = json!("cosmon.checkpoint/v2");
    record["evidence_refs"] = json!([{"sha256": SHA, "size": 3}]);
    let checkpoint: PilotCheckpoint = serde_json::from_value(record.clone()).unwrap();
    assert_eq!(serde_json::to_value(checkpoint).unwrap(), record);
}

use cosmon_core::cas::{CasStore, ContentHash};
use cosmon_filestore::cas::FileCas;
use cosmon_pilot_checkpoint::MissionId;
use cosmon_pilot_checkpoint::{
    compare, compare_with_evidence, completeness, CheckpointError, CheckpointStore, Claim,
    DriftClass, EvidenceBytes, EvidenceCompleteness, EvidenceRead, EvidenceRef, EvidenceStatus,
    LegacyEvidenceRef, Scope, Side, Stance, Verdict, CHECKPOINT_SCHEMA_V2, MAX_EVIDENCE_BYTES,
    MAX_MISSION_EVIDENCE_BYTES, MAX_MISSION_EVIDENCE_DIGESTS,
};
use sha2::Digest as _;
use std::io;

fn hash() -> ContentHash {
    ContentHash::new(SHA).unwrap()
}

fn reference(size: u64) -> EvidenceRef {
    EvidenceRef::new(hash(), size).unwrap()
}

#[test]
fn v2_evidence_accepts_only_the_canonical_object_and_size_range() {
    let accepted = json!({"sha256": SHA, "size": MAX_EVIDENCE_BYTES});
    let parsed: EvidenceRef = serde_json::from_value(accepted.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), accepted);
    assert!(EvidenceRef::new(hash(), 1).is_ok());
    assert!(EvidenceRef::new(hash(), 0).is_err());
    assert!(EvidenceRef::new(hash(), MAX_EVIDENCE_BYTES + 1).is_err());
    for invalid in [
        json!([SHA, 3]),
        json!(SHA),
        json!({"sha256": SHA}),
        json!({"size": 3}),
        json!({"locator": "cas/ba/test", "digest": SHA}),
        json!({"sha256": SHA, "size": 3, "locator": "%2Fprivate"}),
        json!({"sha256": SHA, "size": 3, "label": "notes"}),
        json!({"sha256": SHA, "size": "3"}),
        json!({"sha256": SHA, "size": 3.0}),
        json!({"sha256": SHA, "size": -1}),
        json!({"sha256": SHA, "size": 0}),
        json!({"sha256": SHA, "size": MAX_EVIDENCE_BYTES + 1}),
        json!({"sha256": "/private/notes", "size": 3}),
        json!({"sha256": "%2fprivate%2fnotes", "size": 3}),
        json!({"sha256": format!("sha256:{SHA}"), "size": 3}),
        json!({"sha256": format!(" {SHA}"), "size": 3}),
        json!({"sha256": SHA.to_uppercase(), "size": 3}),
        json!({"sha256": "g".repeat(64), "size": 3}),
    ] {
        let error = serde_json::from_value::<EvidenceRef>(invalid)
            .unwrap_err()
            .to_string();
        assert!(!error.contains("/private") && !error.contains("%2Fprivate"));
    }

    for duplicate in [
        format!(r#"{{"sha256":"{SHA}","sha256":"{SHA}","size":3}}"#),
        format!(r#"{{"sha256":"{SHA}","size":3,"size":3}}"#),
    ] {
        assert!(serde_json::from_str::<EvidenceRef>(&duplicate).is_err());
    }
}

#[test]
fn a_checkpoint_refuses_citations_from_the_other_schema_in_every_list() {
    for (schema, invalid) in [
        ("cosmon.checkpoint/v1", json!({"sha256": SHA, "size": 3})),
        (
            CHECKPOINT_SCHEMA_V2,
            json!({"locator": "opaque", "digest": SHA, "sha256": SHA, "size": 3}),
        ),
    ] {
        let mut record = serde_json::to_value(checkpoint("cp-a")).unwrap();
        record["schema"] = json!(schema);
        let mut top_level = record.clone();
        top_level["evidence_refs"] = json!([invalid.clone()]);
        assert!(serde_json::from_value::<PilotCheckpoint>(top_level).is_err());
        for field in ["current_hypotheses", "intended_next_actions"] {
            let mut claim_record = record.clone();
            claim_record[field] = json!([{
                "id": "h1", "subject": "build", "stance": "affirm",
                "statement": "built", "evidence": [invalid.clone()],
            }]);
            assert!(serde_json::from_value::<PilotCheckpoint>(claim_record).is_err());
        }
    }
    let mut unknown_schema = serde_json::to_value(checkpoint("cp-a")).unwrap();
    unknown_schema["schema"] = json!("cosmon.checkpoint/v3");
    assert!(serde_json::from_value::<PilotCheckpoint>(unknown_schema).is_err());
}

#[test]
fn a_legacy_record_is_read_without_rewrite_or_byte_resolution() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cp = checkpoint("cp-a");
    let path = store.path_of(&cp.mission_id, &cp.id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut record = serde_json::to_value(&cp).unwrap();
    record.as_object_mut().unwrap().remove("schema");
    record["evidence_refs"] = json!([{"locator": "artifact/report", "digest": "legacy"}]);
    let original = serde_json::to_vec(&record).unwrap();
    std::fs::write(&path, &original).unwrap();

    let loaded = store.load(&cp.mission_id, &cp.id).unwrap().unwrap();
    let resolved = store.resolve_evidence(&loaded, &NoBytes).unwrap();
    assert_eq!(resolved.statuses(), [EvidenceStatus::Unresolvable]);
    assert_eq!(resolved.completeness(), EvidenceCompleteness::Incomplete);
    assert_eq!(std::fs::read(path).unwrap(), original);
}

struct NoBytes;

impl EvidenceBytes for NoBytes {
    fn put(&self, _: &[u8]) -> io::Result<()> {
        panic!("unexpected evidence write")
    }

    fn read_bounded(&self, _: &ContentHash, _: u64) -> io::Result<Vec<u8>> {
        panic!("unexpected evidence read")
    }
}

#[test]
fn completeness_requires_at_least_one_readable_citation_and_no_other_status() {
    use EvidenceStatus::*;
    assert_eq!(completeness(&[]), EvidenceCompleteness::NoneCited);
    assert_eq!(
        completeness(&[Readable, Readable]),
        EvidenceCompleteness::Complete
    );
    for failure in [Unknown, Missing, Mismatched, Unresolvable] {
        assert_eq!(
            completeness(&[failure, Readable]),
            EvidenceCompleteness::Incomplete
        );
    }
}

#[test]
fn admission_is_mission_scoped_and_resolution_rechecks_the_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cas_root = temp.path().join("cas");
    let cas = FileCas::new(&cas_root);
    let mut cp = checkpoint("cp-a");
    cp.schema = CHECKPOINT_SCHEMA_V2.to_owned();
    cp.evidence_refs.push(reference(3).into());
    store.publish(&cp).unwrap();

    // A blob held by the host alone gives this mission no custody.
    CasStore::put(&cas, b"abc").unwrap();
    assert_eq!(
        store.resolve_evidence(&cp, &NoBytes).unwrap().statuses(),
        [EvidenceStatus::Unknown]
    );
    assert_eq!(
        store
            .read_evidence(&cp.mission_id, &hash(), &NoBytes)
            .unwrap(),
        EvidenceRead::Unknown
    );
    let receipt = store
        .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
        .unwrap();
    assert_eq!(receipt, reference(3));
    let admission = store
        .mission_dir(&cp.mission_id)
        .join("evidence")
        .join(format!("{SHA}.json"));
    let before = std::fs::read(&admission).unwrap();
    assert_eq!(
        serde_json::from_slice::<EvidenceRef>(&before).unwrap(),
        receipt
    );
    let mut other = cp.clone();
    other.mission_id = cosmon_pilot_checkpoint::MissionId::new("task-other").unwrap();
    assert_eq!(
        store
            .read_evidence(&other.mission_id, &hash(), &NoBytes)
            .unwrap(),
        EvidenceRead::Unknown
    );

    let resolved = store.resolve_evidence(&cp, &cas).unwrap();
    assert_eq!(resolved.statuses(), [EvidenceStatus::Readable]);
    assert_eq!(resolved.completeness(), EvidenceCompleteness::Complete);
    assert_eq!(
        store.read_evidence(&cp.mission_id, &hash(), &cas).unwrap(),
        EvidenceRead::Readable(b"abc".to_vec())
    );
    let mut wrong_size = cp.clone();
    wrong_size.evidence_refs = vec![reference(4).into()];
    assert_eq!(
        store
            .resolve_evidence(&wrong_size, &cas)
            .unwrap()
            .statuses(),
        [EvidenceStatus::Mismatched]
    );

    let blob = cas_root.join(&SHA[..2]).join(SHA);
    for corrupt in [b"ab".as_slice(), b"abd", b"abcd"] {
        std::fs::write(&blob, corrupt).unwrap();
        let resolved = store.resolve_evidence(&cp, &cas).unwrap();
        assert_eq!(resolved.statuses(), [EvidenceStatus::Mismatched]);
        assert_eq!(resolved.completeness(), EvidenceCompleteness::Incomplete);
        assert_eq!(
            store.read_evidence(&cp.mission_id, &hash(), &cas).unwrap(),
            EvidenceRead::Mismatched
        );
    }
    std::fs::remove_file(&blob).unwrap();
    let resolved = store.resolve_evidence(&cp, &cas).unwrap();
    assert_eq!(resolved.statuses(), [EvidenceStatus::Missing]);
    assert_eq!(resolved.completeness(), EvidenceCompleteness::Incomplete);
    assert_eq!(
        store.read_evidence(&cp.mission_id, &hash(), &cas).unwrap(),
        EvidenceRead::Missing
    );

    assert_eq!(
        store
            .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
            .unwrap(),
        receipt
    );
    assert_eq!(
        store.resolve_evidence(&cp, &cas).unwrap().completeness(),
        EvidenceCompleteness::Complete
    );
    assert_eq!(std::fs::read(admission).unwrap(), before);
}

struct FailingBytes<'a> {
    admission: &'a std::path::Path,
}

impl EvidenceBytes for FailingBytes<'_> {
    fn put(&self, bytes: &[u8]) -> io::Result<()> {
        assert_eq!(bytes, b"abc");
        assert!(
            !self.admission.exists(),
            "the admission was written before the blob"
        );
        Err(io::Error::other("injected blob write failure"))
    }

    fn read_bounded(&self, hash: &ContentHash, limit: u64) -> io::Result<Vec<u8>> {
        assert_eq!(hash.as_str(), SHA);
        assert_eq!(limit, 3);
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected blob read failure",
        ))
    }
}

#[test]
fn upload_validates_before_custody_and_publishes_admission_only_after_blob_write() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cp = checkpoint("cp-a");
    let admission = store
        .mission_dir(&cp.mission_id)
        .join("evidence")
        .join(format!("{SHA}.json"));
    for body in [&[][..], &vec![0; MAX_EVIDENCE_BYTES as usize + 1][..]] {
        assert!(matches!(
            store.admit_evidence(&cp.mission_id, &hash(), body, &NoBytes),
            Err(CheckpointError::InvalidEvidenceSize { .. })
        ));
    }
    assert!(matches!(
        store.admit_evidence(&cp.mission_id, &hash(), b"abd", &NoBytes),
        Err(CheckpointError::EvidenceDigestMismatch)
    ));
    assert!(!store.mission_dir(&cp.mission_id).exists());

    let failure = FailingBytes {
        admission: &admission,
    };
    assert!(matches!(
        store.admit_evidence(&cp.mission_id, &hash(), b"abc", &failure),
        Err(CheckpointError::EvidenceIo { .. })
    ));
    assert!(!admission.exists());
    assert_eq!(
        store
            .read_evidence(&cp.mission_id, &hash(), &NoBytes)
            .unwrap(),
        EvidenceRead::Unknown
    );
    let cas = FileCas::new(temp.path().join("cas"));
    store
        .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
        .unwrap();
    assert!(admission.is_file());
}

#[test]
fn a_custody_io_fault_does_not_become_an_evidence_status() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cas = FileCas::new(temp.path().join("cas"));
    let mut cp = checkpoint("cp-a");
    cp.schema = CHECKPOINT_SCHEMA_V2.to_owned();
    cp.evidence_refs.push(reference(3).into());
    store
        .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
        .unwrap();
    let admission = store
        .mission_dir(&cp.mission_id)
        .join("evidence")
        .join(format!("{SHA}.json"));
    assert!(matches!(
        store.resolve_evidence(&cp, &FailingBytes { admission: &admission }),
        Err(CheckpointError::EvidenceIo { source }) if source.kind() == io::ErrorKind::PermissionDenied
    ));

    std::fs::write(&admission, b"invalid admission").unwrap();
    assert!(matches!(
        store.resolve_evidence(&cp, &NoBytes),
        Err(CheckpointError::Io { .. })
    ));
    std::fs::remove_file(&admission).unwrap();
    let obstruction = store.mission_dir(&cp.mission_id).join("evidence");
    std::fs::remove_dir_all(&obstruction).unwrap();
    std::fs::write(&obstruction, b"not a directory").unwrap();
    assert!(matches!(
        store.resolve_evidence(&cp, &NoBytes),
        Err(CheckpointError::Io { .. })
    ));
}

#[test]
fn comparison_reports_each_unresolved_occurrence_only_when_supplied_statuses() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let now = DateTime::UNIX_EPOCH;
    let mut a = checkpoint("cp-a");
    a.scope = Scope::new(["build".to_owned()], []);
    a.evidence_refs
        .push(LegacyEvidenceRef::new("artifact/report").into());
    let mut b = a.clone();
    b.id = cosmon_pilot_checkpoint::CheckpointId::new("cp-b").unwrap();
    b.schema = CHECKPOINT_SCHEMA_V2.to_owned();
    b.evidence_refs = vec![reference(3).into()];
    b.current_hypotheses.push(
        Claim::new("h1", "build", Stance::Affirm, "built")
            .unwrap()
            .with_evidence([reference(3).into(), reference(3).into()]),
    );

    let local = compare(Some(&a), Some(&b), now);
    assert_eq!(local.verdict, Verdict::Agree);
    assert!(!local.has_class(DriftClass::UnresolvedEvidence));
    let a = store.resolve_evidence(&a, &NoBytes).unwrap();
    let b = store.resolve_evidence(&b, &NoBytes).unwrap();
    let remote = compare_with_evidence(&a, &b, now);
    assert_eq!(remote.verdict, Verdict::Inconclusive);
    let unresolved: Vec<_> = remote
        .findings
        .iter()
        .filter(|f| f.class == DriftClass::UnresolvedEvidence)
        .collect();
    assert_eq!(unresolved.len(), 4);
    assert!(unresolved
        .iter()
        .all(|f| f.verdict == Verdict::Inconclusive && f.evidence_refs.len() == 1));
    assert_eq!(unresolved[0].cited_claims[0].side, Side::A);
    assert_eq!(unresolved[1].cited_claims[0].side, Side::B);
    assert_eq!(unresolved[0].cited_claims[0].claim, None);
    assert_eq!(
        unresolved[2].cited_claims[0]
            .claim
            .as_ref()
            .unwrap()
            .as_str(),
        "h1"
    );
    assert_eq!(unresolved[2].cited_claims[0].statement, "built");
    assert_ne!(unresolved[2].id, unresolved[3].id);
    assert_eq!(unresolved[0].class.as_str(), "unresolved_evidence");
    assert_eq!(
        serde_json::to_value(unresolved[0]).unwrap()["class"],
        "unresolved_evidence"
    );
}

fn seed_admissions(
    store: &CheckpointStore,
    checkpoint: &PilotCheckpoint,
    sizes: impl IntoIterator<Item = u64>,
) {
    let dir = store.mission_dir(&checkpoint.mission_id).join("evidence");
    std::fs::create_dir_all(&dir).unwrap();
    for (index, size) in sizes.into_iter().enumerate() {
        let sha256 = format!("{index:064x}");
        let record = EvidenceRef::new(ContentHash::new(&sha256).unwrap(), size).unwrap();
        std::fs::write(
            dir.join(format!("{sha256}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn concurrent_admissions_cannot_both_take_the_last_digest_slot() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cp = checkpoint("cp-a");
    seed_admissions(
        &store,
        &cp,
        std::iter::repeat_n(1, MAX_MISSION_EVIDENCE_DIGESTS - 1),
    );
    let cas = FileCas::new(temp.path().join("cas"));
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let upload = |body: &[u8]| {
            use sha2::{Digest, Sha256};
            let sha256 = ContentHash::new(format!("{:x}", Sha256::digest(body))).unwrap();
            barrier.wait();
            store.admit_evidence(&cp.mission_id, &sha256, body, &cas)
        };
        let a = scope.spawn(move || upload(b"abc"));
        let b = scope.spawn(move || upload(b"abd"));
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        let allowed = match (a, b) {
            (Ok(admitted), Err(CheckpointError::EvidenceLimit)) => admitted,
            (Err(CheckpointError::EvidenceLimit), Ok(admitted)) => admitted,
            other => panic!("exactly one must be admitted: {other:?}"),
        };
        let EvidenceRead::Readable(body) = store
            .read_evidence(&cp.mission_id, allowed.sha256(), &cas)
            .unwrap()
        else {
            panic!("winning upload must be readable");
        };
        assert_eq!(
            store
                .admit_evidence(&cp.mission_id, allowed.sha256(), &body, &cas)
                .unwrap(),
            allowed
        );
    });
}

#[test]
fn the_byte_allowance_accepts_its_exact_limit_and_refuses_the_next_byte() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cp = checkpoint("cp-a");
    let full_blobs = (MAX_MISSION_EVIDENCE_BYTES / MAX_EVIDENCE_BYTES - 1) as usize;
    seed_admissions(
        &store,
        &cp,
        std::iter::repeat_n(MAX_EVIDENCE_BYTES, full_blobs).chain([MAX_EVIDENCE_BYTES - 3]),
    );
    let cas = FileCas::new(temp.path().join("cas"));
    let allowed = store
        .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
        .unwrap();
    let one_byte =
        ContentHash::new("ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb")
            .unwrap();
    assert!(matches!(
        store.admit_evidence(&cp.mission_id, &one_byte, b"a", &NoBytes),
        Err(CheckpointError::EvidenceLimit)
    ));
    assert_eq!(
        store
            .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
            .unwrap(),
        allowed
    );
}

#[test]
fn resolution_with_all_readable_evidence_preserves_the_drift_report() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cas = FileCas::new(temp.path().join("cas"));
    let now = DateTime::UNIX_EPOCH;
    let mut a = checkpoint("cp-a");
    a.schema = CHECKPOINT_SCHEMA_V2.to_owned();
    a.scope = Scope::new(["build".to_owned()], []);
    a.evidence_refs = vec![reference(3).into()];
    let b = checkpoint("cp-b");
    store
        .admit_evidence(&a.mission_id, &hash(), b"abc", &cas)
        .unwrap();

    let local = compare(Some(&a), Some(&b), now);
    let a = store.resolve_evidence(&a, &cas).unwrap();
    let b = store.resolve_evidence(&b, &NoBytes).unwrap();
    assert_eq!(compare_with_evidence(&a, &b, now), local);
}

struct LostWriteReceipt(FileCas);

impl EvidenceBytes for LostWriteReceipt {
    fn put(&self, bytes: &[u8]) -> io::Result<()> {
        EvidenceBytes::put(&self.0, bytes)?;
        Err(io::Error::other("interrupted after the blob was written"))
    }

    fn read_bounded(&self, hash: &ContentHash, limit: u64) -> io::Result<Vec<u8>> {
        self.0.read_bounded(hash, limit)
    }
}

#[test]
fn a_write_interrupted_between_blob_and_admission_can_be_retried() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cp = checkpoint("cp-a");
    let cas = FileCas::new(temp.path().join("cas"));
    let interrupted = LostWriteReceipt(cas.clone());
    assert!(matches!(
        store.admit_evidence(&cp.mission_id, &hash(), b"abc", &interrupted),
        Err(CheckpointError::EvidenceIo { .. })
    ));
    assert_eq!(CasStore::get(&cas, &hash()).unwrap(), b"abc");
    assert_eq!(
        store
            .read_evidence(&cp.mission_id, &hash(), &NoBytes)
            .unwrap(),
        EvidenceRead::Unknown
    );
    store
        .admit_evidence(&cp.mission_id, &hash(), b"abc", &cas)
        .unwrap();
    assert_eq!(
        store.read_evidence(&cp.mission_id, &hash(), &cas).unwrap(),
        EvidenceRead::Readable(b"abc".to_vec())
    );
}

#[test]
fn an_inconsistent_admission_fails_closed_without_rewriting_it() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cp = checkpoint("cp-a");
    let dir = store.mission_dir(&cp.mission_id).join("evidence");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{SHA}.json"));
    let wrong_digest = json!({"sha256": "f".repeat(64), "size": 3});
    let cas = FileCas::new(temp.path().join("cas"));
    CasStore::put(&cas, b"abc").unwrap();
    let mut exact_size = serde_json::to_vec(&reference(3)).unwrap();
    exact_size.resize(128, b' ');
    std::fs::write(&path, &exact_size).unwrap();
    assert_eq!(
        store.read_evidence(&cp.mission_id, &hash(), &cas).unwrap(),
        EvidenceRead::Readable(b"abc".to_vec())
    );
    let mut oversized = exact_size;
    oversized.push(b' ');

    for invalid in [serde_json::to_vec(&wrong_digest).unwrap(), oversized] {
        std::fs::write(&path, &invalid).unwrap();
        assert!(matches!(
            store.read_evidence(&cp.mission_id, &hash(), &NoBytes),
            Err(CheckpointError::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidData
        ));
        assert_eq!(std::fs::read(&path).unwrap(), invalid);
    }

    let wrong_size = serde_json::to_vec(&reference(4)).unwrap();
    std::fs::write(&path, &wrong_size).unwrap();
    assert!(matches!(
        store.admit_evidence(&cp.mission_id, &hash(), b"abc", &NoBytes),
        Err(CheckpointError::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidData
    ));
    assert_eq!(std::fs::read(path).unwrap(), wrong_size);
}

#[test]
fn missions_that_differ_only_in_case_have_independent_admissions() {
    use cosmon_pilot_checkpoint::MissionId;

    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path());
    let cas = FileCas::new(temp.path().join("cas"));
    let lower = MissionId::new("task-20261128-abcd").unwrap();
    let upper = MissionId::new("Task-20261128-abcd").unwrap();
    store.admit_evidence(&lower, &hash(), b"abc", &cas).unwrap();
    assert_eq!(
        store.read_evidence(&upper, &hash(), &NoBytes).unwrap(),
        EvidenceRead::Unknown
    );
    store.admit_evidence(&upper, &hash(), b"abc", &cas).unwrap();
    for mission in [lower, upper] {
        assert_eq!(
            store.read_evidence(&mission, &hash(), &cas).unwrap(),
            EvidenceRead::Readable(b"abc".to_vec())
        );
    }
}

/// Which write path each admission took, observed instead of timed.
struct Recording<'a> {
    cas: &'a FileCas,
    calls: std::cell::RefCell<Vec<&'static str>>,
}

impl EvidenceBytes for Recording<'_> {
    fn put(&self, bytes: &[u8]) -> io::Result<()> {
        self.calls.borrow_mut().push("put");
        EvidenceBytes::put(self.cas, bytes)
    }

    fn put_first(&self, bytes: &[u8]) -> io::Result<()> {
        self.calls.borrow_mut().push("put_first");
        EvidenceBytes::put_first(self.cas, bytes)
    }

    fn read_bounded(&self, sha256: &ContentHash, limit: u64) -> io::Result<Vec<u8>> {
        EvidenceBytes::read_bounded(self.cas, sha256, limit)
    }
}

/// F2 of the adversarial review: the first admission of a digest by a mission
/// takes the full write path whether or not the host already holds the bytes,
/// so a faster answer cannot tell the caller that another mission uploaded
/// them. Only a repeat inside the same mission may take the shortcut.
#[test]
fn the_first_admission_in_a_mission_never_takes_the_already_held_shortcut() {
    let tmp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(tmp.path());
    let cas = FileCas::new(tmp.path().join("cas"));
    let recording = Recording {
        cas: &cas,
        calls: std::cell::RefCell::new(Vec::new()),
    };
    let body = b"bytes another mission already uploaded";
    let digest = ContentHash::new(format!("{:x}", sha2::Sha256::digest(body))).unwrap();
    let mission_a = MissionId::new("task-20261128-aaaa").unwrap();
    let mission_b = MissionId::new("task-20261128-bbbb").unwrap();

    store
        .admit_evidence(&mission_a, &digest, body, &recording)
        .unwrap();
    // The host now holds the blob. Mission B's first admission must still write.
    store
        .admit_evidence(&mission_b, &digest, body, &recording)
        .unwrap();
    // A repeat inside mission B is the only case that may verify and return.
    store
        .admit_evidence(&mission_b, &digest, body, &recording)
        .unwrap();

    assert_eq!(*recording.calls.borrow(), ["put_first", "put_first", "put"]);
}

#[test]
fn every_status_and_completeness_has_its_wire_name() {
    // The names are the ones S-CKGET and `cs sessions checkpoint verify` print.
    for (status, name) in [
        (EvidenceStatus::Readable, "readable"),
        (EvidenceStatus::Unknown, "unknown"),
        (EvidenceStatus::Missing, "missing"),
        (EvidenceStatus::Mismatched, "mismatched"),
        (EvidenceStatus::Unresolvable, "unresolvable"),
    ] {
        assert_eq!(status.as_str(), name);
        assert_eq!(serde_json::to_value(status).unwrap(), json!(name));
    }
    for (value, name) in [
        (EvidenceCompleteness::Complete, "complete"),
        (EvidenceCompleteness::NoneCited, "none_cited"),
        (EvidenceCompleteness::Incomplete, "incomplete"),
    ] {
        assert_eq!(value.as_str(), name);
        assert_eq!(serde_json::to_value(value).unwrap(), json!(name));
    }
}

#[test]
fn list_all_returns_every_mission_by_the_record_not_the_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(tmp.path());
    assert!(
        store.list_all().unwrap().is_empty(),
        "an absent store is empty"
    );
    assert!(
        !tmp.path().join("pilot").exists(),
        "listing creates nothing"
    );

    let at = |secs| DateTime::from_timestamp(secs, 0).unwrap();
    for (id, mission, secs) in [
        ("cp-2", "task-1", 20),
        ("cp-1", "task-1", 10),
        ("cp-u", "task-A", 5),
        ("cp-l", "task-a", 5),
    ] {
        let record = PilotCheckpoint::new(id, mission, "sess-a", 1, at(secs)).unwrap();
        store.publish(&record).unwrap();
    }

    let listed: Vec<(String, String)> = store
        .list_all()
        .unwrap()
        .iter()
        .map(|c| (c.mission_id.to_string(), c.id.to_string()))
        .collect();
    assert_eq!(
        listed,
        [
            ("task-1", "cp-1"),
            ("task-1", "cp-2"),
            ("task-A", "cp-u"),
            ("task-a", "cp-l"),
        ]
        .map(|(m, i)| (m.to_owned(), i.to_owned())),
        "ordered by mission, then oldest first; case-variant missions stay apart"
    );

    let only: Vec<String> = store
        .list(&MissionId::new("task-a").unwrap())
        .unwrap()
        .iter()
        .map(|c| c.id.to_string())
        .collect();
    assert_eq!(only, ["cp-l"], "list(mission) still isolates by case");
}

// SPDX-License-Identifier: AGPL-3.0-only

//! `cs sessions checkpoint verify` through the real binary (issue #212, W8a):
//! the host-side check that every evidence reference of every stored
//! checkpoint still resolves, run after a restore. The tests build the store
//! the way the host does (library publication, `cs sessions evidence put`),
//! then judge what the command prints, what it exits with, and whether it
//! wrote anything.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::{DateTime, Utc};
use cosmon_pilot_checkpoint::{
    CheckpointStore, EvidenceRef, LegacyEvidenceRef, PilotCheckpoint, CHECKPOINT_SCHEMA_V2,
};
use sha2::{Digest, Sha256};

const MISSION: &str = "task-20261129-a001";

struct World {
    tmp: tempfile::TempDir,
}

fn world() -> World {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("state")).expect("state");
    std::fs::create_dir_all(tmp.path().join("repo/.git")).expect("repo");
    World { tmp }
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn now() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(1_700_000_000, 0).expect("in range")
}

impl World {
    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn cs(&self, args: &[&str]) -> Output {
        Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/no-pilot-env.sh"
        ))
        .arg("env")
        .arg(env!("CARGO_BIN_EXE_cs"))
        .arg("--config")
        .arg(self.state())
        .args(args)
        .current_dir(self.tmp.path().join("repo"))
        .output()
        .expect("spawn cs")
    }

    fn verify(&self, extra: &[&str]) -> Output {
        let mut args = vec!["--json", "sessions", "checkpoint", "verify"];
        args.extend_from_slice(extra);
        self.cs(&args)
    }

    /// Admit `bytes` for `mission` through the shipped command; return the digest.
    fn admit(&self, mission: &str, bytes: &[u8]) -> String {
        let file = self.tmp.path().join(format!("blob-{}", sha(bytes)));
        std::fs::write(&file, bytes).expect("write blob");
        let put = self.cs(&[
            "sessions",
            "evidence",
            "put",
            "--mission",
            mission,
            file.to_str().unwrap(),
        ]);
        assert!(put.status.success(), "{}", stderr(&put));
        sha(bytes)
    }

    /// Publish a v2 checkpoint of `mission` citing `bytes`' digests.
    fn publish_v2(&self, mission: &str, id: &str, cited: &[&[u8]]) {
        let mut checkpoint = PilotCheckpoint::new(id, mission, "sess-a", 1, now()).expect("new");
        checkpoint.schema = CHECKPOINT_SCHEMA_V2.to_owned();
        checkpoint.evidence_refs = cited
            .iter()
            .map(|bytes| {
                EvidenceRef::new(sha256_of(bytes), bytes.len() as u64)
                    .expect("ref")
                    .into()
            })
            .collect();
        CheckpointStore::new(self.state())
            .publish(&checkpoint)
            .expect("publish");
    }

    fn publish_v1(&self, mission: &str, id: &str) {
        let mut checkpoint = PilotCheckpoint::new(id, mission, "sess-a", 1, now()).expect("new");
        checkpoint.evidence_refs = vec![LegacyEvidenceRef::new("docs/notes.md").into()];
        CheckpointStore::new(self.state())
            .publish(&checkpoint)
            .expect("publish");
    }

    fn blob(&self, digest: &str) -> PathBuf {
        let mut found = Vec::new();
        walk(&self.state(), &mut |path| {
            if path.file_name().is_some_and(|n| n == digest)
                && path.to_string_lossy().contains("/cas/")
            {
                found.push(path.to_path_buf());
            }
        });
        assert_eq!(found.len(), 1, "blob {digest}: {found:?}");
        found.remove(0)
    }

    /// Every file under the state root with its bytes, for a before/after comparison.
    fn tree(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(&self.state(), &mut |path| {
            out.insert(path.to_path_buf(), std::fs::read(path).expect("read"));
        });
        out
    }

    /// Every directory under the state root, so an empty directory created by
    /// the command shows up too.
    fn dirs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        fn go(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    out.push(path.clone());
                    go(&path, out);
                }
            }
        }
        go(&self.state(), &mut out);
        out.sort();
        out
    }
}

fn sha256_of(bytes: &[u8]) -> cosmon_core::cas::ContentHash {
    cosmon_core::cas::ContentHash::new(sha(bytes)).expect("digest")
}

fn walk(dir: &Path, visit: &mut dyn FnMut(&Path)) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            walk(&path, visit);
        } else {
            visit(&path);
        }
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn report(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exit code")
}

#[test]
fn a_complete_store_exits_zero_and_names_each_reference_readable() {
    let w = world();
    let blob: &[u8] = b"evidence one";
    w.admit(MISSION, blob);
    w.publish_v2(MISSION, "cp-1", &[blob]);
    w.publish_v2(MISSION, "cp-2", &[]);

    let out = w.verify(&[]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let r = report(&out);
    assert_eq!(r["outcome"], "verified");
    assert_eq!(r["failing"], serde_json::json!([]));
    let rows = r["checkpoints"].as_array().expect("array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["mission"], MISSION);
    assert_eq!(rows[0]["id"], "cp-1");
    assert_eq!(rows[0]["completeness"], "complete");
    assert_eq!(
        rows[0]["evidence"],
        serde_json::json!([{"sha256": sha(blob), "size": blob.len(), "status": "readable"}])
    );
    assert_eq!(rows[1]["id"], "cp-2");
    assert_eq!(rows[1]["completeness"], "none_cited");
}

#[test]
fn a_missing_blob_fails_and_the_report_names_the_checkpoint_and_status() {
    let w = world();
    let blob: &[u8] = b"will be lost";
    w.admit(MISSION, blob);
    w.publish_v2(MISSION, "cp-lost", &[blob]);
    std::fs::remove_file(w.blob(&sha(blob))).expect("lose blob");

    let out = w.verify(&[]);
    assert_eq!(code(&out), 1);
    let r = report(&out);
    assert_eq!(r["outcome"], "incomplete");
    assert_eq!(
        r["failing"],
        serde_json::json!([format!("{MISSION}/cp-lost")])
    );
    assert_eq!(r["checkpoints"][0]["completeness"], "incomplete");
    assert_eq!(r["checkpoints"][0]["evidence"][0]["status"], "missing");
    assert!(stderr(&out).contains("cp-lost"), "{}", stderr(&out));
}

#[test]
fn a_corrupt_blob_and_a_wrong_size_blob_are_mismatched() {
    let w = world();
    let corrupt: &[u8] = b"original bytes!";
    let short: &[u8] = b"a longer original";
    w.admit(MISSION, corrupt);
    w.admit(MISSION, short);
    w.publish_v2(MISSION, "cp-corrupt", &[corrupt]);
    w.publish_v2(MISSION, "cp-short", &[short]);
    // Same length, other bytes: the digest check must catch it.
    std::fs::write(w.blob(&sha(corrupt)), b"tampered bytes!").expect("corrupt");
    // Shorter: the length check must catch it.
    std::fs::write(w.blob(&sha(short)), b"short").expect("truncate");

    let out = w.verify(&[]);
    assert_eq!(code(&out), 1);
    let r = report(&out);
    let status_of = |id: &str| {
        r["checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .map(|row| row["evidence"][0]["status"].clone())
            .expect("checkpoint present")
    };
    assert_eq!(status_of("cp-corrupt"), "mismatched");
    assert_eq!(status_of("cp-short"), "mismatched");
    assert_eq!(r["failing"].as_array().unwrap().len(), 2);
}

#[test]
fn a_citation_the_mission_never_admitted_is_unknown() {
    let w = world();
    let admitted: &[u8] = b"admitted for the mission";
    w.admit(MISSION, admitted);
    // Cited, never admitted: dropping the admission record leaves the blob.
    let ghost: &[u8] = b"cited but never admitted";
    w.publish_v2(MISSION, "cp-ghost", &[admitted, ghost]);

    let out = w.verify(&[]);
    assert_eq!(code(&out), 1);
    let evidence = &report(&out)["checkpoints"][0]["evidence"];
    assert_eq!(evidence[0]["status"], "readable");
    assert_eq!(evidence[1]["status"], "unknown");
}

#[test]
fn a_v1_reference_is_unresolvable_and_fails_the_check() {
    let w = world();
    w.publish_v1(MISSION, "cp-v1");

    let out = w.verify(&[]);
    assert_eq!(code(&out), 1);
    let r = report(&out);
    assert_eq!(
        r["checkpoints"][0]["evidence"],
        serde_json::json!([{"status": "unresolvable"}])
    );
    assert_eq!(r["checkpoints"][0]["completeness"], "incomplete");
}

#[test]
fn missions_that_differ_only_by_case_are_resolved_each_in_its_own_custody() {
    let w = world();
    let lower = "task-20261129-ab01";
    let upper = "task-20261129-AB01";
    let blob: &[u8] = b"belongs to the lower-case mission only";
    w.admit(lower, blob);
    w.publish_v2(lower, "cp-lower", &[blob]);
    // The upper-case mission cites the same bytes without having admitted them.
    w.publish_v2(upper, "cp-upper", &[blob]);

    let out = w.verify(&[]);
    assert_eq!(code(&out), 1);
    let r = report(&out);
    let row = |id: &str| {
        r["checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .cloned()
            .expect("row")
    };
    assert_eq!(row("cp-lower")["mission"], lower);
    assert_eq!(row("cp-lower")["completeness"], "complete");
    assert_eq!(row("cp-upper")["mission"], upper);
    assert_eq!(row("cp-upper")["evidence"][0]["status"], "unknown");
    assert_eq!(
        r["failing"],
        serde_json::json!([format!("{upper}/cp-upper")])
    );

    // --mission selects exactly one of the two.
    let only_lower = w.verify(&["--mission", lower]);
    assert_eq!(code(&only_lower), 0, "{}", stderr(&only_lower));
    assert_eq!(
        report(&only_lower)["checkpoints"].as_array().unwrap().len(),
        1
    );
    let only_upper = w.verify(&["--mission", upper]);
    assert_eq!(code(&only_upper), 1);
}

#[test]
fn mission_scopes_the_walk_to_that_mission() {
    let w = world();
    let good = "task-20261129-a002";
    let bad = "task-20261129-a003";
    w.publish_v1(bad, "cp-bad");
    w.publish_v2(good, "cp-good", &[]);

    let scoped = w.verify(&["--mission", good]);
    assert_eq!(code(&scoped), 0, "{}", stderr(&scoped));
    let rows = report(&scoped)["checkpoints"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["id"], "cp-good");

    assert_eq!(
        code(&w.verify(&[])),
        1,
        "the unscoped walk sees the bad one"
    );
}

#[test]
fn an_empty_store_has_its_own_exit_code_and_message() {
    let w = world();
    let out = w.verify(&[]);
    assert_eq!(code(&out), 2);
    assert_eq!(report(&out)["outcome"], "empty");
    assert!(stderr(&out).contains("no checkpoint"), "{}", stderr(&out));

    // A mission with nothing stored is empty too, not a success.
    w.publish_v2(MISSION, "cp-1", &[]);
    let none = w.verify(&["--mission", "task-20261129-ffff"]);
    assert_eq!(code(&none), 2);
    assert_eq!(code(&w.verify(&[])), 0);
}

#[test]
fn an_unreadable_store_is_custody_unavailable_not_a_status() {
    let w = world();
    let blob: &[u8] = b"fine";
    w.admit(MISSION, blob);
    w.publish_v2(MISSION, "cp-1", &[blob]);
    // A record that is not a checkpoint: the store cannot be read.
    let dir = w.state().join("pilot/checkpoints").join(MISSION);
    std::fs::write(dir.join("cp-broken.json"), b"{not json").expect("plant");

    let out = w.verify(&[]);
    assert_eq!(code(&out), 3);
    let r = report(&out);
    assert_eq!(r["outcome"], "custody_unavailable");
    assert_eq!(r["checkpoints"], serde_json::json!([]), "no partial list");
    assert!(r["error"].is_string());
    assert!(
        stderr(&out).contains("custody_unavailable"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn verify_writes_nothing() {
    let w = world();
    let blob: &[u8] = b"read-only please";
    w.admit(MISSION, blob);
    w.publish_v2(MISSION, "cp-1", &[blob]);
    w.publish_v1(MISSION, "cp-2");
    let (files, dirs) = (w.tree(), w.dirs());

    for args in [&[][..], &["--mission", MISSION][..]] {
        assert_eq!(code(&w.verify(args)), 1);
    }
    assert_eq!(w.tree(), files, "no file created, changed or removed");
    assert_eq!(w.dirs(), dirs, "no directory created");

    // A store that does not exist stays nonexistent.
    let bare = world();
    std::fs::remove_dir_all(bare.state()).expect("remove state");
    assert_eq!(code(&bare.verify(&[])), 2);
    assert!(
        !bare.state().exists(),
        "verify must not create the state root"
    );
}

#[test]
fn the_text_report_names_each_checkpoint_and_status() {
    let w = world();
    let blob: &[u8] = b"text view";
    w.admit(MISSION, blob);
    w.publish_v2(MISSION, "cp-text", &[blob]);
    w.publish_v1(MISSION, "cp-old");

    let out = w.cs(&["sessions", "checkpoint", "verify"]);
    assert_eq!(code(&out), 1);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains(&format!("{MISSION}  cp-text  complete")),
        "{text}"
    );
    assert!(
        text.contains(&format!("{MISSION}  cp-old  incomplete")),
        "{text}"
    );
    assert!(
        text.contains(&format!("readable      {}", sha(blob))),
        "{text}"
    );
    assert!(text.contains("unresolvable"), "{text}");
    assert!(text.contains("incomplete: 1 of 2"), "{text}");
}

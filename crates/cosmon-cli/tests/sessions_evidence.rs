// SPDX-License-Identifier: AGPL-3.0-only

//! `cs sessions evidence put|get` through the real binary (issue #212, W7c).
//!
//! The verbs are the host-local counterparts of S-EVPUT and S-EVGET: the host
//! reads a host file, on the host, and admits it for one mission; the
//! reference it prints is what a v2 checkpoint cites. The tests check what a
//! user of the verbs sees, not how the store keeps it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

const MISSION: &str = "task-20261128-e4d0";
const OTHER_MISSION: &str = "task-20261128-e4d1";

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

impl World {
    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn cs(&self, json: bool, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
        cmd.current_dir(self.tmp.path().join("repo"))
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .arg("--config")
            .arg(self.state());
        if json {
            cmd.arg("--json");
        }
        cmd.arg("sessions").args(args);
        cmd.output().expect("spawn cs")
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.tmp.path().join(name);
        std::fs::write(&path, bytes).expect("write file");
        path
    }

    fn put(&self, mission: &str, file: &Path) -> Output {
        self.cs(
            true,
            &[
                "evidence",
                "put",
                "--mission",
                mission,
                file.to_str().unwrap(),
            ],
        )
    }

    fn get(&self, mission: &str, digest: &str) -> Output {
        self.cs(false, &["evidence", "get", "--mission", mission, digest])
    }

    /// The only blob file named `digest` under the state root.
    fn blob(&self, digest: &str) -> PathBuf {
        fn find(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    find(&path, name, out);
                } else if path.file_name().is_some_and(|n| n == name) {
                    out.push(path);
                }
            }
        }
        let mut found = Vec::new();
        find(&self.tmp.path().join("state"), digest, &mut found);
        found.retain(|path| path.to_string_lossy().contains("/cas/"));
        assert_eq!(found.len(), 1, "blob {digest}: {found:?}");
        found.remove(0)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_file_is_admitted_with_a_reference_and_read_back_byte_for_byte() {
    let w = world();
    let bytes = b"the cursor is a byte offset\n\0binary tail";
    let put = w.put(MISSION, &w.file("notes.bin", bytes));
    assert!(put.status.success(), "{}", stderr(&put));
    let reference: serde_json::Value = serde_json::from_str(stdout(&put).trim()).expect("json");
    assert_eq!(reference["sha256"], sha(bytes));
    assert_eq!(reference["size"], bytes.len());
    assert_eq!(reference["mission"], MISSION);

    let got = w.get(MISSION, &sha(bytes));
    assert!(got.status.success(), "{}", stderr(&got));
    assert_eq!(got.stdout, bytes);

    let out = w.tmp.path().join("copy.bin");
    let written = w.cs(
        false,
        &[
            "evidence",
            "get",
            "--mission",
            MISSION,
            &sha(bytes),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(written.status.success(), "{}", stderr(&written));
    assert_eq!(std::fs::read(&out).unwrap(), bytes);
    let again = w.cs(
        false,
        &[
            "evidence",
            "get",
            "--mission",
            MISSION,
            &sha(bytes),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(
        !again.status.success(),
        "an existing --out is never overwritten"
    );
}

#[test]
fn admitting_the_same_file_again_succeeds_with_the_same_reference() {
    let w = world();
    let file = w.file("a.txt", b"same bytes");
    let first = w.put(MISSION, &file);
    let second = w.put(MISSION, &file);
    assert!(first.status.success() && second.status.success());
    assert_eq!(stdout(&first), stdout(&second));
}

#[test]
fn evidence_admitted_for_one_mission_is_not_readable_for_another() {
    let w = world();
    let bytes = b"mission one only";
    assert!(w.put(MISSION, &w.file("a.txt", bytes)).status.success());
    let got = w.get(OTHER_MISSION, &sha(bytes));
    assert!(!got.status.success());
    assert!(got.stdout.is_empty(), "no bytes on a refusal");
    assert!(stderr(&got).contains("never admitted"), "{}", stderr(&got));
    let random = w.get(MISSION, &sha(b"nobody uploaded this"));
    assert_eq!(stderr(&random).contains("never admitted"), true);
}

#[test]
fn a_digest_is_parsed_not_normalised() {
    let w = world();
    let bytes = b"digest spelling";
    assert!(w.put(MISSION, &w.file("a.txt", bytes)).status.success());
    for bad in [
        sha(bytes).to_uppercase(),
        sha(bytes)[..63].to_owned(),
        "../x".to_owned(),
    ] {
        let got = w.get(MISSION, &bad);
        assert!(!got.status.success(), "{bad}");
        assert!(got.stdout.is_empty());
    }
}

#[test]
fn an_empty_or_oversized_file_is_refused_and_nothing_is_admitted() {
    let w = world();
    let empty = w.put(MISSION, &w.file("empty", b""));
    assert!(!empty.status.success());
    let big = vec![b'x'; 1_048_577];
    let over = w.put(MISSION, &w.file("big", &big));
    assert!(!over.status.success());
    assert!(stderr(&over).contains("1048576"), "{}", stderr(&over));
    assert!(!w.get(MISSION, &sha(&big)).status.success());
    let largest = vec![b'y'; 1_048_576];
    assert!(w.put(MISSION, &w.file("max", &largest)).status.success());
}

#[test]
fn a_missing_file_is_a_refusal() {
    let w = world();
    let absent = w.tmp.path().join("absent");
    let put = w.put(MISSION, &absent);
    assert!(!put.status.success());
    assert!(stderr(&put).contains("could not read"), "{}", stderr(&put));
}

#[test]
fn corrupt_bytes_are_refused_and_uploading_again_repairs_them() {
    let w = world();
    let bytes = b"original evidence";
    let file = w.file("a.txt", bytes);
    assert!(w.put(MISSION, &file).status.success());
    let blob = w.blob(&sha(bytes));
    std::fs::write(&blob, b"swapped evidence").unwrap();
    let corrupt = w.get(MISSION, &sha(bytes));
    assert!(!corrupt.status.success());
    assert!(corrupt.stdout.is_empty(), "corrupt bytes are never sent");
    assert!(stderr(&corrupt).contains("corrupt"), "{}", stderr(&corrupt));

    assert!(w.put(MISSION, &file).status.success());
    assert_eq!(w.get(MISSION, &sha(bytes)).stdout, bytes);

    std::fs::remove_file(&blob).unwrap();
    let gone = w.get(MISSION, &sha(bytes));
    assert!(!gone.status.success());
    assert!(stderr(&gone).contains("gone"), "{}", stderr(&gone));
}

// SPDX-License-Identifier: AGPL-3.0-only

//! `cs sessions` end to end — the M5 acceptance walk, through the real binary.
//!
//! The unit tests beside the module pin the naming rules. What they cannot pin
//! is the mission's own acceptance clause, which is about a *route*: an
//! operator must be able to find a session, sit beside it, talk to it, hand
//! over from it and take the controls, using nothing but the CLI. So this file
//! walks it, in order, against a fixture provider tree it owns.
//!
//! Three properties are asserted along the way, because each is a mission
//! falsifier rather than a nicety:
//!
//! - **exact selection** — a selector that matches nothing prints the ones that
//!   do exist and exits non-zero; it never falls back to "the most recent";
//! - **at-least-once, consume-once** — an envelope read is gone on the next
//!   read, and only because it was read;
//! - **the three verdicts** — `drift` exits 0 / 1 / 2, and a missing checkpoint
//!   is 2, never 0.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use cosmon_minisign_testkit::Operator;

const MISSION: &str = "task-20260731-e4d0";
const CODEX_NATIVE: &str = "0198cccc-2222-4000-8000-000000000001";
const CLAUDE_NATIVE: &str = "4940f28e-0000-4000-8000-000000000001";

/// The fixture world: a state root, a repository, and a provider tree holding
/// one Codex rollout whose `cwd` is that repository.
struct World {
    _tmp: tempfile::TempDir,
    state: PathBuf,
    repo: PathBuf,
    codex_root: PathBuf,
    claude_root: PathBuf,
    /// The human at the keyboard. A transfer is their signature, so the walk
    /// needs one to sign with — see `tests/takeover_unforgeable.rs`.
    operator: Operator,
    pubkey: PathBuf,
}

fn world() -> World {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = tmp.path().join("state");
    let repo = tmp.path().join("repo");
    let codex_root = tmp.path().join("codex");
    let claude_root = tmp.path().join("claude");
    std::fs::create_dir_all(&state).expect("state");
    std::fs::create_dir_all(repo.join(".git")).expect("repo");
    std::fs::create_dir_all(&claude_root).expect("claude root");

    let day = codex_root.join("2026").join("08").join("03");
    std::fs::create_dir_all(&day).expect("codex day");
    let meta = serde_json::json!({
        "timestamp": "2026-08-03T10:00:00.000Z",
        "type": "session_meta",
        "payload": { "session_id": CODEX_NATIVE, "cwd": repo.display().to_string() },
    });
    let turn = serde_json::json!({
        "timestamp": "2026-08-03T10:00:05.000Z",
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "hello" },
    });
    std::fs::write(
        day.join(format!("rollout-2026-08-03T10-00-00-{CODEX_NATIVE}.jsonl")),
        format!("{meta}\n{turn}\n"),
    )
    .expect("write rollout");

    let operator = Operator::from_seed(11);
    let pubkey = state.join("..").join("takeover.pub");
    std::fs::write(&pubkey, operator.public_key_file()).expect("pin the operator key");

    World {
        _tmp: tmp,
        state,
        repo,
        codex_root,
        claude_root,
        operator,
        pubkey,
    }
}

impl World {
    /// `cs --config <state> sessions …`, with the provider roots pointed at the
    /// fixture so the test never reads the developer's own sessions.
    fn cs(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
        cmd.current_dir(&self.repo)
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env("COSMON_SESSIONS_CODEX_ROOT", &self.codex_root)
            .env("COSMON_SESSIONS_CLAUDE_ROOT", &self.claude_root)
            .env("COSMON_TAKEOVER_PUBKEY", &self.pubkey)
            .arg("--config")
            .arg(&self.state)
            .arg("sessions")
            .args(args);
        cmd.output().expect("spawn cs")
    }

    /// Play the operator: print the challenge for a transfer, sign it, and
    /// return the path of the detached signature.
    fn sign_takeover(&self, request_id: &str) -> PathBuf {
        let challenge = ok(
            &self.cs(&[
                "takeover",
                "challenge",
                "--mission",
                MISSION,
                "--request",
                request_id,
                "--by",
                "test-operator",
            ]),
            "takeover challenge",
        );
        let path = self.repo.join("takeover.minisig");
        std::fs::write(&path, self.operator.sign(challenge.as_bytes())).expect("write signature");
        path
    }

    /// Same, with the global `--json` flag ahead of the verb.
    fn cs_json(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
        cmd.current_dir(&self.repo)
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env("COSMON_SESSIONS_CODEX_ROOT", &self.codex_root)
            .env("COSMON_SESSIONS_CLAUDE_ROOT", &self.claude_root)
            .env("COSMON_TAKEOVER_PUBKEY", &self.pubkey)
            .arg("--config")
            .arg(&self.state)
            .arg("--json")
            .arg("sessions")
            .args(args);
        cmd.output().expect("spawn cs")
    }

    fn cs_json_without_trust_root(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
        cmd.current_dir(&self.repo)
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env_remove("COSMON_TAKEOVER_PUBKEY")
            .env("COSMON_SESSIONS_CODEX_ROOT", &self.codex_root)
            .env("COSMON_SESSIONS_CLAUDE_ROOT", &self.claude_root)
            .arg("--config")
            .arg(&self.state)
            .arg("--json")
            .arg("sessions")
            .args(args);
        cmd.output().expect("spawn cs without trust root")
    }

    /// Run `cs sessions` with stdin attached, for the documented `--from-file
    /// -` boundary rather than a parser-only approximation.
    fn cs_with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
        cmd.current_dir(&self.repo)
            .env_remove("COSMON_PARENT_MOL_ID")
            .env_remove("COSMON_MOL_DIR")
            .env("COSMON_SESSIONS_CODEX_ROOT", &self.codex_root)
            .env("COSMON_SESSIONS_CLAUDE_ROOT", &self.claude_root)
            .env("COSMON_TAKEOVER_PUBKEY", &self.pubkey)
            .arg("--config")
            .arg(&self.state)
            .arg("sessions")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn cs with stdin");
        child
            .stdin
            .as_mut()
            .expect("stdin pipe")
            .write_all(input.as_bytes())
            .expect("write checkpoint draft");
        child.wait_with_output().expect("collect cs output")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("stdout is utf8")
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).expect("stderr is utf8")
}

fn ok(out: &Output, what: &str) -> String {
    assert!(
        out.status.success(),
        "{what} failed ({:?}):\n{}\n{}",
        out.status.code(),
        stdout(out),
        stderr(out),
    );
    stdout(out)
}

fn json_lines(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not json: {l} ({e})")))
        .collect()
}

fn grant_holder(w: &World, session: &str) {
    let requested = ok(
        &w.cs(&[
            "takeover",
            "request",
            "--mission",
            MISSION,
            "--from",
            session,
            "--reason",
            "test holder",
        ]),
        "request holder lease",
    );
    let request_id = requested
        .split_whitespace()
        .nth(1)
        .expect("request id")
        .to_owned();
    let attestation = w.sign_takeover(&request_id);
    ok(
        &w.cs(&[
            "takeover",
            "grant",
            "--mission",
            MISSION,
            "--request",
            &request_id,
            "--by",
            "test-operator",
            "--attestation",
            &attestation.display().to_string(),
        ]),
        "grant holder lease",
    );
}

fn checkpoint_count(w: &World) -> usize {
    let path = w.state.join("pilot/checkpoints").join(MISSION);
    std::fs::read_dir(path).map_or(0, |entries| entries.count())
}

#[test]
fn checkpoint_draft_admission_is_real_cli_boundary_and_never_writes_on_refusal() {
    let w = world();
    grant_holder(&w, "sess-codex");
    let valid = r#"{
        "schema":"cosmon.checkpoint-draft/v1",
        "scope":{"includes":["contract"]},
        "hypotheses":[{
            "id":"h1","subject":"build","stance":"affirm","statement":"build is reproducible",
            "evidence":[{"locator":"artifact/build-log","digest":"pinned-build-log"}]
        }],
        "evidence":[{"locator":"artifact/contract","digest":"pinned-contract"}],
        "completed_actions":[],"intended_next_actions":[],"risks":[],"unresolved_questions":[]
    }"#;
    let file = w.repo.join("draft.json");
    std::fs::write(&file, valid).expect("write draft file");
    let file_path = file.display().to_string();

    ok(
        &w.cs(&[
            "checkpoint",
            "publish",
            "--mission",
            MISSION,
            "--session",
            "sess-codex",
            "--from-file",
            &file_path,
        ]),
        "publish draft file",
    );
    ok(
        &w.cs_with_stdin(
            &[
                "checkpoint",
                "publish",
                "--mission",
                MISSION,
                "--session",
                "sess-codex",
                "--from-file",
                "-",
            ],
            valid,
        ),
        "publish draft stdin",
    );
    let admitted = checkpoint_count(&w);
    assert_eq!(admitted, 2, "file and stdin each publish one record");

    let args = [
        "checkpoint",
        "show",
        "--mission",
        MISSION,
        "--session",
        "sess-codex",
    ];
    let shown = ok(&w.cs(&args), "render legacy draft citations");
    assert!(shown.contains("  evidence  artifact/contract\n"), "{shown}");
    assert!(
        shown.contains("  holds     [build] affirm build is reproducible ← artifact/build-log\n"),
        "{shown}"
    );
    let shown = ok(&w.cs_json(&args), "read stored draft citations");
    let record: serde_json::Value = serde_json::from_str(&shown).expect("checkpoint JSON");
    assert_eq!(record["evidence_refs"][0]["digest"], "pinned-contract");
    assert_eq!(
        record["current_hypotheses"][0]["evidence"][0]["digest"],
        "pinned-build-log"
    );

    for (name, draft) in [
        ("schema", r#"{"schema":"cosmon.checkpoint-draft/v2"}"#),
        (
            "intruder",
            r#"{"schema":"cosmon.checkpoint-draft/v1","intruder":true}"#,
        ),
        (
            "id",
            r#"{"schema":"cosmon.checkpoint-draft/v1","id":"forged"}"#,
        ),
        (
            "mission_id",
            r#"{"schema":"cosmon.checkpoint-draft/v1","mission_id":"forged"}"#,
        ),
        (
            "session_id",
            r#"{"schema":"cosmon.checkpoint-draft/v1","session_id":"forged"}"#,
        ),
        (
            "lease_epoch",
            r#"{"schema":"cosmon.checkpoint-draft/v1","lease_epoch":99}"#,
        ),
        (
            "created_at",
            r#"{"schema":"cosmon.checkpoint-draft/v1","created_at":"2026-01-01T00:00:00Z"}"#,
        ),
    ] {
        let out = w.cs_with_stdin(
            &[
                "checkpoint",
                "publish",
                "--mission",
                MISSION,
                "--session",
                "sess-codex",
                "--from-file",
                "-",
            ],
            draft,
        );
        assert!(!out.status.success(), "{name} must be refused");
        let text = format!("{}{}", stdout(&out), stderr(&out));
        assert!(
            text.contains(name),
            "{name} refusal must name the field: {text}"
        );
        assert_eq!(checkpoint_count(&w), admitted, "{name} wrote a record");
    }

    for args in [
        vec!["--epoch", "1"],
        vec!["--id", "forged"],
        vec!["--include", "scope"],
        vec!["--exclude", "scope"],
        vec!["--hypothesis", "x=yes"],
        vec!["--next", "x=yes"],
        vec!["--done", "done"],
        vec!["--risk", "risk"],
        vec!["--question", "question"],
        vec!["--evidence", "x=file"],
        vec!["--checkpoint-evidence", "file"],
    ] {
        let mut command = vec![
            "checkpoint",
            "publish",
            "--mission",
            MISSION,
            "--session",
            "sess-codex",
            "--from-file",
            &file_path,
        ];
        command.extend(args);
        let out = w.cs(&command);
        assert!(!out.status.success(), "conflict {command:?} must fail");
        assert_eq!(checkpoint_count(&w), admitted, "conflict wrote a record");
    }

    // The ledger still has a grant, but removing its trust root makes it
    // unverifiable. That is a typed absence, never a fallback to a publication.
    std::fs::remove_file(&w.pubkey).expect("remove trust root");
    let selected = json_lines(&ok(
        &w.cs_json_without_trust_root(&["checkpoint", "show", "--mission", MISSION, "--of-holder"]),
        "unverifiable ledger holder selection",
    ));
    assert_eq!(selected[0]["checkpoint"], serde_json::Value::Null);
    assert_eq!(selected[0]["selected_by"]["kind"], "verified_lease_holder");
    assert_eq!(
        selected[0]["selected_by"]["holder_session"],
        serde_json::Value::Null
    );
    assert_eq!(selected[0]["selected_by"]["epoch"], serde_json::Value::Null);
}

/// Discovery keys on the provider's own id, and the selector it prints is the
/// one `show` accepts back — the round trip an operator actually performs by
/// copy-paste.
#[test]
fn a_stored_v2_checkpoint_displays_sha256_in_local_show() {
    let w = world();
    let dir = w.state.join("pilot/checkpoints").join(MISSION);
    std::fs::create_dir_all(&dir).expect("create checkpoint directory");
    let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let reference = serde_json::json!({"sha256": hash, "size": 3});
    let checkpoint = serde_json::json!({
        "schema": "cosmon.checkpoint/v2", "id": "cp-content", "mission_id": MISSION,
        "session_id": "sess-codex", "lease_epoch": 1, "created_at": "2026-11-28T12:00:00Z",
        "evidence_refs": [reference],
        "current_hypotheses": [{
            "id": "h1", "subject": "build", "stance": "affirm", "statement": "built",
            "evidence": [reference]
        }]
    });
    std::fs::write(dir.join("cp-content.json"), checkpoint.to_string()).expect("store v2 record");

    let shown = ok(
        &w.cs(&[
            "checkpoint",
            "show",
            "--mission",
            MISSION,
            "--id",
            "cp-content",
        ]),
        "show v2 checkpoint",
    );
    assert!(shown.contains(&format!("  evidence  {hash}\n")), "{shown}");
    assert!(
        shown.contains(&format!("  holds     [build] affirm built ← {hash}\n")),
        "{shown}"
    );
}

#[test]
fn discover_then_show_round_trips_through_the_canonical_selector() {
    let w = world();
    let rows = json_lines(&ok(&w.cs_json(&["discover"]), "discover"));
    assert_eq!(rows.len(), 1, "one fixture rollout, one session: {rows:?}");
    let selector = rows[0]["selector"].as_str().expect("selector").to_owned();
    assert_eq!(selector, format!("codex:{CODEX_NATIVE}"));
    assert_eq!(
        rows[0]["repo_kind"].as_str(),
        Some("checkout"),
        "the fixture repo is a canonical checkout, not a worktree"
    );

    let shown = json_lines(&ok(&w.cs_json(&["show", &selector]), "show"));
    assert_eq!(shown[0]["selector"].as_str(), Some(selector.as_str()));
    // The log was read, and reading it produced normalised events — with no
    // conversation content anywhere in the output.
    assert!(
        shown[0]["event_counts"]["user_message"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{:?}",
        shown[0]["event_counts"]
    );
    assert!(
        !stdout(&w.cs_json(&["show", &selector])).contains("hello"),
        "the cockpit must never print conversation content"
    );
    // Claude publishes no proactive quota reading; absence must render as
    // unknown rather than as fine (ADR-168 trace A).
    let human = ok(&w.cs(&["show", &selector]), "show (human)");
    assert!(human.contains("quota"), "{human}");
}

/// A selector that names nothing is refused *with the candidates*, and a
/// malformed one is refused with the shape. Neither ever picks a session.
#[test]
fn an_unresolvable_selector_offers_candidates_and_refuses() {
    let w = world();

    let miss = w.cs(&["show", "codex:does-not-exist"]);
    assert!(!miss.status.success(), "an unknown id must not succeed");
    let text = format!("{}{}", stdout(&miss), stderr(&miss));
    assert!(text.contains("no session codex:does-not-exist"), "{text}");
    assert!(
        text.contains(CODEX_NATIVE),
        "the refusal must offer the id that does exist: {text}"
    );

    let malformed = w.cs(&["show", "not-a-selector"]);
    assert!(!malformed.status.success());
    let text = format!("{}{}", stdout(&malformed), stderr(&malformed));
    assert!(text.contains("<provider>:<native-session-id>"), "{text}");
}

/// The full operator walk: two pilots attach, see each other, exchange one
/// traced envelope, checkpoint, and hand the controls over.
#[test]
fn the_operator_walk_runs_end_to_end() {
    let w = world();

    // A holder-scoped read is always one JSON wrapper. Before a verified lease
    // exists it reports typed absence rather than choosing a checkpoint by
    // filename, publication time, or session.
    let absent = json_lines(&ok(
        &w.cs_json(&["checkpoint", "show", "--mission", MISSION, "--of-holder"]),
        "holder checkpoint with no lease",
    ));
    assert_eq!(absent.len(), 1);
    assert_eq!(absent[0]["checkpoint"], serde_json::Value::Null);
    assert_eq!(absent[0]["selected_by"]["kind"], "verified_lease_holder");
    assert_eq!(
        absent[0]["selected_by"]["holder_session"],
        serde_json::Value::Null
    );
    assert_eq!(absent[0]["selected_by"]["epoch"], serde_json::Value::Null);

    // ── attach: a primary and a co-pilot that follows it ────────────────
    ok(
        &w.cs(&[
            "attach",
            "--session",
            "sess-claude",
            "--provider",
            "claude",
            "--native-session-id",
            CLAUDE_NATIVE,
            "--role",
            "copilot",
            "--capability",
            "observe",
        ]),
        "attach claude",
    );
    let attached = ok(
        &w.cs(&[
            "attach",
            "--session",
            "sess-codex",
            "--as",
            &format!("codex:{CODEX_NATIVE}"),
            "--role",
            "copilot",
            "--follow",
            "sess-claude",
        ]),
        "attach codex",
    );
    assert!(attached.contains("following sess-claude"), "{attached}");

    // ── list / peers: presence is reciprocal, and says which way ────────
    let listed = json_lines(&ok(&w.cs_json(&["list"]), "list"));
    assert_eq!(listed.len(), 2, "{listed:?}");
    let peers = ok(&w.cs(&["peers", "--session", "sess-claude"]), "peers");
    assert!(peers.contains("follows-me"), "{peers}");
    assert!(peers.contains("self"), "{peers}");

    // A pilot may be addressed by the selector it advertises.
    let by_selector = ok(
        &w.cs(&[
            "send",
            "--to",
            &format!("claude:{CLAUDE_NATIVE}"),
            "--from",
            "sess-codex",
            "--message",
            "that evidence ref is circular",
        ]),
        "send",
    );
    assert!(by_selector.contains("sess-claude"), "{by_selector}");

    // ── inbox: at-least-once delivery, consume-once semantics ───────────
    let peeked = json_lines(&ok(
        &w.cs_json(&["inbox", "--session", "sess-claude", "--peek"]),
        "inbox --peek",
    ));
    assert_eq!(peeked.len(), 1, "{peeked:?}");
    assert_eq!(
        peeked[0]["body"].as_str(),
        Some("that evidence ref is circular")
    );
    // Peeking consumed nothing…
    let read = json_lines(&ok(
        &w.cs_json(&["inbox", "--session", "sess-claude"]),
        "inbox",
    ));
    assert_eq!(read.len(), 1, "a peek must not consume: {read:?}");
    // …and reading consumed exactly once.
    let again = json_lines(&ok(
        &w.cs_json(&["inbox", "--session", "sess-claude"]),
        "inbox again",
    ));
    assert!(again.is_empty(), "read twice: {again:?}");

    // ── checkpoints: two pilots, opposite intentions on one subject ─────
    ok(
        &w.cs(&[
            "checkpoint",
            "publish",
            "--mission",
            MISSION,
            "--session",
            "sess-claude",
            "--id",
            "cp-claude-1",
            "--include",
            "the cockpit",
            "--next",
            "merge-strategy:affirm=merge once the gates are green",
            "--evidence",
            "merge-strategy=docs/adr/168.md",
            "--checkpoint-evidence",
            "artifact/gate-receipt#pinned-gates",
        ]),
        "checkpoint publish (claude)",
    );
    ok(
        &w.cs(&[
            "checkpoint",
            "publish",
            "--mission",
            MISSION,
            "--session",
            "sess-codex",
            "--id",
            "cp-codex-1",
            "--include",
            "the cockpit",
            "--next",
            "merge-strategy:deny=merge once the gates are green",
            "--evidence",
            "merge-strategy=docs/adr/168.md",
        ]),
        "checkpoint publish (codex)",
    );
    let published = json_lines(&ok(
        &w.cs_json(&["checkpoint", "list", "--mission", MISSION]),
        "checkpoint list",
    ));
    assert_eq!(published.len(), 2, "{published:?}");
    let primary = published
        .iter()
        .find(|record| record["id"] == "cp-claude-1")
        .expect("primary checkpoint");
    assert_eq!(
        primary["evidence_refs"],
        serde_json::json!([{"locator":"artifact/gate-receipt","digest":"pinned-gates"}])
    );

    // ── drift: a decidable contradiction is exit 1, with both sides cited
    let drift = w.cs(&["drift", "sess-claude", "sess-codex", "--mission", MISSION]);
    assert_eq!(
        drift.status.code(),
        Some(1),
        "opposite stances on one subject must be a FINDING:\n{}",
        stdout(&drift)
    );
    let text = stdout(&drift);
    assert!(text.contains("Finding"), "{text}");
    assert!(text.contains("merge once the gates are green"), "{text}");

    assert_eq!(
        text,
        concat!(
            "Finding — 2 record(s) comparing sess-claude and sess-codex on task-20260731-e4d0\n",
            "  [scope_agreement] both checkpoints declare the same perimeter (1 included, 0 excluded)\n",
            "  [contradictory_intent] intent claims on \"merge-strategy\" hold opposite stances (Affirm vs Deny)\n",
            "      A: merge once the gates are green\n",
            "      B: merge once the gates are green\n",
        )
    );

    // A pilot that never published is INCONCLUSIVE — never agreement.
    let unknown = w.cs(&["drift", "sess-claude", "sess-nobody", "--mission", MISSION]);
    assert_eq!(
        unknown.status.code(),
        Some(2),
        "a missing checkpoint is not agreement:\n{}",
        stdout(&unknown)
    );

    // ── takeover: ask, grant, and the epoch that refuses the old holder ─
    let requested = ok(
        &w.cs(&[
            "takeover",
            "request",
            "--mission",
            MISSION,
            "--from",
            "sess-codex",
            "--reason",
            "the primary is out of quota",
        ]),
        "takeover request",
    );
    let request_id = requested
        .split_whitespace()
        .nth(1)
        .expect("request id in output")
        .to_owned();
    // The ask alone confers nothing.
    let before = w.cs(&[
        "takeover",
        "check",
        "--mission",
        MISSION,
        "--session",
        "sess-codex",
        "--epoch",
        "1",
    ]);
    assert_eq!(before.status.code(), Some(1), "{}", stdout(&before));

    // The grant is the operator's signature over this exact transfer — the
    // one gesture the beneficiary cannot produce for itself (F1).
    let attestation = w.sign_takeover(&request_id);
    ok(
        &w.cs(&[
            "takeover",
            "grant",
            "--mission",
            MISSION,
            "--request",
            &request_id,
            "--by",
            "test-operator",
            "--attestation",
            &attestation.display().to_string(),
        ]),
        "takeover grant",
    );
    let after = w.cs(&[
        "takeover",
        "check",
        "--mission",
        MISSION,
        "--session",
        "sess-codex",
        "--epoch",
        "1",
    ]);
    assert_eq!(
        after.status.code(),
        Some(0),
        "the granted holder may pilot at its epoch:\n{}",
        stdout(&after)
    );
    // The seat follows the ledger, not the claim: the pilot that was never
    // granted anything cannot take the primary seat.
    let usurp = w.cs(&[
        "attach",
        "--session",
        "sess-claude",
        "--role",
        "primary",
        "--mission",
        MISSION,
        "--epoch",
        "1",
    ]);
    assert!(
        !usurp.status.success(),
        "a session with no lease must not seat itself as primary"
    );
    ok(
        &w.cs(&[
            "attach",
            "--session",
            "sess-codex",
            "--role",
            "primary",
            "--mission",
            MISSION,
            "--epoch",
            "1",
        ]),
        "attach as the granted primary",
    );

    // Existing inline publications recorded epoch zero, so the new strict
    // selector must not silently pick one after a lease appears.
    let no_match = json_lines(&ok(
        &w.cs_json(&["checkpoint", "show", "--mission", MISSION, "--of-holder"]),
        "holder checkpoint with no exact epoch",
    ));
    assert_eq!(no_match[0]["checkpoint"], serde_json::Value::Null);
    assert_eq!(no_match[0]["selected_by"]["holder_session"], "sess-codex");
    assert_eq!(no_match[0]["selected_by"]["epoch"], 1);

    let draft = w.repo.join("checkpoint-draft.json");
    std::fs::write(
        &draft,
        r#"{"schema":"cosmon.checkpoint-draft/v1","scope":{"includes":["the cockpit"]},"hypotheses":[],"evidence":[],"completed_actions":["verified lease"],"intended_next_actions":[],"risks":[],"unresolved_questions":[]}"#,
    )
    .expect("write checkpoint draft");
    let draft_path = draft.display().to_string();
    let published = json_lines(&ok(
        &w.cs_json(&[
            "checkpoint",
            "publish",
            "--mission",
            MISSION,
            "--session",
            "sess-codex",
            "--from-file",
            &draft_path,
        ]),
        "publish holder draft",
    ));
    let holder_id = published[0]["id"]
        .as_str()
        .expect("checkpoint id")
        .to_owned();

    // A later co-pilot checkpoint is deliberately irrelevant to the holder
    // selector; only the exact session-and-epoch pair is admissible.
    ok(
        &w.cs(&[
            "checkpoint",
            "publish",
            "--mission",
            MISSION,
            "--session",
            "sess-claude",
            "--id",
            "later-copilot",
            "--done",
            "later but not holder",
        ]),
        "later copilot checkpoint",
    );
    let selected = json_lines(&ok(
        &w.cs_json(&["checkpoint", "show", "--mission", MISSION, "--of-holder"]),
        "exact holder checkpoint",
    ));
    assert_eq!(selected[0]["checkpoint"]["id"], holder_id);
    assert_eq!(selected[0]["selected_by"]["holder_session"], "sess-codex");
    assert_eq!(selected[0]["selected_by"]["epoch"], 1);
}

/// A grant seats nobody by itself, and `takeover check` must say so.
///
/// The M8 relève exercise found this the expensive way. `check` takes the
/// epoch from its `--flag` — what the caller *asserts* — while a lifecycle
/// verb takes it from the pilot's presence snapshot — what the seat *records*.
/// The real Codex successor was told `granted`, believed it had the controls,
/// and reported so; its snapshot still said `role: copilot`, so it presented
/// no authority at all and its first real gesture would have been refused.
///
/// A confirmation that is right about the ledger and wrong about the gesture
/// is worse than none, because a relève consults it at the one moment nobody
/// can afford to re-check by hand.
#[test]
fn a_granted_session_that_has_not_taken_the_seat_is_told_so() {
    let w = world();
    let requested = ok(
        &w.cs(&[
            "takeover",
            "request",
            "--mission",
            MISSION,
            "--from",
            "sess-codex",
            "--reason",
            "the primary is out of quota",
        ]),
        "takeover request",
    );
    let request_id = requested
        .split_whitespace()
        .nth(1)
        .expect("request id in output")
        .to_owned();
    let attestation = w.sign_takeover(&request_id);
    ok(
        &w.cs(&[
            "takeover",
            "grant",
            "--mission",
            MISSION,
            "--request",
            &request_id,
            "--by",
            "test-operator",
            "--attestation",
            &attestation.display().to_string(),
        ]),
        "takeover grant",
    );

    // Granted by the ledger, seated by nothing.
    let granted_unseated = w.cs(&[
        "takeover",
        "check",
        "--mission",
        MISSION,
        "--session",
        "sess-codex",
        "--epoch",
        "1",
    ]);
    let said = stdout(&granted_unseated);
    assert_eq!(
        granted_unseated.status.code(),
        Some(0),
        "the ledger's verdict is unchanged — this is an addition, not a new refusal:\n{said}",
    );
    assert!(
        said.contains("its seat presents nothing") && said.contains("would be refused"),
        "a granted-but-unseated session must be told its next gesture will be \
         refused, and told how to fix it:\n{said}",
    );
    assert!(
        said.contains("attach --role primary"),
        "and the remedy must be the command to run:\n{said}",
    );

    // Once it really takes the seat, the caveat goes away.
    ok(
        &w.cs(&[
            "attach",
            "--session",
            "sess-codex",
            "--role",
            "primary",
            "--mission",
            MISSION,
            "--epoch",
            "1",
        ]),
        "attach as the granted primary",
    );
    let seated = w.cs(&[
        "takeover",
        "check",
        "--mission",
        MISSION,
        "--session",
        "sess-codex",
        "--epoch",
        "1",
    ]);
    let said = stdout(&seated);
    assert_eq!(seated.status.code(), Some(0), "{said}");
    assert!(
        !said.contains("would be refused"),
        "a seated holder must not be warned about a gesture that will succeed:\n{said}",
    );
}

/// Observation is neutral: everything above reads provider logs, and not one
/// byte of the provider tree changes.
#[test]
fn following_a_session_never_writes_to_it() {
    let w = world();
    let before = tree_digest(&w.codex_root);

    let selector = format!("codex:{CODEX_NATIVE}");
    ok(&w.cs(&["discover"]), "discover");
    ok(&w.cs(&["show", &selector, "--tail", "3"]), "show --tail");
    ok(&w.cs_json(&["discover", "--all"]), "discover --all");

    assert_eq!(
        before,
        tree_digest(&w.codex_root),
        "the provider tree changed under observation"
    );
}

/// `(path, len, mtime)` for every file under `root`, sorted.
fn tree_digest(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if let Ok(meta) = entry.metadata() {
                out.push(format!(
                    "{} {} {:?}",
                    path.display(),
                    meta.len(),
                    meta.modified().ok()
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

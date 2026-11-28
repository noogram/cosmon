// SPDX-License-Identifier: AGPL-3.0-only

//! dsh receipt reads through the same worker collector as `cs peek` (#244).

use std::collections::HashMap;
use std::fs;

use cosmon_core::agent::AgentRole;
use cosmon_core::clearance::Clearance;
use cosmon_core::id::{AgentId, MoleculeId, WorkerId};
use cosmon_core::usage::{TokenCount, UnavailableReason, UsageHistory};
use cosmon_core::worker::{WorkerRole, WorkerStatus};
use cosmon_filestore::FileStore;
use cosmon_observability::dsh::{DshOutcome, DshRefusal, DshStatus};
use cosmon_realized::energy_probe::{load_worker_energy_with_adapters, WorkerEnergy};
use cosmon_state::{Fleet, WorkerData};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

const TURN: &str = include_str!("../../cosmon-cli/tests/fixtures/dsh/turn.jsonl");
const QUOTA: &str = include_str!("../../cosmon-cli/tests/fixtures/dsh/quota.jsonl");
const SESSION: &str = "{\"type\":\"session\",\"sessionId\":\"session-t\",\"cwd\":\"/w\"}\n";

struct Receipt {
    state: tempfile::TempDir,
    id: MoleculeId,
    worker_id: WorkerId,
}

impl Receipt {
    fn new() -> TestResult<Self> {
        Ok(Self {
            state: tempfile::tempdir()?,
            id: MoleculeId::new("task-20261128-d244")?,
            worker_id: WorkerId::new("worker-dsh-test")?,
        })
    }

    fn append(&self, text: &str) -> std::io::Result<()> {
        use std::io::Write as _;
        let dir = FileStore::new(self.state.path()).molecule_dir(&self.id);
        fs::create_dir_all(&dir)?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("dsh-stream.jsonl"))?
            .write_all(text.as_bytes())
    }

    fn observe(&self, adapter: &str, role: WorkerRole) -> TestResult<Option<WorkerEnergy>> {
        let mut worker = WorkerData::new(
            self.worker_id.clone(),
            AgentId::new("receipt-test")?,
            AgentRole::Implementation,
            Clearance::Execute,
            WorkerStatus::Stopped,
        )
        .with_worker_role(role);
        worker.current_molecule = Some(self.id.clone());
        let mut fleet = Fleet::new();
        fleet.workers.insert(self.worker_id.clone(), worker);
        let adapters = HashMap::from([(self.id.clone(), adapter.to_owned())]);
        Ok(
            load_worker_energy_with_adapters(self.state.path(), &[], &fleet, &adapters)
                .remove(&self.worker_id),
        )
    }
}

fn history(energy: &WorkerEnergy) -> UsageHistory {
    energy
        .usage
        .as_ref()
        .map(|record| record.subject.history.clone())
        .expect("a usage record")
}

#[test]
fn a_completed_run_becomes_canonical_usage_and_a_completed_status() -> TestResult<()> {
    let fixture = Receipt::new()?;
    fixture.append(SESSION)?;
    fixture.append(TURN)?;
    let energy = fixture
        .observe("dsh", WorkerRole::Cognition)?
        .expect("dsh worker read");
    assert_eq!(energy.token_tuple(), (2_140, 2_000, 40, 0));
    let tokens = &energy.usage.as_ref().expect("usage").tokens;
    assert_eq!(tokens.input_tokens, TokenCount::Measured { tokens: 2_140 });
    assert_eq!(
        tokens.cached_input_tokens,
        TokenCount::Measured { tokens: 2_000 }
    );
    assert_eq!(
        tokens.cache_write_tokens,
        TokenCount::Unavailable {
            reason: UnavailableReason::NotObserved
        },
        "dsh never reported a cache write"
    );
    assert_eq!(tokens.output_tokens, TokenCount::Measured { tokens: 40 });
    assert_eq!(
        tokens.reasoning_output_tokens,
        TokenCount::Unavailable {
            reason: UnavailableReason::NotObserved
        }
    );
    assert_eq!(tokens.provenance.source, "dsh_stream_jsonl");
    assert_eq!(tokens.provenance.provider, None);
    assert_eq!(
        energy.dsh,
        Some(DshStatus {
            outcome: Some(DshOutcome::Completed),
            refusal: None
        })
    );
    Ok(())
}

#[test]
fn a_resumed_run_extends_the_same_cumulative_history() -> TestResult<()> {
    let fixture = Receipt::new()?;
    fixture.append(SESSION)?;
    fixture.append(TURN)?;
    let first = fixture
        .observe("dsh", WorkerRole::Cognition)?
        .expect("read");
    fixture.append(SESSION)?;
    fixture.append(TURN)?;
    let second = fixture
        .observe("dsh", WorkerRole::Cognition)?
        .expect("read");
    assert_eq!(second.token_tuple().0, 2 * 2_140);
    assert_eq!(
        history(&first),
        history(&second),
        "a resume must not open a second history that would be summed again"
    );
    assert_ne!(
        first.usage.as_ref().map(|r| r.observation_id.clone()),
        second.usage.as_ref().map(|r| r.observation_id.clone()),
        "a grown total is a new observation"
    );
    Ok(())
}

#[test]
fn a_quota_refusal_keeps_usage_unknown_and_types_the_refusal() -> TestResult<()> {
    let fixture = Receipt::new()?;
    fixture.append(SESSION)?;
    fixture.append(QUOTA)?;
    let energy = fixture
        .observe("dsh", WorkerRole::Cognition)?
        .expect("read");
    let tokens = &energy.usage.as_ref().expect("a step ended").tokens;
    assert!(matches!(
        tokens.input_tokens,
        TokenCount::Unavailable { .. }
    ));
    assert_eq!(energy.token_tuple(), (0, 0, 0, 0));
    let status = energy.dsh.expect("dsh status");
    assert_eq!(status.refusal, Some(DshRefusal::QuotaExhausted));
    Ok(())
}

#[test]
fn reasoning_larger_than_output_is_a_malformed_count() -> TestResult<()> {
    let fixture = Receipt::new()?;
    fixture.append(
        "{\"type\":\"status\",\"phase\":\"step_end\",\"usage\":\
         {\"inputTokens\":1,\"outputTokens\":2,\"totalTokens\":3,\"reasoningTokens\":5}}\n",
    )?;
    let energy = fixture
        .observe("dsh", WorkerRole::Cognition)?
        .expect("read");
    let tokens = &energy.usage.as_ref().expect("usage").tokens;
    assert_eq!(
        tokens.reasoning_output_tokens,
        TokenCount::Unavailable {
            reason: UnavailableReason::MalformedSource
        }
    );
    assert_eq!(tokens.output_tokens, TokenCount::Measured { tokens: 2 });

    let equal = Receipt::new()?;
    equal.append(
        "{\"type\":\"status\",\"phase\":\"step_end\",\"usage\":\
         {\"inputTokens\":1,\"outputTokens\":2,\"totalTokens\":3,\"reasoningTokens\":2}}\n",
    )?;
    let energy = equal.observe("dsh", WorkerRole::Cognition)?.expect("read");
    assert_eq!(energy.token_tuple(), (1, 0, 2, 2));
    Ok(())
}

#[test]
fn a_missing_receipt_is_an_empty_status_without_usage() -> TestResult<()> {
    let fixture = Receipt::new()?;
    let energy = fixture
        .observe("dsh", WorkerRole::Cognition)?
        .expect("read");
    assert_eq!(energy.dsh, Some(DshStatus::default()));
    assert!(energy.usage.is_none());
    assert!(energy.api_equivalent.is_none());
    Ok(())
}

#[test]
fn only_a_dsh_cognition_worker_reads_the_receipt() -> TestResult<()> {
    let fixture = Receipt::new()?;
    fixture.append(SESSION)?;
    fixture.append(TURN)?;
    let runtime = fixture.observe("dsh", WorkerRole::Runtime)?;
    assert!(runtime.is_none_or(|energy| energy.dsh.is_none()));
    let other = fixture.observe("agy", WorkerRole::Cognition)?;
    assert!(other.is_none_or(|energy| energy.dsh.is_none()));
    Ok(())
}

// SPDX-License-Identifier: AGPL-3.0-only

//! Checkpoints and their evidence (issue #212, W7c): S-CKPUT, S-CKGET,
//! S-CKCMP, S-EVPUT and S-EVGET of `docs/specs/cross-machine-collaboration.md`.
//!
//! Admission is the W7a door (`door` in [`super::pilot`]): the mission in the
//! path must be the binding's. The author written into a checkpoint is the
//! attachment's mailbox id ([`mailbox_of`]) and the mission is the path's;
//! neither is a request field. The only request bytes that reach path
//! construction are a digest parsed by `ContentHash` and an identifier parsed
//! by `CheckpointId`. Evidence is readable for a mission only through that
//! mission's admission record, so a digest a pilot merely knows grants nothing
//! and a foreign digest answers exactly as a random one. The checkpoint store
//! is the only writer; the read routes write nothing. No lifecycle executor,
//! lease ledger, presence writer or mailbox is reachable from this module.

use std::io::ErrorKind;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use cosmon_core::cas::ContentHash;
use cosmon_core::collaboration::CollaborationScope;
use cosmon_core::remote_mailbox::mailbox_of;
use cosmon_filestore::cas::FileCas;
use cosmon_pilot_checkpoint::{
    compare_with_evidence, CheckpointError, CheckpointId, CheckpointStore, Claim, EvidenceCitation,
    EvidenceCompleteness, EvidenceRead, EvidenceResolution, EvidenceStatus, MissionId,
    PilotCheckpoint, Scope, CHECKPOINT_SCHEMA_V2, MAX_CHECKPOINT_BYTES, MAX_EVIDENCE_BYTES,
    MAX_EVIDENCE_REFS,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::pilot::{api, commit, door, envelope, invalid, Door};
use crate::error::ApiError;
use crate::AppState;

/// S-CKPUT request body. Mission, author and publication time are not
/// fields: the path and the binding fix the first two and the server stamps
/// the third. `schema` is required and must name v2, the only schema a
/// remote record may declare.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckpointBody {
    schema: String,
    id: CheckpointId,
    lease_epoch: u64,
    #[serde(default)]
    scope: Scope,
    #[serde(default)]
    current_hypotheses: Vec<Claim>,
    #[serde(default)]
    evidence_refs: Vec<EvidenceCitation>,
    #[serde(default)]
    completed_actions: Vec<String>,
    #[serde(default)]
    intended_next_actions: Vec<Claim>,
    #[serde(default)]
    open_risks: Vec<String>,
    #[serde(default)]
    unresolved_questions: Vec<String>,
}

/// S-CKCMP query: the other revision of the same mission, required.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompareQuery {
    against: String,
}

fn unavailable() -> ApiError {
    api(StatusCode::SERVICE_UNAVAILABLE, "custody_unavailable")
}

fn corrupt() -> ApiError {
    api(StatusCode::INTERNAL_SERVER_ERROR, "corrupt_evidence")
}

fn unknown_checkpoint() -> ApiError {
    api(StatusCode::NOT_FOUND, "unknown_checkpoint")
}

fn unreadable() -> ApiError {
    api(StatusCode::UNPROCESSABLE_ENTITY, "evidence_unreadable")
}

fn too_large() -> ApiError {
    api(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
}

/// Map a store failure to its wire refusal. A failure to reach custody, or
/// to read a record, is `custody_unavailable`: the outcome is unknown, never
/// "absent". A record or blob that fails validation is `corrupt_evidence`.
fn store_error(error: &CheckpointError) -> ApiError {
    match error {
        CheckpointError::EvidenceDigestMismatch => {
            api(StatusCode::UNPROCESSABLE_ENTITY, "digest_mismatch")
        }
        CheckpointError::EvidenceLimit => api(StatusCode::TOO_MANY_REQUESTS, "evidence_limit"),
        CheckpointError::InvalidEvidenceSize { .. } | CheckpointError::InvalidEvidenceSchema => {
            invalid()
        }
        CheckpointError::TooLarge { .. } | CheckpointError::TooManyEvidenceRefs { .. } => {
            too_large()
        }
        CheckpointError::AlreadyPublished { .. } => api(StatusCode::CONFLICT, "key_collision"),
        CheckpointError::Io { source, .. } | CheckpointError::EvidenceIo { source } => {
            if source.kind() == ErrorKind::InvalidData {
                corrupt()
            } else {
                unavailable()
            }
        }
        // Reaching this module with an identifier or client path the route
        // already parsed, or a digest failure, is a server fault, not input.
        _ => corrupt(),
    }
}

fn mission_of(door: &Door) -> Result<MissionId, ApiError> {
    MissionId::new(door.mission.as_str()).map_err(|_| corrupt())
}

fn cas_of(door: &Door) -> FileCas {
    FileCas::new(door.state_dir.join("cas"))
}

/// A path digest is parsed, never trimmed or case-folded.
fn digest_of(path: &str) -> Result<ContentHash, ApiError> {
    ContentHash::new(path).map_err(|_| invalid())
}

fn status_name(status: EvidenceStatus) -> &'static str {
    match status {
        EvidenceStatus::Readable => "readable",
        EvidenceStatus::Unknown => "unknown",
        EvidenceStatus::Missing => "missing",
        EvidenceStatus::Mismatched => "mismatched",
        EvidenceStatus::Unresolvable => "unresolvable",
    }
}

fn completeness_name(completeness: EvidenceCompleteness) -> &'static str {
    match completeness {
        EvidenceCompleteness::Complete => "complete",
        EvidenceCompleteness::NoneCited => "none_cited",
        EvidenceCompleteness::Incomplete => "incomplete",
    }
}

/// One entry per citation in checkpoint order; a v2 citation also names its
/// digest and size, which the caller already holds in the record.
fn statuses_view(checkpoint: &PilotCheckpoint, resolution: &EvidenceResolution<'_>) -> Value {
    json!(checkpoint
        .all_evidence()
        .zip(resolution.statuses())
        .map(|(citation, status)| match citation {
            EvidenceCitation::V2(reference) => json!({
                "sha256": reference.sha256().as_str(),
                "size": reference.size(),
                "status": status_name(*status),
            }),
            EvidenceCitation::Legacy(_) => json!({"status": status_name(*status)}),
        })
        .collect::<Vec<_>>())
}

fn id_of(revision: &str) -> Result<CheckpointId, ApiError> {
    CheckpointId::new(revision).map_err(|_| invalid())
}

fn load(
    store: &CheckpointStore,
    mission: &MissionId,
    revision: &str,
) -> Result<PilotCheckpoint, ApiError> {
    let id = id_of(revision)?;
    store
        .load(mission, &id)
        .map_err(|error| store_error(&error))?
        .ok_or_else(unknown_checkpoint)
}

/// The statuses of a checkpoint, with a failure of custody refusing the
/// whole request instead of yielding a status.
fn resolve<'a>(
    store: &CheckpointStore,
    checkpoint: &'a PilotCheckpoint,
    cas: &FileCas,
) -> Result<EvidenceResolution<'a>, ApiError> {
    store
        .resolve_evidence(checkpoint, cas)
        .map_err(|error| store_error(&error))
}

/// A refusal that lists the status of each cited reference.
struct Unreadable(Value);

impl IntoResponse for Unreadable {
    fn into_response(self) -> Response {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "evidence_unreadable", "evidence": self.0})),
        )
            .into_response()
    }
}

/// S-CKPUT: publish a checkpoint of the bound attachment, idempotent by id.
/// An identical retry is answered before any evidence is resolved; a new
/// record is accepted only when every cited reference is `readable` for the
/// path mission, and otherwise nothing is written.
pub(crate) async fn publish(
    State(state): State<Arc<AppState>>,
    Path(mission): Path<String>,
    headers: HeaderMap,
    body: Result<Json<CheckpointBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let door = door(
        &state,
        &headers,
        &mission,
        CollaborationScope::SessionsWrite,
    )?;
    let Json(body) = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large()
        } else {
            invalid()
        }
    })?;
    if body.schema != CHECKPOINT_SCHEMA_V2 {
        return Err(invalid());
    }
    let mission_id = mission_of(&door)?;
    let author = mailbox_of(door.admitted.attachment()).map_err(|_| corrupt())?;
    let mut checkpoint = PilotCheckpoint::new(
        body.id.as_str(),
        mission_id.as_str(),
        author.as_str(),
        body.lease_epoch,
        Utc::now(),
    )
    .map_err(|_| invalid())?;
    CHECKPOINT_SCHEMA_V2.clone_into(&mut checkpoint.schema);
    checkpoint.scope = body.scope;
    checkpoint.current_hypotheses = body.current_hypotheses;
    checkpoint.evidence_refs = body.evidence_refs;
    checkpoint.completed_actions = body.completed_actions;
    checkpoint.intended_next_actions = body.intended_next_actions;
    checkpoint.open_risks = body.open_risks;
    checkpoint.unresolved_questions = body.unresolved_questions;
    // A v2 record holds v2 references only, and at most MAX_EVIDENCE_REFS of
    // them. Refuse both before anything is read or resolved.
    if checkpoint
        .all_evidence()
        .any(|citation| matches!(citation, EvidenceCitation::Legacy(_)))
    {
        return Err(invalid());
    }
    if checkpoint.all_evidence().count() > MAX_EVIDENCE_REFS {
        return Err(too_large());
    }
    // The record bound is the store's own measure (the pretty-printed record).
    // Check it before resolving, so a record that will be refused as too large
    // costs no hashing of the evidence it cites.
    let record_bytes = serde_json::to_vec_pretty(&checkpoint).map_err(|_| corrupt())?;
    if record_bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(too_large());
    }

    let store = CheckpointStore::new(&door.state_dir);
    let cas = cas_of(&door);
    let outcome = commit(&door, || {
        match store.load(&mission_id, &checkpoint.id) {
            Ok(Some(existing)) if existing.same_content_as(&checkpoint) => {
                return Ok(Ok(("duplicate", existing)));
            }
            Ok(Some(_)) => return Err(api(StatusCode::CONFLICT, "key_collision")),
            Ok(None) => {}
            Err(error) => return Err(store_error(&error)),
        }
        let resolution = resolve(&store, &checkpoint, &cas)?;
        if resolution.completeness() == EvidenceCompleteness::Incomplete {
            return Ok(Err(Unreadable(statuses_view(&checkpoint, &resolution))));
        }
        let publication = store
            .publish(&checkpoint)
            .map_err(|error| store_error(&error))?;
        let stored = if publication.written {
            checkpoint.clone()
        } else {
            // A concurrent identical publication won the race.
            load(&store, &mission_id, checkpoint.id.as_str())?
        };
        Ok(Ok((
            if publication.written {
                "created"
            } else {
                "duplicate"
            },
            stored,
        )))
    })?;
    match outcome {
        Err(unreadable) => Ok(unreadable.into_response()),
        Ok((disposition, stored)) => {
            let mut output = envelope(&door);
            output["checkpoint"] = json!({
                "id": stored.id,
                "schema": stored.schema,
                "session_id": stored.session_id,
                "created_at": stored.created_at,
            });
            output["duplicate"] = json!(disposition == "duplicate");
            Ok(Json(output).into_response())
        }
    }
}

/// S-CKGET: one revision with the status of each cited reference, resolved
/// at this read. Writes nothing; a failure of custody refuses the request.
pub(crate) async fn show(
    State(state): State<Arc<AppState>>,
    Path((mission, revision)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let door = door(&state, &headers, &mission, CollaborationScope::SessionsRead)?;
    let mission_id = mission_of(&door)?;
    let store = CheckpointStore::new(&door.state_dir);
    let checkpoint = load(&store, &mission_id, &revision)?;
    let resolution = resolve(&store, &checkpoint, &cas_of(&door))?;
    let mut output = envelope(&door);
    output["checkpoint"] = serde_json::to_value(&checkpoint).map_err(|_| corrupt())?;
    output["evidence"] = statuses_view(&checkpoint, &resolution);
    output["completeness"] = json!(completeness_name(resolution.completeness()));
    output["resolved_at"] = json!(Utc::now());
    Ok(Json(output))
}

/// S-CKCMP: the drift report of a revision against another of the same
/// mission, with each side's completeness. Each reference that is not
/// `readable` adds an inconclusive record, so the roll-up is never AGREE over
/// an incomplete side. Writes nothing; no field states portability.
pub(crate) async fn compare(
    State(state): State<Arc<AppState>>,
    Path((mission, revision)): Path<(String, String)>,
    headers: HeaderMap,
    query: Result<Query<CompareQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let door = door(&state, &headers, &mission, CollaborationScope::SessionsRead)?;
    let Query(query) = query.map_err(|_| invalid())?;
    let mission_id = mission_of(&door)?;
    let store = CheckpointStore::new(&door.state_dir);
    let left = load(&store, &mission_id, &revision)?;
    let right = load(&store, &mission_id, &query.against)?;
    let cas = cas_of(&door);
    let left_resolution = resolve(&store, &left, &cas)?;
    let right_resolution = resolve(&store, &right, &cas)?;
    let now = Utc::now();
    let report = compare_with_evidence(&left_resolution, &right_resolution, now);
    let mut output = envelope(&door);
    output["drift"] = serde_json::to_value(&report).map_err(|_| corrupt())?;
    output["revision"] = json!({
        "id": left.id,
        "completeness": completeness_name(left_resolution.completeness()),
    });
    output["against"] = json!({
        "id": right.id,
        "completeness": completeness_name(right_resolution.completeness()),
    });
    output["resolved_at"] = json!(now);
    Ok(Json(output))
}

/// S-EVPUT: admit the raw body as evidence of the path mission. The body is
/// hashed and must match the path digest; the answer does not depend on
/// whether the host store already held the blob.
pub(crate) async fn put_evidence(
    State(state): State<Arc<AppState>>,
    Path((mission, sha256)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let door = door(
        &state,
        &headers,
        &mission,
        CollaborationScope::SessionsWrite,
    )?;
    let digest = digest_of(&sha256)?;
    let limit = usize::try_from(MAX_EVIDENCE_BYTES).map_err(|_| corrupt())?;
    let bytes = to_bytes(body, limit + 1).await.map_err(|_| too_large())?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    let mission_id = mission_of(&door)?;
    let store = CheckpointStore::new(&door.state_dir);
    let cas = cas_of(&door);
    commit(&door, || {
        let reference = store
            .admit_evidence(&mission_id, &digest, &bytes, &cas)
            .map_err(|error| store_error(&error))?;
        let mut output = envelope(&door);
        output["evidence"] = json!({
            "sha256": reference.sha256().as_str(),
            "size": reference.size(),
        });
        Ok(Json(output))
    })
}

/// S-EVGET: the bytes of a digest admitted for the path mission, verified
/// at this read. A digest no mission admitted answers exactly as one not
/// admitted for this mission; a blob that fails its digest sends nothing.
pub(crate) async fn get_evidence(
    State(state): State<Arc<AppState>>,
    Path((mission, sha256)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let door = door(&state, &headers, &mission, CollaborationScope::SessionsRead)?;
    let digest = digest_of(&sha256)?;
    let mission_id = mission_of(&door)?;
    let store = CheckpointStore::new(&door.state_dir);
    match store
        .read_evidence(&mission_id, &digest, &cas_of(&door))
        .map_err(|error| store_error(&error))?
    {
        EvidenceRead::Readable(bytes) => {
            let mut response = bytes.into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            Ok(response)
        }
        EvidenceRead::Unknown | EvidenceRead::Missing => Err(unreadable()),
        EvidenceRead::Mismatched => Err(corrupt()),
    }
}

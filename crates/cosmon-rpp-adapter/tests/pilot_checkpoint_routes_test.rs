// SPDX-License-Identifier: AGPL-3.0-only

//! Checkpoint and evidence routes (issue #212, W7c): S-CKPUT, S-CKGET,
//! S-CKCMP, S-EVPUT and S-EVGET through the authenticated router against the
//! checkpoint store and the host content-addressed store.
//!
//! The tests follow invariants I3, I4, I8 and I9 of the W7c deliberation and
//! its adversary's attacks A1 to A7; each names the attack it refutes.
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use chrono::Utc;
use cosmon_core::cas::ContentHash;
use cosmon_core::collaboration::{
    AdmittedIdentity, AttachmentProof, BindingSpec, CollaborationBinding, CollaborationCapability,
    CollaborationScope,
};
use cosmon_core::id::MoleculeId;
use cosmon_filestore::cas::FileCas;
use cosmon_oidc_testkit::{IssueJwt, OidcMock, OidcMockConfig, TenantWorkspaces};
use cosmon_pilot_checkpoint::{CheckpointStore, MissionId};
use cosmon_rpp_adapter::deny_list::DenyList;
use cosmon_rpp_adapter::nucleon_map::{HabilitationId, HabilitationMap, Noyau};
use cosmon_rpp_adapter::rate_limit::IngressRateLimiter;
use cosmon_rpp_adapter::{router, AppState, BackendHealthRegistry, JwksStore, Posture};
use cosmon_state::collaboration::CollaborationBindingStore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const MISSION: &str = "task-20261120-b000";
const OTHER_MISSION: &str = "task-20261120-b999";
/// Differs from [`MISSION`] only by the case of one character. On a
/// case-insensitive filesystem the two ids name the same path.
const CASE_MISSION: &str = "task-20261120-B000";
const SESSIONS_WRITE: &str = "cosmon:sessions:write";
const SESSIONS_READ: &str = "cosmon:sessions:read";
type Binding<'a> = (&'a str, &'a str, &'a str, &'a str, Option<&'a [&'a str]>);

fn make_state(
    oidc: &OidcMock,
    tenants: &TenantWorkspaces,
    nucleons: Vec<Binding<'_>>,
    security_dir: &std::path::Path,
    backend: cosmon_transport::MockBackend,
) -> AppState {
    let _ = oidc.write_jwks_file(security_dir).unwrap();
    let jwks = JwksStore::load(security_dir).unwrap();

    let mut builder = HabilitationMap::builder();
    for (sub, nucleon, noyau, audience, scopes) in nucleons {
        builder = match scopes {
            Some(scopes) => builder.insert_with_scopes(
                oidc.issuer(),
                sub,
                HabilitationId::new(nucleon),
                Noyau::new(noyau),
                audience,
                scopes.iter().map(|s| (*s).to_owned()).collect(),
            ),
            None => builder.insert(
                oidc.issuer(),
                sub,
                HabilitationId::new(nucleon),
                Noyau::new(noyau),
                audience,
            ),
        };
    }

    // Large enough for a test that crosses one 100-entry page per seat.
    let rate_limiter = IngressRateLimiter::new(security_dir.join("oidc-rate-limit"), 512.0, 0.0);
    let deny_list = DenyList::new(security_dir.to_path_buf()).with_ttl(Duration::from_secs(0));

    AppState {
        harvest_effect: std::sync::Arc::new(
            cosmon_rpp_adapter::harvest_effect::UnavailableHarvestEffect,
        ),
        worker_backend: cosmon_rpp_adapter::worker_env::WorkerBackends::fixed(std::sync::Arc::new(
            backend,
        )),
        state_dir: security_dir.to_path_buf(),
        inbox_root: security_dir.join("whispers/inbox"),
        galaxies_root: tenants.galaxies_root().to_path_buf(),
        jwks: cosmon_rpp_adapter::SharedJwksStore::new(jwks),
        nucleon_map: cosmon_rpp_adapter::SharedHabilitationMap::new(builder.build()),
        rate_limiter: Arc::new(rate_limiter),
        deny_list: Arc::new(deny_list),
        posture: Posture::Prepared,
        drain_timeout: Duration::from_secs(10),
        anthropic_api_key: None,
        claude_model: None,
        backend_health: Arc::new(BackendHealthRegistry::new()),
        auth_claude: None,
        artifact_root: std::path::PathBuf::from("/tmp/cosmon"),
        dist: std::sync::Arc::new(cosmon_rpp_adapter::routes::dist::DistState::new(
            "/tmp/cosmon-dist",
        )),
        install_templating: std::sync::Arc::new(
            cosmon_rpp_adapter::config::InstallTemplating::default(),
        ),
        events: std::sync::Arc::new(cosmon_rpp_adapter::EventBus::with_default_capacity()),
        metrics: std::sync::Arc::new(cosmon_rpp_adapter::MetricsRegistry::new()),
        drains: std::sync::Arc::new(cosmon_rpp_adapter::DrainRegistry::default()),
        admin_seal: std::sync::Arc::new(cosmon_rpp_adapter::admin_seal::AdminSeal::disabled()),
        provisioner: std::sync::Arc::new(cosmon_rpp_adapter::provisioner::Provisioner::inert()),
        portee_provisioner: std::sync::Arc::new(
            cosmon_rpp_adapter::portee::PorteeProvisioner::inert(),
        ),
    }
}

struct Client {
    token: String,
    binding: CollaborationBinding,
    proof: AttachmentProof,
}

struct Fixture {
    _oidc: OidcMock,
    _tenants: TenantWorkspaces,
    _security: tempfile::TempDir,
    app: axum::Router,
    tenant_state: std::path::PathBuf,
    clients: BTreeMap<String, Client>,
}

/// One pilot binding per name on [`MISSION`], each with its own attachment.
/// A name listed in `granted` holds exactly those token scopes instead of
/// `cosmon:sessions:write`; its binding keeps `SessionsWrite`, so the token
/// scope is the only thing a route can refuse on. A name listed in
/// `elsewhere` is bound to [`OTHER_MISSION`] instead.
async fn fixture(
    names: &[&str],
    granted: &[(&str, &'static [&'static str])],
    elsewhere: &[&str],
) -> Fixture {
    let scopes_of = |name: &str| -> &'static [&'static str] {
        granted
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(&[SESSIONS_WRITE][..], |(_, scopes)| *scopes)
    };
    let mut tenants = TenantWorkspaces::new();
    let tenant = tenants.add("a");
    for mission in [MISSION, OTHER_MISSION, CASE_MISSION] {
        tenant
            .insert_molecule(mission, &json!({"status":"running"}))
            .unwrap();
    }
    let oidc = OidcMock::start_with(OidcMockConfig {
        audiences: vec!["cosmon-rpp-a".to_owned()],
        ..OidcMockConfig::default()
    })
    .await;
    let security = tempfile::tempdir().unwrap();
    let backend = cosmon_transport::MockBackend::new();
    let bindings = names
        .iter()
        .map(|name| (*name, *name, "a", "cosmon-rpp-a", Some(scopes_of(name))))
        .collect();
    let state = make_state(&oidc, &tenants, bindings, security.path(), backend);
    let store = CollaborationBindingStore::new(&tenant.state_dir);
    let clients = names
        .iter()
        .map(|name| {
            let mission = if name.starts_with("case-") {
                CASE_MISSION
            } else if elsewhere.contains(name) {
                OTHER_MISSION
            } else {
                MISSION
            };
            let (binding, proof) = store
                .provision(
                    BindingSpec {
                        identity: AdmittedIdentity::new(oidc.issuer(), *name, "cosmon-rpp-a", "a")
                            .unwrap(),
                        capability: CollaborationCapability::PilotMission {
                            mission: MoleculeId::new(mission).unwrap(),
                        },
                        scopes: [CollaborationScope::SessionsWrite].into_iter().collect(),
                        label: None,
                    },
                    Utc::now(),
                )
                .unwrap();
            let token = oidc.issue(&IssueJwt {
                subject: name,
                audience: Some("cosmon-rpp-a"),
                scopes: scopes_of(name),
                lifetime_secs: Some(3600),
                jti: Some(name),
            });
            (
                (*name).to_owned(),
                Client {
                    token,
                    binding,
                    proof,
                },
            )
        })
        .collect();
    Fixture {
        _oidc: oidc,
        _tenants: tenants,
        _security: security,
        app: router(state),
        tenant_state: tenant.state_dir,
        clients,
    }
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl Fixture {
    fn attachment(&self, name: &str) -> String {
        self.clients[name].binding.attachment.to_string()
    }

    /// Every file under the tenant state, with its bytes.
    fn snapshot(&self) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
        fn walk(dir: &std::path::Path, out: &mut BTreeMap<std::path::PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.tenant_state, &mut out);
        out
    }

    fn blob_path(&self, digest: &str) -> std::path::PathBuf {
        self.tenant_state
            .join("cas")
            .join(&digest[..2])
            .join(digest)
    }

    async fn raw(
        &self,
        name: &str,
        method: &str,
        path: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        self.raw_typed(name, method, path, body, "application/octet-stream")
            .await
    }

    async fn raw_typed(
        &self,
        name: &str,
        method: &str,
        path: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> (StatusCode, Vec<u8>) {
        let client = &self.clients[name];
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("Authorization", format!("Bearer {}", client.token))
            .header("cosmon-attachment", client.binding.attachment.to_string())
            .header("cosmon-attachment-proof", client.proof.expose_secret())
            .header("Content-Type", content_type);
        let response = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    async fn request(
        &self,
        name: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body.map_or_else(Vec::new, |body| serde_json::to_vec(&body).unwrap());
        let (status, bytes) = self
            .raw_typed(name, method, path, body, "application/json")
            .await;
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&bytes)}));
        (status, value)
    }

    async fn put_evidence(&self, name: &str, mission: &str, bytes: &[u8]) -> (StatusCode, Value) {
        let path = format!("/v1/pilot/{mission}/evidence/{}", sha(bytes));
        let (status, raw) = self.raw(name, "PUT", &path, bytes.to_vec()).await;
        (status, serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }

    async fn get_evidence(&self, name: &str, mission: &str, digest: &str) -> (StatusCode, Vec<u8>) {
        self.raw(
            name,
            "GET",
            &format!("/v1/pilot/{mission}/evidence/{digest}"),
            Vec::new(),
        )
        .await
    }

    async fn publish(&self, name: &str, body: Value) -> (StatusCode, Value) {
        self.request(
            name,
            "POST",
            &format!("/v1/pilot/{MISSION}/checkpoints"),
            Some(body),
        )
        .await
    }

    async fn show(&self, name: &str, id: &str) -> (StatusCode, Value) {
        self.request(
            name,
            "GET",
            &format!("/v1/pilot/{MISSION}/checkpoints/{id}"),
            None,
        )
        .await
    }

    async fn compare(&self, name: &str, id: &str, query: &str) -> (StatusCode, Value) {
        self.request(
            name,
            "GET",
            &format!("/v1/pilot/{MISSION}/checkpoints/{id}/comparison{query}"),
            None,
        )
        .await
    }

    /// The host-local CAS, as the routes build it.
    fn cas(&self) -> FileCas {
        FileCas::new(self.tenant_state.join("cas"))
    }
}

/// A v2 checkpoint body citing `refs` at top level.
fn body(id: &str, refs: &[(&str, usize)]) -> Value {
    json!({
        "schema": "cosmon.checkpoint/v2",
        "id": id,
        "lease_epoch": 1,
        "evidence_refs": refs.iter().map(|(d, s)| json!({"sha256": d, "size": s})).collect::<Vec<_>>(),
    })
}

fn reference(bytes: &[u8]) -> (String, usize) {
    (sha(bytes), bytes.len())
}

/// Upload `bytes` as `name` on [`MISSION`] and publish a checkpoint citing them.
async fn complete_checkpoint(fx: &Fixture, name: &str, id: &str, bytes: &[u8]) {
    let (status, put) = fx.put_evidence(name, MISSION, bytes).await;
    assert_eq!(status, StatusCode::OK, "{put}");
    let (digest, size) = reference(bytes);
    let (status, published) = fx.publish(name, body(id, &[(&digest, size)])).await;
    assert_eq!(status, StatusCode::OK, "{published}");
}

#[tokio::test]
async fn uploaded_evidence_makes_a_checkpoint_complete_and_is_fetchable_by_the_same_token() {
    // I9: a `readable` status can be fetched through S-EVGET by the same caller.
    let fx = fixture(&["laptop", "desk"], &[], &[]).await;
    let bytes = b"the cursor is a byte offset".as_slice();
    complete_checkpoint(&fx, "laptop", "cp-1", bytes).await;

    let (status, shown) = fx.show("desk", "cp-1").await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["completeness"], "complete");
    assert_eq!(shown["evidence"][0]["status"], "readable");
    assert_eq!(shown["checkpoint"]["schema"], "cosmon.checkpoint/v2");
    assert!(shown["resolved_at"].is_string());

    let (digest, _) = reference(bytes);
    let (status, fetched) = fx.get_evidence("desk", MISSION, &digest).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched, bytes);
}

#[tokio::test]
async fn the_stored_record_takes_mission_and_author_from_the_binding_and_the_server_clock() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    complete_checkpoint(&fx, "laptop", "cp-1", b"evidence").await;
    let stored = CheckpointStore::new(&fx.tenant_state)
        .load(&MissionId::new(MISSION).unwrap(), &"cp-1".parse_id())
        .unwrap()
        .unwrap();
    assert_eq!(stored.mission_id.as_str(), MISSION);
    assert_eq!(stored.session_id.as_str(), fx.attachment("laptop"));
    assert_eq!(stored.schema, "cosmon.checkpoint/v2");
}

trait ParseId {
    fn parse_id(&self) -> cosmon_pilot_checkpoint::CheckpointId;
}
impl ParseId for &str {
    fn parse_id(&self) -> cosmon_pilot_checkpoint::CheckpointId {
        cosmon_pilot_checkpoint::CheckpointId::new(*self).unwrap()
    }
}

#[tokio::test]
async fn a_forged_author_mission_or_time_is_refused_and_writes_nothing() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let before = fx.snapshot();
    for field in [
        ("mission_id", json!(OTHER_MISSION)),
        ("session_id", json!("someone-else")),
        ("created_at", json!("2020-01-01T00:00:00Z")),
        ("extra", json!(1)),
    ] {
        let mut forged = body("cp-1", &[]);
        forged[field.0] = field.1;
        let (status, refused) = fx.publish("laptop", forged).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{} {refused}", field.0);
        assert_eq!(refused["error"], "invalid_json_body");
    }
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_v1_schema_or_a_locator_is_refused_remotely_and_writes_nothing() {
    // A1: a locator that passes the old path refusal cannot silence anything.
    let fx = fixture(&["laptop"], &[], &[]).await;
    let before = fx.snapshot();
    let mut v1 = body("cp-1", &[]);
    v1["schema"] = json!("cosmon.checkpoint/v1");
    let mut locator = body("cp-2", &[]);
    locator["evidence_refs"] = json!([{"locator": "artifact/notes"}]);
    let mut claim = body("cp-3", &[]);
    claim["current_hypotheses"] = json!([{
        "id": "h1", "subject": "s", "stance": "affirm", "statement": "x",
        "evidence": [{"locator": "Users/me/notes.md"}]
    }]);
    let mut no_schema = body("cp-4", &[]);
    no_schema.as_object_mut().unwrap().remove("schema");
    for refused in [v1, locator, claim, no_schema] {
        let (status, answer) = fx.publish("laptop", refused).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer["error"], "invalid_json_body");
    }
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn only_the_closed_reference_grammar_is_accepted() {
    // I1 and I2: one spelling; nothing but a parsed digest reaches a path.
    let fx = fixture(&["laptop"], &[], &[]).await;
    let (digest, _) = reference(b"x");
    let before = fx.snapshot();
    let bad: Vec<Value> = vec![
        json!({"sha256": digest.to_uppercase(), "size": 1}),
        json!({"sha256": format!(" {digest}"), "size": 1}),
        json!({"sha256": format!("sha256:{digest}"), "size": 1}),
        json!({"sha256": &digest[..63], "size": 1}),
        json!({"sha256": digest, "size": 0}),
        json!({"sha256": digest, "size": 1_048_577}),
        json!({"sha256": digest, "size": -1}),
        json!({"sha256": digest}),
        json!({"size": 1}),
        json!({"sha256": digest, "size": 1, "label": "notes"}),
        json!({"sha256": digest, "size": 1, "locator": "/etc/passwd"}),
        json!({"sha256": "../../../../etc/passwd", "size": 1}),
        json!({"sha256": "%2e%2e%2f", "size": 1}),
        json!([digest, 1]),
        json!(digest),
    ];
    for reference in bad {
        let mut candidate = body("cp-1", &[]);
        candidate["evidence_refs"] = json!([reference]);
        let (status, answer) = fx.publish("laptop", candidate).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reference} {answer}");
        assert_eq!(answer["error"], "invalid_json_body");
        assert!(
            !answer.to_string().contains("passwd"),
            "the refusal echoes the value: {answer}"
        );
    }
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_path_digest_is_parsed_never_normalised() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let (digest, _) = reference(b"x");
    let before = fx.snapshot();
    for path in [
        digest.to_uppercase(),
        digest[..63].to_owned(),
        format!("{digest}0"),
        "..".to_owned(),
        "%2e%2e".to_owned(),
        format!("{}%20", digest),
    ] {
        for method in ["PUT", "GET"] {
            let (status, bytes) = fx
                .raw(
                    "laptop",
                    method,
                    &format!("/v1/pilot/{MISSION}/evidence/{path}"),
                    b"x".to_vec(),
                )
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}");
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
                "invalid_json_body"
            );
        }
    }
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn an_upload_that_does_not_hash_to_its_path_is_a_digest_mismatch_and_writes_nothing() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let before = fx.snapshot();
    let (status, bytes) = fx
        .raw(
            "laptop",
            "PUT",
            &format!("/v1/pilot/{MISSION}/evidence/{}", sha(b"claimed")),
            b"actual".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
        "digest_mismatch"
    );
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_blob_is_at_most_1048576_bytes_and_never_empty() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let largest = vec![b'a'; 1_048_576];
    let (status, put) = fx.put_evidence("laptop", MISSION, &largest).await;
    assert_eq!(status, StatusCode::OK, "{put}");
    assert_eq!(put["evidence"]["size"], 1_048_576);

    let before = fx.snapshot();
    let over = vec![b'b'; 1_048_577];
    let (status, put) = fx.put_evidence("laptop", MISSION, &over).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{put}");
    assert_eq!(put["error"], "payload_too_large");

    let (status, put) = fx.put_evidence("laptop", MISSION, b"").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{put}");
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn evidence_admitted_for_another_mission_is_unknown_here() {
    // A3: cross-mission read by bare hash. `stranger` holds mission B only.
    let fx = fixture(&["laptop", "stranger"], &[], &["stranger"]).await;
    let secret = b"mission B confidential".as_slice();
    let (status, put) = fx.put_evidence("stranger", OTHER_MISSION, secret).await;
    assert_eq!(status, StatusCode::OK, "{put}");
    let (digest, size) = reference(secret);

    let before = fx.snapshot();
    let (status, refused) = fx.publish("laptop", body("cp-1", &[(&digest, size)])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["error"], "evidence_unreadable");
    assert_eq!(refused["evidence"][0]["status"], "unknown");
    let (status, bytes) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!String::from_utf8_lossy(&bytes).contains("confidential"));
    assert_eq!(fx.snapshot(), before, "a refusal writes nothing");
}

#[tokio::test]
async fn a_mailbox_body_in_the_host_cas_is_not_evidence() {
    // A3 and A7: a hash the host holds, but no upload of this mission admitted.
    let fx = fixture(&["laptop"], &[], &[]).await;
    let held = b"a pilot message body".as_slice();
    fx.cas_put(held);
    let (digest, size) = reference(held);
    let (status, refused) = fx.publish("laptop", body("cp-1", &[(&digest, size)])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["evidence"][0]["status"], "unknown");
    let (status, _) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

impl Fixture {
    fn cas_put(&self, bytes: &[u8]) {
        use cosmon_core::cas::CasStore;
        self.cas().put(bytes).unwrap();
    }
}

#[tokio::test]
async fn a_foreign_digest_and_a_random_digest_are_answered_identically() {
    // I4: no observable difference between "held for another mission" and
    // "held by nobody", for the reads, for publication and for the upload.
    let fx = fixture(&["laptop", "stranger"], &[], &["stranger"]).await;
    let foreign = b"foreign bytes".as_slice();
    fx.put_evidence("stranger", OTHER_MISSION, foreign).await;
    let (foreign_digest, size) = reference(foreign);
    let random_digest = sha(b"bytes nobody ever uploaded");

    let (foreign_status, foreign_body) = fx.get_evidence("laptop", MISSION, &foreign_digest).await;
    let (random_status, random_body) = fx.get_evidence("laptop", MISSION, &random_digest).await;
    assert_eq!(foreign_status, random_status);
    assert_eq!(foreign_body, random_body);

    let strip = |mut value: Value| {
        value["evidence"][0]
            .as_object_mut()
            .unwrap()
            .remove("sha256");
        value
    };
    let (a_status, a_body) = fx
        .publish("laptop", body("cp-a", &[(&foreign_digest, size)]))
        .await;
    let (b_status, b_body) = fx
        .publish("laptop", body("cp-b", &[(&random_digest, size)]))
        .await;
    assert_eq!(a_status, b_status);
    assert_eq!(strip(a_body), strip(b_body));

    // S-EVPUT: a blob the host already holds (admitted for mission B) and a
    // fresh one answer alike, up to the digest itself.
    let held = b"already held".as_slice();
    fx.put_evidence("stranger", OTHER_MISSION, held).await;
    let (held_status, mut held_body) = fx.put_evidence("laptop", MISSION, held).await;
    let (fresh_status, mut fresh_body) = fx.put_evidence("laptop", MISSION, b"fresh bytes!").await;
    assert_eq!(held_status, fresh_status);
    for body in [&mut held_body, &mut fresh_body] {
        body.as_object_mut().unwrap().remove("received_at");
        body["evidence"].as_object_mut().unwrap().remove("sha256");
    }
    // Same length on purpose: size is the only thing left, and it matches.
    assert_eq!(
        held_body["evidence"]["size"],
        fresh_body["evidence"]["size"]
    );
    assert_eq!(held_body, fresh_body);
}

#[tokio::test]
async fn a_corrupt_blob_is_mismatched_never_sent_and_a_reupload_repairs_it() {
    // A4 and A6: swap or poison, then a successful upload must repair.
    let fx = fixture(&["laptop"], &[], &[]).await;
    let bytes = b"original evidence".as_slice();
    complete_checkpoint(&fx, "laptop", "cp-1", bytes).await;
    let (digest, _) = reference(bytes);
    std::fs::write(fx.blob_path(&digest), b"swapped evidence").unwrap();

    let (status, shown) = fx.show("laptop", "cp-1").await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["evidence"][0]["status"], "mismatched");
    assert_eq!(shown["completeness"], "incomplete");
    let (status, sent) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!String::from_utf8_lossy(&sent).contains("swapped"));
    assert_eq!(
        serde_json::from_slice::<Value>(&sent).unwrap()["error"],
        "corrupt_evidence"
    );

    let (status, put) = fx.put_evidence("laptop", MISSION, bytes).await;
    assert_eq!(status, StatusCode::OK, "{put}");
    let (_, shown) = fx.show("laptop", "cp-1").await;
    assert_eq!(shown["completeness"], "complete");
    let (status, fetched) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!((status, fetched.as_slice()), (StatusCode::OK, bytes));
}

#[tokio::test]
async fn a_lost_blob_makes_the_checkpoint_incomplete_until_identical_bytes_return() {
    // A5: completeness is derived at each read, never stored.
    let fx = fixture(&["laptop"], &[], &[]).await;
    let bytes = b"decaying evidence".as_slice();
    complete_checkpoint(&fx, "laptop", "cp-1", bytes).await;
    let (digest, _) = reference(bytes);
    std::fs::remove_file(fx.blob_path(&digest)).unwrap();

    let (_, shown) = fx.show("laptop", "cp-1").await;
    assert_eq!(shown["evidence"][0]["status"], "missing");
    assert_eq!(shown["completeness"], "incomplete");
    let (status, _) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    fx.put_evidence("laptop", MISSION, bytes).await;
    let (_, shown) = fx.show("laptop", "cp-1").await;
    assert_eq!(shown["completeness"], "complete");
}

#[tokio::test]
async fn a_store_failure_answers_the_request_and_never_yields_a_status() {
    // I7: a read error that is not absence is custody_unavailable.
    let fx = fixture(&["laptop"], &[], &[]).await;
    let bytes = b"evidence behind a failing store".as_slice();
    complete_checkpoint(&fx, "laptop", "cp-1", bytes).await;
    let (digest, _) = reference(bytes);
    let path = fx.blob_path(&digest);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    let (status, shown) = fx.show("laptop", "cp-1").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{shown}");
    assert_eq!(shown["error"], "custody_unavailable");
    assert!(shown.get("evidence").is_none() && shown.get("completeness").is_none());
    let (status, bytes) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
        "custody_unavailable"
    );
}

#[tokio::test]
async fn publication_is_idempotent_by_id_and_answers_a_retry_before_resolving() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let bytes = b"retry evidence".as_slice();
    complete_checkpoint(&fx, "laptop", "cp-1", bytes).await;
    let (digest, size) = reference(bytes);

    // The blob is gone, yet the identical retry is answered from the record.
    std::fs::remove_file(fx.blob_path(&digest)).unwrap();
    let before = fx.snapshot();
    let (status, retry) = fx.publish("laptop", body("cp-1", &[(&digest, size)])).await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(retry["duplicate"], true);

    // The same id with other content is a collision and the first record stays.
    let (status, collision) = fx.publish("laptop", body("cp-1", &[])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{collision}");
    assert_eq!(collision["error"], "key_collision");
    // Neither the retry nor the collision touched any file.
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_checkpoint_citing_nothing_is_accepted_as_none_cited() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let (status, published) = fx.publish("laptop", body("cp-1", &[])).await;
    assert_eq!(status, StatusCode::OK, "{published}");
    assert_eq!(published["duplicate"], false);
    let (_, shown) = fx.show("laptop", "cp-1").await;
    assert_eq!(shown["completeness"], "none_cited");
    assert_eq!(shown["evidence"], json!([]));
}

#[tokio::test]
async fn at_most_100_references_are_accepted() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let bytes = b"padding".as_slice();
    fx.put_evidence("laptop", MISSION, bytes).await;
    let (digest, size) = reference(bytes);
    let hundred = vec![(digest.as_str(), size); 100];
    let (status, ok) = fx.publish("laptop", body("cp-100", &hundred)).await;
    assert_eq!(status, StatusCode::OK, "{ok}");
    let (_, shown) = fx.show("laptop", "cp-100").await;
    assert_eq!(shown["evidence"].as_array().unwrap().len(), 100);

    let before = fx.snapshot();
    let over = vec![(digest.as_str(), size); 101];
    let (status, refused) = fx.publish("laptop", body("cp-101", &over)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_v1_checkpoint_is_readable_and_reports_its_citations_unresolvable() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let store = CheckpointStore::new(&fx.tenant_state);
    let mut v1 = cosmon_pilot_checkpoint::PilotCheckpoint::new(
        "legacy",
        MISSION,
        "local-pilot",
        1,
        Utc::now(),
    )
    .unwrap();
    v1.evidence_refs
        .push(cosmon_pilot_checkpoint::LegacyEvidenceRef::new("artifact/notes").into());
    store.publish(&v1).unwrap();

    let (status, shown) = fx.show("laptop", "legacy").await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["checkpoint"]["schema"], "cosmon.checkpoint/v1");
    assert_eq!(shown["evidence"][0]["status"], "unresolvable");
    assert_eq!(shown["completeness"], "incomplete");
}

#[tokio::test]
async fn reads_write_nothing() {
    // I8.
    let fx = fixture(&["laptop"], &[], &[]).await;
    complete_checkpoint(&fx, "laptop", "cp-1", b"first").await;
    complete_checkpoint(&fx, "laptop", "cp-2", b"second").await;
    let (digest, _) = reference(b"first");
    let before = fx.snapshot();
    let (status, _) = fx.show("laptop", "cp-1").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = fx.compare("laptop", "cp-1", "?against=cp-2").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = fx.get_evidence("laptop", MISSION, &digest).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = fx.get_evidence("laptop", MISSION, &sha(b"nobody")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_comparison_is_never_agree_over_an_incomplete_side() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    complete_checkpoint(&fx, "laptop", "cp-1", b"first").await;
    complete_checkpoint(&fx, "laptop", "cp-2", b"second").await;
    let (digest, _) = reference(b"second");
    std::fs::remove_file(fx.blob_path(&digest)).unwrap();

    let (status, report) = fx.compare("laptop", "cp-1", "?against=cp-2").await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["revision"]["completeness"], "complete");
    assert_eq!(report["against"]["completeness"], "incomplete");
    assert_ne!(report["drift"]["verdict"], "AGREE");
    let classes: Vec<_> = report["drift"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["class"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        classes.iter().any(|class| class == "unresolved_evidence"),
        "{classes:?}"
    );
    assert!(!report.to_string().contains("portable"));
}

#[tokio::test]
async fn a_comparison_names_its_second_operand_in_the_same_mission() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    complete_checkpoint(&fx, "laptop", "cp-1", b"first").await;
    let before = fx.snapshot();
    for (query, status, code) in [
        ("", StatusCode::BAD_REQUEST, "invalid_json_body"),
        ("?against=", StatusCode::BAD_REQUEST, "invalid_json_body"),
        (
            "?against=../x",
            StatusCode::BAD_REQUEST,
            "invalid_json_body",
        ),
        (
            "?against=cp-1&x=1",
            StatusCode::BAD_REQUEST,
            "invalid_json_body",
        ),
        ("?against=nope", StatusCode::NOT_FOUND, "unknown_checkpoint"),
    ] {
        let (got, body) = fx.compare("laptop", "cp-1", query).await;
        assert_eq!(
            (got, body["error"].as_str()),
            (status, Some(code)),
            "{query}"
        );
    }
    let (got, body) = fx.compare("laptop", "nope", "?against=cp-1").await;
    assert_eq!(got, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn an_unknown_revision_is_not_found_and_an_invalid_one_is_refused() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let (status, body) = fx.show("laptop", "nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "unknown_checkpoint");
    let (status, body) = fx.show("laptop", "a%20b").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn the_per_mission_allowance_refuses_a_1001st_digest_with_evidence_limit() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let store = CheckpointStore::new(&fx.tenant_state);
    let mission = MissionId::new(MISSION).unwrap();
    let cas = fx.cas();
    for n in 0..1000 {
        let bytes = format!("blob {n}").into_bytes();
        store
            .admit_evidence(
                &mission,
                &ContentHash::new(sha(&bytes)).unwrap(),
                &bytes,
                &cas,
            )
            .unwrap();
    }
    let (status, refused) = fx.put_evidence("laptop", MISSION, b"one too many").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["error"], "evidence_limit");
    // An admitted digest can still be repeated: no new admission is charged.
    let (status, again) = fx.put_evidence("laptop", MISSION, b"blob 7").await;
    assert_eq!(status, StatusCode::OK, "{again}");
}

#[tokio::test]
async fn write_routes_need_sessions_write_and_read_routes_need_sessions_read() {
    let fx = fixture(
        &["writer", "reader", "outsider"],
        &[
            ("reader", &[SESSIONS_READ]),
            ("outsider", &["cosmon:work:write"]),
        ],
        &[],
    )
    .await;
    complete_checkpoint(&fx, "writer", "cp-1", b"scoped").await;
    let (digest, size) = reference(b"scoped");
    let before = fx.snapshot();
    for (status, body) in [
        fx.put_evidence("reader", MISSION, b"x").await,
        fx.publish("reader", body("cp-2", &[(&digest, size)])).await,
        fx.show("outsider", "cp-1").await,
        fx.compare("outsider", "cp-1", "?against=cp-1").await,
    ] {
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "scope_missing");
    }
    let (status, _) = fx.get_evidence("outsider", MISSION, &digest).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, shown) = fx.show("reader", "cp-1").await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let (status, _) = fx.get_evidence("reader", MISSION, &digest).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn another_mission_in_the_path_is_refused() {
    let fx = fixture(&["laptop", "stranger"], &[], &["stranger"]).await;
    complete_checkpoint(&fx, "laptop", "cp-1", b"mine").await;
    let (digest, size) = reference(b"mine");
    let before = fx.snapshot();
    for (status, body) in [
        fx.request(
            "stranger",
            "GET",
            &format!("/v1/pilot/{MISSION}/checkpoints/cp-1"),
            None,
        )
        .await,
        fx.request(
            "stranger",
            "POST",
            &format!("/v1/pilot/{MISSION}/checkpoints"),
            Some(body("cp-2", &[(&digest, size)])),
        )
        .await,
        fx.request(
            "laptop",
            "GET",
            &format!("/v1/pilot/{OTHER_MISSION}/checkpoints/cp-1"),
            None,
        )
        .await,
        fx.put_evidence("laptop", OTHER_MISSION, b"x").await,
    ] {
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "binding_missing");
    }
    let (status, _) = fx.get_evidence("stranger", MISSION, &digest).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_record_over_262144_bytes_is_refused_as_too_large_and_writes_nothing() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let before = fx.snapshot();
    let mut big = body("cp-big", &[]);
    big["open_risks"] = json!(["x".repeat(300_000)]);
    let (status, refused) = fx.publish("laptop", big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
    assert_eq!(refused["error"], "payload_too_large");
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn concurrent_publications_of_one_id_with_different_content_leave_one_winner() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let variant = |n: u8| {
        let mut candidate = body("cp-race", &[]);
        candidate["open_risks"] = json!([format!("variant {n}")]);
        candidate
    };
    let (a, b, c, d) = tokio::join!(
        fx.publish("laptop", variant(0)),
        fx.publish("laptop", variant(1)),
        fx.publish("laptop", variant(2)),
        fx.publish("laptop", variant(3)),
    );
    let results = [a, b, c, d];
    let created = results
        .iter()
        .filter(|(status, body)| *status == StatusCode::OK && body["duplicate"] == false)
        .count();
    assert_eq!(created, 1, "{results:?}");
    for (status, body) in results.iter().filter(|(s, _)| *s != StatusCode::OK) {
        assert_eq!(*status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "key_collision");
    }
}

/// F1 of the adversarial review: two missions whose ids differ only by case
/// must not read, compare or collide with each other's checkpoints, whatever
/// the filesystem does with the two spellings.
#[tokio::test]
async fn missions_differing_only_by_case_do_not_see_each_others_checkpoints() {
    let fx = fixture(&["laptop", "case-pilot"], &[], &[]).await;
    complete_checkpoint(&fx, "laptop", "cp-1", b"lowercase mission evidence").await;
    let upper = |tail: &str| format!("/v1/pilot/{CASE_MISSION}/checkpoints{tail}");
    let lower_before = fx.show("laptop", "cp-1").await;

    let (status, shown) = fx.request("case-pilot", "GET", &upper("/cp-1"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{shown}");
    assert_eq!(shown["error"], "unknown_checkpoint");
    let (status, compared) = fx
        .request(
            "case-pilot",
            "GET",
            &upper("/cp-1/comparison?against=cp-1"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{compared}");

    // The same id with other content is a first publication here, not a
    // key_collision that would reveal the other mission's record.
    let (status, published) = fx
        .request("case-pilot", "POST", &upper(""), Some(body("cp-1", &[])))
        .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    assert_eq!(published["duplicate"], false);
    let (_, lower_after) = fx.show("laptop", "cp-1").await;
    assert_eq!(lower_after["checkpoint"], lower_before.1["checkpoint"]);
    assert_eq!(lower_after["evidence"], lower_before.1["evidence"]);
    let (_, own) = fx.request("case-pilot", "GET", &upper("/cp-1"), None).await;
    assert_eq!(own["completeness"], "none_cited");
}

/// F3 of the adversarial review: the record bound is checked before any
/// evidence is resolved, so an oversized record that cites references is
/// refused as too large without hashing a byte of them. The observable
/// difference is the answer: resolving first would say `evidence_unreadable`.
#[tokio::test]
async fn an_oversized_record_is_refused_before_its_evidence_is_resolved() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let (digest, size) = reference(b"never admitted");
    let mut big = body("cp-big-cited", &[(&digest, size)]);
    big["open_risks"] = json!(["x".repeat(300_000)]);
    let before = fx.snapshot();
    let (status, refused) = fx.publish("laptop", big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
    assert_eq!(refused["error"], "payload_too_large");
    assert_eq!(fx.snapshot(), before);
}

#[tokio::test]
async fn a_record_just_under_the_262144_byte_bound_is_accepted() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let mut near = body("cp-near", &[]);
    near["open_risks"] = json!(["x".repeat(262_144 - 1_000)]);
    let (status, published) = fx.publish("laptop", near).await;
    assert_eq!(status, StatusCode::OK, "{published}");
}

/// The bound is inclusive: the largest accepted record is exactly 262144
/// bytes on disk and one more byte is refused. The server stamps the time, so
/// the padding that reaches the bound is searched, not computed.
#[tokio::test]
async fn the_record_bound_is_inclusive_at_exactly_262144_bytes() {
    let fx = fixture(&["laptop"], &[], &[]).await;
    let attempt = |n: usize, pad: usize| {
        let mut candidate = body(&format!("cp-bound-{n}"), &[]);
        candidate["open_risks"] = json!(["x".repeat(pad)]);
        candidate
    };
    let (mut accepted, mut refused) = (200_000usize, 300_000usize);
    let mut n = 0;
    while refused - accepted > 1 {
        let pad = usize::midpoint(accepted, refused);
        n += 1;
        let (status, answer) = fx.publish("laptop", attempt(n, pad)).await;
        match status {
            StatusCode::OK => accepted = pad,
            StatusCode::PAYLOAD_TOO_LARGE => refused = pad,
            other => panic!("unexpected {other}: {answer}"),
        }
    }
    let largest = fx
        .snapshot()
        .into_iter()
        .filter(|(path, _)| path.to_string_lossy().contains("/checkpoints/"))
        .map(|(_, bytes)| bytes.len())
        .max()
        .unwrap();
    assert_eq!(largest, 262_144, "the largest accepted record");
}

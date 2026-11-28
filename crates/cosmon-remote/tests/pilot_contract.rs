// SPDX-License-Identifier: AGPL-3.0-only

//! Pilot presence and message requests carry attachment evidence and never a
//! mission, attachment, author, role or lease field in the body (issue #212,
//! W7a and W7b).

use cosmon_core::collaboration::{AttachmentId, AttachmentProof};
use cosmon_remote::pilot::AttachRequest;
use cosmon_remote::{Client, Profile};
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn pilot_commands_reach_the_four_presence_routes_with_attachment_evidence() {
    let server = MockServer::start().await;
    let mut profile = Profile::from_host(server.uri());
    profile.sub = "pilot".into();
    profile.aud = "cosmon-rpp".into();
    profile.oidc_url = "https://issuer.invalid".into();
    profile.phone_home = false;
    let client = Client::new(&profile, Some("test-bearer".into())).unwrap();
    let attachment = AttachmentId::from_random([1; 8]);
    let proof = AttachmentProof::from_secret_bytes([2; 32]);
    let base = || {
        Mock::given(header("authorization", "Bearer test-bearer"))
            .and(header("cosmon-attachment", attachment.as_str()))
            .and(header("cosmon-attachment-proof", proof.expose_secret()))
    };
    let mission = "task-20261120-b000";
    let own = format!("/v1/pilot/{mission}/attachments/{attachment}");
    base()
        .and(method("POST"))
        .and(path(format!("/v1/pilot/{mission}/attachments")))
        .and(body_json(json!({"idempotency_key":"k1","label":"laptop"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"duplicate":false})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("PUT"))
        .and(path(format!("{own}/heartbeat")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("DELETE"))
        .and(path(own.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"detached":true})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("GET"))
        .and(path(format!("/v1/pilot/{mission}/attachments")))
        .and(query_param("limit", "1"))
        .and(query_param("after", attachment.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"attachments":[]})))
        .expect(1)
        .mount(&server)
        .await;
    let body = AttachRequest {
        idempotency_key: "k1".into(),
        label: Some("laptop".into()),
    };
    client
        .pilot_attach(mission, &attachment, &proof, &body)
        .await
        .unwrap();
    client
        .pilot_heartbeat(mission, &attachment, &proof)
        .await
        .unwrap();
    client
        .pilot_detach(mission, &attachment, &proof)
        .await
        .unwrap();
    client
        .pilot_peers(mission, &attachment, &proof, Some(attachment.as_str()), 1)
        .await
        .unwrap();
}

#[test]
fn attach_dto_refuses_authority_fields() {
    for forged in [
        json!({"idempotency_key":"k","role":"primary"}),
        json!({"idempotency_key":"k","lease_epoch":1}),
        json!({"idempotency_key":"k","mission":"task-20261120-b000"}),
    ] {
        assert!(serde_json::from_value::<AttachRequest>(forged).is_err());
    }
}

/// W7b: send, pull and ack reach the three mailbox routes with attachment
/// evidence; the send body names no author or mission.
#[tokio::test]
async fn pilot_commands_reach_the_three_mailbox_routes_with_attachment_evidence() {
    use cosmon_remote::pilot::SendRequest;
    let server = MockServer::start().await;
    let mut profile = Profile::from_host(server.uri());
    profile.sub = "pilot".into();
    profile.aud = "cosmon-rpp".into();
    profile.oidc_url = "https://issuer.invalid".into();
    profile.phone_home = false;
    let client = Client::new(&profile, Some("test-bearer".into())).unwrap();
    let attachment = AttachmentId::from_random([1; 8]);
    let proof = AttachmentProof::from_secret_bytes([2; 32]);
    let base = || {
        Mock::given(header("authorization", "Bearer test-bearer"))
            .and(header("cosmon-attachment", attachment.as_str()))
            .and(header("cosmon-attachment-proof", proof.expose_secret()))
    };
    let mission = "task-20261121-b000";
    let messages = format!("/v1/pilot/{mission}/messages");
    base()
        .and(method("POST"))
        .and(path(messages.clone()))
        .and(body_json(
            json!({"idempotency_key":"k1","to":"att-0202020202020202","message":"hi","expires_in_secs":60}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"duplicate":false})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("GET"))
        .and(path(messages.clone()))
        .and(query_param("limit", "5"))
        .and(query_param("after", "7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"messages":[]})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("POST"))
        .and(path(format!("{messages}/rmsg-0011/ack")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"duplicate":false})))
        .expect(1)
        .mount(&server)
        .await;
    let body = SendRequest {
        idempotency_key: "k1".into(),
        to: "att-0202020202020202".into(),
        message: "hi".into(),
        expires_in_secs: Some(60),
    };
    client
        .pilot_send(mission, &attachment, &proof, &body)
        .await
        .unwrap();
    client
        .pilot_pull(mission, &attachment, &proof, Some(7), 5)
        .await
        .unwrap();
    client
        .pilot_ack(mission, "rmsg-0011", &attachment, &proof)
        .await
        .unwrap();
}

#[test]
fn send_dto_refuses_author_and_mission_fields() {
    use cosmon_remote::pilot::SendRequest;
    for forged in [
        json!({"idempotency_key":"k","to":"x","message":"m","from":"att-1"}),
        json!({"idempotency_key":"k","to":"x","message":"m","mission":"task-20261121-b000"}),
    ] {
        assert!(serde_json::from_value::<SendRequest>(forged).is_err());
    }
}

fn pilot_client(server: &MockServer) -> Client {
    let mut profile = Profile::from_host(server.uri());
    profile.sub = "pilot".into();
    profile.aud = "cosmon-rpp".into();
    profile.oidc_url = "https://issuer.invalid".into();
    profile.phone_home = false;
    Client::new(&profile, Some("test-bearer".into())).unwrap()
}

/// W7c: the checkpoint and evidence verbs reach the five routes with
/// attachment evidence; the evidence path carries the SHA-256 the client
/// computed from the bytes it sends.
#[tokio::test]
async fn pilot_commands_reach_the_checkpoint_and_evidence_routes_with_attachment_evidence() {
    use sha2::{Digest, Sha256};
    let server = MockServer::start().await;
    let client = pilot_client(&server);
    let attachment = AttachmentId::from_random([1; 8]);
    let proof = AttachmentProof::from_secret_bytes([2; 32]);
    let base = || {
        Mock::given(header("authorization", "Bearer test-bearer"))
            .and(header("cosmon-attachment", attachment.as_str()))
            .and(header("cosmon-attachment-proof", proof.expose_secret()))
    };
    let mission = "task-20261128-b000";
    let evidence = b"cited bytes".to_vec();
    let digest = format!("{:x}", Sha256::digest(&evidence));
    let checkpoint = json!({"schema":"cosmon.checkpoint/v2","id":"cp-1","lease_epoch":1});
    base()
        .and(method("PUT"))
        .and(path(format!("/v1/pilot/{mission}/evidence/{digest}")))
        .and(header("content-type", "application/octet-stream"))
        .and(wiremock::matchers::body_bytes(evidence.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"evidence":{}})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("GET"))
        .and(path(format!("/v1/pilot/{mission}/evidence/{digest}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(evidence.clone()))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("POST"))
        .and(path(format!("/v1/pilot/{mission}/checkpoints")))
        .and(body_json(checkpoint.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"duplicate":false})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("GET"))
        .and(path(format!("/v1/pilot/{mission}/checkpoints/cp-1")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"completeness":"complete"})))
        .expect(1)
        .mount(&server)
        .await;
    base()
        .and(method("GET"))
        .and(path(format!(
            "/v1/pilot/{mission}/checkpoints/cp-1/comparison"
        )))
        .and(query_param("against", "cp-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"drift":{}})))
        .expect(1)
        .mount(&server)
        .await;

    client
        .pilot_evidence_put(mission, evidence.clone(), &attachment, &proof)
        .await
        .unwrap();
    let fetched = client
        .pilot_evidence_get(mission, &digest, &attachment, &proof)
        .await
        .unwrap();
    assert_eq!(fetched, evidence);
    client
        .pilot_checkpoint_publish(mission, &attachment, &proof, &checkpoint)
        .await
        .unwrap();
    client
        .pilot_checkpoint_show(mission, "cp-1", &attachment, &proof)
        .await
        .unwrap();
    client
        .pilot_checkpoint_compare(mission, "cp-1", "cp-2", &attachment, &proof)
        .await
        .unwrap();
}

/// A host that answers an evidence read with other bytes than the digest
/// names does not get them accepted: the client re-hashes what it receives.
#[tokio::test]
async fn evidence_get_refuses_bytes_that_do_not_match_the_requested_digest() {
    use sha2::{Digest, Sha256};
    let server = MockServer::start().await;
    let client = pilot_client(&server);
    let attachment = AttachmentId::from_random([1; 8]);
    let proof = AttachmentProof::from_secret_bytes([2; 32]);
    let digest = format!("{:x}", Sha256::digest(b"what was asked for"));
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"something else".to_vec()))
        .mount(&server)
        .await;
    let error = client
        .pilot_evidence_get("task-20261128-b000", &digest, &attachment, &proof)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("do not match"),
        "unexpected error: {error}"
    );
}

/// A refusal of an evidence read surfaces the host's code, not bytes.
#[tokio::test]
async fn evidence_get_surfaces_a_host_refusal() {
    let server = MockServer::start().await;
    let client = pilot_client(&server);
    let attachment = AttachmentId::from_random([1; 8]);
    let proof = AttachmentProof::from_secret_bytes([2; 32]);
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(422).set_body_json(json!({"error":"evidence_unreadable"})),
        )
        .mount(&server)
        .await;
    let error = client
        .pilot_evidence_get("task-20261128-b000", &"0".repeat(64), &attachment, &proof)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, cosmon_remote::Error::Api { status: 422, body, .. } if body["error"] == "evidence_unreadable"),
        "unexpected error: {error:?}"
    );
}

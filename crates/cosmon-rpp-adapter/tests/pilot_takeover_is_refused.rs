// SPDX-License-Identifier: AGPL-3.0-only

//! W7d checks the collaboration refusal boundary through the shipped server.

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use chrono::Utc;
use cosmon_core::collaboration::{
    AdmittedIdentity, BindingSpec, CollaborationCapability, CollaborationScope,
};
use cosmon_core::id::MoleculeId;
use cosmon_oidc_testkit::{IssueJwt, OidcMock, TenantWorkspace};
use cosmon_rpp_adapter::nucleon_map::{render_oidc_identity_toml, HabilitationBindingSpec};
use cosmon_state::collaboration::CollaborationBindingStore;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

const MISSION: &str = "task-20261128-d001";
const SUBJECT: &str = "w7d-pilot";
const SCOPES: &[&str] = &["cosmon:sessions:read", "cosmon:sessions:write"];

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Include directory names as well as file bytes, so creating an empty store
/// or lock is also visible. Keys are relative to the root under test.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if entry.file_type().unwrap().is_dir() {
                entries.insert(relative, None);
                walk(root, &path, entries);
            } else {
                entries.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut entries = BTreeMap::new();
    walk(root, root, &mut entries);
    entries
}

#[tokio::test]
async fn collaboration_cannot_take_over_or_exercise_lifecycle_authority() {
    let home = tempfile::tempdir().unwrap();
    let tenant = TenantWorkspace::new("sandbox");
    tenant
        .tenant()
        .insert_molecule(MISSION, &json!({"status": "running"}))
        .unwrap();
    fs::write(
        tenant.tenant_root().join(".cosmon/config.toml"),
        "[harvest_authority]\nremote = \"sealed\"\n",
    )
    .unwrap();
    let oidc = OidcMock::start().await;
    let audience = &oidc.audiences()[0];
    let state = home.path().join("state");
    oidc.write_jwks_file(&state).unwrap();
    let nucleon_dir = state.join("nucleons/sandbox");
    fs::create_dir_all(&nucleon_dir).unwrap();
    let identity = HabilitationBindingSpec {
        noyau: tenant.noyau().to_owned(),
        sub: SUBJECT.to_owned(),
        issuer: oidc.issuer().to_owned(),
        audience: audience.to_owned(),
        nucleon_id: None,
        phase: None,
        scopes: SCOPES.iter().map(|scope| (*scope).to_owned()).collect(),
        sealed_at: None,
    };
    fs::write(
        nucleon_dir.join("oidc-identity.toml"),
        render_oidc_identity_toml(&identity).unwrap(),
    )
    .unwrap();
    let (binding, proof) = CollaborationBindingStore::new(tenant.state_dir())
        .provision(
            BindingSpec {
                identity: AdmittedIdentity::new(oidc.issuer(), SUBJECT, audience, tenant.noyau())
                    .unwrap(),
                capability: CollaborationCapability::PilotMission {
                    mission: MoleculeId::new(MISSION).unwrap(),
                },
                scopes: [
                    CollaborationScope::SessionsWrite,
                    CollaborationScope::SessionsRead,
                ]
                .into_iter()
                .collect(),
                label: None,
            },
            Utc::now(),
        )
        .unwrap();
    let token = oidc.issue(&IssueJwt {
        subject: SUBJECT,
        audience: Some(audience),
        scopes: SCOPES,
        lifetime_secs: Some(3600),
        jti: None,
    });

    let config = home.path().join("rpp.toml");
    fs::write(
        &config,
        format!(
            "state_dir = {:?}\ngalaxies_root = {:?}\n",
            state.to_str().unwrap(),
            tenant.galaxies_root().to_str().unwrap()
        ),
    )
    .unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = reservation.local_addr().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cosmon-rpp-adapter"));
    command
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .current_dir(home.path())
        .arg("--config")
        .arg(config)
        .arg("--bind")
        .arg(addr.to_string());
    drop(reservation);
    let mut server = Server(command.spawn().unwrap());
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let base = format!("http://{addr}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert_eq!(server.0.try_wait().unwrap(), None, "server exited at boot");
        if http.get(format!("{base}/healthz")).send().await.is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "server did not become ready");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let request = |method, path: &str| {
        http.request(method, format!("{base}{path}"))
            .bearer_auth(&token)
            .header("cosmon-attachment", binding.attachment.to_string())
            .header("cosmon-attachment-proof", proof.expose_secret())
    };
    let pilot = format!("/v1/pilot/{MISSION}");
    let attach = request(Method::POST, &format!("{pilot}/attachments"))
        .json(&json!({"idempotency_key": "w7d-control"}))
        .send()
        .await
        .unwrap();
    let status = attach.status();
    let attached = attach.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "pilot attachment: {attached}");
    let peers = request(Method::GET, &format!("{pilot}/attachments"))
        .send()
        .await
        .unwrap();
    assert_eq!(peers.status(), StatusCode::OK);

    let host_before = snapshot(home.path());
    let tenant_before = snapshot(tenant.tenant_root());
    for (id, endpoint) in [
        (
            "S-TKREQ",
            request(Method::POST, &format!("{pilot}/takeover-requests"))
                .json(&json!({"idempotency_key": "w7d-request"})),
        ),
        (
            "S-TKGET",
            request(
                Method::GET,
                &format!("{pilot}/takeover-requests/w7d-request"),
            ),
        ),
    ] {
        let response = endpoint.send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND, "X-TAKEOVER {id}: {body}");
        assert!(body.is_empty(), "X-TAKEOVER {id} disclosed a body: {body}");
        assert!(
            snapshot(home.path()) == host_before,
            "X-TAKEOVER {id} wrote host state"
        );
        assert!(
            snapshot(tenant.tenant_root()) == tenant_before,
            "X-TAKEOVER {id} wrote tenant state"
        );
    }

    // The established molecule routes have their own authority. A pilot
    // binding, even with the sessions write scope, cannot exercise it.
    let tenant_state_before = snapshot(tenant.state_dir());
    for (method, path) in [
        (Method::POST, "/v1/molecules".to_owned()),
        (Method::POST, "/v1/molecules/merge".to_owned()),
        (Method::POST, format!("/v1/molecules/{MISSION}/collapse")),
        (
            Method::PUT,
            format!("/v1/molecules/{MISSION}/collapse-receipts/w7d"),
        ),
        (Method::POST, format!("/v1/molecules/{MISSION}/evolve")),
        (Method::POST, format!("/v1/molecules/{MISSION}/freeze")),
        (Method::POST, format!("/v1/molecules/{MISSION}/stuck")),
        (Method::POST, format!("/v1/molecules/{MISSION}/resurrect")),
        (Method::POST, format!("/v1/molecules/{MISSION}/decay")),
        (Method::POST, format!("/v1/molecules/{MISSION}/transform")),
        (Method::POST, format!("/v1/molecules/{MISSION}/tackle")),
        (Method::POST, format!("/v1/molecules/{MISSION}/run")),
        (Method::POST, format!("/v1/molecules/{MISSION}/done")),
    ] {
        let response = request(method.clone(), &path)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["error"], "forbidden", "{method} {path}: {body}");
        assert!(
            snapshot(tenant.state_dir()) == tenant_state_before,
            "{method} {path} wrote tenant state"
        );
    }
}

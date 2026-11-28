// SPDX-License-Identifier: AGPL-3.0-only

//! Pilot presence and message commands (issue #212, W7a and W7b). The
//! attachment and its proof come from the profile and the private credential
//! store, exactly as for `work`; the host takes mission, attachment and
//! author from the binding.

use clap::Subcommand;
use cosmon_remote::canon;
use cosmon_remote::credential::CredentialStore;
use cosmon_remote::pilot::{AttachRequest, SendRequest};
use cosmon_remote::{Error, Profile, Result};

#[derive(Debug, Subcommand)]
pub(crate) enum PilotCmd {
    #[command(about = format!("Attach the bound attachment to its mission, at most two per mission ({})", canon::POST_V1_PILOT_MISSION_ATTACHMENTS.label()))]
    Attach {
        mission: String,
        /// Keep this key unchanged when retrying a lost response.
        #[arg(long)]
        key: String,
        /// Display label; never authority.
        #[arg(long)]
        label: Option<String>,
    },
    #[command(about = format!("Record a server-observed heartbeat, at most one per 10 seconds ({})", canon::PUT_V1_PILOT_MISSION_ATTACHMENTS_ATTACHMENT_HEARTBEAT.label()))]
    Heartbeat { mission: String },
    #[command(about = format!("Withdraw the bound attachment's presence; safe to repeat ({})", canon::DELETE_V1_PILOT_MISSION_ATTACHMENTS_ATTACHMENT.label()))]
    Detach { mission: String },
    #[command(about = format!("List one page of the mission's attachments ({})", canon::GET_V1_PILOT_MISSION_ATTACHMENTS.label()))]
    Peers {
        mission: String,
        /// Cursor: the last attachment of the previous page.
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    #[command(about = format!("Send a message to a pilot of the mission, at most 65536 bytes ({})", canon::POST_V1_PILOT_MISSION_MESSAGES.label()))]
    Send {
        mission: String,
        /// Recipient: an attachment or local session piloting the mission.
        #[arg(long)]
        to: String,
        /// Keep this key unchanged when retrying a lost response.
        #[arg(long)]
        key: String,
        /// Message body.
        #[arg(long)]
        message: String,
        /// Seconds after which an unacknowledged message reads as expired.
        #[arg(long = "expires-in", value_name = "SECONDS")]
        expires_in: Option<u64>,
    },
    #[command(about = format!("List unacknowledged messages without consuming them ({})", canon::GET_V1_PILOT_MISSION_MESSAGES.label()))]
    Inbox {
        mission: String,
        /// Cursor: the last sequence of the previous page.
        #[arg(long)]
        after: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    #[command(about = format!("Acknowledge one message after its safe point; safe to repeat ({})", canon::POST_V1_PILOT_MISSION_MESSAGES_KEY_ACK.label()))]
    Ack { mission: String, key: String },
    /// Checkpoints of the mission; mission and author come from the binding.
    Checkpoint {
        #[command(subcommand)]
        sub: CheckpointCmd,
    },
    /// Evidence bytes of the mission, addressed by SHA-256.
    Evidence {
        #[command(subcommand)]
        sub: EvidenceCmd,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum CheckpointCmd {
    #[command(about = format!("Publish a v2 checkpoint from a JSON file, idempotent by id; every cited evidence must be uploaded first ({})", canon::POST_V1_PILOT_MISSION_CHECKPOINTS.label()))]
    Publish {
        mission: String,
        /// JSON file holding the checkpoint (`schema`, `id`, `lease_epoch`, claims); at most 262144 bytes.
        #[arg(long, value_name = "FILE")]
        file: std::path::PathBuf,
    },
    #[command(about = format!("Show a checkpoint with the status of each cited evidence reference ({})", canon::GET_V1_PILOT_MISSION_CHECKPOINTS_REVISION.label()))]
    Show { mission: String, revision: String },
    #[command(about = format!("Compare a checkpoint against another revision of the same mission ({})", canon::GET_V1_PILOT_MISSION_CHECKPOINTS_REVISION_COMPARISON.label()))]
    Compare {
        mission: String,
        revision: String,
        /// The other revision of the same mission.
        #[arg(long)]
        against: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum EvidenceCmd {
    #[command(about = format!("Upload a file as evidence of the mission, at most 1048576 bytes; safe to repeat ({})", canon::PUT_V1_PILOT_MISSION_EVIDENCE_SHA256.label()))]
    Put {
        mission: String,
        /// File to upload; its SHA-256 is computed here and re-checked by the host.
        file: std::path::PathBuf,
    },
    #[command(about = format!("Download admitted evidence by SHA-256 into a new file ({})", canon::GET_V1_PILOT_MISSION_EVIDENCE_SHA256.label()))]
    Get {
        mission: String,
        /// 64 lowercase hexadecimal characters.
        sha256: String,
        /// Destination; it must not exist.
        #[arg(long, value_name = "FILE")]
        out: std::path::PathBuf,
    },
}

/// Read a local file of at most `limit` bytes; one more byte means too large.
fn read_bounded(path: &std::path::Path, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|error| Error::Config(format!("cannot read {}: {error}", path.display())))?;
    if bytes.len() as u64 > limit {
        return Err(Error::Config(format!(
            "{} is over the {limit}-byte limit",
            path.display()
        )));
    }
    Ok(bytes)
}

/// The checkpoint verbs: publish reads a bounded local JSON file, the other
/// two read from the host.
async fn run_checkpoint(
    client: &cosmon_remote::Client,
    cmd: CheckpointCmd,
    attachment: &cosmon_core::collaboration::AttachmentId,
    proof: &cosmon_core::collaboration::AttachmentProof,
) -> Result<serde_json::Value> {
    match cmd {
        CheckpointCmd::Publish { mission, file } => {
            let bytes = read_bounded(&file, 262_144)?;
            let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(Error::Json)?;
            client
                .pilot_checkpoint_publish(&mission, attachment, proof, &body)
                .await
        }
        CheckpointCmd::Show { mission, revision } => {
            client
                .pilot_checkpoint_show(&mission, &revision, attachment, proof)
                .await
        }
        CheckpointCmd::Compare {
            mission,
            revision,
            against,
        } => {
            client
                .pilot_checkpoint_compare(&mission, &revision, &against, attachment, proof)
                .await
        }
    }
}

/// The evidence verbs: put uploads a bounded local file, get writes a new one.
async fn run_evidence(
    client: &cosmon_remote::Client,
    cmd: EvidenceCmd,
    attachment: &cosmon_core::collaboration::AttachmentId,
    proof: &cosmon_core::collaboration::AttachmentProof,
) -> Result<serde_json::Value> {
    use std::io::Write as _;
    match cmd {
        EvidenceCmd::Put { mission, file } => {
            let bytes = read_bounded(&file, cosmon_remote::pilot::MAX_EVIDENCE_BYTES)?;
            client
                .pilot_evidence_put(&mission, bytes, attachment, proof)
                .await
        }
        EvidenceCmd::Get {
            mission,
            sha256,
            out,
        } => {
            let bytes = client
                .pilot_evidence_get(&mission, &sha256, attachment, proof)
                .await?;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out)
                .and_then(|mut file| file.write_all(&bytes))
                .map_err(|error| {
                    Error::Config(format!("cannot write {}: {error}", out.display()))
                })?;
            Ok(serde_json::json!({"sha256": sha256, "size": bytes.len(), "written_to": out}))
        }
    }
}

pub(crate) async fn run(
    profile: &Profile,
    cmd: PilotCmd,
    token: Option<String>,
    json: bool,
) -> Result<()> {
    let slot = crate::work_cli::slot(profile)?;
    let proof = CredentialStore::detect()?
        .load_attachment_proof(&slot)?
        .ok_or_else(|| {
            Error::Config(
                "no attachment proof stored; import the host-issued proof with `work store-proof` through stdin"
                    .into(),
            )
        })?;
    let client = crate::client_for(profile, token).await?;
    let attachment = slot.attachment();
    let response = match cmd {
        PilotCmd::Attach {
            mission,
            key,
            label,
        } => {
            client
                .pilot_attach(
                    &mission,
                    attachment,
                    &proof,
                    &AttachRequest {
                        idempotency_key: key,
                        label,
                    },
                )
                .await?
        }
        PilotCmd::Heartbeat { mission } => {
            client.pilot_heartbeat(&mission, attachment, &proof).await?
        }
        PilotCmd::Detach { mission } => client.pilot_detach(&mission, attachment, &proof).await?,
        PilotCmd::Peers {
            mission,
            after,
            limit,
        } => {
            client
                .pilot_peers(&mission, attachment, &proof, after.as_deref(), limit)
                .await?
        }
        PilotCmd::Send {
            mission,
            to,
            key,
            message,
            expires_in,
        } => {
            client
                .pilot_send(
                    &mission,
                    attachment,
                    &proof,
                    &SendRequest {
                        idempotency_key: key,
                        to,
                        message,
                        expires_in_secs: expires_in,
                    },
                )
                .await?
        }
        PilotCmd::Inbox {
            mission,
            after,
            limit,
        } => {
            client
                .pilot_pull(&mission, attachment, &proof, after, limit)
                .await?
        }
        PilotCmd::Ack { mission, key } => {
            client.pilot_ack(&mission, &key, attachment, &proof).await?
        }
        PilotCmd::Checkpoint { sub } => run_checkpoint(&client, sub, attachment, &proof).await?,
        PilotCmd::Evidence { sub } => run_evidence(&client, sub, attachment, &proof).await?,
    };
    crate::print_json(json, &response);
    Ok(())
}

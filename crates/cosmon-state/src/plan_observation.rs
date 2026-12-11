// SPDX-License-Identifier: AGPL-3.0-only

//! Worker-attempt and private account plan samples, atomically replaced under
//! a per-source lock. Loads never create directories or configure providers. Launch composition
//! requires explicitly resolved settings; this adapter never discovers or
//! rewrites global configuration.

use cosmon_core::{
    id::WorkerId,
    plan_observation::{PlanObservation, PlanObservationStore, PlanSource},
    usage::UnavailableReason,
};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Opaque machine-local account identity; never a config path or an email.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountKey(String);

impl AccountKey {
    /// Accept only the canonical keyed-digest representation, safe as a path component.
    ///
    /// # Errors
    /// Returns invalid input for anything other than 64 lowercase hex characters.
    pub fn parse(value: &str) -> io::Result<Self> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid account key",
            ));
        }
        Ok(Self(value.to_owned()))
    }

    /// Derive an identity from an explicitly resolved Claude config directory.
    /// The secret is generated once under the cosmon home, under an exclusive
    /// lock. Neither the directory nor a plain digest is persisted.
    ///
    /// # Errors
    /// Returns filesystem, entropy or corrupt-secret errors without disclosing identity.
    pub fn for_claude_config(home: &Path, config_dir: &str) -> io::Result<Self> {
        use rand::RngCore as _;
        use std::io::Read as _;

        let root = home.join("plan-observations");
        private_dir(&root)?;
        let lock = private_file(&root.join("account-key.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let path = root.join("account-key.secret");
        let mut secret = [0_u8; 32];
        match OpenOptions::new().read(true).open(&path) {
            Ok(mut file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                }
                if file.metadata()?.len() != 32 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid account secret",
                    ));
                }
                file.read_exact(&mut secret)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                rand::rngs::OsRng
                    .try_fill_bytes(&mut secret)
                    .map_err(io::Error::other)?;
                let pending = root.join("account-key.pending");
                let mut file = private_file(&pending)?;
                file.set_len(0)?;
                file.write_all(&secret)?;
                file.sync_all()?;
                fs::rename(pending, path)?;
                fs::File::open(&root)?.sync_all()?;
            }
            Err(error) => return Err(error),
        }
        let mut hasher = blake3::Hasher::new_keyed(&secret);
        hasher.update(b"cosmon.account-key.claude.v1\0");
        hasher.update(config_dir.as_bytes());
        secret.fill(0);
        Ok(Self(hasher.finalize().to_hex().to_string()))
    }

    /// Canonical digest for the private hook carrier and machine-store lookup.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Filesystem adapter rooted in a durable worker-attempt observation directory.
///
/// The caller owns its lifecycle: remove the directory when retiring the
/// attempt. Files contain only normalized samples, not raw provider payloads.
pub struct FilePlanObservationStore {
    root: PathBuf,
}

impl FilePlanObservationStore {
    /// Bind to an explicit attempt root without creating or modifying it.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Bind a Claude account to its private machine-wide sample directory.
    /// Use the stable worker name `account` when saving or loading, so captures
    /// from different workers compete only within this account and source.
    /// Directories require owner traversal (0700); files are owner-only (0600).
    ///
    /// # Errors
    /// Returns an error if private directories cannot be established.
    pub fn for_claude_account(home: &Path, key: &AccountKey) -> io::Result<Self> {
        let root = home.join("plan-observations");
        private_dir(&root)?;
        let provider = root.join("claude");
        private_dir(&provider)?;
        let account = provider.join(key.as_str());
        private_dir(&account)?;
        Ok(Self::new(account))
    }

    fn path(&self, worker: &WorkerId, source: PlanSource) -> PathBuf {
        self.root
            .join(format!("{}-{}.json", worker.as_str(), source.schema()))
    }

    /// Retire a previous reading before reusing a worker name for a new
    /// dispatch. Removal holds the same source lock as a concurrent writer.
    ///
    /// # Errors
    /// Returns a filesystem error if the cache cannot be reset safely.
    pub fn retire(&self, worker: &WorkerId, source: PlanSource) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        let path = self.path(worker, source);
        let lock = private_file(&path.with_extension("lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        match fs::remove_file(path) {
            Ok(()) => fs::File::open(&self.root)?.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl PlanObservationStore for FilePlanObservationStore {
    type Error = io::Error;

    fn save(&self, worker: &WorkerId, sample: &PlanObservation) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        let path = self.path(worker, sample.source);
        let lock = private_file(&path.with_extension("lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        // The lock lives through rename. A slow older invocation cannot
        // replace a newer capture, including after reconstructing this store.
        if self
            .load(worker, sample.source)?
            .is_some_and(|old| old.captured_at >= sample.captured_at)
        {
            return Ok(());
        }
        let bytes = serde_json::to_vec(sample).map_err(io::Error::other)?;
        let pending = path.with_extension("pending");
        let mut file = private_file(&pending)?;
        file.set_len(0)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&pending, &path)?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    fn load(&self, worker: &WorkerId, source: PlanSource) -> io::Result<Option<PlanObservation>> {
        match fs::read(self.path(worker, source)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Compose a worker-only status-line overlay from explicitly resolved settings.
///
/// `collector` is a shell-quoted invocation of the internal plan hook. It
/// passes the original stdin through even if persistence fails, so an existing
/// status command sees the same input and owns all display output. Only the
/// status-line object is copied; unrelated settings never enter the overlay.
/// Use the returned JSON with the worker's `--settings` launch carrier. The
/// observer must never call this function as a side effect of reading usage.
///
/// # Errors
/// Returns unsupported if effective settings are unknown, non-object, or have
/// an unrecognized status-line contract. It never guesses which global,
/// managed, project, local, or command-line configuration won precedence.
pub fn claude_statusline_overlay(
    effective: Option<&Value>,
    collector: &str,
) -> Result<Value, UnavailableReason> {
    let effective = effective
        .filter(|v| v.is_object())
        .ok_or(UnavailableReason::Unsupported)?;
    let mut status = match effective.get("statusLine") {
        None | Some(Value::Null) => json!({"type":"command"}),
        Some(value)
            if value.get("type").and_then(Value::as_str) == Some("command")
                && value.get("command").and_then(Value::as_str).is_some() =>
        {
            value.clone()
        }
        Some(_) => return Err(UnavailableReason::Unsupported),
    };
    let command = match status.get("command").and_then(Value::as_str) {
        Some(original) if !original.trim().is_empty() => format!("{collector} | (\n{original}\n)"),
        _ => format!("{collector} > /dev/null"),
    };
    status["command"] = Value::String(command);
    Ok(json!({"statusLine":status}))
}

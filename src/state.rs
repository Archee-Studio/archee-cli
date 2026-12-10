//! Local state, outside any served folder: the sign-in, worker credentials and journals.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::LoginTokens;
use crate::output::{CliError, EXIT_USAGE};
use crate::paths::{CaseSensitivity, contained};
use crate::platform;

const STATE_ENV: &str = "ARCHEE_CLI_HOME";

/// The signed-in person, on this machine; the current project and what the next run attaches.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct UserSession {
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) stored: Option<StoredLogin>,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum StoredLogin {
    Keychain,
    PrivateFile(SessionTokens),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SessionTokens {
    pub(crate) tokens: LoginTokens,
    pub(crate) expires_at: u64,
}

fn keychain(url: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new("Archee CLI", url)
}

fn keychain_error(error: keyring::Error) -> CliError {
    CliError::new(
        "keychain",
        format!("the system keychain is unavailable: {error}"),
    )
    .next("unlock your keychain and retry")
}

impl UserSession {
    pub(crate) fn load_tokens(&mut self, url: &str) -> Result<Option<SessionTokens>, CliError> {
        if self.url.as_deref() != Some(url) {
            return Ok(None);
        }
        match self.stored.take() {
            Some(StoredLogin::Keychain) => {
                match keychain(url).and_then(|entry| entry.get_password()) {
                    Ok(raw) => serde_json::from_str(&raw).map(Some).map_err(|error| {
                        CliError::new(
                            "keychain",
                            format!("the stored connection is unreadable: {error}"),
                        )
                    }),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(error) => Err(keychain_error(error)),
                }
            }
            Some(StoredLogin::PrivateFile(tokens)) => Ok(Some(tokens)),
            None => Ok(None),
        }
    }

    pub(crate) fn store_tokens(
        &mut self,
        url: &str,
        tokens: SessionTokens,
    ) -> Result<(), CliError> {
        let encoded = serde_json::to_string(&tokens).map_err(|error| {
            CliError::new("state", format!("could not encode the connection: {error}"))
        })?;
        let stored = match keychain(url).and_then(|entry| entry.set_password(&encoded)) {
            Ok(()) => StoredLogin::Keychain,
            Err(keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)) => {
                eprintln!(
                    "The OS keychain is unavailable. Saving this connection in a private file."
                );
                StoredLogin::PrivateFile(tokens)
            }
            Err(error) => return Err(keychain_error(error)),
        };
        self.url = Some(url.to_owned());
        self.stored = Some(stored);
        save_session(self)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StoredCredential {
    pub(crate) base_url: String,
    pub(crate) worker_token: String,
    pub(crate) outpost_id: String,
    /// The folder this outpost serves. Its chats' commands must never reach another folder.
    #[serde(default)]
    pub(crate) folder: Option<String>,
}

pub(crate) fn state_root() -> Result<PathBuf, CliError> {
    if let Some(value) = std::env::var_os(STATE_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(value));
    }
    platform::default_state_root()
}

/// Written 0600 from the first byte (Windows: an owner-only ACL before any byte).
/// A rename keeps a reader from seeing half a file.
fn write_private(path: &Path, data: &[u8]) -> Result<(), CliError> {
    let fail = |e: std::io::Error| CliError::io(&format!("could not write {}", path.display()), &e);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(fail)?;
    }
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    let mut file = platform::private_mode(options.write(true).create_new(true))
        .open(&temp)
        .map_err(fail)?;
    platform::restrict_to_owner(&temp).map_err(fail)?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(fail)?;
    fs::rename(&temp, path).map_err(fail)
}

pub(crate) async fn lock_connection() -> Result<fs::File, CliError> {
    let root = state_root()?;
    fs::create_dir_all(&root)
        .map_err(|error| CliError::io("could not open connection state", &error))?;
    let mut options = fs::OpenOptions::new();
    let lock = platform::private_mode(options.read(true).write(true).create(true).truncate(false))
        .open(root.join("session.lock"))
        .map_err(|error| CliError::io("could not open connection lock", &error))?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(CliError::io("could not lock the connection", &error));
                }
            }
        }
    })
    .await
    .map_err(|_elapsed| CliError::new("state", "another Archee command is using this connection"))?
}

fn session_path() -> Result<PathBuf, CliError> {
    Ok(state_root()?.join("session.json"))
}

pub(crate) fn load_session() -> Result<UserSession, CliError> {
    let path = session_path()?;
    match fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| {
            CliError::new("state", format!("{} is unreadable: {e}", path.display()))
                .next(format!("delete {} and run `archee login`", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(UserSession::default()),
        Err(e) => Err(CliError::io("could not read the sign-in", &e)),
    }
}

fn save_session(session: &UserSession) -> Result<(), CliError> {
    let raw = serde_json::to_vec(session)
        .map_err(|e| CliError::new("internal", format!("could not encode the sign-in: {e}")))?;
    write_private(&session_path()?, &raw)
}

pub(crate) fn clear_session(url: &str) -> Result<(), CliError> {
    let session = load_session()?;
    if matches!(session.stored, Some(StoredLogin::Keychain)) {
        match keychain(url).and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(error) => return Err(keychain_error(error)),
        }
    }
    match fs::remove_file(session_path()?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(CliError::io("could not remove the sign-in", &e))
        }
        _ => Ok(()),
    }
}

/// The worker's own state must never live inside the folder it serves.
pub(crate) fn ensure_outside(workdir: &Path, state: &Path) -> Result<(), CliError> {
    if contained(workdir, state, CaseSensitivity::platform()) {
        return Err(CliError::new(
            "state",
            format!(
                "state directory {} is inside the served folder",
                state.display()
            ),
        )
        .next("point ARCHEE_CLI_HOME elsewhere"));
    }
    Ok(())
}

/// One stable id per outpost on this machine: the server lets an id serve one outpost only.
pub(crate) fn instance_id(outpost: &str) -> Result<String, CliError> {
    let marker = state_root()?.join("instances").join(outpost);
    match fs::read_to_string(&marker) {
        Ok(existing) if !existing.trim().is_empty() => return Ok(existing.trim().to_owned()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // A fresh id would register a second outpost, so an unreadable marker stops here.
        Err(e) => {
            return Err(CliError::io(
                &format!("could not read {}", marker.display()),
                &e,
            ));
        }
    }
    let fresh = uuid::Uuid::new_v4().simple().to_string();
    write_private(&marker, fresh.as_bytes())?;
    Ok(fresh)
}

fn credential_path(outpost: &str) -> Result<PathBuf, CliError> {
    Ok(state_root()?
        .join("credentials")
        .join(format!("{outpost}.json")))
}

pub(crate) fn save_credential(
    outpost: &str,
    credential: &StoredCredential,
) -> Result<(), CliError> {
    let raw = serde_json::to_vec(credential)
        .map_err(|e| CliError::new("internal", format!("could not encode the credential: {e}")))?;
    write_private(&credential_path(outpost)?, &raw)
}

impl StoredCredential {
    /// A chat bound to this outpost must stay in its folder, so no other folder may take over.
    pub(crate) fn ensure_serves(&self, outpost: &str, folder: &Path) -> Result<(), CliError> {
        match self.folder.as_deref() {
            Some(own) if !same_folder(Path::new(own), folder) => Err(CliError::new(
                "usage",
                format!("outpost {outpost} serves {own}, not {}", folder.display()),
            )
            .next("use another outpost name for this folder")
            .exit(EXIT_USAGE)),
            _ => Ok(()),
        }
    }
}

pub(crate) fn load_credential(outpost: &str) -> Result<StoredCredential, CliError> {
    let raw = fs::read(credential_path(outpost)?).map_err(|_not_stored| {
        CliError::new(
            "no_credential",
            format!("no stored credential for outpost {outpost}"),
        )
        .next("archee connect")
    })?;
    serde_json::from_slice(&raw)
        .map_err(|e| CliError::new("state", format!("stored credential is unusable: {e}")))
}

/// Windows folder names ignore letter case.
fn same_folder(left: &Path, right: &Path) -> bool {
    contained(left, right, CaseSensitivity::platform())
        && contained(right, left, CaseSensitivity::platform())
}

/// The served folder's identity: see `platform::folder_identity`.
pub(crate) fn workdir_id(folder: &Path) -> Result<String, CliError> {
    platform::folder_identity(folder).map_err(|e| CliError::io("could not read the folder", &e))
}

//! Account-scoped installation IDs for Windows; `installation_id` owns the shared ID.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Result;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_login::CodexAuth;
use uuid::Uuid;

const INSTALLATION_ID_FILENAME: &str = "installation_id";
const ACCOUNT_INSTALLATION_IDS_DIRECTORY: &str = "acc";

/// Returns the installation ID owned by the signed-in ChatGPT account on Windows, so requests
/// follow account switches in long-running processes. Otherwise returns `fallback`.
pub fn installation_id_for_auth(
    codex_home: &Path,
    auth: Option<&CodexAuth>,
    fallback: &str,
) -> String {
    static ACCOUNT_INSTALLATION_IDS: LazyLock<Mutex<HashMap<Vec<PathBuf>, String>>> =
        LazyLock::new(Mutex::default);

    if !cfg!(windows) {
        return fallback.to_string();
    }
    let Some(auth) = auth.filter(|auth| auth.is_chatgpt_auth()) else {
        return fallback.to_string();
    };
    let user_id = auth
        .get_chatgpt_user_id()
        .map(|user_id| user_id.trim().to_string())
        .filter(|user_id| !user_id.is_empty())
        .map(|user_id| format!("chatgpt-user:{user_id}"));
    let email = auth
        .get_account_email()
        .map(|email| email.trim().to_lowercase())
        .filter(|email| !email.is_empty())
        .map(|email| format!("mailto:{email}"));
    // Keep the existing directory derivation; prefer a user-id file, then an older email file.
    let candidates: Vec<PathBuf> = user_id
        .into_iter()
        .chain(email)
        .map(|identity| {
            codex_home
                .join(ACCOUNT_INSTALLATION_IDS_DIRECTORY)
                .join(Uuid::new_v5(&Uuid::NAMESPACE_URL, identity.as_bytes()).to_string())
                .join(INSTALLATION_ID_FILENAME)
        })
        .collect();
    let mut installation_ids = ACCOUNT_INSTALLATION_IDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(installation_id) = installation_ids.get(&candidates) {
        return installation_id.clone();
    }
    let Some(path) = candidates
        .iter()
        .find(|path| path.is_file())
        .or(candidates.first())
    else {
        return fallback.to_string();
    };
    let resolved = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| read_or_create_installation_id(path));
    match resolved {
        Ok(installation_id) => {
            installation_ids.insert(candidates, installation_id.clone());
            installation_id
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to resolve the account installation ID");
            fallback.to_string()
        }
    }
}

fn read_or_create_installation_id(path: &Path) -> Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    if let Ok(existing) = Uuid::parse_str(contents.trim()) {
        return Ok(existing.to_string());
    }

    let installation_id = Uuid::new_v4().to_string();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(installation_id.as_bytes())?;
    file.sync_all()?;
    Ok(installation_id)
}

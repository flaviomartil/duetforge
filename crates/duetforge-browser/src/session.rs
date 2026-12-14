//! Implementation of `session`.
//!
//! Owns the local credential file. Cookies are written after an
//! interactive login or a cookie import; secrets are never logged and
//! never echoed back beyond counts/domains (see `SessionInfo`).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One stored cookie (Playwright storage-state shape).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Unix seconds; -1 / absent = session cookie (Playwright shape).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
    /// "Strict" | "Lax" | "None" (Playwright storage-state spelling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OriginState {
    pub origin: String,
    #[serde(default)]
    pub local_storage: Vec<LocalStorageEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalStorageEntry {
    pub name: String,
    pub value: String,
}

/// On-disk session file (`storageState` + forge metadata).
/// Implementation of the TS `StorageState` interface; `sessionKey` is the raw
/// top-level field the TS reader also accepts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageState {
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    #[serde(default)]
    pub origins: Vec<OriginState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    #[serde(
        rename = "sessionKey",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub session_key_raw: Option<String>,
}

/// What we know about the stored credentials, without ever printing them.
#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub file: PathBuf,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<String>,
    /// True when a claude.ai session cookie (or raw sessionKey) is present.
    pub authenticated: bool,
    pub cookie_domains: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
}

/// Default session file inside `DUETFORGE_HOME` (`~/.duetforge/session.json`).
/// Divergence from TS default (`~/.claude-duet-mcp/session.json`): forge
/// homes are explicit (`Config.home`), so the file follows the home.
pub fn session_file_for_home(home: &Path) -> PathBuf {
    home.join("session.json")
}

/// Owns the credential file. Implementation of TS `SessionStore`.
#[derive(Debug, Clone)]
pub struct SessionStore {
    file: PathBuf,
}

impl SessionStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        SessionStore { file: file.into() }
    }

    pub fn file_path(&self) -> &Path {
        &self.file
    }

    pub fn read(&self) -> Option<StorageState> {
        let raw = std::fs::read_to_string(&self.file).ok()?;
        let parsed: StorageState = serde_json::from_str(&raw).ok()?;
        Some(parsed)
    }

    /// Atomic write: tmp file (mode 0600 on unix) + rename, `savedAt`
    /// stamped. Mirrors TS `write()` incl. the `{file}.tmp` name.
    pub fn write(&self, mut state: StorageState) -> std::io::Result<()> {
        state.saved_at = Some(chrono::Utc::now().to_rfc3339());
        if let Some(parent) = self.file.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = {
            let mut t = self.file.clone().into_os_string();
            t.push(".tmp");
            PathBuf::from(t)
        };
        let body = serde_json::to_string_pretty(&state)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        write_private_atomic(&tmp, &self.file, body.as_bytes())
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.file);
    }

    /// The claude.ai session cookie, or a raw `sessionKey` JSON field.
    pub fn session_key(&self) -> Option<String> {
        let state = self.read()?;
        let cookie = state.cookies.iter().find(|c| {
            c.name == "sessionKey"
                && (c.domain.is_none()
                    || c.domain
                        .as_deref()
                        .map(|d| d.contains("claude.ai"))
                        .unwrap_or(false))
        });
        if let Some(c) = cookie {
            if !c.value.is_empty() {
                return Some(c.value.clone());
            }
        }
        state.session_key_raw.filter(|s| !s.is_empty())
    }

    pub fn org_id(&self) -> Option<String> {
        self.read().and_then(|s| s.org_id)
    }

    pub fn set_org_id(&self, org_id: &str) -> std::io::Result<()> {
        let mut state = self.read().unwrap_or_default();
        state.org_id = Some(org_id.to_string());
        self.write(state)
    }

    pub fn info(&self) -> SessionInfo {
        let Some(state) = self.read() else {
            return SessionInfo {
                file: self.file.clone(),
                exists: false,
                saved_at: None,
                authenticated: false,
                cookie_domains: Vec::new(),
                org_id: None,
            };
        };
        let mut domains: Vec<String> = state
            .cookies
            .iter()
            .map(|c| c.domain.clone().unwrap_or_else(|| "(unknown)".to_string()))
            .collect();
        domains.sort();
        domains.dedup();
        SessionInfo {
            file: self.file.clone(),
            exists: true,
            saved_at: state.saved_at.clone(),
            authenticated: self.session_key().is_some(),
            cookie_domains: domains,
            org_id: state.org_id.clone(),
        }
    }
}

/// Write `bytes` to `tmp` with mode 0600 (unix), fsync, rename to `dest`,
/// best-effort directory fsync. Shared by session + receipts writes.
pub(crate) fn write_private_atomic(tmp: &Path, dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    {
        let mut f = opts.open(tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(tmp, dest)?;
    if let Some(parent) = dest.parent() {
        if let Ok(d) = std::fs::File::open(parent) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

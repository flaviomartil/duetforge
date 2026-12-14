//! Session credential file (Playwright storage-state shape).
//!
//! Implementation of `session` (`SessionStore`).
//! Default location inside a duetforge home: `<DUETFORGE_HOME>/session.json`.
//! Writes are atomic (tmp + rename) and mode `0600` on unix, mirroring the
//! TS `writeFileSync(..., { mode: 0o600 })` + rename. Secrets are never
//! logged.

use crate::ApiError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredCookie {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    #[serde(default, rename = "httpOnly", skip_serializing_if = "Option::is_none")]
    pub http_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
    #[serde(default, rename = "sameSite", skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredLocalStorageEntry {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOrigin {
    pub origin: String,
    #[serde(default, rename = "localStorage")]
    pub local_storage: Vec<StoredLocalStorageEntry>,
}

/// Playwright `storageState()` shape plus duetforge additions (`orgId`,
/// raw `sessionKey`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<StoredCookie>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<StoredOrigin>,
    #[serde(default, rename = "savedAt", skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<String>,
    #[serde(default, rename = "orgId", skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    /// Raw `sessionKey` JSON field (fallback when no cookie is present).
    #[serde(
        default,
        rename = "sessionKey",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_key: Option<String>,
}

/// What we know about the stored credentials, without ever printing them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub file: String,
    pub exists: bool,
    #[serde(rename = "savedAt", skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<String>,
    /// True when a claude.ai session cookie (or raw sessionKey) is present.
    pub authenticated: bool,
    #[serde(rename = "cookieDomains")]
    pub cookie_domains: Vec<String>,
    #[serde(rename = "orgId", skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
}

/// Owns the credential file. Cookies are written by the browser transport
/// after an interactive login; the API client only reads `sessionKey`.
#[derive(Debug, Clone)]
pub struct SessionStore {
    file: PathBuf,
}

impl SessionStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    /// `<home>/session.json` — home is `DUETFORGE_HOME` (core `Config::home`).
    pub fn from_home(home: &Path) -> Self {
        Self::new(home.join("session.json"))
    }

    pub fn from_core_config(cfg: &duetforge_core::Config) -> Self {
        Self::from_home(&cfg.home)
    }

    pub fn file_path(&self) -> &Path {
        &self.file
    }

    /// Tolerant read: missing / unreadable / non-object JSON yields `None`
    /// (TS logs a warning and returns null).
    pub fn read(&self) -> Option<StorageState> {
        if !self.file.exists() {
            return None;
        }
        let raw = std::fs::read_to_string(&self.file)
            .inspect_err(|e| tracing::warn!("session file unreadable: {e}"))
            .ok()?;
        match serde_json::from_str::<StorageState>(&raw) {
            Ok(state) => Some(state),
            Err(e) => {
                tracing::warn!("session file unreadable: {e}");
                None
            }
        }
    }

    /// Atomic write: `<file>.tmp` (mode 0600 on unix) + rename, parent dirs
    /// created. Stamps `savedAt` with the current UTC time (TS parity).
    pub fn write(&self, state: &StorageState) -> Result<(), ApiError> {
        if let Some(parent) = self.file.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut stamped = state.clone();
        stamped.saved_at = Some(now_iso8601());
        let body = serde_json::to_string_pretty(&stamped)
            .map_err(|e| ApiError::Invalid(format!("session state not serializable: {e}")))?;

        let tmp = {
            let mut t = self.file.clone().into_os_string();
            t.push(".tmp");
            PathBuf::from(t)
        };
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Pre-existing tmp file may carry wider modes; tighten regardless.
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.file, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Best-effort removal (TS swallows errors with a warning).
    pub fn clear(&self) {
        if let Err(e) = std::fs::remove_file(&self.file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("session clear failed: {e}");
            }
        }
    }

    /// The claude.ai session cookie, or a raw `sessionKey` JSON field.
    pub fn session_key(&self) -> Option<String> {
        let state = self.read()?;
        let cookie = state.cookies.iter().find(|c| {
            c.name == "sessionKey" && c.domain.as_deref().is_none_or(|d| d.contains("claude.ai"))
        });
        if let Some(c) = cookie {
            if !c.value.is_empty() {
                return Some(c.value.clone());
            }
        }
        state.session_key.filter(|k| !k.is_empty())
    }

    pub fn org_id(&self) -> Option<String> {
        self.read().and_then(|s| s.org_id).filter(|o| !o.is_empty())
    }

    pub fn set_org_id(&self, org_id: &str) -> Result<(), ApiError> {
        let mut state = self.read().unwrap_or_default();
        state.org_id = Some(org_id.to_string());
        self.write(&state)
    }

    pub fn info(&self) -> SessionInfo {
        let Some(state) = self.read() else {
            return SessionInfo {
                file: self.file.display().to_string(),
                exists: false,
                saved_at: None,
                authenticated: false,
                cookie_domains: Vec::new(),
                org_id: None,
            };
        };
        let domains: Vec<String> = state
            .cookies
            .iter()
            .map(|c| c.domain.clone().unwrap_or_else(|| "(unknown)".to_string()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        SessionInfo {
            file: self.file.display().to_string(),
            exists: true,
            saved_at: state.saved_at.clone(),
            authenticated: self.session_key().is_some(),
            cookie_domains: domains,
            org_id: state.org_id.clone(),
        }
    }
}

pub fn now_iso8601() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

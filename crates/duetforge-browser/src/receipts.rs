//! Implementation of the `Receipts` class in
//! `browser_driver.mjs`.
//!
//! One private file per job (`sha256(job_id).json`) records the turn
//! phase (`click_started` -> `acknowledged` -> `completed`) so a replay
//! after a crash never re-clicks send. Prompt is bound by sha256 — a
//! divergent prompt for the same job id is a conflict, never a resend.

use crate::error::{BrowserError, Result};
use crate::session::write_private_atomic;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Max completed-answer bytes accepted from the page (64 KiB, core limit).
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Max bytes of the `account-identity.json` read-back.
const MAX_IDENTITY_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    ClickStarted,
    Acknowledged,
    Completed,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::ClickStarted => "click_started",
            Phase::Acknowledged => "acknowledged",
            Phase::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub version: u32,
    pub provider: String,
    pub job_id: String,
    pub prompt_sha256: String,
    pub phase: Phase,
    pub output: Option<String>,
    pub at: String,
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    crate::hex_lower(&h.finalize())
}

#[derive(Debug, Clone)]
pub struct Receipts {
    folder: PathBuf,
    provider: String,
}

impl Receipts {
    pub fn new(folder: impl Into<PathBuf>, provider: impl Into<String>) -> Self {
        Receipts {
            folder: folder.into(),
            provider: provider.into(),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    fn filename(&self, job_id: &str) -> PathBuf {
        self.folder
            .join(format!("{}.json", sha256_hex(job_id.as_bytes())))
    }

    /// Read + validate a receipt for (job_id, prompt). `Ok(None)` = no
    /// receipt yet. A prompt mismatch is `ReceiptConflict`, exactly like
    /// the JS `browser_receipt_conflict`.
    pub fn get(&self, job_id: &str, prompt: &str) -> Result<Option<Receipt>> {
        let path = self.filename(job_id);
        let Some(meta) = read_private_meta(&path)? else {
            return Ok(None);
        };
        if meta > crate::MAX_FRAME as u64 {
            return Err(BrowserError::StateRefused);
        }
        let raw = std::fs::read_to_string(&path).map_err(BrowserError::io)?;
        let record: Receipt = serde_json::from_str(&raw).map_err(|_| BrowserError::StateRefused)?;
        if record.version != 1
            || record.provider != self.provider
            || record.job_id != job_id
            || record.prompt_sha256 != sha256_hex(prompt.as_bytes())
        {
            return Err(BrowserError::ReceiptConflict);
        }
        if record.phase == Phase::Completed {
            let valid =
                record.output.as_deref().map(|o| {
                    !o.trim().is_empty() && !o.contains('\0') && o.len() <= MAX_OUTPUT_BYTES
                }) == Some(true);
            if !valid {
                return Err(BrowserError::StateRefused);
            }
        }
        Ok(Some(record))
    }

    pub fn save(
        &self,
        job_id: &str,
        prompt: &str,
        phase: Phase,
        output: Option<&str>,
    ) -> Result<()> {
        std::fs::create_dir_all(&self.folder).map_err(BrowserError::io)?;
        let record = Receipt {
            version: 1,
            provider: self.provider.clone(),
            job_id: job_id.to_string(),
            prompt_sha256: sha256_hex(prompt.as_bytes()),
            phase,
            output: output.map(|s| s.to_string()),
            at: chrono::Utc::now().to_rfc3339(),
        };
        let body = serde_json::to_string(&record).map_err(|e| BrowserError::Json(e.to_string()))?;
        let dest = self.filename(job_id);
        let tmp = dest.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        write_private_atomic(&tmp, &dest, body.as_bytes()).map_err(BrowserError::io)
    }

    /// Bind the observed account identity (`{organization, owner}`) to
    /// this profile on first sight; a change is `AccountChanged`.
    /// Returns the identity sha256 hex.
    pub fn identity(&self, value: &serde_json::Value) -> Result<String> {
        std::fs::create_dir_all(&self.folder).map_err(BrowserError::io)?;
        let digest = sha256_hex(
            serde_json::to_string(value)
                .map_err(|e| BrowserError::Json(e.to_string()))?
                .as_bytes(),
        );
        let path = self.folder.join("account-identity.json");
        if let Some(meta) = read_private_meta(&path)? {
            if meta > MAX_IDENTITY_BYTES as u64 {
                return Err(BrowserError::StateRefused);
            }
            let raw = std::fs::read_to_string(&path).map_err(BrowserError::io)?;
            let saved: serde_json::Value =
                serde_json::from_str(&raw).map_err(|_| BrowserError::StateRefused)?;
            if saved.get("version").and_then(|v| v.as_u64()) != Some(1)
                || saved.get("provider").and_then(|v| v.as_str()) != Some(self.provider.as_str())
                || saved.get("sha256").and_then(|v| v.as_str()) != Some(digest.as_str())
            {
                return Err(BrowserError::AccountChanged);
            }
            return Ok(digest);
        }
        let body = serde_json::json!({
            "version": 1,
            "provider": self.provider,
            "sha256": digest,
        })
        .to_string();
        let tmp = self.folder.join(format!(
            "account-identity.{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        write_private_atomic(&tmp, &path, body.as_bytes()).map_err(BrowserError::io)?;
        Ok(digest)
    }
}

/// Stat a private state file. `Ok(None)` when absent; refuses symlinks,
/// non-regular files, group/other-accessible files, hardlinks (unix).
fn read_private_meta(path: &Path) -> Result<Option<u64>> {
    let md = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(BrowserError::io(e)),
    };
    let ft = md.file_type();
    if ft.is_symlink() || !ft.is_file() {
        return Err(BrowserError::StateRefused);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if md.mode() & 0o077 != 0 || md.nlink() != 1 {
            return Err(BrowserError::StateRefused);
        }
        if let Some(uid) = crate::current_uid() {
            if md.uid() != uid {
                return Err(BrowserError::StateRefused);
            }
        }
    }
    Ok(Some(md.len()))
}

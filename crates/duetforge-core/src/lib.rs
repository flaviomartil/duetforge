//! duetforge-core — shared types, config, limits, errors.
//! Foundation crate: every other crate imports this. Do not depend on siblings.
//! Behavioral spec for limits/config: {ledger,config,API.md}
//! and config.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ---------------------------------------------------------------- limits

pub mod limits {
    /// Max UTF-8 bytes of a job/chat input body.
    pub const INPUT_MAX_BYTES: usize = 32 * 1024;
    /// Max UTF-8 bytes of an answer.
    pub const ANSWER_MAX_BYTES: usize = 64 * 1024;
    /// Max open (unfinished) jobs.
    pub const MAX_OPEN_JOBS: usize = 100;
    /// Seconds a reservation may go without a body before re-waiting.
    pub const RESERVE_BODY_WINDOW_SECS: u64 = 120;
    /// Reservation window bounds (secs).
    pub const WINDOW_MIN_SECS: u64 = 5;
    pub const WINDOW_MAX_SECS: u64 = 86_400;
    /// Completed-answer replay cache.
    pub const RESULT_CACHE_SECS: u64 = 600;
    /// Failure cache window.
    pub const FAILURE_CACHE_SECS: u64 = 60;
    /// Ledger GC horizon for dedupe/idempotency records.
    pub const LEDGER_GC_SECS: u64 = 2 * 24 * 3600;
    /// SSE keepalive comment interval.
    pub const SSE_KEEPALIVE_SECS: u64 = 15;
    /// Concurrent held SSE streams.
    pub const MAX_STREAMS: usize = 8;
    /// Default non-streaming wait before 504 still_running.
    pub const DEFAULT_CHAT_WAIT_SECS: u64 = 30;
    /// Local assignment cap window (duet-cap) — hours.
    pub const DUET_CAP_WINDOW_HOURS: i64 = 5;
}

// ---------------------------------------------------------------- config

/// DuetForge configuration. Env-first, file-second.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// DUETFORGE_HOME, default ~/.duetforge
    pub home: PathBuf,
    /// DUETFORGE_PORT, default 8787
    pub port: u16,
    /// DUETFORGE_OWNER_KEY (client; overrides the stored key file)
    pub owner_key: Option<String>,
    /// Transport mode: browser (CDP) or api (internal HTTP).
    pub mode: Mode,
    /// --duet-cap: max local assignments per DUET_CAP_WINDOW_HOURS (None = unlimited).
    pub duet_cap: Option<u32>,
    /// Duet internal API base (api mode).
    pub duet_api_base: String,
    /// Chromium launch args for browser mode.
    pub chromium_args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Browser,
    Api,
}

impl Config {
    pub fn load() -> Self {
        let home = std::env::var("DUETFORGE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| dirs_home().join(".duetforge"));
        let port = std::env::var("DUETFORGE_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8787);
        let owner_key = std::env::var("DUETFORGE_OWNER_KEY").ok();
        let mode = std::env::var("DUETFORGE_MODE")
            .ok()
            .map(|m| match m.to_lowercase().as_str() {
                "api" => Mode::Api,
                _ => Mode::Browser,
            })
            .unwrap_or_default();
        let duet_cap = std::env::var("DUETFORGE_DUET_CAP")
            .ok()
            .and_then(|c| c.parse().ok());
        Config {
            home,
            port,
            owner_key,
            mode,
            duet_cap,
            duet_api_base: std::env::var("DUETFORGE_API_BASE")
                .unwrap_or_else(|_| "https://claude.ai".into()),
            chromium_args: vec!["--no-sandbox".into()],
        }
    }

    /// SQLite ledger path inside home.
    pub fn ledger_path(&self) -> PathBuf {
        self.home.join("ledger.sqlite")
    }
    /// Owner key file inside home.
    pub fn owner_key_path(&self) -> PathBuf {
        self.home.join("owner_key")
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

// ---------------------------------------------------------------- jobs

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Pending,
    Reserved,
    Running,
    Done,
    Failed,
    Cancelled,
    /// Remote result unknown — assignment suspended until reconciled.
    Uncertain,
    QuotaExhausted,
    LoginRequired,
}

impl JobState {
    /// States that suspend the account's assignment on entry (README: 장애 복구).
    pub fn suspends_assignment(self) -> bool {
        matches!(
            self,
            JobState::Uncertain | JobState::QuotaExhausted | JobState::LoginRequired
        )
    }
    pub fn is_open(self) -> bool {
        !matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    /// sha256 of canonical request body (dedupe key alongside idempotency key).
    pub content_hash: String,
    pub idempotency_key: Option<String>,
    pub account: String,
    pub state: JobState,
    pub input: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Reserved-for expiry (unix secs) when state == Reserved.
    pub reserve_expiry: Option<i64>,
}

// ---------------------------------------------------------------- errors

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("input exceeds {limit} bytes (got {got})")]
    InputTooLarge { limit: usize, got: usize },
    #[error("answer exceeds {limit} bytes (got {got})")]
    AnswerTooLarge { limit: usize, got: usize },
    #[error("too many open jobs ({max})")]
    TooManyOpenJobs { max: usize },
    #[error("same idempotency key with different content")]
    ContentConflict,
    #[error("job {0} not found")]
    NotFound(String),
    #[error("still running — retry allowed")]
    StillRunning,
    #[error("stream limit reached ({max} concurrent)")]
    StreamLimit { max: usize },
    #[error("quota exhausted")]
    QuotaExhausted,
    #[error("login required")]
    LoginRequired,
    #[error("ledger error: {0}")]
    Ledger(#[from] rusqlite_stub::Error),
    #[error("{0}")]
    Other(String),
}

/// Tiny alias so core doesn't hard-depend on rusqlite (ledger crate owns the DB).
pub mod rusqlite_stub {
    #[derive(Debug)]
    pub struct Error(pub String);
    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl std::error::Error for Error {}
}

// ---------------------------------------------------------------- helpers

/// HTTP status a ForgeError maps to (used by server/responses crates).
pub mod status {
    pub fn of(e: &crate::ForgeError) -> u16 {
        use crate::ForgeError::*;
        match e {
            InputTooLarge { .. } | AnswerTooLarge { .. } => 400,
            // Same idempotency key with divergent content: the raises 409.
            ContentConflict => 409,
            NotFound(_) => 404,
            StillRunning => 504,
            StreamLimit { .. } => 503,
            TooManyOpenJobs { .. } => 429,
            QuotaExhausted => 429,
            LoginRequired => 401,
            Ledger(_) | Other(_) => 500,
        }
    }
}

// ---------------------------------------------------------------- helpers

/// Canonical content hash: sha256 hex of the raw request body bytes.
pub fn content_hash(body: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(body);
    hex(&h.finalize())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits_sane() {
        assert_eq!(limits::INPUT_MAX_BYTES, 32 * 1024);
        assert_eq!(limits::ANSWER_MAX_BYTES, 64 * 1024);
        assert_eq!(limits::MAX_STREAMS, 8);
    }
    #[test]
    fn suspend_states() {
        assert!(JobState::Uncertain.suspends_assignment());
        assert!(!JobState::Done.suspends_assignment());
        assert!(JobState::Running.is_open());
    }
    #[test]
    fn hash_stable() {
        assert_eq!(content_hash(b"abc"), content_hash(b"abc"));
        assert_ne!(content_hash(b"abc"), content_hash(b"abd"));
    }
}

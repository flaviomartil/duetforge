//! Worker errors. Codes mirror `ledger` `Problem(status, code)` exactly
//! where the raises; the snake_case [`WorkerError::code`] strings are
//! the same strings the connector/owner APIs return.

use duetforge_core::ForgeError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkerError {
    /// `invalid_ttl` (400) — job window outside 5..=86400s.
    #[error("invalid_ttl: window {secs}s outside {min}..={max}s")]
    InvalidWindow { secs: u64, min: u64, max: u64 },
    /// `invalid_prompt` / `invalid_text` (400).
    #[error("invalid_input: {0}")]
    InvalidInput(&'static str),
    /// `invalid_output` (400) — completed outcome without valid text.
    /// Distinct from oversize: `valid_text` uses one code for both;
    /// oversize maps to core `AnswerTooLarge` (also 400) via [`Self::AnswerTooLarge`].
    #[error("invalid_output: {0}")]
    InvalidOutput(&'static str),
    /// Completed answer over 64 KiB (400).
    #[error("answer exceeds {limit} bytes (got {got})")]
    AnswerTooLarge { limit: usize, got: usize },
    /// `output_not_allowed` (400) — non-completed outcome carrying output.
    #[error("output_not_allowed: non-completed outcome carries output")]
    OutputNotAllowed,
    /// `invalid_outcome` (400).
    #[error("invalid_outcome: {0}")]
    InvalidOutcome(String),
    /// `invalid_account` / `invalid_accounts` (400).
    #[error("invalid_account: {0}")]
    InvalidAccount(String),
    /// `unknown_account` (404).
    #[error("unknown_account: {0}")]
    UnknownAccount(String),
    /// `job_not_found` (404).
    #[error("job_not_found: {0}")]
    NotFound(String),
    /// `queue_full` (429) — 100 open jobs reached.
    #[error("queue_full: {max} open jobs")]
    QueueFull { max: usize },
    /// `stale_or_wrong_ticket` (409) — ticket/account proof failed.
    #[error("stale_or_wrong_ticket")]
    WrongTicket,
    /// `already_dispatched` (409) — accept on a job already running/finished.
    #[error("already_dispatched: {0}")]
    AlreadyDispatched(String),
    /// `dispatch_paused` (409) — hold or cap rechecked (and tripped) at accept.
    #[error("dispatch_paused: {0}")]
    DispatchPaused(String),
    /// `not_received` (409) — finish on a merely reserved (offered) job.
    #[error("not_received")]
    NotReceived,
    /// `stale_or_conflicting_result` (409) — late/divergent finish on a final job.
    #[error("stale_or_conflicting_result")]
    StaleResult,
    /// `invalid_arguments` style config errors (worker construction).
    #[error("invalid_config: {0}")]
    InvalidConfig(String),
}

impl WorkerError {
    /// Stable snake_case code, same strings as the `Problem.code`.
    pub fn code(&self) -> &str {
        match self {
            WorkerError::InvalidWindow { .. } => "invalid_ttl",
            WorkerError::InvalidInput(_) => "invalid_prompt",
            WorkerError::InvalidOutput(_) => "invalid_output",
            WorkerError::AnswerTooLarge { .. } => "invalid_output",
            WorkerError::OutputNotAllowed => "output_not_allowed",
            WorkerError::InvalidOutcome(_) => "invalid_outcome",
            WorkerError::InvalidAccount(_) => "invalid_account",
            WorkerError::UnknownAccount(_) => "unknown_account",
            WorkerError::NotFound(_) => "job_not_found",
            WorkerError::QueueFull { .. } => "queue_full",
            WorkerError::WrongTicket => "stale_or_wrong_ticket",
            WorkerError::AlreadyDispatched(_) => "already_dispatched",
            WorkerError::DispatchPaused(_) => "dispatch_paused",
            WorkerError::NotReceived => "not_received",
            WorkerError::StaleResult => "stale_or_conflicting_result",
            WorkerError::InvalidConfig(_) => "invalid_config",
        }
    }

    /// HTTP status, mirroring the `Problem` status (and core `status::of`
    /// for the shared cases: 400 validation, 404 missing, 409 conflicts, 429 caps).
    pub fn http_status(&self) -> u16 {
        match self {
            WorkerError::UnknownAccount(_) | WorkerError::NotFound(_) => 404,
            WorkerError::WrongTicket
            | WorkerError::AlreadyDispatched(_)
            | WorkerError::DispatchPaused(_)
            | WorkerError::NotReceived
            | WorkerError::StaleResult => 409,
            WorkerError::QueueFull { .. } => 429,
            _ => 400,
        }
    }

    /// Bridge to the shared error type for server-layer mapping.
    pub fn to_forge_error(&self) -> ForgeError {
        match self {
            WorkerError::InvalidInput(_) | WorkerError::InvalidWindow { .. } => {
                ForgeError::Other(self.to_string())
            }
            WorkerError::AnswerTooLarge { limit, got } => ForgeError::AnswerTooLarge {
                limit: *limit,
                got: *got,
            },
            WorkerError::QueueFull { max } => ForgeError::TooManyOpenJobs { max: *max },
            WorkerError::NotFound(id) => ForgeError::NotFound(id.clone()),
            _ => ForgeError::Other(self.to_string()),
        }
    }
}

impl From<&WorkerError> for ForgeError {
    fn from(e: &WorkerError) -> Self {
        e.to_forge_error()
    }
}

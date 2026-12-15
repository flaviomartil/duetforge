//! duetforge-api — Duet internal HTTP API client, session and cookies.
//!
//! Spec: `{api,session,cookies,driver}`
//! + `{client,api_product}` (see module docs for
//!   which parts of client are adopted: prompt validation, wire cap).
//!   The `api_product` server-surface (models/readiness routes) belongs to
//!   duetforge-responses/server, not this crate.
//!
//! Shape parity with TS `ApiResult<T>`: HTTP-level failures are in-band
//! (`ok: false`, `status`, `error`, `url`, tolerant `data`); `Err` is only
//! for pre-flight validation and session IO.

pub mod client;
pub mod cookies;
pub mod endpoints;
pub mod session;
pub mod transport;

pub use client::{
    ApiClient, ApiConfig, HttpExecutor, HttpRequest, HttpResponse, ReqwestExecutor,
    MAX_PROMPT_BYTES, MAX_WIRE_BYTES,
};
pub use cookies::{import_chrome_cookie_export, parse_chrome_cookie_export, ImportOutcome};
pub use session::{SessionInfo, SessionStore, StorageState, StoredCookie};
pub use transport::{
    AnyTransport, BrowserTransport, DefaultTransport, DuetTransport, LinkSnapshot, LinkStatus,
    LinkStatusTracker, ProbeResult,
};

use serde::{Deserialize, Serialize};

/// TS `ApiResult<T>`: tolerant envelope around one Duet HTTP call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiResult<T = serde_json::Value> {
    pub ok: bool,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub url: String,
}

impl<T> ApiResult<T> {
    pub fn fail(status: u16, url: &str, error: &str, data: Option<T>) -> Self {
        Self {
            ok: false,
            status,
            data,
            error: Some(error.to_string()),
            url: url.to_string(),
        }
    }
}

/// Errors that abort a call before/instead of an HTTP round-trip.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(transparent)]
    Forge(#[from] duetforge_core::ForgeError),
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl ApiError {
    /// HTTP status this error maps to (core `status::of` semantics).
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Forge(e) => duetforge_core::status::of(e),
            Self::Invalid(_) => 400,
            Self::Io(_) => 500,
        }
    }

    pub fn into_forge(self) -> duetforge_core::ForgeError {
        match self {
            Self::Forge(e) => e,
            Self::Invalid(m) => duetforge_core::ForgeError::Other(format!("invalid request: {m}")),
            Self::Io(e) => duetforge_core::ForgeError::Other(format!("io error: {e}")),
        }
    }
}

impl From<ApiError> for duetforge_core::ForgeError {
    fn from(e: ApiError) -> Self {
        e.into_forge()
    }
}

/// Terminal task statuses (driver `TERMINAL_TASK_STATUSES`, lowercased).
pub const TERMINAL_TASK_STATUSES: [&str; 7] = [
    "done",
    "completed",
    "complete",
    "failed",
    "error",
    "cancelled",
    "canceled",
];

pub fn is_terminal_task_status(status: &str) -> bool {
    TERMINAL_TASK_STATUSES.contains(&status.to_lowercase().as_str())
}

/// `status ?? state`, lowercased, else `"unknown"` (driver `taskStatusOf`).
pub fn task_status_of(payload: &serde_json::Value) -> String {
    let s = payload
        .get("status")
        .or_else(|| payload.get("state"))
        .and_then(|v| v.as_str());
    match s {
        Some(s) => s.to_lowercase(),
        None => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_status_parity() {
        assert_eq!(task_status_of(&json!({"status": "Running"})), "running");
        assert_eq!(task_status_of(&json!({"state": "DONE"})), "done");
        assert_eq!(task_status_of(&json!({"status": 3})), "unknown");
        assert_eq!(task_status_of(&json!([])), "unknown");
        assert!(is_terminal_task_status("Completed"));
        assert!(is_terminal_task_status("canceled"));
        assert!(!is_terminal_task_status("running"));
        assert!(!is_terminal_task_status("unknown"));
    }

    #[test]
    fn api_error_http_status_mapping() {
        assert_eq!(ApiError::Invalid("x".into()).http_status(), 400);
        assert_eq!(
            ApiError::from(duetforge_core::ForgeError::InputTooLarge { limit: 1, got: 2 })
                .http_status(),
            400
        );
        assert_eq!(
            ApiError::from(duetforge_core::ForgeError::LoginRequired).http_status(),
            401
        );
        assert_eq!(
            ApiError::from(duetforge_core::ForgeError::StillRunning).http_status(),
            504
        );
        let f: duetforge_core::ForgeError = ApiError::Invalid("bad".into()).into();
        assert!(matches!(f, duetforge_core::ForgeError::Other(_)));
    }
}

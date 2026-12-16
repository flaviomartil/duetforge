//! Browser errors. Codes mirror `BrowserError` in
//! `browser_bridge` and the `fail(code)` codes in
//! `browser_driver.mjs` verbatim (snake_case), so
//! status payloads keep the same `code` strings as the spec.

use std::path::PathBuf;

/// Outcome of one browser turn. Mirrors the bridge/driver outcome strings:
/// `completed | failed | uncertain | login_required | quota_exhausted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Completed,
    Failed,
    /// The request may have reached the provider; never auto-retry.
    Uncertain,
    LoginRequired,
    QuotaExhausted,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Completed => "completed",
            Outcome::Failed => "failed",
            Outcome::Uncertain => "uncertain",
            Outcome::LoginRequired => "login_required",
            Outcome::QuotaExhausted => "quota_exhausted",
        }
    }

    pub fn from_spec(s: &str) -> Option<Self> {
        match s {
            "completed" => Some(Outcome::Completed),
            "failed" => Some(Outcome::Failed),
            "uncertain" => Some(Outcome::Uncertain),
            "login_required" => Some(Outcome::LoginRequired),
            "quota_exhausted" => Some(Outcome::QuotaExhausted),
            _ => None,
        }
    }

    /// Whether this outcome suspends the account assignment (core rule:
    /// uncertain/quota/login suspend). Re-exported convenience; the ledger
    /// crate owns the actual suspension.
    pub fn suspends_assignment(self) -> bool {
        matches!(
            self,
            Outcome::Uncertain | Outcome::QuotaExhausted | Outcome::LoginRequired
        )
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("unknown_browser_provider")]
    UnknownProvider,
    #[error("invalid_account")]
    InvalidAccount,
    #[error("browser_url_refused")]
    UrlRefused,
    #[error("browser_directory_refused: {0}")]
    DirectoryRefused(PathBuf),
    #[error("browser_directory_unavailable")]
    DirectoryUnavailable,
    #[error("browser_profile_refused")]
    ProfileRefused,
    #[error("browser_profile_busy")]
    ProfileBusy,
    #[error("browser_profile_changed")]
    ProfileChanged,
    #[error("browser_state_refused")]
    StateRefused,
    #[error("chromium_missing")]
    ChromiumMissing,
    #[error("browser_closed")]
    Closed,
    #[error("browser_busy")]
    Busy,
    #[error("browser_driver_disconnected")]
    Disconnected,
    #[error("browser_driver_unavailable")]
    DriverUnavailable,
    #[error("browser_driver_invalid_response")]
    InvalidResponse,
    #[error("browser_request_too_large")]
    RequestTooLarge,
    #[error("browser_request_interrupted")]
    RequestInterrupted,
    #[error("invalid_browser_request")]
    InvalidRequest,
    #[error("browser_protocol_error")]
    ProtocolError,
    #[error("browser_protocol_timeout")]
    ProtocolTimeout,
    #[error("browser_navigation_timeout")]
    NavigationTimeout,
    #[error("browser_navigation_failed")]
    NavigationFailed,
    #[error("browser_page_changed")]
    PageChanged,
    #[error("browser_page_not_ready")]
    PageNotReady,
    #[error("browser_window_required: open a browser window on the attached host, then retry")]
    WindowRequired,
    #[error("browser_human_check_required")]
    HumanCheckRequired,
    #[error("login_required")]
    LoginRequired,
    #[error("quota_exhausted")]
    QuotaExhausted,
    #[error("browser_draft_present")]
    DraftPresent,
    #[error("browser_composer_missing")]
    ComposerMissing,
    #[error("browser_composer_changed")]
    ComposerChanged,
    #[error("browser_provider_busy")]
    ProviderBusy,
    #[error("browser_channel_required")]
    ChannelRequired,
    #[error("browser_channel_changed")]
    ChannelChanged,
    #[error("browser_channel_unavailable")]
    ChannelUnavailable,
    #[error("browser_channel_refused")]
    ChannelRefused,
    #[error("browser_channel_selected")]
    ChannelSelected,
    #[error("browser_activity_unavailable")]
    ActivityUnavailable,
    #[error("browser_activity_disconnected")]
    ActivityDisconnected,
    #[error("browser_send_unconfirmed")]
    SendUnconfirmed,
    #[error("browser_output_invalid")]
    OutputInvalid,
    #[error("browser_turn_timeout")]
    TurnTimeout,
    #[error("browser_receipt_conflict")]
    ReceiptConflict,
    #[error("browser_account_changed")]
    AccountChanged,
    #[error("browser_fresh_thread_unverified")]
    FreshThreadUnverified,
    #[error("browser_thread_changed")]
    ThreadChanged,
    #[error("browser_concurrent_user_message")]
    ConcurrentUserMessage,
    #[error("browser_user_message_changed")]
    UserMessageChanged,
    #[error("browser_timeline_window_exceeded")]
    TimelineWindowExceeded,
    #[error("browser_approval_required")]
    ApprovalRequired,
    #[error("browser_read_failed")]
    ReadFailed,
    #[error("browser_operation_failed")]
    OperationFailed,
    #[error("browser_queue_full")]
    QueueFull,
    #[error("browser_queue_closed")]
    QueueClosed,
    #[error("browser_starting")]
    Starting,
    #[error("io error: {0}")]
    Io(String),
    #[error("cdp error: {0}")]
    Cdp(String),
    #[error("json error: {0}")]
    Json(String),
}

impl BrowserError {
    /// The spec `code` string for this error (first token before ':' etc.).
    /// Kept identical to the/JS codes above.
    pub fn code(&self) -> String {
        match self {
            BrowserError::Io(_) => "browser_operation_failed".to_string(),
            BrowserError::Cdp(_) => "browser_protocol_error".to_string(),
            BrowserError::Json(_) => "browser_driver_invalid_response".to_string(),
            BrowserError::DirectoryRefused(_) => "browser_directory_refused".to_string(),
            other => {
                let s = other.to_string();
                s.split(':')
                    .next()
                    .unwrap_or("browser_operation_failed")
                    .trim()
                    .to_string()
            }
        }
    }

    /// Map a queue/bridge-layer error to an outcome the way
    /// `browser_queue` does: anything lost after dispatch is uncertain.
    pub fn into_outcome(self) -> Outcome {
        match self {
            BrowserError::LoginRequired => Outcome::LoginRequired,
            BrowserError::QuotaExhausted => Outcome::QuotaExhausted,
            _ => Outcome::Uncertain,
        }
    }

    pub fn io(e: std::io::Error) -> Self {
        BrowserError::Io(e.to_string())
    }

    /// Map a spec code string (`browser_page_changed`, `login_required`,...)
    /// back to the variant. Unknown codes keep the raw text in `Cdp` so the
    /// `.code()` round-trip stays `browser_protocol_error` — callers that
    /// need the original string read it before converting.
    pub fn from_code(code: &str) -> Self {
        use BrowserError::*;
        match code {
            "browser_driver_disconnected" => Disconnected,
            "browser_closed" => Closed,
            "browser_busy" => Busy,
            "browser_page_changed" => PageChanged,
            "browser_page_not_ready" => PageNotReady,
            "browser_window_required" => WindowRequired,
            "browser_human_check_required" => HumanCheckRequired,
            "login_required" => LoginRequired,
            "quota_exhausted" => QuotaExhausted,
            "browser_draft_present" => DraftPresent,
            "browser_composer_missing" => ComposerMissing,
            "browser_composer_changed" => ComposerChanged,
            "browser_provider_busy" => ProviderBusy,
            "browser_channel_required" => ChannelRequired,
            "browser_channel_changed" => ChannelChanged,
            "browser_channel_unavailable" => ChannelUnavailable,
            "browser_channel_refused" => ChannelRefused,
            "browser_channel_selected" => ChannelSelected,
            "browser_activity_unavailable" => ActivityUnavailable,
            "browser_activity_disconnected" => ActivityDisconnected,
            "browser_send_unconfirmed" => SendUnconfirmed,
            "browser_output_invalid" => OutputInvalid,
            "browser_turn_timeout" => TurnTimeout,
            "browser_receipt_conflict" => ReceiptConflict,
            "browser_account_changed" => AccountChanged,
            "browser_fresh_thread_unverified" => FreshThreadUnverified,
            "browser_thread_changed" => ThreadChanged,
            "browser_concurrent_user_message" => ConcurrentUserMessage,
            "browser_user_message_changed" => UserMessageChanged,
            "browser_timeline_window_exceeded" => TimelineWindowExceeded,
            "browser_approval_required" => ApprovalRequired,
            "browser_navigation_timeout" => NavigationTimeout,
            "browser_navigation_failed" => NavigationFailed,
            "browser_protocol_timeout" => ProtocolTimeout,
            "browser_read_failed" => ReadFailed,
            _ => OperationFailed,
        }
    }
}

impl From<std::io::Error> for BrowserError {
    fn from(e: std::io::Error) -> Self {
        BrowserError::Io(e.to_string())
    }
}

impl From<serde_json::Error> for BrowserError {
    fn from(e: serde_json::Error) -> Self {
        BrowserError::Json(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, BrowserError>;

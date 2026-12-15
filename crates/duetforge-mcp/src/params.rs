//! Tool argument structs — the serde equivalents of the zod schemas in
//! `tools-session` / `tools-workspace` / `tools-diagnostics`,
//! plus the new `forge_*` tools.
//!
//! Serde handles shape/types (and integer-ness); each `validate()` replays
//! the zod constraints the TS SDK enforced before the handler ran:
//! `min`/`max` lengths, integer ranges, defaults, the `YYYY-MM-DD` regex
//! for `duet_get_brief`, and a minimal URL check for `duet_dump_page`.
//! Field lengths count Unicode scalar values (`.chars()`); zod counts
//! UTF-16 code units — identical except for astral-plane characters.
//!
//! Defaults are applied by serde (`#[serde(default =...)]`), mirroring
//! zod `.default(...)`: an omitted field arrives already defaulted, just
//! like the TS handlers observed.

use serde::Deserialize;
use serde_json::{Map, Value};

// ---------------------------------------------------------------- helpers

fn default_240() -> i64 {
    240
}
fn default_20() -> i64 {
    20
}
fn default_120() -> i64 {
    120
}
fn default_50() -> i64 {
    50
}

fn err(msg: impl Into<String>) -> String {
    msg.into()
}

fn require_non_empty(field: &str, v: &str) -> Result<(), String> {
    if v.is_empty() {
        return Err(err(format!(
            "{field}: String must contain at least 1 character(s)"
        )));
    }
    Ok(())
}

fn check_len(field: &str, v: &str, min: usize, max: usize) -> Result<(), String> {
    let n = v.chars().count();
    if n < min {
        return Err(err(format!(
            "{field}: String must contain at least {min} character(s)"
        )));
    }
    if n > max {
        return Err(err(format!(
            "{field}: String must contain at most {max} character(s)"
        )));
    }
    Ok(())
}

fn check_opt_len(field: &str, v: &Option<String>, min: usize, max: usize) -> Result<(), String> {
    match v {
        Some(s) => check_len(field, s, min, max),
        None => Ok(()),
    }
}

fn check_range(field: &str, v: i64, min: i64, max: i64) -> Result<(), String> {
    if v < min {
        return Err(err(format!(
            "{field}: Number must be greater than or equal to {min}"
        )));
    }
    if v > max {
        return Err(err(format!(
            "{field}: Number must be less than or equal to {max}"
        )));
    }
    Ok(())
}

/// `^\d{4}-\d{2}-\d{2}$` — format only, like the zod regex (no calendar check).
fn is_date_shaped(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// Minimal `z.string().url()` equivalent: `http(s)://` scheme, non-empty
/// authority, no whitespace. Full WHATWG URL parsing is the driver's job.
fn is_url_shaped(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    match rest {
        Some(rest) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            !authority.is_empty()
        }
        None => false,
    }
}

// ---------------------------------------------------------------- session tools

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct StatusParams {}

impl StatusParams {
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

/// `duet_login`: `waitSec` int 10..=600, default 240.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LoginParams {
    #[serde(default = "default_240")]
    pub wait_sec: i64,
}

impl LoginParams {
    pub fn validate(&self) -> Result<(), String> {
        check_range("waitSec", self.wait_sec, 10, 600)
    }
    /// TS handler: `a.waitSec ? a.waitSec * 1000: undefined`.
    pub fn wait_ms(&self) -> Option<u64> {
        if self.wait_sec == 0 {
            None
        } else {
            Some(self.wait_sec as u64 * 1000)
        }
    }
}

impl Default for LoginParams {
    fn default() -> Self {
        LoginParams { wait_sec: 240 }
    }
}

/// `duet_import_cookies`: `path` min(1).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ImportCookiesParams {
    pub path: String,
}

impl ImportCookiesParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("path", &self.path)
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct LogoutParams {}

impl LogoutParams {
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ListChannelsParams {}

impl ListChannelsParams {
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

/// `duet_create_channel`: `name` 1..=120, `objective` max 2000.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CreateChannelParams {
    pub name: String,
    #[serde(default)]
    pub objective: Option<String>,
}

impl CreateChannelParams {
    pub fn validate(&self) -> Result<(), String> {
        check_len("name", &self.name, 1, 120)?;
        check_opt_len("objective", &self.objective, 0, 2000)
    }
}

/// `duet_send_message`: `message` min(1), `channelId` min(1) optional.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageParams {
    pub message: String,
    #[serde(default)]
    pub channel_id: Option<String>,
}

impl SendMessageParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("message", &self.message)?;
        check_opt_len("channelId", &self.channel_id, 1, usize::MAX)
    }
}

/// `duet_read_thread`: `limit` int 1..=200, default 20.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReadThreadParams {
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default = "default_20")]
    pub limit: i64,
}

impl ReadThreadParams {
    pub fn validate(&self) -> Result<(), String> {
        check_opt_len("channelId", &self.channel_id, 1, usize::MAX)?;
        check_range("limit", self.limit, 1, 200)
    }
    pub fn effective_limit(&self) -> u64 {
        self.limit as u64
    }
}

impl Default for ReadThreadParams {
    fn default() -> Self {
        ReadThreadParams {
            channel_id: None,
            limit: 20,
        }
    }
}

/// `duet_search_history`: `query` min(1), `limit` int 1..=50, default 20.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SearchHistoryParams {
    pub query: String,
    #[serde(default = "default_20")]
    pub limit: i64,
}

impl SearchHistoryParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("query", &self.query)?;
        check_range("limit", self.limit, 1, 50)
    }
    pub fn effective_limit(&self) -> u64 {
        self.limit as u64
    }
}

// ---------------------------------------------------------------- workspace tools

/// `duet_list_tasks`: `status` min(1) optional.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ListTasksParams {
    #[serde(default)]
    pub status: Option<String>,
}

impl ListTasksParams {
    pub fn validate(&self) -> Result<(), String> {
        check_opt_len("status", &self.status, 1, usize::MAX)
    }
}

/// `duet_get_task`: `id` min(1).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct GetTaskParams {
    pub id: String,
}

impl GetTaskParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("id", &self.id)
    }
}

/// `duet_wait_for_task`: `timeoutSec` int 5..=900, default 120.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WaitForTaskParams {
    pub id: String,
    #[serde(default = "default_120")]
    pub timeout_sec: i64,
}

impl WaitForTaskParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("id", &self.id)?;
        check_range("timeoutSec", self.timeout_sec, 5, 900)
    }
    pub fn effective_timeout_sec(&self) -> u64 {
        self.timeout_sec as u64
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ListApprovalsParams {}

impl ListApprovalsParams {
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

/// `duet_respond_to_approval`: `id` min(1), `approve` bool, `note` max 500.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RespondToApprovalParams {
    pub id: String,
    pub approve: bool,
    #[serde(default)]
    pub note: Option<String>,
}

impl RespondToApprovalParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("id", &self.id)?;
        check_opt_len("note", &self.note, 0, 500)
    }
}

/// `duet_get_brief`: `date` optional, `^\d{4}-\d{2}-\d{2}$`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct GetBriefParams {
    #[serde(default)]
    pub date: Option<String>,
}

impl GetBriefParams {
    pub fn validate(&self) -> Result<(), String> {
        match &self.date {
            Some(d) if !is_date_shaped(d) => Err(err(
                "date: Invalid string: must match /^\\d{4}-\\d{2}-\\d{2}$/".to_string(),
            )),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ListConnectorsParams {}

impl ListConnectorsParams {
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

/// `duet_set_preferences`: `prefs` record with min(1) keys.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SetPreferencesParams {
    pub prefs: Map<String, Value>,
}

impl SetPreferencesParams {
    pub fn validate(&self) -> Result<(), String> {
        if self.prefs.keys().any(|k| k.is_empty()) {
            return Err(err(
                "prefs: Record keys must contain at least 1 character(s)".to_string(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- diagnostics tools

/// `duet_screenshot`: `path` min(1) optional, `inline` bool default false.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ScreenshotParams {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub inline: bool,
}

impl ScreenshotParams {
    pub fn validate(&self) -> Result<(), String> {
        check_opt_len("path", &self.path, 1, usize::MAX)
    }
}

/// `duet_dump_page`: `url` optional URL string.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct DumpPageParams {
    #[serde(default)]
    pub url: Option<String>,
}

impl DumpPageParams {
    pub fn validate(&self) -> Result<(), String> {
        match &self.url {
            Some(u) if !is_url_shaped(u) => Err(err("url: Invalid URL".to_string())),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct CalibrateParams {}

impl CalibrateParams {
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

// ---------------------------------------------------------------- forge tools (new)

/// `forge_submit_job`: `input` min(1) (+32 KiB enforced in dispatch),
/// optional `account` pin and `idempotencyKey`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ForgeSubmitJobParams {
    pub input: String,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

impl ForgeSubmitJobParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("input", &self.input)?;
        check_opt_len("account", &self.account, 1, usize::MAX)?;
        check_opt_len("idempotencyKey", &self.idempotency_key, 1, usize::MAX)
    }
}

/// `forge_chat`: `message` min(1) (+32 KiB in dispatch), optional
/// `conversationId`, `idempotencyKey`, `timeoutSec` 5..=900.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ForgeChatParams {
    pub message: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub timeout_sec: Option<i64>,
}

impl ForgeChatParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("message", &self.message)?;
        check_opt_len("conversationId", &self.conversation_id, 1, usize::MAX)?;
        check_opt_len("idempotencyKey", &self.idempotency_key, 1, usize::MAX)?;
        match self.timeout_sec {
            Some(t) => check_range("timeoutSec", t, 5, 900),
            None => Ok(()),
        }
    }
    pub fn effective_timeout_sec(&self) -> Option<u64> {
        self.timeout_sec.map(|t| t as u64)
    }
}

/// `forge_job_status`: `jobId` min(1).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ForgeJobStatusParams {
    pub job_id: String,
}

impl ForgeJobStatusParams {
    pub fn validate(&self) -> Result<(), String> {
        require_non_empty("jobId", &self.job_id)
    }
}

/// `forge_list_jobs`: optional `state`, `limit` 1..=100 default 50.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ForgeListJobsParams {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default = "default_50")]
    pub limit: i64,
}

impl ForgeListJobsParams {
    pub fn validate(&self) -> Result<(), String> {
        check_opt_len("state", &self.state, 1, usize::MAX)?;
        check_range("limit", self.limit, 1, 100)
    }
    pub fn effective_limit(&self) -> u64 {
        self.limit as u64
    }
}

impl Default for ForgeListJobsParams {
    fn default() -> Self {
        ForgeListJobsParams {
            state: None,
            limit: 50,
        }
    }
}

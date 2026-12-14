//! Transport abstraction over the Duet drivers.
//!
//! Implementation of `driver` (`DuetDriver`
//! facade + `ToolOutcome`) and `{jobs,chat}` stubs.
//!
//! The concrete drivers live in other crates (`duetforge-api` for api mode,
//! `duetforge-browser` for browser mode) and are injected by the CLI /
//! integrator; this crate only owns the trait surface and the normalised
//! outcome shape. Mode-specific gating that `DuetDriver` performed inline
//! (interactive login is browser-only, channel creation is api-only) stays
//! the driver's job — see the notes on [`DuetTransport`].

use duetforge_core::{ForgeError, Job, JobState, Mode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::future::Future;
use std::time::Duration;

// ---------------------------------------------------------------- ToolOutcome

/// Normalised result of every Duet operation. Implementation of TS `ToolOutcome<T>`.
///
/// Serialisation order is contractual: `render` builds
/// `{ok, error?, status?, url?, data?}` and pretty-prints it, so the field
/// declaration order here is the wire order. `inlineBase64` is never part
/// of the JSON payload — `render()` turns it into an image content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Base64 PNG, only set by the screenshot operation. Never part of the
    /// JSON payload (`render()` turns it into an image content block,
    /// exactly like TS, whose payload builder omits it).
    #[serde(default, skip_serializing, rename = "inlineBase64")]
    pub inline_base64: Option<String>,
}

impl ToolOutcome {
    pub fn ok(data: Value) -> Self {
        ToolOutcome {
            ok: true,
            error: None,
            status: None,
            url: None,
            data: Some(data),
            inline_base64: None,
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        ToolOutcome {
            ok: false,
            error: Some(error.into()),
            status: None,
            url: None,
            data: None,
            inline_base64: None,
        }
    }

    /// Outcome from a [`ForgeError`]; `status` carries the HTTP-style code
    /// from [`duetforge_core::status::of`] (400/401/404/429/500/503/504).
    pub fn from_forge_error(e: &ForgeError) -> Self {
        ToolOutcome {
            ok: false,
            error: Some(e.to_string()),
            status: Some(i64::from(duetforge_core::status::of(e))),
            url: None,
            data: None,
            inline_base64: None,
        }
    }

    /// Implementation of `DuetDriver::wrap` for api-mode results:
    /// with an `echo`, data becomes `{request: echo, response: res.data}`.
    pub fn wrap_api(res: ApiResult, echo: Option<Value>) -> Self {
        let data = match echo {
            Some(request) => Some(serde_json::json!({
                "request": request,
                "response": res.data,
            })),
            None => res.data,
        };
        ToolOutcome {
            ok: res.ok,
            error: res.error,
            status: res.status,
            url: res.url,
            data,
            inline_base64: None,
        }
    }
}

/// Implementation of the TS `ApiResult` (api driver normalised HTTP outcome).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiResult {
    pub ok: bool,
    pub status: Option<i64>,
    pub url: Option<String>,
    pub error: Option<String>,
    pub data: Option<Value>,
}

// ---------------------------------------------------------------- task status

/// Terminal when polling `duet_wait_for_task` (driver
/// `TERMINAL_TASK_STATUSES`).
pub const TERMINAL_TASK_STATUSES: &[&str] = &[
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

/// Implementation of `taskStatusOf`: `payload.status ?? payload.state`, lowercased;
/// `"unknown"` when neither is a string.
pub fn task_status_of(payload: &Value) -> String {
    if let Value::Object(obj) = payload {
        for key in ["status", "state"] {
            if let Some(Value::String(s)) = obj.get(key) {
                return s.to_lowercase();
            }
        }
    }
    "unknown".to_string()
}

// ---------------------------------------------------------------- DuetTransport

/// The Duet driver surface the MCP tools dispatch to.
///
/// One method per ported tool. Implementations come from
/// `duetforge-api` (api mode) and `duetforge-browser` (browser mode);
/// the integrator composes them behind this trait — typically exactly
/// like TS `DuetDriver`, which branched on `cfg.mode` per call.
///
/// Mode gating kept in the TS facade and therefore expected here:
/// - `login`: api mode returns `ok:false` (no interactive login).
/// - `create_channel`: browser mode returns `ok:false`.
/// - `screenshot` / `dump_page` / `calibrate`: browser-driver operations;
/// api-mode impls report what they can probe or error honestly.
///
/// Returning `Err(ForgeError)` mirrors a TS handler throwing: the server
/// renders it as an `isError` text result (the `safe()` wrapper). Most
/// operational failures should instead be `Ok(ToolOutcome { ok:false,.. })`,
/// matching driver, which returns outcomes rather than throwing.
pub trait DuetTransport: Send + Sync + 'static {
    fn mode<'a>(&'a self) -> Mode;

    /// Poll interval for `wait_for_task` (TS `cfg.taskPollMs`, default 2000).
    fn task_poll_ms<'a>(&'a self) -> u64 {
        2000
    }

    fn status<'a>(&'a self) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    /// `wait_ms`: wait budget in milliseconds (TS `waitSec * 1000`).
    fn login<'a>(
        &'a self,
        wait_ms: Option<u64>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn import_cookies<'a>(
        &'a self,
        path: &'a str,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn logout<'a>(&'a self) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn list_channels<'a>(
        &'a self,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn create_channel<'a>(
        &'a self,
        name: &'a str,
        objective: Option<&'a str>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn send_message<'a>(
        &'a self,
        message: &'a str,
        channel_id: Option<&'a str>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn read_thread<'a>(
        &'a self,
        channel_id: Option<&'a str>,
        limit: u64,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn search_history<'a>(
        &'a self,
        query: &'a str,
        limit: u64,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn list_tasks<'a>(
        &'a self,
        status: Option<&'a str>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn get_task<'a>(
        &'a self,
        id: &'a str,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn list_approvals<'a>(
        &'a self,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn respond_to_approval<'a>(
        &'a self,
        id: &'a str,
        approve: bool,
        note: Option<&'a str>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn get_brief<'a>(
        &'a self,
        date: Option<&'a str>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn list_connectors<'a>(
        &'a self,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn set_preferences<'a>(
        &'a self,
        prefs: &'a Map<String, Value>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn screenshot<'a>(
        &'a self,
        path: Option<&'a str>,
        inline: bool,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn dump_page<'a>(
        &'a self,
        url: Option<&'a str>,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;
    fn calibrate<'a>(&'a self)
        -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a;

    /// Close browser / release resources (TS `driver.dispose()`).
    fn dispose<'a>(&'a self) -> impl Future<Output = Result<(), ForgeError>> + Send + 'a {
        async move { Ok(()) }
    }

    /// Implementation of `DuetDriver::waitForTask`: poll `get_task` until a terminal
    /// status or the deadline; returns the last known status either way.
    /// In api mode a failed probe returns immediately (TS `wrap(res)`);
    /// a timeout is `ok:false` with `finished:false` and the last payload.
    fn wait_for_task<'a>(
        &'a self,
        id: &'a str,
        timeout_sec: u64,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a {
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_sec);
            let mut last_status = "unknown".to_string();
            let mut payload: Value = Value::Null;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                let outcome = self.get_task(id).await?;
                if !outcome.ok && self.mode() == Mode::Api {
                    return Ok(outcome);
                }
                payload = outcome.data.clone().unwrap_or(Value::Null);
                last_status = task_status_of(&payload);
                if is_terminal_task_status(&last_status) {
                    return Ok(ToolOutcome {
                        ok: true,
                        error: None,
                        status: None,
                        url: None,
                        data: Some(serde_json::json!({
                            "id": id,
                            "status": last_status,
                            "finished": true,
                            "task": payload,
                        })),
                        inline_base64: None,
                    });
                }
                tokio::time::sleep(Duration::from_millis(self.task_poll_ms())).await;
            }
            Ok(ToolOutcome {
                ok: false,
                error: Some(format!(
                    "timed out after {timeout_sec}s waiting for task {id}"
                )),
                status: None,
                url: None,
                data: Some(serde_json::json!({
                    "id": id,
                    "status": last_status,
                    "finished": false,
                    "task": payload,
                })),
                inline_base64: None,
            })
        }
    }
}

// ---------------------------------------------------------------- ForgeBackend

/// Wire view of a core [`Job`] returned by the forge tools.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForgeJobView {
    pub id: String,
    pub state: String,
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ForgeJobView {
    pub fn state_str(state: JobState) -> &'static str {
        // Matches core JobState serde rename_all = "snake_case".
        match state {
            JobState::Pending => "pending",
            JobState::Reserved => "reserved",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::Uncertain => "uncertain",
            JobState::QuotaExhausted => "quota_exhausted",
            JobState::LoginRequired => "login_required",
        }
    }
}

impl From<&Job> for ForgeJobView {
    fn from(job: &Job) -> Self {
        ForgeJobView {
            id: job.id.clone(),
            state: Self::state_str(job.state).to_string(),
            account: job.account.clone(),
            answer: job.answer.clone(),
            error: job.error.clone(),
            created_at: job.created_at,
            updated_at: job.updated_at,
        }
    }
}

impl From<Job> for ForgeJobView {
    fn from(job: Job) -> Self {
        (&job).into()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForgeSubmitOutcome {
    pub job: ForgeJobView,
    /// True when an existing job was returned for the same
    /// idempotency key + content (dedupe hit).
    pub deduplicated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForgeChatOutcome {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub state: String,
    pub answer: String,
}

/// Backend for the `forge_*` tools: the DuetForge job ledger / chat engine
/// (`duetforge-server` + `duetforge-chat`, wired by the integrator).
///
/// Semantics owned by the backend crates, enforced again at this layer:
/// input ≤ 32 KiB ([`duetforge_core::limits::INPUT_MAX_BYTES`]), answer
/// ≤ 64 KiB, same idempotency key + different content → 409
/// ([`ForgeError::ContentConflict`]), 100 open jobs max.
pub trait ForgeBackend: Send + Sync + 'static {
    fn submit_job<'a>(
        &'a self,
        input: &'a str,
        account: Option<&'a str>,
        idempotency_key: Option<&'a str>,
    ) -> impl Future<Output = Result<ForgeSubmitOutcome, ForgeError>> + Send + 'a;

    /// Conversation chat: joins an in-flight turn for the conversation,
    /// replays a completed answer inside the 10 min cache window.
    fn chat<'a>(
        &'a self,
        message: &'a str,
        conversation_id: Option<&'a str>,
        idempotency_key: Option<&'a str>,
        timeout_sec: Option<u64>,
    ) -> impl Future<Output = Result<ForgeChatOutcome, ForgeError>> + Send + 'a;

    fn job_status<'a>(
        &'a self,
        job_id: &'a str,
    ) -> impl Future<Output = Result<ForgeJobView, ForgeError>> + Send + 'a;

    fn list_jobs<'a>(
        &'a self,
        state: Option<&'a str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<ForgeJobView>, ForgeError>> + Send + 'a;
}

/// Forge input limit check (32 KiB UTF-8), shared by the forge tools.
pub fn check_input_limit(input: &str) -> Result<(), ForgeError> {
    let got = input.len();
    if got > duetforge_core::limits::INPUT_MAX_BYTES {
        return Err(ForgeError::InputTooLarge {
            limit: duetforge_core::limits::INPUT_MAX_BYTES,
            got,
        });
    }
    Ok(())
}

/// Forge answer limit check (64 KiB UTF-8) for chat/submit outcomes.
pub fn check_answer_limit(answer: &str) -> Result<(), ForgeError> {
    let got = answer.len();
    if got > duetforge_core::limits::ANSWER_MAX_BYTES {
        return Err(ForgeError::AnswerTooLarge {
            limit: duetforge_core::limits::ANSWER_MAX_BYTES,
            got,
        });
    }
    Ok(())
}

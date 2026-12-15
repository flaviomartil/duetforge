//! duetforge-chat — chat completions engine.
//!
//! Behavioral implementation of `chat` plus the keyless-chat
//! join/replay machinery that lives in `ledger`
//! (`auto_key` / `told`) and `server` (failure mapping, delivered check).
//!
//! Semantics carried over verbatim:
//! - `parse`: field whitelist, tools/response_format/stream_options rules,
//!   1..=128 text-only messages, last turn must be `user`, whole prompt
//!   (INTRO + transcript JSON) capped at `INPUT_MAX_BYTES` (32 KiB) with code
//!   `context_length_exceeded`. Ignored OpenAI controls are accepted, not applied.
//! - Keyless requests (no `Idempotency-Key`, `--keyless-chat` equivalent) get an
//!   automatic key per canonical request: identical requests **join** one running
//!   job, **replay** its answer for `RESULT_CACHE_SECS` (600s) after it ends, and
//!   only then start a fresh job. A failure is **repeated for `FAILURE_CACHE_SECS`
//!   (60s) from the first time it is actually returned** (`told`), however long ago
//!   the job ended; a failure nobody received yet starts no window, so a retry can
//!   never cause a second dispatch. Keyed requests keep their prompt bytes and
//!   fingerprint (no canonical respelling) and conflict (409) on divergent content.
//! - Delivered tracking: `told` is recorded by the caller (server) only after the
//!   failure bytes were written to a client that had not already gone away
//!   (`told_if_delivered`). A client closing early consumes nothing.
//! - Streaming output is produced only from the final, durably recorded result:
//!   role frame, content frame, stop frame, `[DONE]`; a failed stream ends with
//!   an error event and no `[DONE]`.
//!
//! Persistence seam: this crate ships an in-memory store implementing the ledger
//! semantics above. The durable `auto_keys`/jobs tables belong to
//! `duetforge-ledger`; wiring it in is a cross-crate step (see CROSS-CRATE NEEDS
//! in the agent report). Execution is injected via [`ChatBackend`].

use duetforge_core::limits::{
    ANSWER_MAX_BYTES, FAILURE_CACHE_SECS, INPUT_MAX_BYTES, LEDGER_GC_SECS, MAX_OPEN_JOBS,
    RESULT_CACHE_SECS,
};
use duetforge_core::{content_hash, ForgeError, Job, JobState};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;

// ------------------------------------------------------------------- constants

/// Prompt prefix naming the task for the answering side (chat `INTRO`).
pub const INTRO: &str = "Answer the final user turn of this supplied transcript.\n";
/// Controls stock OpenAI clients send by default; accepted, never applied.
pub const IGNORED_FIELDS: [&str; 14] = [
    "temperature",
    "top_p",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "seed",
    "frequency_penalty",
    "presence_penalty",
    "logit_bias",
    "user",
    "metadata",
    "store",
    "service_tier",
    "reasoning_effort",
];
const ALLOWED_FIELDS: [&str; 8] = [
    "model",
    "messages",
    "stream",
    "n",
    "stream_options",
    "tools",
    "tool_choice",
    "response_format",
];
pub const MAX_MESSAGES: usize = 128;
/// Per-message cap before the whole-transcript cap applies (chat: 1 MiB).
pub const PER_MESSAGE_MAX_BYTES: usize = 1 << 20;
/// An automatic key unused this long is forgotten (ledger AUTO_KEY_SECONDS = GC horizon).
pub const AUTO_KEY_SECONDS: i64 = LEDGER_GC_SECS as i64;
const DEFAULT_TTL_SECS: i64 = 3600;
const DEFAULT_ACCOUNT: &str = "default";

// ------------------------------------------------------------------- errors

/// Implementation of ledger `Problem(status, code)`: an HTTP status, a stable machine
/// `code`, and a human message. `job_id` mirrors the `job_id` extra field the
/// The error bodies carry (notably on 504 `still_running`).
#[derive(Debug, Clone)]
pub struct ChatError {
    pub code: String,
    pub status: u16,
    pub message: String,
    pub job_id: Option<String>,
}

impl ChatError {
    pub fn new(code: impl Into<String>, status: u16) -> Self {
        let code = code.into();
        let message = code.replace('_', " ");
        ChatError {
            code,
            status,
            message,
            job_id: None,
        }
    }
    pub fn with_message(code: impl Into<String>, status: u16, message: impl Into<String>) -> Self {
        ChatError {
            code: code.into(),
            status,
            message: message.into(),
            job_id: None,
        }
    }
    /// The usual 400 validation failure.
    pub fn invalid(code: impl Into<String>) -> Self {
        Self::new(code, 400)
    }
    pub fn with_job_id(mut self, job_id: impl Into<String>) -> Self {
        self.job_id = Some(job_id.into());
        self
    }
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}
impl std::error::Error for ChatError {}

impl From<ChatError> for ForgeError {
    fn from(e: ChatError) -> Self {
        match e.code.as_str() {
            "idempotency_conflict" => ForgeError::ContentConflict,
            "still_running" => ForgeError::StillRunning,
            "queue_full" => ForgeError::TooManyOpenJobs { max: MAX_OPEN_JOBS },
            "context_length_exceeded" | "invalid_message_content" => {
                ForgeError::Other(format!("{}: {}", e.code, e.message))
            }
            _ => ForgeError::Other(format!("{}: {}", e.code, e.message)),
        }
    }
}

pub type Result<T> = std::result::Result<T, ChatError>;

// ------------------------------------------------------------------- request parsing (chat)

/// The normalized form of a chat request: what a job is created from.
/// `model` is kept as-sent (any JSON value) the way chat keeps
/// `data.get("model")`; validity is judged at fingerprint/submit time,
/// exactly like ledger `normalize` judging it before a fingerprint exists.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedRequest {
    pub model: Option<Value>,
    pub prompt: String,
    /// Optional worker account pin (ledger normalize appends it to the
    /// fingerprint). Responses/server layers set this; chat clients never do.
    pub account: Option<String>,
}

impl NormalizedRequest {
    pub fn new(model: impl Into<String>, prompt: impl Into<String>) -> Self {
        NormalizedRequest {
            model: Some(Value::String(model.into())),
            prompt: prompt.into(),
            account: None,
        }
    }
    pub fn model_str(&self) -> Option<&str> {
        self.model.as_ref().and_then(Value::as_str)
    }
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn json_value(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

/// ledger `valid_text`: a string, non-blank, no NUL, within byte cap.
fn valid_text(value: &str, maximum: usize, code: &str) -> Result<String> {
    if value.trim().is_empty() || value.contains('\0') || value.len() > maximum {
        return Err(ChatError::invalid(code));
    }
    Ok(value.to_string())
}

/// chat `text_of`: a string, or the text parts stock clients send for plain text.
fn text_of(content: &Value) -> Result<String> {
    match content {
        Value::Array(parts) => {
            let ok = !parts.is_empty()
                && parts.iter().all(|p| {
                    p.as_object().is_some_and(|o| {
                        o.len() == 2
                            && o.get("type").and_then(Value::as_str) == Some("text")
                            && o.get("text").is_some_and(Value::is_string)
                    })
                });
            if !ok {
                return Err(ChatError::invalid("text_messages_only"));
            }
            Ok(parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        Value::String(s) => Ok(s.clone()),
        // chat hands the value to valid_text, which reports the content code.
        _ => Err(ChatError::invalid("invalid_message_content")),
    }
}

/// Serialize one turn preserving the key order of the source object, swapping
/// in the joined text content (chat `{**part, "content":...}`).
fn turn_json(obj: &Map<String, Value>, content_text: &str) -> String {
    let parts: Vec<String> = obj
        .iter()
        .map(|(k, v)| {
            let val = if k == "content" {
                json_str(content_text)
            } else {
                json_value(v)
            };
            format!("{}:{}", json_str(k), val)
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// chat `parse(data) -> (normalized, stream)`.
pub fn parse(data: &Value) -> Result<(NormalizedRequest, bool)> {
    let obj = data
        .as_object()
        .ok_or_else(|| ChatError::invalid("unsupported_chat_fields"))?;
    if obj
        .keys()
        .any(|k| !ALLOWED_FIELDS.contains(&k.as_str()) && !IGNORED_FIELDS.contains(&k.as_str()))
    {
        return Err(ChatError::invalid("unsupported_chat_fields"));
    }
    let tools_ok = match obj.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        Some(_) => false,
    };
    let choice_ok = match obj.get("tool_choice") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s == "none" || s == "auto",
        Some(_) => false,
    };
    if !tools_ok || !choice_ok {
        return Err(ChatError::invalid("tools_unsupported"));
    }
    let rf_ok = match obj.get("response_format") {
        None | Some(Value::Null) => true,
        Some(Value::Object(o)) => {
            o.len() == 1 && o.get("type").and_then(Value::as_str) == Some("text")
        }
        _ => false,
    };
    if !rf_ok {
        return Err(ChatError::invalid("response_format_unsupported"));
    }
    let stream = match obj.get("stream") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err(ChatError::invalid("invalid_request")),
    };
    let n_ok = match obj.get("n") {
        None => true,
        Some(v) => v.as_i64() == Some(1),
    };
    if !n_ok {
        return Err(ChatError::invalid("invalid_request"));
    }
    if obj.contains_key("stream_options") {
        let ok = stream
            && obj
                .get("stream_options")
                .and_then(Value::as_object)
                .is_some_and(|o| {
                    o.keys().all(|k| k == "include_usage") && o.values().all(|v| v.is_boolean())
                });
        if !ok {
            return Err(ChatError::invalid("invalid_stream_options"));
        }
    }
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .filter(|m| (1..=MAX_MESSAGES).contains(&m.len()))
        .ok_or_else(|| ChatError::invalid("invalid_messages"))?;

    let mut turns: Vec<String> = Vec::with_capacity(messages.len());
    let mut last_role: Option<String> = None;
    for part in messages {
        let turn_obj = part
            .as_object()
            .ok_or_else(|| ChatError::invalid("text_messages_only"))?;
        let role = turn_obj.get("role").and_then(Value::as_str).unwrap_or("");
        let shape_ok = turn_obj.len() == 2
            && turn_obj.contains_key("role")
            && turn_obj.contains_key("content")
            && ["system", "developer", "user", "assistant"].contains(&role);
        if !shape_ok {
            return Err(ChatError::invalid("text_messages_only"));
        }
        let content = turn_obj.get("content").expect("shape checked above");
        let text = valid_text(
            &text_of(content)?,
            PER_MESSAGE_MAX_BYTES,
            "invalid_message_content",
        )?;
        turns.push(turn_json(turn_obj, &text));
        last_role = Some(role.to_string());
    }
    if last_role.as_deref() != Some("user") {
        return Err(ChatError::invalid("last_user_message_required"));
    }
    let prompt = format!("{}[{}]", INTRO, turns.join(","));
    // Name the overflow the way OpenAI clients expect, so a host can shorten its history.
    if prompt.len() > INPUT_MAX_BYTES {
        return Err(ChatError::invalid("context_length_exceeded"));
    }
    Ok((
        NormalizedRequest {
            model: obj.get("model").cloned(),
            prompt,
            account: None,
        },
        stream,
    ))
}

/// chat `canonical(request)`: each message respelled role, then content, so
/// two spellings of one conversation are one request. Only for a request
/// without a key: a keyed request keeps the bytes its fingerprint was made from.
pub fn canonical(request: &NormalizedRequest) -> Result<NormalizedRequest> {
    let rest = request
        .prompt
        .strip_prefix(INTRO)
        .ok_or_else(|| ChatError::invalid("invalid_prompt"))?;
    let turns: Value =
        serde_json::from_str(rest).map_err(|_| ChatError::invalid("invalid_prompt"))?;
    let arr = turns
        .as_array()
        .ok_or_else(|| ChatError::invalid("invalid_prompt"))?;
    let mut parts: Vec<String> = Vec::with_capacity(arr.len());
    for t in arr {
        let role = t
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| ChatError::invalid("invalid_prompt"))?;
        let content = t
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| ChatError::invalid("invalid_prompt"))?;
        parts.push(format!(
            "{{\"role\":{},\"content\":{}}}",
            json_str(role),
            json_str(content)
        ));
    }
    Ok(NormalizedRequest {
        model: request.model.clone(),
        prompt: format!("{}[{}]", INTRO, parts.join(",")),
        account: request.account.clone(),
    })
}

// ------------------------------------------------------------------- completion rendering (chat)

/// The fields of a job that `completion` reads (chat's job dict keys).
#[derive(Debug, Clone, PartialEq)]
pub struct ChatJobView {
    pub id: String,
    pub model: String,
    pub created_at: i64,
    pub output: Option<String>,
    pub state: JobState,
}

/// chat `completion(job, stream)`: a buffered completion released only from
/// the final recorded result. Non-streaming is one JSON object; streaming is
/// role frame, content frame, stop frame, then `[DONE]`.
pub fn completion(view: &ChatJobView, stream: bool) -> Vec<u8> {
    let output = view.output.as_deref().unwrap_or("");
    let meta = |object: &str| {
        json!({
            "id": format!("chatcmpl-{}", view.id),
            "model": view.model,
            "created": view.created_at,
            "object": object,
        })
    };
    if !stream {
        let body = json!({
            "id": format!("chatcmpl-{}", view.id),
            "model": view.model,
            "created": view.created_at,
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": output},
                "finish_reason": "stop",
            }],
        });
        return json_value(&body).into_bytes();
    }
    let frame = |delta: Value, reason: Option<&str>| -> String {
        let mut m = meta("chat.completion.chunk");
        m["choices"] = json!([{ "index": 0, "delta": delta, "finish_reason": reason }]);
        format!("data: {}\n\n", json_value(&m))
    };
    let mut out = frame(json!({"role": "assistant"}), None);
    out.push_str(&frame(json!({"content": output}), None));
    out.push_str(&frame(json!({}), Some("stop")));
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

/// chat `stream_error(body)`: the event OpenAI clients raise on.
/// No `[DONE]` follows a failed stream.
pub fn stream_error(body: &Value) -> Vec<u8> {
    format!("data: {}\n\n", json_value(body)).into_bytes()
}

/// Whether a state will never change again (ledger `FINAL`, minus `expired`,
/// which duetforge-core does not model).
pub fn is_final(state: JobState) -> bool {
    matches!(
        state,
        JobState::Done
            | JobState::Failed
            | JobState::Cancelled
            | JobState::Uncertain
            | JobState::QuotaExhausted
            | JobState::LoginRequired
    )
}

/// The wire/state word for a core state (ledger state strings).
pub fn state_code(state: JobState) -> &'static str {
    match state {
        JobState::Pending => "queued",
        JobState::Reserved => "offered",
        JobState::Running => "running",
        JobState::Done => "completed",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
        JobState::Uncertain => "uncertain",
        JobState::QuotaExhausted => "quota_exhausted",
        JobState::LoginRequired => "login_required",
    }
}

/// server `failure(job)`: (status, code) for a chat job with no answer.
pub fn failure_status(state: JobState) -> (u16, &'static str) {
    if !is_final(state) {
        return (504, "still_running");
    }
    let code = state_code(state);
    let status = match state {
        JobState::QuotaExhausted => 429,
        JobState::Cancelled => 409,
        _ => 502,
    };
    (status, code)
}

/// server `failure` + `error_body` rendering (hints text is the server's;
/// programs branch on `code`). Shape: {"error":{code,type,message,job_id}}.
pub fn failure_body(view: &ChatJobView) -> (u16, Value) {
    let (status, code) = failure_status(view.state);
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        _ if status >= 500 => "api_error",
        _ => "invalid_request_error",
    };
    (
        status,
        json!({"error": {
            "code": code,
            "type": kind,
            "message": code.replace('_', " "),
            "job_id": view.id,
        }}),
    )
}

// ------------------------------------------------------------------- backend seam

pub struct BackendRequest {
    pub job_id: String,
    pub model: String,
    pub prompt: String,
}

/// Execution injected by the server/worker layers: run one chat job's prompt
/// to its final answer. Errors carry a machine code; `quota_exhausted`,
/// `login_required` and `uncertain` land the job in the suspending states,
/// anything else is a plain failure (ledger `finish` outcomes).
pub trait ChatBackend: Send + Sync {
    fn run<'a>(
        &'a self,
        request: &'a BackendRequest,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, ChatError>> + Send + 'a>>;
}

// ------------------------------------------------------------------- engine store

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    })
}

#[derive(Debug, Clone)]
struct AutoKeyRow {
    key: String,
    idem: String,
    used_at: i64,
    told_at: Option<i64>,
}

struct Record {
    job: Job,
    model: String,
    fingerprint: String,
    ended_at: Option<i64>,
    notify: Arc<Notify>,
}

#[derive(Default)]
struct State {
    jobs: HashMap<String, Record>,
    by_idem: HashMap<String, String>,
    auto_keys: HashMap<String, AutoKeyRow>, // base fingerprint -> row
    auto_by_key: HashMap<String, String>,   // key -> base
}

fn lock_state(state: &Arc<Mutex<State>>) -> MutexGuard<'_, State> {
    match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// ledger `submit` key rule: 1..=96 chars of [a-zA-Z0-9._:-].
fn valid_idempotency_key(key: &str) -> bool {
    (1..=96).contains(&key.chars().count())
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// ledger `normalize` fingerprint: digest of [model, role, prompt, ttl, access]
/// (plus account when pinned). role/ttl/access are the fixed job defaults here.
fn fingerprint(req: &NormalizedRequest) -> Result<String> {
    let model = req
        .model_str()
        .filter(|m| !m.is_empty())
        .ok_or_else(|| ChatError::invalid("invalid_model_or_role"))?;
    let mut payload = format!(
        "[{},{},{},{},{}]",
        json_str(model),
        json_str("worker"),
        json_str(&req.prompt),
        DEFAULT_TTL_SECS,
        json_str("none")
    );
    if let Some(account) = &req.account {
        let ok = !account.is_empty()
            && account.len() <= 32
            && account
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && account
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !ok {
            return Err(ChatError::invalid("invalid_account"));
        }
        payload = format!("{}]", &payload[..payload.len() - 1]);
        payload.push_str(&format!(",{}]", json_str(account)));
    }
    Ok(content_hash(payload.as_bytes()))
}

fn gc_auto_keys_locked(state: &mut State, now: i64) {
    let cutoff = now - AUTO_KEY_SECONDS;
    // Drop iff unused past the horizon AND its job (if any) is not unfinished.
    let stale_bases: Vec<String> = state
        .auto_keys
        .iter()
        .filter(|(_, row)| {
            row.used_at < cutoff
                && !matches!(
                    state
                        .by_idem
                        .get(&row.idem)
                        .and_then(|id| state.jobs.get(id))
                        .map(|rec| rec.job.state),
                    Some(JobState::Pending | JobState::Reserved | JobState::Running)
                )
        })
        .map(|(base, _)| base.clone())
        .collect();
    for base in stale_bases {
        if let Some(row) = state.auto_keys.remove(&base) {
            state.auto_by_key.remove(&row.key);
        }
    }
}

/// ledger `auto_key`: the same request joins its job while unfinished and
/// replays the answer for RESULT_CACHE_SECS after it ends; a failure is kept
/// until FAILURE_CACHE_SECS after it was first returned (`told_at`), or
/// forever while nobody has been told. Looking a key up starts no window.
fn resolve_auto_key(state: &mut State, base: &str, now: i64) -> String {
    if let Some(row) = state.auto_keys.get(base) {
        let job_final_ended: Option<(bool, i64)> = state
            .by_idem
            .get(&row.idem)
            .and_then(|id| state.jobs.get(id))
            .map(|rec| {
                (
                    is_final(rec.job.state),
                    rec.ended_at.unwrap_or(rec.job.updated_at),
                )
            });
        let failed = job_final_ended.is_some_and(|(fin, _)| fin)
            && state
                .by_idem
                .get(&row.idem)
                .and_then(|id| state.jobs.get(id))
                .is_some_and(|rec| rec.job.state != JobState::Done);
        let keep = match job_final_ended {
            None => true,
            Some((false, _)) => true,
            Some((true, _)) if failed => row
                .told_at
                .is_none_or(|t| now - t < FAILURE_CACHE_SECS as i64),
            Some((true, ended)) => now - ended < RESULT_CACHE_SECS as i64,
        };
        if keep {
            let key = row.key.clone();
            if let Some(r) = state.auto_keys.get_mut(base) {
                r.used_at = now;
            }
            return key;
        }
    }
    gc_auto_keys_locked(state, now);
    let key = format!("auto.{}", uuid::Uuid::new_v4().simple());
    let idem = content_hash(key.as_bytes());
    // A replaced key is forgotten: told() on it must no-op, not reach this base's new row.
    if let Some(old) = state.auto_keys.get(base) {
        state.auto_by_key.remove(&old.key);
    }
    state.auto_by_key.insert(key.clone(), base.to_string());
    state.auto_keys.insert(
        base.to_string(),
        AutoKeyRow {
            key: key.clone(),
            idem,
            used_at: now,
            told_at: None,
        },
    );
    key
}

// ------------------------------------------------------------------- engine API

#[derive(Debug, Clone)]
pub enum WaitPolicy {
    /// Return as soon as the job exists (queued semantics).
    NoWait,
    /// Wait for the final result without a bound.
    UntilDone,
    /// Wait up to the bound, then fail with 504 `still_running` carrying the
    /// job id; the job keeps running and a retry joins it (server `--chat-wait`).
    Timeout(Duration),
}

impl Default for WaitPolicy {
    fn default() -> Self {
        WaitPolicy::Timeout(Duration::from_secs(
            duetforge_core::limits::DEFAULT_CHAT_WAIT_SECS,
        ))
    }
}

#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    /// Client `Idempotency-Key`. Takes precedence over keyless grouping.
    pub idempotency_key: Option<String>,
    /// Enable automatic keys for this call (defaults to the engine flag).
    pub keyless: Option<bool>,
    pub wait: Option<WaitPolicy>,
}

#[derive(Debug, Clone)]
pub struct ChatOutcome {
    pub job: Job,
    pub model: String,
    /// True when this call created the job.
    pub fresh: bool,
    /// True when this call joined an already-open job.
    pub joined: bool,
    /// True when an already-final job was returned (answer replay or repeated failure).
    pub replay: bool,
    pub stream: bool,
    /// The automatic key minted/used for a keyless request, if any.
    pub auto_key: Option<String>,
    /// The idempotency key the job is stored under.
    pub idempotency_key: String,
}

impl ChatOutcome {
    pub fn view(&self) -> ChatJobView {
        ChatJobView {
            id: self.job.id.clone(),
            model: self.model.clone(),
            created_at: self.job.created_at,
            output: self.job.answer.clone(),
            state: self.job.state,
        }
    }
    pub fn is_final(&self) -> bool {
        is_final(self.job.state)
    }
    /// Render this outcome the way chat renders a job (buffered).
    pub fn completion_bytes(&self) -> Vec<u8> {
        completion(&self.view(), self.stream)
    }
}

pub struct EngineConfig {
    /// `--keyless-chat`: identical keyless requests join/replay one job.
    pub keyless_chat: bool,
    pub clock: Clock,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            keyless_chat: false,
            clock: system_clock(),
        }
    }
}

/// The chat engine: parse -> key resolution -> submit/join -> execute -> wait.
/// One engine per process; state is behind a single lock so key resolution,
/// submit and GC are atomic (the ledger's write transaction).
pub struct ChatEngine {
    backend: Arc<dyn ChatBackend>,
    state: Arc<Mutex<State>>,
    clock: Clock,
    keyless_chat: bool,
}

struct Receipt {
    job_id: String,
    fresh: bool,
    joined: bool,
    replay: bool,
    stream: bool,
    auto_key: Option<String>,
    idempotency_key: String,
}

impl ChatEngine {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        Self::with_config(backend, EngineConfig::default())
    }
    pub fn with_config(backend: Arc<dyn ChatBackend>, config: EngineConfig) -> Self {
        ChatEngine {
            backend,
            state: Arc::new(Mutex::new(State::default())),
            clock: config.clock,
            keyless_chat: config.keyless_chat,
        }
    }
    pub fn with_keyless(backend: Arc<dyn ChatBackend>, keyless_chat: bool) -> Self {
        Self::with_config(
            backend,
            EngineConfig {
                keyless_chat,
                ..EngineConfig::default()
            },
        )
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    /// ledger `auto_key` for an already-canonicalized request. Exposed for the
    /// server/responses layers (and parity tests); chat callers go through
    /// `send_chat`, which canonicalizes first.
    pub fn auto_key(&self, normalized: &NormalizedRequest) -> Result<String> {
        let base = fingerprint(normalized)?;
        let now = self.now();
        let mut state = lock_state(&self.state);
        Ok(resolve_auto_key(&mut state, &base, now))
    }

    /// ledger `told`: a client is being sent this automatic key's failure.
    /// The first call starts the repetition window; the earliest time is kept
    /// even if a later handler commits after an earlier one. Returns false
    /// when the key is unknown (already forgotten).
    /// Callers invoke this only after the failure was actually written to a
    /// client that had not gone away — see `told_if_delivered`.
    pub fn told(&self, key: &str) -> bool {
        // Read the time before the lock is waited for, so lock contention
        // cannot move the window (ledger.told).
        let now = self.now();
        let mut state = lock_state(&self.state);
        match state.auto_by_key.get(key).cloned() {
            Some(base) => {
                if let Some(row) = state.auto_keys.get_mut(&base) {
                    row.used_at = row.used_at.max(now);
                    row.told_at = Some(row.told_at.map_or(now, |t| t.min(now)));
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    /// Delivered-tracking gate (server `gone()` + write): record the failure
    /// return only when the write reached a client that had not already
    /// closed. A client that closed before reading consumes nothing, and the
    /// failure stays repeatable for its retry.
    pub fn told_if_delivered(&self, key: &str, delivered: bool) -> bool {
        delivered && self.told(key)
    }

    /// Forget automatic keys unused past the GC horizon, never one whose job
    /// is still open (ledger auto_key clean-up, runnable on its own).
    pub fn gc_auto_keys(&self) -> usize {
        let now = self.now();
        let mut state = lock_state(&self.state);
        let before = state.auto_keys.len();
        gc_auto_keys_locked(&mut state, now);
        before - state.auto_keys.len()
    }

    /// Current snapshot of a job, if it exists.
    pub fn job(&self, job_id: &str) -> Option<Job> {
        lock_state(&self.state)
            .jobs
            .get(job_id)
            .map(|r| r.job.clone())
    }

    pub fn view(&self, job_id: &str) -> Option<ChatJobView> {
        lock_state(&self.state)
            .jobs
            .get(job_id)
            .map(|r| ChatJobView {
                id: r.job.id.clone(),
                model: r.model.clone(),
                created_at: r.job.created_at,
                output: r.job.answer.clone(),
                state: r.job.state,
            })
    }

    /// Cancel a non-final job. A backend still running for it has its result
    /// discarded on arrival (the cancel stands), mirroring ledger `cancel`.
    pub fn cancel(&self, job_id: &str) -> Result<Job> {
        let now = self.now();
        let mut state = lock_state(&self.state);
        let rec = state.jobs.get_mut(job_id).ok_or_else(|| {
            ChatError::with_message("not_found", 404, format!("job {job_id} not found"))
        })?;
        if !is_final(rec.job.state) {
            rec.job.state = JobState::Cancelled;
            rec.job.error = Some("cancelled".to_string());
            rec.job.updated_at = now;
            rec.ended_at = Some(now);
            rec.notify.notify_waiters();
        }
        Ok(rec.job.clone())
    }

    fn open_active_count(state: &State) -> usize {
        state
            .jobs
            .values()
            .filter(|r| {
                matches!(
                    r.job.state,
                    JobState::Pending | JobState::Reserved | JobState::Running
                )
            })
            .count()
    }

    fn snapshot(state: &State, receipt: &Receipt) -> Option<ChatOutcome> {
        state.jobs.get(&receipt.job_id).map(|r| ChatOutcome {
            job: r.job.clone(),
            model: r.model.clone(),
            fresh: receipt.fresh,
            joined: receipt.joined,
            replay: receipt.replay,
            stream: receipt.stream,
            auto_key: receipt.auto_key.clone(),
            idempotency_key: receipt.idempotency_key.clone(),
        })
    }

    /// Submit without executing inline beyond spawning: creates or joins a job
    /// and returns its current snapshot. Execution runs on a spawned task.
    pub fn submit_normalized(
        &self,
        normalized: NormalizedRequest,
        stream: bool,
        opts: &SendOptions,
    ) -> Result<ChatOutcome> {
        let (receipt, spawn_req) = self.submit_inner(normalized, stream, opts)?;
        if let Some(req) = spawn_req {
            self.spawn_execution(req);
        }
        let state = lock_state(&self.state);
        Self::snapshot(&state, &receipt).ok_or_else(|| ChatError::new("not_found", 404))
    }

    fn submit_inner(
        &self,
        mut normalized: NormalizedRequest,
        stream: bool,
        opts: &SendOptions,
    ) -> Result<(Receipt, Option<BackendRequest>)> {
        // Key validation/resolution precedes model validation on the keyed path
        // (ledger.submit checks the key, then normalize); on the keyless path
        // auto_key's normalize is what rejects a bad model.
        let keyless = opts.keyless.unwrap_or(self.keyless_chat);
        enum KeySource {
            Client(String),
            Auto(String),
        }
        let now = self.now();
        let mut state = lock_state(&self.state);
        let source: KeySource = match &opts.idempotency_key {
            Some(k) => {
                if !valid_idempotency_key(k) {
                    return Err(ChatError::invalid("invalid_idempotency_key"));
                }
                KeySource::Client(k.clone())
            }
            None => {
                if !keyless {
                    return Err(ChatError::invalid("invalid_idempotency_key"));
                }
                normalized = canonical(&normalized)?;
                let base = fingerprint(&normalized)?;
                KeySource::Auto(resolve_auto_key(&mut state, &base, now))
            }
        };
        let (key, auto_key) = match source {
            KeySource::Client(k) => (k, None),
            KeySource::Auto(k) => (k.clone(), Some(k)),
        };
        let fp = fingerprint(&normalized)?;
        let idem = content_hash(key.as_bytes());
        if let Some(job_id) = state.by_idem.get(&idem).cloned() {
            let rec = &state.jobs[&job_id];
            if rec.fingerprint != fp {
                return Err(ChatError::new("idempotency_conflict", 409));
            }
            let fin = is_final(rec.job.state);
            return Ok((
                Receipt {
                    job_id,
                    fresh: false,
                    joined: !fin,
                    replay: fin,
                    stream,
                    auto_key,
                    idempotency_key: key,
                },
                None,
            ));
        }
        if Self::open_active_count(&state) >= MAX_OPEN_JOBS {
            return Err(ChatError::new("queue_full", 429));
        }
        let job_id = uuid::Uuid::new_v4().to_string();
        let model = normalized.model_str().unwrap_or_default().to_string();
        let account = normalized
            .account
            .clone()
            .unwrap_or_else(|| DEFAULT_ACCOUNT.to_string());
        let job = Job {
            id: job_id.clone(),
            content_hash: fp.clone(),
            idempotency_key: Some(key.clone()),
            account,
            state: JobState::Pending,
            input: normalized.prompt.clone(),
            answer: None,
            error: None,
            created_at: now,
            updated_at: now,
            reserve_expiry: None,
        };
        state.by_idem.insert(idem, job_id.clone());
        state.jobs.insert(
            job_id.clone(),
            Record {
                job,
                model: model.clone(),
                fingerprint: fp,
                ended_at: None,
                notify: Arc::new(Notify::new()),
            },
        );
        let req = BackendRequest {
            job_id: job_id.clone(),
            model,
            prompt: normalized.prompt.clone(),
        };
        Ok((
            Receipt {
                job_id,
                fresh: true,
                joined: false,
                replay: false,
                stream,
                auto_key,
                idempotency_key: key,
            },
            Some(req),
        ))
    }

    fn spawn_execution(&self, req: BackendRequest) {
        let backend = self.backend.clone();
        let state = self.state.clone();
        let clock = self.clock.clone();
        let job_id = req.job_id.clone();
        tokio::spawn(async move {
            {
                let mut st = lock_state(&state);
                if let Some(rec) = st.jobs.get_mut(&job_id) {
                    if !is_final(rec.job.state) {
                        rec.job.state = JobState::Running;
                        rec.job.updated_at = (clock)();
                    }
                }
            }
            let result = backend.run(&req).await;
            let now = (clock)();
            let mut st = lock_state(&state);
            if let Some(rec) = st.jobs.get_mut(&job_id) {
                if is_final(rec.job.state) {
                    return; // cancelled while running: the cancel stands
                }
                match result {
                    Ok(answer) => {
                        // ledger.finish: completed output must be valid text within OUTPUT_BYTES.
                        if valid_text(&answer, ANSWER_MAX_BYTES, "invalid_output").is_ok() {
                            rec.job.state = JobState::Done;
                            rec.job.answer = Some(answer);
                        } else {
                            rec.job.state = JobState::Failed;
                            rec.job.error = Some("invalid_output".to_string());
                        }
                    }
                    Err(e) => {
                        rec.job.state = match e.code.as_str() {
                            "quota_exhausted" => JobState::QuotaExhausted,
                            "login_required" => JobState::LoginRequired,
                            "uncertain" => JobState::Uncertain,
                            _ => JobState::Failed,
                        };
                        rec.job.error = Some(e.code.clone());
                    }
                }
                rec.job.updated_at = now;
                rec.ended_at = Some(now);
                rec.notify.notify_waiters();
            }
        });
    }

    fn outcome_now(&self, receipt: &Receipt) -> Option<ChatOutcome> {
        let state = lock_state(&self.state);
        Self::snapshot(&state, receipt)
    }

    async fn wait_receipt(&self, receipt: &Receipt, wait: &WaitPolicy) -> Result<ChatOutcome> {
        let deadline = match wait {
            WaitPolicy::Timeout(d) => Some(tokio::time::Instant::now() + *d),
            _ => None,
        };
        loop {
            if let Some(out) = self.outcome_now(receipt) {
                if is_final(out.job.state) || matches!(wait, WaitPolicy::NoWait) {
                    return Ok(out);
                }
            } else {
                return Err(ChatError::new("not_found", 404));
            }
            let notify = {
                let state = lock_state(&self.state);
                state.jobs.get(&receipt.job_id).map(|r| r.notify.clone())
            };
            let Some(notify) = notify else {
                return Err(ChatError::new("not_found", 404));
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            // Register before re-checking, so a finish between check and wait is not missed.
            let _ = notified.as_mut().enable();
            if let Some(out) = self.outcome_now(receipt) {
                if is_final(out.job.state) {
                    return Ok(out);
                }
            }
            match deadline {
                Some(dl) => {
                    if tokio::time::timeout_at(dl, notified).await.is_err() {
                        return Err(ChatError::new("still_running", 504)
                            .with_job_id(receipt.job_id.clone()));
                    }
                }
                None => {
                    let _ = notified.await;
                }
            }
        }
    }

    /// Wait on an existing job under a policy (server holds/polling use this).
    pub async fn wait(&self, job_id: &str, wait: WaitPolicy) -> Result<ChatOutcome> {
        let receipt = {
            let state = lock_state(&self.state);
            let rec = state
                .jobs
                .get(job_id)
                .ok_or_else(|| ChatError::new("not_found", 404))?;
            Receipt {
                job_id: job_id.to_string(),
                fresh: false,
                joined: true,
                replay: is_final(rec.job.state),
                stream: false,
                auto_key: None,
                idempotency_key: rec.job.idempotency_key.clone().unwrap_or_default(),
            }
        };
        self.wait_receipt(&receipt, &wait).await
    }

    /// send_chat with a pre-parsed normalized request (responses layer).
    pub async fn send_normalized(
        &self,
        normalized: NormalizedRequest,
        stream: bool,
        opts: &SendOptions,
    ) -> Result<ChatOutcome> {
        let (receipt, spawn_req) = self.submit_inner(normalized, stream, opts)?;
        if let Some(req) = spawn_req {
            self.spawn_execution(req);
        }
        let wait = opts.wait.clone().unwrap_or_default();
        // submit_inner is synchronous; the receipt's job may already be final.
        self.wait_receipt(&receipt, &wait).await
    }

    /// send_chat(conversation history) -> Job: parse an OpenAI-style request
    /// body, join/replay an existing job for the same request, otherwise
    /// create one and run it through the backend. Waits per `opts.wait`
    /// (default: 30s, then 504 `still_running` with the job id, job keeps
    /// running). A returned final job should be rendered by the caller;
    /// for keyless failures the caller records delivery via
    /// `told_if_delivered` once the bytes are written.
    pub async fn send_chat(&self, data: &Value, opts: &SendOptions) -> Result<ChatOutcome> {
        let (normalized, stream) = parse(data)?;
        self.send_normalized(normalized, stream, opts).await
    }

    /// Convenience for transcript-style callers: history as (role, content) turns.
    pub async fn send_messages(
        &self,
        model: impl Into<String>,
        history: &[(impl AsRef<str>, impl AsRef<str>)],
        opts: &SendOptions,
    ) -> Result<ChatOutcome> {
        let messages: Vec<Value> = history
            .iter()
            .map(|(role, content)| json!({"role": role.as_ref(), "content": content.as_ref()}))
            .collect();
        let data = json!({"model": model.into(), "messages": messages});
        self.send_chat(&data, opts).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // ------------------------------------------------------------ fake backend

    #[derive(Clone)]
    struct FakeBackend {
        calls: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        gate: Arc<AtomicBool>, // true = release immediately
        results: Arc<Mutex<VecDeque<std::result::Result<String, ChatError>>>>,
    }

    impl FakeBackend {
        fn new(results: Vec<std::result::Result<String, ChatError>>) -> Self {
            let gate = Arc::new(AtomicBool::new(true));
            FakeBackend {
                calls: Arc::new(AtomicUsize::new(0)),
                entered: Arc::new(Notify::new()),
                gate,
                results: Arc::new(Mutex::new(results.into_iter().collect())),
            }
        }
        fn gated(results: Vec<std::result::Result<String, ChatError>>) -> Self {
            let mut b = Self::new(results);
            b.gate = Arc::new(AtomicBool::new(false));
            b
        }
        fn release(&self) {
            self.gate.store(true, Ordering::SeqCst);
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ChatBackend for FakeBackend {
        fn run<'a>(
            &'a self,
            _req: &'a BackendRequest,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<String, ChatError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_waiters();
                while !self.gate.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                self.results
                    .lock()
                    .expect("test mutex")
                    .pop_front()
                    .unwrap_or_else(|| Ok("answer".to_string()))
            })
        }
    }

    fn clock_at(t: Arc<Mutex<i64>>) -> Clock {
        Arc::new(move || *t.lock().expect("clock mutex"))
    }

    fn engine(backend: FakeBackend, keyless: bool, now: Arc<Mutex<i64>>) -> ChatEngine {
        ChatEngine::with_config(
            Arc::new(backend),
            EngineConfig {
                keyless_chat: keyless,
                clock: clock_at(now),
            },
        )
    }

    fn chat_json(content: &str) -> Value {
        json!({"model": "duetforge", "messages": [{"role": "user", "content": content}]})
    }

    fn keyless_opts() -> SendOptions {
        SendOptions {
            wait: Some(WaitPolicy::UntilDone),
            ..Default::default()
        }
    }

    // ------------------------------------------------------------ parse / canonical / completion

    #[test]
    fn parse_happy_and_ignored_controls() {
        let data = json!({
            "model": "duetforge",
            "messages": [{"role": "system", "content": "be brief"},
                         {"role": "user", "content": "hello"}],
            "temperature": 0.5, "max_tokens": 10, "seed": 7, "user": "u1"
        });
        let (norm, stream) = parse(&data).unwrap();
        assert!(!stream);
        assert_eq!(norm.model_str(), Some("duetforge"));
        assert!(norm.prompt.starts_with(INTRO));
        assert!(norm.prompt.contains("\"be brief\""));
    }

    #[test]
    fn parse_rejects_unknown_fields_and_tools() {
        let base = chat_json("hi");
        let mut bad = base.clone();
        bad["logprobs"] = json!(true);
        assert_eq!(parse(&bad).unwrap_err().code, "unsupported_chat_fields");

        let mut bad = base.clone();
        bad["tools"] = json!([{"type": "function"}]);
        assert_eq!(parse(&bad).unwrap_err().code, "tools_unsupported");

        let mut bad = base.clone();
        bad["tool_choice"] = json!("required");
        assert_eq!(parse(&bad).unwrap_err().code, "tools_unsupported");

        let mut bad = base.clone();
        bad["response_format"] = json!({"type": "json_object"});
        assert_eq!(parse(&bad).unwrap_err().code, "response_format_unsupported");

        let mut ok = base.clone();
        ok["tools"] = json!([]);
        ok["tool_choice"] = json!("none");
        ok["response_format"] = json!({"type": "text"});
        assert!(parse(&ok).is_ok());
    }

    #[test]
    fn parse_stream_and_n_rules() {
        let mut d = chat_json("hi");
        d["stream"] = json!("yes");
        assert_eq!(parse(&d).unwrap_err().code, "invalid_request");
        let mut d = chat_json("hi");
        d["n"] = json!(2);
        assert_eq!(parse(&d).unwrap_err().code, "invalid_request");
        let mut d = chat_json("hi");
        d["n"] = json!(1.0);
        assert_eq!(parse(&d).unwrap_err().code, "invalid_request");
        // stream_options without stream
        let mut d = chat_json("hi");
        d["stream_options"] = json!({"include_usage": true});
        assert_eq!(parse(&d).unwrap_err().code, "invalid_stream_options");
        // stream_options with stream: accepted, no usage ever reported
        let mut d = chat_json("hi");
        d["stream"] = json!(true);
        d["stream_options"] = json!({"include_usage": true});
        let (_, stream) = parse(&d).unwrap();
        assert!(stream);
        let mut d = chat_json("hi");
        d["stream"] = json!(true);
        d["stream_options"] = json!({"include_usage": "yes"});
        assert_eq!(parse(&d).unwrap_err().code, "invalid_stream_options");
    }

    #[test]
    fn parse_message_rules() {
        // 0 messages / 129 messages
        assert_eq!(
            parse(&json!({"model": "m", "messages": []}))
                .unwrap_err()
                .code,
            "invalid_messages"
        );
        let many: Vec<Value> = (0..129)
            .map(|_| json!({"role": "user", "content": "x"}))
            .collect();
        assert_eq!(
            parse(&json!({"model": "m", "messages": many}))
                .unwrap_err()
                .code,
            "invalid_messages"
        );
        // bad role / extra key harmless? extra key in message -> text_messages_only
        assert_eq!(
            parse(&json!({"model": "m", "messages": [{"role": "tool", "content": "x"}]}))
                .unwrap_err()
                .code,
            "text_messages_only"
        );
        assert_eq!(
            parse(
                &json!({"model": "m", "messages": [{"role": "user", "content": "x", "name": "n"}]})
            )
            .unwrap_err()
            .code,
            "text_messages_only"
        );
        // last turn must be user
        assert_eq!(
            parse(&json!({"model": "m", "messages": [{"role": "assistant", "content": "x"}]}))
                .unwrap_err()
                .code,
            "last_user_message_required"
        );
        // blank / NUL content
        assert_eq!(
            parse(&json!({"model": "m", "messages": [{"role": "user", "content": "  "}]}))
                .unwrap_err()
                .code,
            "invalid_message_content"
        );
        assert_eq!(
            parse(&json!({"model": "m", "messages": [{"role": "user", "content": "a\0b"}]}))
                .unwrap_err()
                .code,
            "invalid_message_content"
        );
        // content parts: joined with \n
        let (norm, _) = parse(
            &json!({"model": "m", "messages": [{"role": "user", "content": [
            {"type": "text", "text": "line1"}, {"type": "text", "text": "line2"}]}]}),
        )
        .unwrap();
        assert!(norm.prompt.contains("line1\\nline2"), "{}", norm.prompt);
        // image part -> text_messages_only
        assert_eq!(
            parse(
                &json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "image_url", "text": "x"}]}]})
            )
            .unwrap_err()
            .code,
            "text_messages_only"
        );
        // numeric content -> invalid_message_content (valid_text path)
        assert_eq!(
            parse(&json!({"model": "m", "messages": [{"role": "user", "content": 5}]}))
                .unwrap_err()
                .code,
            "invalid_message_content"
        );
    }

    #[test]
    fn parse_context_length_exceeded() {
        let big = "a".repeat(INPUT_MAX_BYTES + 1);
        let err = parse(&json!({"model": "m", "messages": [{"role": "user", "content": big}]}))
            .unwrap_err();
        assert_eq!(err.code, "context_length_exceeded");
        assert_eq!(err.status, 400);
    }

    #[test]
    fn parse_keeps_swapped_bytes_canonical_respells() {
        let swapped: Value =
            serde_json::from_str(r#"{"model":"m","messages":[{"content":"q","role":"user"}]}"#)
                .unwrap();
        let (parsed, _) = parse(&swapped).unwrap();
        assert!(
            parsed
                .prompt
                .contains("{\"content\":\"q\",\"role\":\"user\"}"),
            "{}",
            parsed.prompt
        );
        let canon = canonical(&parsed).unwrap();
        assert!(
            canon
                .prompt
                .contains("{\"role\":\"user\",\"content\":\"q\"}"),
            "{}",
            canon.prompt
        );
        // canonical of canonical is itself
        assert_eq!(canonical(&canon).unwrap().prompt, canon.prompt);
        // garbage prompt is a clean error, not a panic
        let junk = NormalizedRequest::new("m", "no intro here");
        assert_eq!(canonical(&junk).unwrap_err().code, "invalid_prompt");
    }

    #[test]
    fn completion_shapes() {
        let view = ChatJobView {
            id: "abc".into(),
            model: "duetforge".into(),
            created_at: 42,
            output: Some("answer".into()),
            state: JobState::Done,
        };
        let body: Value = serde_json::from_slice(&completion(&view, false)).unwrap();
        assert_eq!(body["id"], "chatcmpl-abc");
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["choices"][0]["message"]["content"], "answer");
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert!(body.get("usage").is_none());

        let raw = completion(&view, true);
        let text = String::from_utf8(raw).unwrap();
        assert!(text.ends_with("data: [DONE]\n\n"));
        let frames: Vec<Value> = text
            .lines()
            .filter(|l| l.starts_with("data: {"))
            .map(|l| serde_json::from_str(&l[6..]).unwrap())
            .collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(frames[1]["choices"][0]["delta"]["content"], "answer");
        assert_eq!(frames[2]["choices"][0]["finish_reason"], "stop");
        assert!(frames.iter().all(|f| f.get("usage").is_none()));

        let err = stream_error(&json!({"error": {"code": "failed"}}));
        let err = String::from_utf8(err).unwrap();
        assert!(err.starts_with("data: {") && !err.contains("[DONE]"));
    }

    #[test]
    fn failure_mapping() {
        assert_eq!(failure_status(JobState::Running), (504, "still_running"));
        assert_eq!(
            failure_status(JobState::QuotaExhausted),
            (429, "quota_exhausted")
        );
        assert_eq!(failure_status(JobState::Cancelled), (409, "cancelled"));
        assert_eq!(failure_status(JobState::Failed), (502, "failed"));
        let view = ChatJobView {
            id: "j1".into(),
            model: "m".into(),
            created_at: 0,
            output: None,
            state: JobState::QuotaExhausted,
        };
        let (status, body) = failure_body(&view);
        assert_eq!(status, 429);
        assert_eq!(body["error"]["type"], "rate_limit_error");
        assert_eq!(body["error"]["job_id"], "j1");
    }

    // ------------------------------------------------------------ engine: keys, join, replay, failure

    #[tokio::test]
    async fn key_required_without_keyless_flag() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Ok("a".into())]);
        let eng = engine(backend.clone(), false, now);
        let err = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_idempotency_key");
        assert_eq!(backend.calls(), 0);
    }

    #[tokio::test]
    async fn keyed_conflict_same_key_different_content() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Ok("a".into())]);
        let eng = engine(backend.clone(), false, now);
        let opts = SendOptions {
            idempotency_key: Some("mine".into()),
            wait: Some(WaitPolicy::UntilDone),
            ..Default::default()
        };
        let first = eng.send_chat(&chat_json("one"), &opts).await.unwrap();
        let err = eng.send_chat(&chat_json("two"), &opts).await.unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.status),
            ("idempotency_conflict", 409)
        );
        assert!(matches!(
            ForgeError::from(err.clone()),
            ForgeError::ContentConflict
        ));
        let again = eng.send_chat(&chat_json("one"), &opts).await.unwrap();
        assert_eq!(again.job.id, first.job.id);
        assert_eq!(backend.calls(), 1);
        // invalid key shapes
        for bad in ["", "has space", &"x".repeat(97)] {
            let o = SendOptions {
                idempotency_key: Some(bad.to_string()),
                ..opts.clone()
            };
            assert_eq!(
                eng.send_chat(&chat_json("one"), &o).await.unwrap_err().code,
                "invalid_idempotency_key"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_identical_keyless_share_one_job() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::gated(vec![Ok("shared".into())]);
        let eng = Arc::new(engine(backend.clone(), true, now));
        let opts = keyless_opts();
        let e1 = eng.clone();
        let first = tokio::spawn(async move { e1.send_chat(&chat_json("hi"), &opts).await });
        backend.entered.notified().await;
        // second identical request joins the running job; it waits until done, so it
        // must not be awaited before the gated backend is released.
        let e2 = eng.clone();
        let second =
            tokio::spawn(async move { e2.send_chat(&chat_json("hi"), &keyless_opts()).await });
        backend.release();
        let first = first.await.unwrap().unwrap();
        let second = second.await.unwrap().unwrap();
        assert_eq!(first.job.id, second.job.id);
        assert!(second.joined);
        assert_eq!(second.job.answer.as_deref(), Some("shared"));
        assert_eq!(backend.calls(), 1);
    }

    #[tokio::test]
    async fn replay_window_ten_minutes_then_new_job() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Ok("a1".into()), Ok("a2".into())]);
        let eng = engine(backend.clone(), true, now.clone());
        let first = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert!(first.fresh);
        *now.lock().unwrap() = 1_000 + 599;
        let replay = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(replay.job.id, first.job.id);
        assert!(replay.replay);
        assert_eq!(backend.calls(), 1);
        *now.lock().unwrap() = 1_000 + 600;
        let later = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_ne!(later.job.id, first.job.id);
        assert_eq!(backend.calls(), 2);
    }

    #[tokio::test]
    async fn swapped_spelling_and_ignored_control_replay_same_job() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Ok("a".into())]);
        let eng = engine(backend.clone(), true, now);
        let first = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        let swapped: Value = serde_json::from_str(
            r#"{"model":"duetforge","temperature":1,"messages":[{"content":"hi","role":"user"}]}"#,
        )
        .unwrap();
        let again = eng.send_chat(&swapped, &keyless_opts()).await.unwrap();
        assert_eq!(again.job.id, first.job.id);
        assert_eq!(backend.calls(), 1);
    }

    #[tokio::test]
    async fn failure_window_starts_at_first_return_not_at_end() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![
            Err(ChatError::new("failed", 502)),
            Ok("second".into()),
        ]);
        let eng = engine(backend.clone(), true, now.clone());
        let first = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(first.job.state, JobState::Failed);
        let key = first.auto_key.clone().expect("auto key");
        // Long after the job ended, untold: the failure is still the one returned.
        *now.lock().unwrap() = 1_000 + 3600;
        let again = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(again.job.id, first.job.id);
        assert_eq!(backend.calls(), 1);
        // A client that closes before the write consumes nothing: no window starts.
        assert!(!eng.told_if_delivered(&key, false));
        *now.lock().unwrap() += 3600;
        let still = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(still.job.id, first.job.id);
        assert_eq!(backend.calls(), 1);
        // Successful delivery starts the 60s window from that moment.
        assert!(eng.told_if_delivered(&key, true));
        let told_at = *now.lock().unwrap();
        *now.lock().unwrap() = told_at + 59;
        let repeated = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(repeated.job.id, first.job.id);
        *now.lock().unwrap() = told_at + 60;
        let fresh = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_ne!(fresh.job.id, first.job.id);
        assert_eq!(fresh.job.answer.as_deref(), Some("second"));
        assert_eq!(backend.calls(), 2);
    }

    #[tokio::test]
    async fn told_keeps_earliest_time_and_counts_as_use() {
        let now = Arc::new(Mutex::new(5_000i64));
        let backend = FakeBackend::new(vec![Err(ChatError::new("failed", 502))]);
        let eng = engine(backend, true, now.clone());
        let first = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        let key = first.auto_key.unwrap();
        assert!(eng.told(&key));
        // clock moves backwards (a handler that wrote earlier commits later)
        *now.lock().unwrap() = 4_990;
        assert!(eng.told(&key));
        let state = lock_state(&eng.state);
        let row = state.auto_keys.values().next().unwrap();
        assert_eq!(row.told_at, Some(4_990)); // earliest kept
        assert_eq!(row.used_at, 5_000); // use only moves forward
    }

    #[tokio::test]
    async fn still_running_timeout_then_join_and_finish() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::gated(vec![Ok("late".into())]);
        let eng = engine(backend.clone(), true, now);
        let opts = SendOptions {
            wait: Some(WaitPolicy::Timeout(Duration::from_millis(30))),
            ..Default::default()
        };
        let err = eng.send_chat(&chat_json("hi"), &opts).await.unwrap_err();
        assert_eq!((err.code.as_str(), err.status), ("still_running", 504));
        let job_id = err.job_id.clone().expect("job id on timeout");
        backend.release();
        let done = eng.wait(&job_id, WaitPolicy::UntilDone).await.unwrap();
        assert_eq!(done.job.answer.as_deref(), Some("late"));
        // immediate retry after completion replays the same job
        let replay = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(replay.job.id, job_id);
        assert_eq!(backend.calls(), 1);
    }

    #[tokio::test]
    async fn cancel_wins_over_late_backend_result() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::gated(vec![Ok("ignored".into())]);
        let eng = Arc::new(engine(backend.clone(), true, now));
        let e1 = eng.clone();
        let task =
            tokio::spawn(async move { e1.send_chat(&chat_json("hi"), &keyless_opts()).await });
        backend.entered.notified().await;
        let job_id = lock_state(&eng.state)
            .jobs
            .keys()
            .next()
            .cloned()
            .expect("job created");
        let cancelled = eng.cancel(&job_id).unwrap();
        assert_eq!(cancelled.state, JobState::Cancelled);
        backend.release();
        let out = task.await.unwrap().unwrap();
        assert_eq!(out.job.state, JobState::Cancelled);
        assert_eq!(out.job.answer, None);
        let (status, code) = failure_status(out.job.state);
        assert_eq!((status, code), (409, "cancelled"));
    }

    #[tokio::test]
    async fn bad_answers_become_invalid_output_failures() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend =
            FakeBackend::new(vec![Ok("   ".into()), Ok("x".repeat(ANSWER_MAX_BYTES + 1))]);
        let eng = engine(backend, true, now);
        let a = eng
            .send_chat(&chat_json("one"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(
            (a.job.state, a.job.error.as_deref()),
            (JobState::Failed, Some("invalid_output"))
        );
        let b = eng
            .send_chat(&chat_json("two"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(
            (b.job.state, b.job.error.as_deref()),
            (JobState::Failed, Some("invalid_output"))
        );
    }

    #[tokio::test]
    async fn quota_failure_maps_to_suspending_state() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Err(ChatError::new("quota_exhausted", 429))]);
        let eng = engine(backend, true, now);
        let out = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_eq!(out.job.state, JobState::QuotaExhausted);
        assert!(out.job.state.suspends_assignment());
        let (status, body) = failure_body(&out.view());
        assert_eq!(status, 429);
        assert_eq!(body["error"]["code"], "quota_exhausted");
    }

    #[tokio::test]
    async fn auto_key_forgotten_by_last_use_never_while_running() {
        let now = Arc::new(Mutex::new(2_000_000i64));
        let backend = FakeBackend::gated(vec![Ok("a".into()), Ok("b".into())]);
        let eng = engine(backend.clone(), true, now.clone());
        let req1 = NormalizedRequest::new(
            "duetforge",
            format!("{}[{{\"role\":\"user\",\"content\":\"p\"}}]", INTRO),
        );
        let key = eng.auto_key(&req1).unwrap();
        // age the key far past the horizon; reuse counts as use and keeps it
        {
            let mut st = lock_state(&eng.state);
            st.auto_keys
                .get_mut(&fingerprint(&req1).unwrap())
                .unwrap()
                .used_at = 1;
        }
        assert_eq!(eng.auto_key(&req1).unwrap(), key);
        // submit + start running; aged again, a different request's GC must keep it
        let opts = keyless_opts();
        let out = eng.submit_normalized(req1.clone(), false, &opts).unwrap();
        assert!(out.fresh);
        backend.entered.notified().await;
        {
            let mut st = lock_state(&eng.state);
            st.auto_keys
                .get_mut(&fingerprint(&req1).unwrap())
                .unwrap()
                .used_at = 1;
        }
        let _other = eng
            .auto_key(&NormalizedRequest::new("duetforge", "other"))
            .unwrap();
        assert_eq!(eng.auto_key(&req1).unwrap(), key); // unfinished job keeps the key
        backend.release();
        let done = eng.wait(&out.job.id, WaitPolicy::UntilDone).await.unwrap();
        assert_eq!(done.job.state, JobState::Done);
        // finished + aged: an unrelated key creation forgets it
        {
            let mut st = lock_state(&eng.state);
            st.auto_keys
                .get_mut(&fingerprint(&req1).unwrap())
                .unwrap()
                .used_at = 1;
        }
        let _ = eng
            .auto_key(&NormalizedRequest::new("duetforge", "another"))
            .unwrap();
        assert_ne!(eng.auto_key(&req1).unwrap(), key);
    }

    #[tokio::test]
    async fn open_jobs_cap_refuses_101st() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::gated(vec![]);
        let eng = engine(backend.clone(), true, now);
        let mut ids = Vec::new();
        for i in 0..MAX_OPEN_JOBS {
            let out = eng
                .submit_normalized(
                    NormalizedRequest::new("duetforge", format!("prompt {i}")),
                    false,
                    &SendOptions {
                        idempotency_key: Some(format!("k{i}")),
                        ..Default::default()
                    },
                )
                .unwrap();
            ids.push(out.job.id);
        }
        let err = eng
            .submit_normalized(
                NormalizedRequest::new("duetforge", "one too many"),
                false,
                &SendOptions {
                    idempotency_key: Some("overflow".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert_eq!((err.code.as_str(), err.status), ("queue_full", 429));
        backend.release();
        for id in &ids {
            let done = eng.wait(id, WaitPolicy::UntilDone).await.unwrap();
            assert_eq!(done.job.state, JobState::Done);
        }
    }

    #[tokio::test]
    async fn replaced_auto_key_is_forgotten() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Ok("a1".into())]);
        let eng = engine(backend, true, now.clone());
        let first = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        let old = first.auto_key.clone().expect("auto key");
        *now.lock().unwrap() = 1_000 + RESULT_CACHE_SECS as i64; // replay window over
        let second = eng
            .send_chat(&chat_json("hi"), &keyless_opts())
            .await
            .unwrap();
        assert_ne!(second.job.id, first.job.id);
        let new = second.auto_key.clone().expect("auto key");
        assert_ne!(new, old);
        // told() on the replaced key reaches no row: it must not start the new key's window.
        assert!(!eng.told(&old));
        assert!(eng.told(&new));
    }

    #[test]
    fn error_body_is_openai_shaped() {
        let view = ChatJobView {
            id: "j9".into(),
            model: "m".into(),
            created_at: 0,
            output: None,
            state: JobState::Failed,
        };
        let (status, body) = failure_body(&view);
        assert_eq!(status, 502);
        let err = &body["error"];
        assert_eq!(err["code"], "failed");
        assert_eq!(err["type"], "api_error");
        assert_eq!(err["message"], "failed");
        assert_eq!(err["job_id"], "j9");
        assert!(body.get("choices").is_none());
    }

    #[tokio::test]
    async fn send_messages_convenience() {
        let now = Arc::new(Mutex::new(1_000i64));
        let backend = FakeBackend::new(vec![Ok("hi".into())]);
        let eng = engine(backend, true, now);
        let history = [("system", "be nice"), ("user", "hello")];
        let out = eng
            .send_messages("duetforge", &history, &keyless_opts())
            .await
            .unwrap();
        assert_eq!(out.job.answer.as_deref(), Some("hi"));
        assert!(out.job.input.contains("be nice"));
    }
}

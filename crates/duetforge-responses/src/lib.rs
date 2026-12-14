//! duetforge-responses — OpenAI-compatible `/v1/responses` + `/v1/chat/completions`.
//!
//! Spec: `responses_api` (+ `chat` for chat completions,
//! `server` for the shared failure/error mapping, `API.md` for the wire contract).
//!
//! Architecture: this crate owns the wire surface only — request validation,
//! canonical transcript prompts (conversation grouping), response/SSE rendering,
//! idempotency-key handling and HTTP error mapping. All durable job state goes
//! through the injected [`JobSink`] trait, implemented by the integrator over
//! `duetforge-ledger` / `duetforge-chat`. The trait is object-safe (boxed
//! futures) so the router can take `Arc<dyn JobSink>`.
//!
//! Wire invariants matching the 
//! - text-only: no tools, images, files, structured output, reasoning items;
//! - `store=false`, `previous_response_id`/`conversation` continuation rejected;
//! - a stored response id (`resp_<job-id>`) retrieves/cancels only jobs created
//! through `/v1/responses`, and only `background=true` jobs can be cancelled;
//! - streams release typed events only after the answer is durably recorded,
//! with `sequence_number` 0..=8 (Responses) or role/content/stop + `[DONE]`
//! (Chat); usage is never invented (`usage: null` / absent);
//! - sync requests still pending after `--chat-wait` get 504 `still_running`
//! with `X-Should-Retry: true` + `Retry-After: 1`;
//! - `remote_remaining` is `null` whenever the remaining quota is host-inferred
//! (the local `--duet-cap` path), never a fabricated number.
//!
//! Divergences from the spec are documented at each site and in the
//! crate handoff notes (keyed chat prompts are always canonicalized here, the
//! 202 legacy job-polling reply lives in the server crate, and the core
//! `Job` type has no model/ended_at fields — see [`JobSnapshot`]).

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::any;
use duetforge_core::{ForgeError, Job, JobState};

/// `responses_api.INTRO`
pub const INTRO_RESPONSES: &str =
    "Answer the final user turn of this supplied Responses transcript.\n";
/// `chat.INTRO`
pub const INTRO_CHAT: &str = "Answer the final user turn of this supplied transcript.\n";
/// Request-body ceiling enforced by `server` (`LIMIT = 512 KiB`).
pub const MAX_BODY_BYTES: usize = 512 * 1024;
/// Per-part text ceiling in the parsers (`1 << 20`).
pub const MAX_PART_BYTES: usize = 1 << 20;
/// Canonical model id (`MODELS[0]` for the Duetomation pool).
pub const CANONICAL_MODEL: &str = "duetomation";
/// Product alias accepted on the wire (`api_product.ALIAS`), normalized away.
pub const MODEL_ALIAS: &str = "duet2api";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// --------------------------------------------------------------------- errors

/// Implementation of `ledger.Problem`: status + stable code + optional detail + extra fields.
#[derive(Debug, Clone)]
pub struct Problem {
    pub status: u16,
    pub code: String,
    pub detail: Option<String>,
    pub extra: Vec<(String, Value)>,
}

impl Problem {
    pub fn new(status: u16, code: impl Into<String>) -> Self {
        Problem {
            status,
            code: code.into(),
            detail: None,
            extra: Vec::new(),
        }
    }
    pub fn with_detail(status: u16, code: impl Into<String>, detail: impl Into<String>) -> Self {
        Problem {
            status,
            code: code.into(),
            detail: Some(detail.into()),
            extra: Vec::new(),
        }
    }
    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.push((key.into(), value));
        self
    }
    /// Human message: explicit detail, else the HINTS table, else the code spaced out.
    pub fn message(&self) -> String {
        if let Some(d) = &self.detail {
            return d.clone();
        }
        hint_for(&self.code).unwrap_or_else(|| self.code.replace('_', " "))
    }
    /// OpenAI error `type` by status (`server.ERROR_TYPES`).
    pub fn kind(&self) -> &'static str {
        match self.status {
            401 => "authentication_error",
            403 => "permission_error",
            429 => "rate_limit_error",
            s if s >= 500 => "api_error",
            _ => "invalid_request_error",
        }
    }
    /// `{"error": {"code", "type", "message",...extra}}` (`server.error_body`).
    pub fn body(&self) -> Value {
        let mut err = Map::new();
        err.insert("code".into(), Value::String(self.code.clone()));
        err.insert("type".into(), Value::String(self.kind().into()));
        err.insert("message".into(), Value::String(self.message()));
        for (k, v) in &self.extra {
            err.insert(k.clone(), v.clone());
        }
        json!({"error": Value::Object(err)})
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.status, self.code, self.message())
    }
}
impl std::error::Error for Problem {}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut headers = HeaderMap::new();
        if self.status >= 400 {
            headers.insert("X-Should-Retry", HeaderValue::from_static("false"));
        }
        if self.status == 401 {
            headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        (status, headers, Json(self.body())).into_response()
    }
}

/// `ForgeError` → wire `Problem`. Note the deliberate divergence from
/// `duetforge_core::status::of`: `ContentConflict` (idempotency) is 409 here,
/// matching the ledger and the DuetForge golden rule, not core's 400.
impl From<ForgeError> for Problem {
    fn from(e: ForgeError) -> Self {
        use ForgeError::*;
        match e {
            InputTooLarge { .. } => Problem::new(400, "context_length_exceeded"),
            AnswerTooLarge { .. } => Problem::new(400, "invalid_output"),
            TooManyOpenJobs { .. } => Problem::new(429, "queue_full"),
            ContentConflict => Problem::new(409, "idempotency_conflict"),
            NotFound(_) => Problem::new(404, "job_not_found"),
            StillRunning => Problem::new(504, "still_running"),
            StreamLimit { .. } => Problem::new(503, "stream_limit"),
            QuotaExhausted => Problem::new(429, "quota_exhausted"),
            LoginRequired => Problem::new(401, "login_required"),
            Ledger(_) | Other(_) => Problem::new(500, "internal_error"),
        }
    }
}
impl From<&ForgeError> for Problem {
    fn from(e: &ForgeError) -> Self {
        match e {
            ForgeError::InputTooLarge { .. } => Problem::new(400, "context_length_exceeded"),
            ForgeError::AnswerTooLarge { .. } => Problem::new(400, "invalid_output"),
            ForgeError::TooManyOpenJobs { .. } => Problem::new(429, "queue_full"),
            ForgeError::ContentConflict => Problem::new(409, "idempotency_conflict"),
            ForgeError::NotFound(_) => Problem::new(404, "job_not_found"),
            ForgeError::StillRunning => Problem::new(504, "still_running"),
            ForgeError::StreamLimit { .. } => Problem::new(503, "stream_limit"),
            ForgeError::QuotaExhausted => Problem::new(429, "quota_exhausted"),
            ForgeError::LoginRequired => Problem::new(401, "login_required"),
            _ => Problem::new(500, "internal_error"),
        }
    }
}

/// Next-step hints (`responses_api.HINTS` + the `server.HINTS` entries this crate emits).
pub fn hint_for(code: &str) -> Option<String> {
    let s: &str = match code {
        "unsupported_responses_fields" => "This Responses endpoint accepts text input, instructions, stream, background, store=true and metadata. Remove unsupported controls.",
        "responses_history_unsupported" => "Send the full text transcript in input. previous_response_id and conversation continuation are not supported.",
        "responses_store_required" => "This endpoint keeps durable jobs and results. Omit store or set it to true; store=false is not supported.",
        "responses_text_only" => "Use text messages with input_text content, or previous assistant output_text. Images, files, tool calls, annotations and reasoning items are not supported.",
        "responses_format_unsupported" => "Use text.format.type=text. Structured output and verbosity controls are not supported.",
        "responses_include_unsupported" => "Omit include or send an empty list. Additional provider data is unavailable.",
        "responses_truncation_unsupported" => "Use truncation=disabled. Shorten the supplied transcript yourself.",
        "invalid_response_metadata" => "metadata must be an object of at most 16 string pairs; keys are at most 64 characters and values at most 512 characters, without NUL characters.",
        "response_not_found" => "Use the resp_ id returned by POST /v1/responses on this server.",
        "response_metadata_conflict" => "This idempotency key already has different Responses settings. Use its original settings or a new key for a new request.",
        "response_not_background" => "Only responses created with background=true can use the cancellation endpoint.",
        "responses_query_unsupported" => "Retrieve a response by its exact /v1/responses/resp_... path. Streaming retrieval and starting_after are not supported.",
        "responses_method_not_allowed" => "Use GET to retrieve a response and POST to create or cancel one.",
        "unsupported_chat_fields" => "Send model, messages, stream and the controls that GET /v1/capabilities lists.",
        "tools_unsupported" => "Text only. Remove tools and tool_choice.",
        "text_messages_only" => "Send text messages with the role system, developer, user or assistant.",
        "invalid_stream_options" => "Send stream_options only with stream=true, as an object with include_usage.",
        "response_format_unsupported" => "Text only. Remove response_format or set its type to text.",
        "invalid_messages" => "Send messages as a list of 1 to 128 items.",
        "invalid_message_content" => "Each message needs non-empty text content without NUL characters.",
        "last_user_message_required" => "The last message must have the role user.",
        "invalid_idempotency_key" => "Send Idempotency-Key with 1 to 96 characters from a-z, A-Z, 0-9 and ._:-.",
        "idempotency_conflict" => "This key already holds a different request. Use a new key for a new request.",
        "still_running" => "The job is not finished. Send the same request again to keep waiting for it.",
        "queue_full" => "Wait for unfinished jobs to end.",
        "job_not_found" => "Use the id returned when the job was created.",
        "post_only" => "Use POST on this path.",
        "invalid_request" => "A field is missing, unknown or of the wrong type. Compare the request with the README example for this path.",
        "failed" => "The worker reported a failure. Nothing is sent again on its own. Use a new key to try again; a request without a key may try again after a minute.",
        "cancelled" => "The job was cancelled. Nothing is sent again on its own. Use a new key to try again; a request without a key may try again after a minute.",
        "expired" => "The job passed its deadline before delivery. Use a new key to send it again; a request without a key may try again after a minute.",
        "uncertain" => "A delivery could not be confirmed. Check the app for the earlier job, then resume dispatch.",
        "quota_exhausted" => "The provider reported its limit. Check the account, then resume dispatch.",
        "login_required" => "Sign in to the app again, then resume dispatch.",
        "malformed_json" => "The body must be one JSON object without duplicate keys or non-finite numbers.",
        "oversize" => "Send a non-empty body of at most 512 KiB.",
        "internal_error" => "Check stored state.",
        _ => {
            return match code {
                "context_length_exceeded" => Some(format!(
                    "The transcript exceeds {} UTF-8 bytes. Shorten or summarize it.",
                    duetforge_core::limits::INPUT_MAX_BYTES
                )),
                "invalid_model_or_role" => Some(format!(
                    "Use model {CANONICAL_MODEL} and role worker, reviewer or researcher."
                )),
                _ => None,
            }
        }
    };
    Some(s.to_string())
}

/// OpenAI-shaped error body (`server.error_body`).
pub fn error_body(p: &Problem) -> Value {
    p.body()
}

fn bad(code: &str) -> Problem {
    Problem::new(400, code.to_string())
}

/// `ledger.valid_text`: a non-blank string without NUL, at most `max` UTF-8 bytes.
fn valid_text_str(s: &str, max: usize, code: &str) -> Result<String, Problem> {
    if !s.trim().is_empty() && !s.contains('\0') && s.len() <= max {
        Ok(s.to_string())
    } else {
        Err(bad(code))
    }
}
fn valid_text_value(v: &Value, max: usize, code: &str) -> Result<String, Problem> {
    match v.as_str() {
        Some(s) => valid_text_str(s, max, code),
        None => Err(bad(code)),
    }
}

/// `ledger.digest`: sha256 hex of compact, key-sorted JSON.
pub fn digest_value(v: &Value) -> String {
    let bytes = serde_json::to_vec(v).unwrap_or_default();
    duetforge_core::content_hash(&bytes)
}

/// Product alias normalization (`api_product.normalize`): aliases change the
/// advertised name, never the destination or the request identity.
pub fn normalize_model(data: &Value, canonical: &str, alias: Option<&str>) -> Value {
    if let (Value::Object(map), Some(alias)) = (data, alias) {
        if let Some(Value::String(m)) = map.get("model") {
            if m.eq_ignore_ascii_case(alias) || m.to_lowercase() == alias.to_lowercase() {
                let mut out = map.clone();
                out.insert("model".into(), Value::String(canonical.to_string()));
                return Value::Object(out);
            }
        }
    }
    data.clone()
}

// ----------------------------------------------------------------- job view

/// The job fields the OpenAI facades render. Deliberately not `core::Job`:
/// core has no model/ended_at and calls the answer `answer`. The ledger/chat
/// adapter returns this richer snapshot; [`JobSnapshot::from_core_job`] is the
/// lossy fallback (model `None`, `ended_at` = `updated_at` when final).
#[derive(Debug, Clone, PartialEq)]
pub struct JobSnapshot {
    pub id: String,
    pub model: Option<String>,
    pub state: JobState,
    /// The ledger state string when it differs from the core enum
    /// (e.g. `"expired"`, which core cannot express). Takes precedence.
    pub raw_state: Option<String>,
    pub output: Option<String>,
    pub created_at: i64,
    pub ended_at: Option<i64>,
}

impl JobSnapshot {
    pub fn state_str(&self) -> String {
        if let Some(raw) = &self.raw_state {
            return raw.clone();
        }
        match self.state {
            JobState::Pending => "queued".into(),
            JobState::Reserved => "offered".into(),
            JobState::Running => "running".into(),
            JobState::Done => "completed".into(),
            JobState::Failed => "failed".into(),
            JobState::Cancelled => "cancelled".into(),
            JobState::Uncertain => "uncertain".into(),
            JobState::QuotaExhausted => "quota_exhausted".into(),
            JobState::LoginRequired => "login_required".into(),
        }
    }
    /// `FINAL`: completed, failed, uncertain, cancelled, expired,
    /// quota_exhausted, login_required.
    pub fn is_final(&self) -> bool {
        matches!(
            self.state_str().as_str(),
            "completed"
                | "failed"
                | "uncertain"
                | "cancelled"
                | "expired"
                | "quota_exhausted"
                | "login_required"
        )
    }
    pub fn from_core_job(job: &Job) -> Self {
        let finished = matches!(
            job.state,
            JobState::Done
                | JobState::Failed
                | JobState::Cancelled
                | JobState::Uncertain
                | JobState::QuotaExhausted
                | JobState::LoginRequired
        );
        JobSnapshot {
            id: job.id.clone(),
            model: None,
            state: job.state,
            raw_state: None,
            output: job.answer.clone(),
            created_at: job.created_at,
            ended_at: if finished { Some(job.updated_at) } else { None },
        }
    }
}

impl From<&Job> for JobSnapshot {
    fn from(job: &Job) -> Self {
        JobSnapshot::from_core_job(job)
    }
}
impl From<Job> for JobSnapshot {
    fn from(job: Job) -> Self {
        JobSnapshot::from_core_job(&job)
    }
}

/// `server.failure`: (status, error body) for a job with no answer yet.
pub fn failure(job: &JobSnapshot) -> (u16, Value) {
    let state = job.state_str();
    if !job.is_final() {
        let p = Problem::new(504, "still_running").with_extra("job_id", json!(job.id));
        return (504, p.body());
    }
    let status = match state.as_str() {
        "quota_exhausted" => 429,
        "cancelled" => 409,
        _ => 502,
    };
    let p = Problem::new(status, state).with_extra("job_id", json!(job.id));
    (status, p.body())
}

/// Quota rule from the golden rules: when the remaining quota is host-inferred
/// (local `--duet-cap` counting), `remote_remaining` is `null` — the host
/// cannot see the provider's real remainder. A sink-reported value passes
/// through only when the quota is *not* host-inferred.
pub fn remote_remaining(host_inferred: bool, reported: Option<i64>) -> Option<i64> {
    if host_inferred {
        None
    } else {
        reported
    }
}

// ------------------------------------------------------------- submit types

/// One durable job submission. `model` stays a raw JSON value (missing/invalid
/// models are the ledger's `invalid_model_or_role` to reject, exactly as the
/// Facade passes `data.get("model")` through).
#[derive(Debug, Clone, PartialEq)]
pub struct SubmitRequest {
    pub idempotency_key: String,
    pub model: Value,
    pub prompt: String,
    pub account: Option<String>,
    /// `X-Duet-Consent` epoch, checked inside the submit transaction
    /// (Responses path only, as in; Chat submits without it).
    pub consent: Option<String>,
}

/// Keyless identity lookup (`ledger.auto_key` input). For Chat this is the
/// canonical request; for Responses the prompt is
/// `"Responses identity " + digest([request, settings])` so that metadata and
/// background mode participate in identity without entering the model prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoKeyRequest {
    pub model: Value,
    pub prompt: String,
    pub account: Option<String>,
}

/// The durable job store + Responses settings binding the facades need.
/// Implemented by the integrator over ledger/chat; returns [`Problem`]s with
/// Codes (`idempotency_conflict` 409, `invalid_model_or_role` 400,
/// `queue_full` 429, `response_not_found` 404, `response_metadata_conflict` 409…).
pub trait JobSink: Send + Sync {
    /// Submit (or join/replay by idempotency key). Mirrors `ledger.submit`.
    fn submit<'a>(&'a self, req: &'a SubmitRequest) -> BoxFuture<'a, Result<JobSnapshot, Problem>>;
    /// Fetch a job, waiting up to `wait_secs` for a state change. Mirrors `ledger.get`.
    fn get<'a>(
        &'a self,
        job_id: &'a str,
        wait_secs: u64,
    ) -> BoxFuture<'a, Result<JobSnapshot, Problem>>;
    /// Cancel a job. Mirrors `ledger.cancel`.
    fn cancel<'a>(&'a self, job_id: &'a str) -> BoxFuture<'a, Result<JobSnapshot, Problem>>;
    /// Durable automatically-generated key for a keyless request (replay 10 min,
    /// failure repeated 60 s from first return). Mirrors `ledger.auto_key`.
    fn auto_key<'a>(&'a self, req: &'a AutoKeyRequest) -> BoxFuture<'a, Result<String, Problem>>;
    /// Record that a keyless failure was returned to a client. Mirrors `ledger.told`.
    fn told<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), Problem>>;
    /// Bind Responses `settings` (+ auto key) to a job before its id is returned.
    /// Mirrors `responses_api._remember`; on fingerprint mismatch →
    /// 409 `response_metadata_conflict`. Returns the stored settings + auto key.
    fn bind_response<'a>(
        &'a self,
        job_id: &'a str,
        settings: &'a ResponseSettings,
        auto_key: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(ResponseSettings, Option<String>), Problem>>;
    /// Load the binding for `GET`/`cancel`. Mirrors `responses_api._load`;
    /// absent binding (job not created via Responses) → 404 `response_not_found`.
    fn load_response<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFuture<'a, Result<(ResponseSettings, Option<String>), Problem>>;
}

impl<T: JobSink + ?Sized> JobSink for Arc<T> {
    fn submit<'a>(&'a self, req: &'a SubmitRequest) -> BoxFuture<'a, Result<JobSnapshot, Problem>> {
        (**self).submit(req)
    }
    fn get<'a>(
        &'a self,
        job_id: &'a str,
        wait_secs: u64,
    ) -> BoxFuture<'a, Result<JobSnapshot, Problem>> {
        (**self).get(job_id, wait_secs)
    }
    fn cancel<'a>(&'a self, job_id: &'a str) -> BoxFuture<'a, Result<JobSnapshot, Problem>> {
        (**self).cancel(job_id)
    }
    fn auto_key<'a>(&'a self, req: &'a AutoKeyRequest) -> BoxFuture<'a, Result<String, Problem>> {
        (**self).auto_key(req)
    }
    fn told<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), Problem>> {
        (**self).told(key)
    }
    fn bind_response<'a>(
        &'a self,
        job_id: &'a str,
        settings: &'a ResponseSettings,
        auto_key: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(ResponseSettings, Option<String>), Problem>> {
        (**self).bind_response(job_id, settings, auto_key)
    }
    fn load_response<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFuture<'a, Result<(ResponseSettings, Option<String>), Problem>> {
        (**self).load_response(job_id)
    }
}

/// Canonical request JSON used for identity digests (model + prompt [+ account]).
pub fn submit_request_value(model: &Value, prompt: &str, account: Option<&str>) -> Value {
    let mut map = Map::new();
    map.insert("model".into(), model.clone());
    map.insert("prompt".into(), Value::String(prompt.to_string()));
    if let Some(a) = account {
        map.insert("account".into(), Value::String(a.to_string()));
    }
    Value::Object(map)
}

// --------------------------------------------------------- responses parse

/// Responses settings bound to a job (`responses_api.parse` third return).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseSettings {
    pub background: bool,
    pub instructions: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

impl Default for ResponseSettings {
    fn default() -> Self {
        ResponseSettings {
            background: false,
            instructions: None,
            metadata: BTreeMap::new(),
        }
    }
}

impl ResponseSettings {
    /// Canonical JSON for digests/storage (keys sorted by `Value`'s BTreeMap).
    pub fn value(&self) -> Value {
        json!({
            "background": self.background,
            "instructions": self.instructions,
            "metadata": self.metadata,
        })
    }
    /// `digest(settings)` fingerprint used by `_remember`.
    pub fn fingerprint(&self) -> String {
        digest_value(&self.value())
    }
}

/// Validated Responses create request (`responses_api.parse`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponses {
    pub model: Value,
    pub prompt: String,
    pub stream: bool,
    pub settings: ResponseSettings,
}

#[derive(Serialize)]
struct RespTurn {
    role: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
}

const RESPONSE_FIELDS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "stream",
    "background",
    "store",
    "metadata",
    "previous_response_id",
    "conversation",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "text",
    "include",
    "truncation",
];

fn resp_content(value: &Value, role: &str) -> Result<String, Problem> {
    if let Some(s) = value.as_str() {
        return valid_text_str(s, MAX_PART_BYTES, "invalid_message_content");
    }
    let text_only = || bad("responses_text_only");
    let parts = match value.as_array() {
        Some(p) if (1..=128).contains(&p.len()) => p,
        _ => return Err(text_only()),
    };
    let mut texts = Vec::new();
    for part in parts {
        let obj = part.as_object().ok_or_else(text_only)?;
        let kind = obj.get("type").and_then(Value::as_str);
        if kind == Some("input_text") {
            if obj.len() != 2 || !obj.contains_key("type") || !obj.contains_key("text") {
                return Err(text_only());
            }
        } else {
            let keys_ok = obj
                .keys()
                .all(|k| matches!(k.as_str(), "type" | "text" | "annotations" | "logprobs"))
                && obj.contains_key("type")
                && obj.contains_key("text");
            // python: part.get("annotations", []) == [] — present-null fails; keep strict:
            let ann_ok = match obj.get("annotations") {
                None => true,
                Some(Value::Array(a)) => a.is_empty(),
                _ => false,
            };
            let log_ok = match obj.get("logprobs") {
                None => true,
                Some(Value::Array(a)) => a.is_empty(),
                _ => false,
            };
            if !(kind == Some("output_text") && role == "assistant" && keys_ok && ann_ok && log_ok)
            {
                return Err(text_only());
            }
        }
        let text = obj.get("text").ok_or_else(text_only)?;
        texts.push(valid_text_value(
            text,
            MAX_PART_BYTES,
            "invalid_message_content",
        )?);
    }
    Ok(texts.join("\n"))
}

fn resp_turn(part: &Value) -> Result<RespTurn, Problem> {
    let text_only = || bad("responses_text_only");
    let obj = part.as_object().ok_or_else(text_only)?;
    let allowed = ["role", "content", "type", "id", "status", "phase"];
    if !obj.contains_key("role")
        || !obj.contains_key("content")
        || obj.keys().any(|k| !allowed.contains(&k.as_str()))
    {
        return Err(text_only());
    }
    let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
    let type_ok = match obj.get("type") {
        None => true,
        Some(Value::String(t)) => t == "message",
        _ => false,
    };
    if !matches!(role, "system" | "developer" | "user" | "assistant") || !type_ok {
        return Err(text_only());
    }
    if let Some(id) = obj.get("id") {
        let ok = role == "assistant"
            && id
                .as_str()
                .map(|s| (1..=128).contains(&s.chars().count()) && !s.contains('\0'))
                .unwrap_or(false);
        if !ok {
            return Err(text_only());
        }
    }
    if let Some(status) = obj.get("status") {
        let ok = status
            .as_str()
            .map(|s| matches!(s, "completed" | "incomplete" | "in_progress"))
            .unwrap_or(false);
        if !ok {
            return Err(text_only());
        }
    }
    let content = resp_content(obj.get("content").unwrap(), role)?;
    let mut phase = None;
    if let Some(p) = obj.get("phase") {
        if !p.is_null() {
            let ok = role == "assistant"
                && p.as_str()
                    .map(|s| matches!(s, "commentary" | "final_answer"))
                    .unwrap_or(false);
            if !ok {
                return Err(text_only());
            }
            phase = p.as_str().map(str::to_string);
        }
    }
    Ok(RespTurn {
        role: role.to_string(),
        content,
        phase,
    })
}

/// Implementation of `responses_api.parse`. Returns the canonical job request, stream
/// flag and stored settings. Key order, string-vs-`input_text` spelling and
/// returned message ids do not change a transcript's identity.
pub fn parse_responses(data: &Value) -> Result<ParsedResponses, Problem> {
    let obj = match data.as_object() {
        Some(o) => o,
        None => return Err(bad("unsupported_responses_fields")),
    };
    if obj.keys().any(|k| !RESPONSE_FIELDS.contains(&k.as_str())) {
        return Err(bad("unsupported_responses_fields"));
    }
    let non_null = |k: &str| matches!(obj.get(k), Some(v) if !v.is_null());
    if non_null("previous_response_id") || non_null("conversation") {
        return Err(bad("responses_history_unsupported"));
    }
    match obj.get("store") {
        None | Some(Value::Bool(true)) => {}
        _ => return Err(bad("responses_store_required")),
    }
    let tools_ok = match obj.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        Some(_) => false,
    };
    let tool_choice_ok = match obj.get("tool_choice") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => matches!(s.as_str(), "none" | "auto"),
        Some(_) => false,
    };
    let parallel_ok = matches!(
        obj.get("parallel_tool_calls"),
        None | Some(Value::Bool(false))
    );
    if !tools_ok || !tool_choice_ok || !parallel_ok {
        return Err(bad("tools_unsupported"));
    }
    let text_ok = match obj.get("text") {
        None | Some(Value::Null) => true,
        Some(v) => v == &json!({}) || v == &json!({"format": {"type": "text"}}),
    };
    if !text_ok {
        return Err(bad("responses_format_unsupported"));
    }
    match obj.get("include") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) if a.is_empty() => {}
        _ => return Err(bad("responses_include_unsupported")),
    }
    match obj.get("truncation") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s == "disabled" => {}
        _ => return Err(bad("responses_truncation_unsupported")),
    }
    let bool_field = |k: &str| -> Result<bool, Problem> {
        match obj.get(k) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            _ => Err(bad("invalid_request")),
        }
    };
    let stream = bool_field("stream")?;
    let background = bool_field("background")?;

    let instructions = match obj.get("instructions") {
        None | Some(Value::Null) => None,
        Some(v) => Some(valid_text_value(
            v,
            duetforge_core::limits::INPUT_MAX_BYTES,
            "invalid_message_content",
        )?),
    };

    let mut metadata = BTreeMap::new();
    match obj.get("metadata") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            if m.len() > 16 {
                return Err(bad("invalid_response_metadata"));
            }
            for (k, v) in m {
                let val = match v.as_str() {
                    Some(s) => s,
                    None => return Err(bad("invalid_response_metadata")),
                };
                if k.chars().count() > 64
                    || val.chars().count() > 512
                    || k.contains('\0')
                    || val.contains('\0')
                {
                    return Err(bad("invalid_response_metadata"));
                }
                metadata.insert(k.clone(), val.to_string());
            }
        }
        Some(_) => return Err(bad("invalid_response_metadata")),
    }

    let raw = obj.get("input");
    let mut turns: Vec<RespTurn> = Vec::new();
    match raw {
        Some(Value::String(s)) => {
            turns.push(RespTurn {
                role: "user".into(),
                content: valid_text_str(s, MAX_PART_BYTES, "invalid_message_content")?,
                phase: None,
            });
        }
        Some(Value::Array(items)) => {
            if !(1..=128).contains(&items.len()) {
                return Err(bad("invalid_messages"));
            }
            for part in items {
                turns.push(resp_turn(part)?);
            }
        }
        _ => return Err(bad("invalid_messages")),
    }
    if let Some(ins) = &instructions {
        turns.insert(
            0,
            RespTurn {
                role: "developer".into(),
                content: ins.clone(),
                phase: None,
            },
        );
    }
    if turns.len() > 128 {
        return Err(bad("invalid_messages"));
    }
    if turns.last().map(|t| t.role != "user").unwrap_or(true) {
        return Err(bad("last_user_message_required"));
    }
    let turns_json = serde_json::to_string(&turns).unwrap_or_default();
    let prompt = format!("{INTRO_RESPONSES}{turns_json}");
    if prompt.len() > duetforge_core::limits::INPUT_MAX_BYTES {
        return Err(bad("context_length_exceeded"));
    }
    Ok(ParsedResponses {
        model: obj.get("model").cloned().unwrap_or(Value::Null),
        prompt,
        stream,
        settings: ResponseSettings {
            background,
            instructions,
            metadata,
        },
    })
}

// --------------------------------------------------------------- chat parse

/// Validated Chat Completions request (`chat.parse`). The prompt is always
/// canonical (role, then content) — see crate-level divergence note.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedChat {
    pub model: Value,
    pub prompt: String,
    pub stream: bool,
}

#[derive(Serialize)]
struct ChatTurn {
    role: String,
    content: String,
}

const CHAT_IGNORED: &[&str] = &[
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

fn chat_text_of(content: &Value) -> Result<String, Problem> {
    if let Value::Array(parts) = content {
        if parts.is_empty() {
            return Err(bad("text_messages_only"));
        }
        let mut texts = Vec::new();
        for p in parts {
            let obj = match p.as_object() {
                Some(o) => o,
                None => return Err(bad("text_messages_only")),
            };
            let ok = obj.len() == 2
                && obj.contains_key("type")
                && obj.contains_key("text")
                && obj.get("type").and_then(Value::as_str) == Some("text")
                && obj.get("text").map(|t| t.is_string()).unwrap_or(false);
            if !ok {
                return Err(bad("text_messages_only"));
            }
            texts.push(obj.get("text").unwrap().as_str().unwrap().to_string());
        }
        Ok(texts.join("\n"))
    } else {
        // valid_text applies to the value as-is (must be a string).
        valid_text_value(content, MAX_PART_BYTES, "invalid_message_content")
    }
}

/// Implementation of `chat.parse`.
pub fn parse_chat(data: &Value) -> Result<ParsedChat, Problem> {
    let obj = match data.as_object() {
        Some(o) => o,
        None => return Err(bad("unsupported_chat_fields")),
    };
    let mut fields: Vec<&str> = vec![
        "model",
        "messages",
        "stream",
        "n",
        "stream_options",
        "tools",
        "tool_choice",
        "response_format",
    ];
    fields.extend(CHAT_IGNORED.iter().copied());
    if obj.keys().any(|k| !fields.contains(&k.as_str())) {
        return Err(bad("unsupported_chat_fields"));
    }
    let tools_ok = match obj.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    };
    let choice_ok = match obj.get("tool_choice") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => matches!(s.as_str(), "none" | "auto"),
        _ => false,
    };
    if !tools_ok || !choice_ok {
        return Err(bad("tools_unsupported"));
    }
    match obj.get("response_format") {
        None | Some(Value::Null) => {}
        Some(v) if *v == json!({"type": "text"}) => {}
        _ => return Err(bad("response_format_unsupported")),
    }
    let stream = match obj.get("stream") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err(bad("invalid_request")),
    };
    let n_ok = match obj.get("n") {
        None => true,
        Some(v) => {
            (v.as_i64().map(|n| n == 1).unwrap_or(false)
                || v.as_u64().map(|n| n == 1).unwrap_or(false))
                && !v.is_f64()
        }
    };
    if !n_ok {
        return Err(bad("invalid_request"));
    }
    if let Some(opts) = obj.get("stream_options") {
        let ok = stream
            && opts
                .as_object()
                .map(|m| {
                    m.keys().all(|k| k == "include_usage")
                        && m.values().all(|v| matches!(v, Value::Bool(_)))
                })
                .unwrap_or(false);
        if !ok {
            return Err(bad("invalid_stream_options"));
        }
    }
    let messages = match obj.get("messages") {
        Some(Value::Array(m)) if (1..=128).contains(&m.len()) => m,
        _ => return Err(bad("invalid_messages")),
    };
    let mut turns: Vec<ChatTurn> = Vec::new();
    for part in messages {
        let pobj = match part.as_object() {
            Some(o) => o,
            None => return Err(bad("text_messages_only")),
        };
        let role = pobj.get("role").and_then(Value::as_str).unwrap_or("");
        if pobj.len() != 2
            || !pobj.contains_key("role")
            || !pobj.contains_key("content")
            || !matches!(role, "system" | "developer" | "user" | "assistant")
        {
            return Err(bad("text_messages_only"));
        }
        let joined = chat_text_of(pobj.get("content").unwrap())?;
        let content = valid_text_str(&joined, MAX_PART_BYTES, "invalid_message_content")?;
        turns.push(ChatTurn {
            role: role.to_string(),
            content,
        });
    }
    if turns.last().map(|t| t.role != "user").unwrap_or(true) {
        return Err(bad("last_user_message_required"));
    }
    let prompt = format!(
        "{INTRO_CHAT}{}",
        serde_json::to_string(&turns).unwrap_or_default()
    );
    if prompt.len() > duetforge_core::limits::INPUT_MAX_BYTES {
        return Err(bad("context_length_exceeded"));
    }
    Ok(ParsedChat {
        model: obj.get("model").cloned().unwrap_or(Value::Null),
        prompt,
        stream,
    })
}

// ------------------------------------------------------------ wire rendering

/// Implementation of `responses_api._response`.
pub fn response_object(job: &JobSnapshot, settings: &ResponseSettings) -> Value {
    let state = job.state_str();
    let status = match state.as_str() {
        "queued" | "offered" => "queued",
        "running" => "in_progress",
        "completed" => "completed",
        "cancelled" => "cancelled",
        _ => "failed",
    };
    let error = if status == "failed" {
        let message = match state.as_str() {
            "failed" => "The worker reported a failure; the request was not resent.",
            "uncertain" => {
                "Delivery could not be confirmed; the request will not be resent automatically."
            }
            "expired" => "The request expired before delivery.",
            "quota_exhausted" => "The provider reported its usage limit.",
            "login_required" => "The provider account requires sign-in.",
            _ => "The response could not be completed.",
        };
        let code = if state == "quota_exhausted" {
            "rate_limit_exceeded"
        } else {
            "server_error"
        };
        json!({"code": code, "message": message})
    } else {
        Value::Null
    };
    let output = if state == "completed" {
        json!([{
            "id": format!("msg_{}", job.id),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": job.output.clone().unwrap_or_default(),
                "annotations": [],
                "logprobs": [],
            }],
        }])
    } else {
        json!([])
    };
    json!({
        "id": format!("resp_{}", job.id),
        "object": "response",
        "created_at": job.created_at,
        "completed_at": if state == "completed" { job.ended_at.map(Value::from).unwrap_or(Value::Null) } else { Value::Null },
        "status": status,
        "model": job.model.as_ref().map(|m| Value::String(m.clone())).unwrap_or(Value::Null),
        "background": settings.background,
        "error": error,
        "incomplete_details": Value::Null,
        "instructions": settings.instructions,
        "output": output,
        "usage": Value::Null,
        "store": true,
        "metadata": settings.metadata,
        "previous_response_id": Value::Null,
        "tools": [],
        "tool_choice": "none",
        "parallel_tool_calls": false,
        "text": {"format": {"type": "text"}},
        "truncation": "disabled",
        "max_output_tokens": Value::Null,
        "temperature": Value::Null,
        "top_p": Value::Null,
    })
}

fn frame(kind: &str, sequence: u32, values: Value) -> String {
    let mut body = Map::new();
    body.insert("type".into(), Value::String(kind.to_string()));
    if let Value::Object(extra) = values {
        for (k, v) in extra {
            body.insert(k, v);
        }
    }
    body.insert("sequence_number".into(), Value::from(sequence));
    format!("event: {kind}\ndata: {}\n\n", Value::Object(body))
}

/// Implementation of `responses_api.completion(job, stream=true)`: typed, sequenced
/// events released only for a durably completed job (504 `still_running` else).
pub fn responses_sse(job: &JobSnapshot, settings: &ResponseSettings) -> Result<String, Problem> {
    if job.state_str() != "completed" {
        return Err(Problem::new(504, "still_running"));
    }
    let response = response_object(job, settings);
    let mut initial = response.clone();
    if let Value::Object(m) = &mut initial {
        m.insert("status".into(), Value::String("in_progress".into()));
        m.insert("completed_at".into(), Value::Null);
        m.insert("output".into(), json!([]));
    }
    let message = response
        .get("output")
        .and_then(|o| o.get(0))
        .cloned()
        .unwrap_or(Value::Null);
    let part = message
        .get("content")
        .and_then(|c| c.get(0))
        .cloned()
        .unwrap_or(Value::Null);
    let text = part
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut item_in_progress = message.clone();
    if let Value::Object(m) = &mut item_in_progress {
        m.insert("status".into(), Value::String("in_progress".into()));
        m.insert("content".into(), json!([]));
    }
    let mut part_empty = part.clone();
    if let Value::Object(m) = &mut part_empty {
        m.insert("text".into(), Value::String(String::new()));
    }
    let loc = json!({
        "item_id": message.get("id").cloned().unwrap_or(Value::Null),
        "output_index": 0,
        "content_index": 0,
    });
    let with_loc = |extra: Value| -> Value {
        let mut base = match loc.clone() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if let Value::Object(m) = extra {
            for (k, v) in m {
                base.insert(k, v);
            }
        }
        Value::Object(base)
    };
    let events = [
        frame("response.created", 0, json!({"response": initial})),
        frame("response.in_progress", 1, json!({"response": initial})),
        frame(
            "response.output_item.added",
            2,
            json!({"output_index": 0, "item": item_in_progress}),
        ),
        frame(
            "response.content_part.added",
            3,
            with_loc(json!({"part": part_empty})),
        ),
        frame(
            "response.output_text.delta",
            4,
            with_loc(json!({"delta": text, "logprobs": []})),
        ),
        frame(
            "response.output_text.done",
            5,
            with_loc(json!({"text": text, "logprobs": []})),
        ),
        frame(
            "response.content_part.done",
            6,
            with_loc(json!({"part": part})),
        ),
        frame(
            "response.output_item.done",
            7,
            json!({"output_index": 0, "item": message}),
        ),
        frame("response.completed", 8, json!({"response": response})),
    ];
    Ok(events.concat())
}

/// Implementation of `responses_api.stream_error`.
pub fn responses_stream_error(body: &Value) -> String {
    let err = body.get("error").cloned().unwrap_or(Value::Null);
    frame(
        "error",
        0,
        json!({
            "code": err.get("code").cloned().unwrap_or(Value::Null),
            "message": err.get("message").cloned().unwrap_or(Value::Null),
            "param": err.get("param").cloned().unwrap_or(Value::Null),
        }),
    )
}

/// Implementation of `chat.completion(job, stream=false)`. No `usage` key, ever.
pub fn chat_completion_object(job: &JobSnapshot) -> Value {
    json!({
        "id": format!("chatcmpl-{}", job.id),
        "model": job.model.as_ref().map(|m| Value::String(m.clone())).unwrap_or(Value::Null),
        "created": job.created_at,
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": job.output.clone().unwrap_or_default()},
            "finish_reason": "stop",
        }],
    })
}

/// Implementation of `chat.completion(job, stream=true)` + `[DONE]`.
pub fn chat_sse(job: &JobSnapshot) -> String {
    let meta = |delta: Value, reason: Value| -> String {
        let data = json!({
            "id": format!("chatcmpl-{}", job.id),
            "model": job.model.as_ref().map(|m| Value::String(m.clone())).unwrap_or(Value::Null),
            "created": job.created_at,
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": delta, "finish_reason": reason}],
        });
        format!("data: {}\n\n", data)
    };
    format!(
        "{}{}{}data: [DONE]\n\n",
        meta(json!({"role": "assistant"}), Value::Null),
        meta(
            json!({"content": job.output.clone().unwrap_or_default()}),
            Value::Null
        ),
        meta(json!({}), Value::String("stop".into())),
    )
}

/// Implementation of `chat.stream_error`. No `[DONE]` follows a failed stream.
pub fn chat_stream_error(body: &Value) -> String {
    format!("data: {}\n\n", body)
}

// -------------------------------------------------------------------- router

/// Router options (server flags `--keyless-chat`, `--chat-wait`, stream cap).
#[derive(Debug, Clone)]
pub struct Options {
    /// Accept requests without `Idempotency-Key` via durable auto keys.
    pub keyless: bool,
    /// Seconds a synchronous request waits before 504 `still_running`.
    pub chat_wait_secs: u64,
    /// Poll slice for held streams; also the `: waiting` comment cadence ceiling.
    pub sse_keepalive_secs: u64,
    /// Concurrent held SSE streams (`Endpoint.held = 8`).
    pub max_streams: usize,
    pub canonical_model: String,
    pub model_alias: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            keyless: false,
            chat_wait_secs: duetforge_core::limits::DEFAULT_CHAT_WAIT_SECS,
            sse_keepalive_secs: duetforge_core::limits::SSE_KEEPALIVE_SECS,
            max_streams: duetforge_core::limits::MAX_STREAMS,
            canonical_model: CANONICAL_MODEL.to_string(),
            model_alias: Some(MODEL_ALIAS.to_string()),
        }
    }
}

#[derive(Clone)]
struct AppState<S> {
    sink: S,
    opts: Options,
    streams: Arc<tokio::sync::Semaphore>,
}

fn header_one(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// `ledger.submit` key format: 1–96 chars of `[a-zA-Z0-9._:-]`.
pub fn valid_idempotency_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().count() <= 96
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn validate_key(key: &str) -> Result<(), Problem> {
    if valid_idempotency_key(key) {
        Ok(())
    } else {
        Err(bad("invalid_idempotency_key"))
    }
}

/// A JSON value that rejects duplicate object keys, mirroring the server's
/// `object_pairs_hook=unique`. `serde_json::Value` silently keeps the last duplicate.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueVisitor)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value without duplicate object keys")
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Unique, E> {
        Ok(Unique(Value::Bool(v)))
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Unique, E> {
        Ok(Unique(Value::from(v)))
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Unique, E> {
        Ok(Unique(Value::from(v)))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Unique, E> {
        Ok(Unique(Value::from(v)))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Unique, E> {
        Ok(Unique(Value::String(v.to_string())))
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<Unique, E> {
        Ok(Unique(Value::String(v)))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_none<E: de::Error>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
        let mut items = Vec::new();
        while let Some(Unique(v)) = seq.next_element::<Unique>()? {
            items.push(v);
        }
        Ok(Unique(Value::Array(items)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
        let mut out = Map::new();
        while let Some((k, Unique(v))) = map.next_entry::<String, Unique>()? {
            if out.insert(k, v).is_some() {
                return Err(de::Error::custom("duplicate key"));
            }
        }
        Ok(Unique(Value::Object(out)))
    }
}

async fn read_json_object(req: Request, allow_empty: bool) -> Result<Value, Problem> {
    let (parts, body) = req.into_parts();
    if parts.headers.contains_key(header::TRANSFER_ENCODING) {
        return Err(Problem::new(400, "unsupported_encoding"));
    }
    let bytes = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| Problem::new(413, "oversize"))?;
    if bytes.is_empty() {
        //: `require(0 < int(size) <= LIMIT, "oversize", 413)` after a
        // mandatory Content-Length; the only empty-body exception is cancel.
        if allow_empty {
            return Ok(json!({}));
        }
        return Err(if parts.headers.contains_key(header::CONTENT_LENGTH) {
            Problem::new(413, "oversize")
        } else {
            Problem::new(411, "length_required")
        });
    }
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        != "application/json"
    {
        return Err(Problem::new(415, "json_only"));
    }
    let Unique(value) = serde_json::from_slice::<Unique>(&bytes)
        .map_err(|_| Problem::new(400, "malformed_json"))?;
    if !value.is_object() {
        return Err(bad("invalid_request"));
    }
    Ok(value)
}

fn json_response(status: u16, value: Value, mut headers: HeaderMap) -> Response {
    if status >= 400 && !headers.contains_key("X-Should-Retry") {
        headers.insert("X-Should-Retry", HeaderValue::from_static("false"));
    }
    if status == 401 && !headers.contains_key(header::WWW_AUTHENTICATE) {
        headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, headers, Json(value)).into_response()
}

fn sse_response(body: String, headers: HeaderMap) -> Response {
    let mut h = headers;
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (StatusCode::OK, h, Body::from(body)).into_response()
}

fn method_not_allowed(allow: &str, code: &str) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(allow) {
        headers.insert(header::ALLOW, v);
    }
    json_response(405, Problem::new(405, code.to_string()).body(), headers)
}

fn response_headers(job_id: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    let resp_id = format!("resp_{job_id}");
    h.insert(
        "X-Job-Id",
        HeaderValue::from_str(job_id).unwrap_or(HeaderValue::from_static("")),
    );
    h.insert(
        "X-Response-Id",
        HeaderValue::from_str(&resp_id).unwrap_or(HeaderValue::from_static("")),
    );
    h.insert(
        "Location",
        HeaderValue::from_str(&format!("/v1/responses/{resp_id}"))
            .unwrap_or(HeaderValue::from_static("")),
    );
    h
}

fn chat_headers(job_id: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        "X-Job-Id",
        HeaderValue::from_str(job_id).unwrap_or(HeaderValue::from_static("")),
    );
    h.insert(
        "Location",
        HeaderValue::from_str(&format!("/v1/jobs/{job_id}"))
            .unwrap_or(HeaderValue::from_static("")),
    );
    h
}

fn failure_response(job: &JobSnapshot, mut headers: HeaderMap) -> Response {
    let (status, body) = failure(job);
    if status == 504 {
        headers.insert("X-Should-Retry", HeaderValue::from_static("true"));
        headers.insert("Retry-After", HeaderValue::from_static("1"));
    }
    json_response(status, body, headers)
}

async fn maybe_told<S: JobSink>(
    sink: &S,
    automatic: &Option<String>,
    job: &JobSnapshot,
    suppress_on_504: bool,
    status: Option<u16>,
) {
    let tell = match (automatic, status) {
        (Some(_), Some(504)) if suppress_on_504 => false,
        (Some(_), _) => job.is_final() && job.state_str() != "completed",
        _ => false,
    };
    if tell {
        if let Some(k) = automatic {
            let _ = sink.told(k).await;
        }
    }
}

/// `resp_<uuid>` path segment → job id (lowercase hex uuid, regex).
fn parse_response_id(segment: &str) -> Option<String> {
    let uuid = segment.strip_prefix("resp_")?;
    let bytes = uuid.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (i, b) in bytes.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
        };
        if !ok {
            return None;
        }
    }
    Some(uuid.to_string())
}

enum LiveKind {
    Responses(ResponseSettings),
    Chat,
}

enum LivePhase {
    Check(JobSnapshot),
    Fetch(String),
    Finished,
}

struct LiveState<S> {
    sink: S,
    phase: LivePhase,
    kind: LiveKind,
    /// Durable auto key for a keyless request; a failure written into the
    /// stream starts its retry window (`Handler.hold`'s `db.told(key)`).
    automatic: Option<String>,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

fn final_live_bytes(kind: &LiveKind, job: &JobSnapshot) -> String {
    match kind {
        LiveKind::Responses(settings) => {
            if job.state_str() == "completed" {
                responses_sse(job, settings).unwrap_or_else(|p| responses_stream_error(&p.body()))
            } else {
                responses_stream_error(&failure(job).1)
            }
        }
        LiveKind::Chat => {
            if job.state_str() == "completed" {
                chat_sse(job)
            } else {
                chat_stream_error(&failure(job).1)
            }
        }
    }
}

/// Held SSE stream (implementation of `Handler.hold`): `: waiting\n` comments while the
/// job is unfinished, then the buffered completion or a stream error event.
fn live_body<S: JobSink + Clone + Send + Sync + 'static>(
    sink: S,
    initial: JobSnapshot,
    kind: LiveKind,
    automatic: Option<String>,
    permit: tokio::sync::OwnedSemaphorePermit,
    keepalive_secs: u64,
) -> Body {
    let state = LiveState {
        sink,
        phase: LivePhase::Check(initial),
        kind,
        automatic,
        _permit: Some(permit),
    };
    let stream = futures::stream::unfold(state, move |mut st: LiveState<S>| async move {
        match st.phase {
            LivePhase::Check(job) => {
                if job.is_final() {
                    let bytes = final_live_bytes(&st.kind, &job);
                    //: tell only when the stream reports a failure (not
                    // completed) for a keyless request. `handler.gone()` cannot
                    // be observed here; the body write failing is the closest
                    // signal and happens after this point.
                    if job.state_str() != "completed" {
                        if let Some(key) = &st.automatic {
                            let _ = st.sink.told(key).await;
                        }
                    }
                    st.phase = LivePhase::Finished;
                    Some((Ok::<String, std::convert::Infallible>(bytes), st))
                } else {
                    let id = job.id.clone();
                    st.phase = LivePhase::Fetch(id);
                    Some((Ok(": waiting\n".to_string()), st))
                }
            }
            LivePhase::Fetch(id) => {
                let wait = if keepalive_secs == 0 {
                    1
                } else {
                    keepalive_secs
                };
                match st.sink.get(&id, wait).await {
                    Ok(job) if job.is_final() => {
                        let bytes = final_live_bytes(&st.kind, &job);
                        if job.state_str() != "completed" {
                            if let Some(key) = &st.automatic {
                                let _ = st.sink.told(key).await;
                            }
                        }
                        st.phase = LivePhase::Finished;
                        Some((Ok(bytes), st))
                    }
                    Ok(_) => {
                        st.phase = LivePhase::Fetch(id);
                        Some((Ok(": waiting\n".to_string()), st))
                    }
                    Err(p) => {
                        let bytes = match &st.kind {
                            LiveKind::Responses(_) => responses_stream_error(&p.body()),
                            LiveKind::Chat => chat_stream_error(&p.body()),
                        };
                        st.phase = LivePhase::Finished;
                        Some((Ok(bytes), st))
                    }
                }
            }
            LivePhase::Finished => None,
        }
    });
    Body::from_stream(stream)
}

fn live_response<S: JobSink + Clone + Send + Sync + 'static>(
    st: &AppState<S>,
    job: &JobSnapshot,
    kind: LiveKind,
    automatic: Option<String>,
    headers: HeaderMap,
) -> Option<Response> {
    let permit = st.streams.clone().try_acquire_owned().ok()?;
    let mut h = headers;
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    let body = live_body(
        st.sink.clone(),
        job.clone(),
        kind,
        automatic,
        permit,
        st.opts.sse_keepalive_secs,
    );
    Some((StatusCode::OK, h, body).into_response())
}

async fn create_response<S: JobSink + Clone + Send + Sync + 'static>(
    State(st): State<AppState<S>>,
    req: Request,
) -> Result<Response, Problem> {
    if req.uri().query().is_some() {
        return Err(bad("responses_query_unsupported"));
    }
    if req.method() != axum::http::Method::POST {
        return Ok(method_not_allowed("POST", "post_only"));
    }
    let headers = req.headers().clone();
    let account = header_one(&headers, "x-worker-account");
    let consent = header_one(&headers, "x-duet-consent");
    let data = read_json_object(req, false).await?;
    let data = normalize_model(
        &data,
        &st.opts.canonical_model,
        st.opts.model_alias.as_deref(),
    );
    let parsed = parse_responses(&data)?;

    let explicit_key = header_one(&headers, "idempotency-key");
    let (key, automatic): (String, Option<String>) = match &explicit_key {
        Some(k) => {
            validate_key(k)?;
            (k.clone(), None)
        }
        None => {
            if !st.opts.keyless {
                return Err(bad("invalid_idempotency_key"));
            }
            let req_value = submit_request_value(&parsed.model, &parsed.prompt, account.as_deref());
            let identity = digest_value(&json!([req_value, parsed.settings.value()]));
            let auto_req = AutoKeyRequest {
                model: parsed.model.clone(),
                prompt: format!("Responses identity {identity}"),
                account: account.clone(),
            };
            let k = st.sink.auto_key(&auto_req).await?;
            (k.clone(), Some(k))
        }
    };

    let submit = SubmitRequest {
        idempotency_key: key.clone(),
        model: parsed.model.clone(),
        prompt: parsed.prompt.clone(),
        account: account.clone(),
        consent: consent.clone(),
    };
    let job = st.sink.submit(&submit).await?;
    let auto_for_bind = if automatic.is_some() {
        automatic.clone()
    } else {
        None
    };
    let (settings, automatic) = st
        .sink
        .bind_response(&job.id, &parsed.settings, auto_for_bind.as_deref())
        .await?;
    let extra = response_headers(&job.id);

    if settings.background && !parsed.stream {
        let resp = json_response(200, response_object(&job, &settings), extra);
        maybe_told(&st.sink, &automatic, &job, false, None).await;
        return Ok(resp);
    }
    if parsed.stream && !job.is_final() {
        if let Some(resp) = live_response(
            &st,
            &job,
            LiveKind::Responses(settings.clone()),
            automatic.clone(),
            extra.clone(),
        ) {
            return Ok(resp);
        }
        // No free hold: fall through to the bounded wait (504 if still running).
    }
    let current = st.sink.get(&job.id, st.opts.chat_wait_secs).await?;
    if current.state_str() == "completed" {
        if parsed.stream {
            return Ok(sse_response(responses_sse(&current, &settings)?, extra));
        }
        return Ok(json_response(
            200,
            response_object(&current, &settings),
            extra,
        ));
    }
    let (status, _) = failure(&current);
    let resp = failure_response(&current, extra);
    maybe_told(&st.sink, &automatic, &current, true, Some(status)).await;
    Ok(resp)
}

/// `resp_<uuid>` or `resp_<uuid>/cancel` → (job id, cancel). Implementation of
/// `RESPONSE_PATH.fullmatch` (lowercase hex uuid only).
fn parse_response_path(rest: &str) -> Option<(String, bool)> {
    let (segment, cancel) = match rest.strip_suffix("/cancel") {
        Some(s) => (s, true),
        None => (rest, false),
    };
    parse_response_id(segment).map(|id| (id, cancel))
}

/// GET retrieve / POST cancel for `/v1/responses/{rest}`. One handler mirrors
/// the `route` branch order: query check, path match, method, `_load`,
/// then cancel's body/background checks.
async fn response_subtree<S: JobSink + Clone + Send + Sync + 'static>(
    State(st): State<AppState<S>>,
    Path(rest): Path<String>,
    req: Request,
) -> Result<Response, Problem> {
    if req.uri().query().is_some() {
        return Err(bad("responses_query_unsupported"));
    }
    let (job_id, cancel) =
        parse_response_path(&rest).ok_or_else(|| Problem::new(404, "response_not_found"))?;
    let method = if cancel {
        axum::http::Method::POST
    } else {
        axum::http::Method::GET
    };
    if req.method() != method {
        return Ok(method_not_allowed(
            method.as_str(),
            "responses_method_not_allowed",
        ));
    }
    // `_load` runs before the cancel body checks: an unknown id is 404
    // even with a malformed cancel body.
    let (settings, automatic) = st.sink.load_response(&job_id).await?;
    let job = if cancel {
        let data = read_json_object(req, true).await?;
        if data.as_object().map(|m| !m.is_empty()).unwrap_or(true) {
            return Err(bad("invalid_request"));
        }
        if !settings.background {
            return Err(bad("response_not_background"));
        }
        st.sink.cancel(&job_id).await?
    } else {
        st.sink.get(&job_id, 0).await?
    };
    let resp = json_response(
        200,
        response_object(&job, &settings),
        response_headers(&job.id),
    );
    maybe_told(&st.sink, &automatic, &job, false, None).await;
    Ok(resp)
}

async fn create_chat<S: JobSink + Clone + Send + Sync + 'static>(
    State(st): State<AppState<S>>,
    req: Request,
) -> Result<Response, Problem> {
    if req.method() != axum::http::Method::POST {
        return Ok(method_not_allowed("POST", "post_only"));
    }
    let headers = req.headers().clone();
    let account = header_one(&headers, "x-worker-account");
    let data = read_json_object(req, false).await?;
    let data = normalize_model(
        &data,
        &st.opts.canonical_model,
        st.opts.model_alias.as_deref(),
    );
    let parsed = parse_chat(&data)?;

    let explicit_key = header_one(&headers, "idempotency-key");
    let (key, automatic): (String, Option<String>) = match &explicit_key {
        Some(k) => {
            validate_key(k)?;
            (k.clone(), None)
        }
        None => {
            if !st.opts.keyless {
                return Err(bad("invalid_idempotency_key"));
            }
            let auto_req = AutoKeyRequest {
                model: parsed.model.clone(),
                prompt: parsed.prompt.clone(),
                account: account.clone(),
            };
            let k = st.sink.auto_key(&auto_req).await?;
            (k.clone(), Some(k))
        }
    };

    let submit = SubmitRequest {
        idempotency_key: key.clone(),
        model: parsed.model.clone(),
        prompt: parsed.prompt.clone(),
        account: account.clone(),
        consent: None,
    };
    let job = st.sink.submit(&submit).await?;
    let extra = chat_headers(&job.id);

    if parsed.stream && !job.is_final() {
        if let Some(resp) =
            live_response(&st, &job, LiveKind::Chat, automatic.clone(), extra.clone())
        {
            return Ok(resp);
        }
    }
    let current = st.sink.get(&job.id, st.opts.chat_wait_secs).await?;
    if current.state_str() == "completed" {
        if parsed.stream {
            return Ok(sse_response(chat_sse(&current), extra));
        }
        return Ok(json_response(200, chat_completion_object(&current), extra));
    }
    // Product/OpenAI mode: pending keyed chats get 504 here, never the legacy
    // 202 job reply (that polling surface belongs to the server crate).
    let (status, _) = failure(&current);
    let resp = failure_response(&current, extra);
    maybe_told(&st.sink, &automatic, &current, true, Some(status)).await;
    Ok(resp)
}

fn build_state<S: JobSink + Clone + Send + Sync + 'static>(
    sink: S,
    mut opts: Options,
) -> AppState<S> {
    if opts.max_streams == 0 {
        opts.max_streams = duetforge_core::limits::MAX_STREAMS;
    }
    AppState {
        streams: Arc::new(tokio::sync::Semaphore::new(opts.max_streams)),
        sink,
        opts,
    }
}

/// Responses-only router (`/v1/responses*`), for composition into the
/// owner server router, which owns `/v1/chat/completions` (legacy 202
/// surface) and adds auth/host policy around everything. Integration
/// (wave 2): the server mounts this subtree; `router()` below remains
/// the standalone product surface.
pub fn responses_router<S: JobSink + Clone + Send + Sync + 'static>(
    sink: S,
    opts: Options,
) -> axum::Router {
    build_router(sink, opts, false)
}

/// Mountable OpenAI-compatible router. Auth, body-size policy above 512 KiB,
/// duplicate-header checks and the legacy `/v1/jobs` 202 reply stay with the
/// server crate; everything OpenAI-shaped lives here.
pub fn router<S: JobSink + Clone + Send + Sync + 'static>(sink: S, opts: Options) -> axum::Router {
    build_router(sink, opts, true)
}

fn build_router<S: JobSink + Clone + Send + Sync + 'static>(
    sink: S,
    opts: Options,
    include_chat: bool,
) -> axum::Router {
    let mut router = axum::Router::new()
        .route("/v1/responses", any(create_response::<S>))
        .route("/v1/responses/{*rest}", any(response_subtree::<S>));
    if include_chat {
        router = router.route("/v1/chat/completions", any(create_chat::<S>));
    }
    router.with_state(build_state(sink, opts))
}

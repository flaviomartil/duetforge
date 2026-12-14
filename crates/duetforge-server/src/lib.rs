//! duetforge-server — HTTP control plane + buffered SSE (axum 0.8).
//!
//! Behavioral implementation of `server` (+ `api_product`,
//! `chat`, `API.md`). Routes:
//!
//! | Method | Path | Notes |
//! |---|---|---|
//! | POST | `/jobs`, `/v1/jobs` | `Idempotency-Key` required; 201 fresh / 200 replay; divergent content same key → 409 |
//! | GET | `/jobs/{id}`, `/v1/jobs/{id}` | `?wait=0..=25` poll window, sole allowed query |
//! | POST | `/jobs/{id}/cancel`, `/v1/jobs/{id}/cancel` | `{}` (or empty); cancelling a *running* job suspends its account assignment in the backend |
//! | POST | `/chat`, `/chat/stream` | lenient aliases: `messages`, `prompt` or `input`; `/stream` forces streaming |
//! | POST | `/v1/chat/completions` | strict `chat.parse` semantics |
//! | GET | `/v1/health`, `/v1/models`, `/v1/models/{id}`, `/v1/capabilities` | discovery surface |
//!
//! Streaming is *buffered*: no token deltas exist the backend. A held stream
//! emits `: waiting\n` comment lines every `keepalive` (default 15s per
//! `duetforge_core::limits::SSE_KEEPALIVE_SECS`), then one completed answer
//! (role frame, content frame, finish frame, `[DONE]`), or a single
//! `data: {"error":…}` event on failure/shutdown. At most
//! `limits::MAX_STREAMS` (8) held streams; overflow falls back to the
//! non-streaming `--chat-wait` behaviour and, if still pending, 504
//! `still_running` with `X-Should-Retry: true`.
//!
//! The durable store is behind [`JobBackend`]. Sibling crates
//! (`duetforge-ledger`, `-chat`, `-responses`) are still placeholders, so this
//! crate ships [`InMemoryBackend`] implementing the same semantics for tests
//! and standalone runs; the ledger crate must implement the trait over SQLite.

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use duetforge_core::{limits, ForgeError, JobState};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;

// ---------------------------------------------------------------------------
// constants & model names

/// Canonical model id advertised by this server.
pub const MODEL: &str = "duetforge";
/// Accepted wire aliases (normalized to [`MODEL`], never change destination).
/// `api_product.normalize` in the spec maps its product alias the same way.
pub const MODEL_ALIASES: &[&str] = &["duetomation", "duet2api"];
/// Whole HTTP request body cap (`server: LIMIT`).
pub const REQUEST_MAX_BYTES: usize = 512 * 1024;
/// `chat: INTRO` — transcript envelope prepended to the canonical prompt.
pub const INTRO: &str = "Answer the final user turn of this supplied transcript.\n";
/// Default job TTL seconds (`ledger.normalize: 3600`).
pub const DEFAULT_TTL_SECS: u64 = 3600;

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Canonicalize a wire model id (case-insensitive). `None` = unknown model.
pub fn canonical_model(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    if lower == MODEL || MODEL_ALIASES.iter().any(|a| *a == lower) {
        Some(MODEL.to_string())
    } else {
        None
    }
}

/// `Idempotency-Key` format: 1..=96 chars of `[A-Za-z0-9._:-]`
/// (`ledger.submit` / HINTS `invalid_idempotency_key`).
pub fn valid_idempotency_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().count() <= 96
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// Worker account names: `[a-z0-9][a-z0-9_-]{0,31}` (`ledger.ACCOUNT_NAME`).
pub fn valid_account(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    name.chars().count() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn valid_text(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && !value.contains('\0') && value.len() <= max_bytes
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// stored job (superset of core::Job; core has no model/role/workspace/deadline)

/// Wire state strings mirror `ledger.FINAL` states exactly, including
/// `expired`, which `duetforge_core::JobState` has no variant for (mapped to
/// `Failed` in [`StoredJob::to_core_job`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredState {
    Queued,
    Reserved,
    Running,
    Completed,
    Failed,
    Uncertain,
    Cancelled,
    Expired,
    QuotaExhausted,
    LoginRequired,
}

impl StoredState {
    pub fn wire(self) -> &'static str {
        match self {
            StoredState::Queued => "queued",
            StoredState::Reserved => "offered",
            StoredState::Running => "running",
            StoredState::Completed => "completed",
            StoredState::Failed => "failed",
            StoredState::Uncertain => "uncertain",
            StoredState::Cancelled => "cancelled",
            StoredState::Expired => "expired",
            StoredState::QuotaExhausted => "quota_exhausted",
            StoredState::LoginRequired => "login_required",
        }
    }
    /// `FINAL`.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            StoredState::Completed
                | StoredState::Failed
                | StoredState::Uncertain
                | StoredState::Cancelled
                | StoredState::Expired
                | StoredState::QuotaExhausted
                | StoredState::LoginRequired
        )
    }
    pub fn is_open(self) -> bool {
        matches!(
            self,
            StoredState::Queued | StoredState::Reserved | StoredState::Running
        )
    }
    /// `uncertain|quota_exhausted|login_required` suspend the account assignment.
    pub fn suspends_assignment(self) -> bool {
        matches!(
            self,
            StoredState::Uncertain | StoredState::QuotaExhausted | StoredState::LoginRequired
        )
    }
    pub fn to_core(self) -> JobState {
        match self {
            StoredState::Queued => JobState::Pending,
            StoredState::Reserved => JobState::Reserved,
            StoredState::Running => JobState::Running,
            StoredState::Completed => JobState::Done,
            StoredState::Cancelled => JobState::Cancelled,
            StoredState::Uncertain => JobState::Uncertain,
            StoredState::QuotaExhausted => JobState::QuotaExhausted,
            StoredState::LoginRequired => JobState::LoginRequired,
            // No Expired variant in core; Failed is the nearest core state.
            StoredState::Failed | StoredState::Expired => JobState::Failed,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredJob {
    pub id: String,
    pub model: String,
    pub role: String,
    pub workspace: String,
    pub transport: String,
    pub account: Option<String>,
    pub state: StoredState,
    /// Canonical prompt input. Never serialized in the public view.
    pub input: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub deadline: i64,
    pub accepted_at: Option<i64>,
    pub ended_at: Option<i64>,
    /// Normalized-fields fingerprint (`digest(list(fields))`).
    pub fingerprint: String,
}

impl StoredJob {
    pub fn is_final(&self) -> bool {
        self.state.is_final()
    }

    /// `ledger.public(row)`.
    pub fn public_view(&self) -> Value {
        let mut view = Map::new();
        let mut put = |k: &str, v: Value| {
            view.insert(k.to_string(), v);
        };
        put("id", Value::String(self.id.clone()));
        put("model", Value::String(self.model.clone()));
        put("role", Value::String(self.role.clone()));
        put("transport", Value::String(self.transport.clone()));
        put("workspace", Value::String(self.workspace.clone()));
        put("state", Value::String(self.state.wire().to_string()));
        put("created_at", Value::Number(self.created_at.into()));
        put("deadline", Value::Number(self.deadline.into()));
        put(
            "accepted_at",
            self.accepted_at.map(Value::from).unwrap_or(Value::Null),
        );
        put(
            "ended_at",
            self.ended_at.map(Value::from).unwrap_or(Value::Null),
        );
        if self.account.is_some()
            || self.state == StoredState::Reserved
            || self.accepted_at.is_some()
        {
            put(
                "account",
                Value::String(
                    self.account
                        .clone()
                        .unwrap_or_else(|| "default".to_string()),
                ),
            );
        }
        put("dispatch_started", Value::Bool(self.accepted_at.is_some()));
        if let Some(output) = &self.answer {
            put("output", Value::String(output.clone()));
        }
        Value::Object(view)
    }

    pub fn to_core_job(&self) -> duetforge_core::Job {
        duetforge_core::Job {
            id: self.id.clone(),
            content_hash: self.fingerprint.clone(),
            idempotency_key: None,
            account: self
                .account
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            state: self.state.to_core(),
            input: self.input.clone(),
            answer: self.answer.clone(),
            error: self.error.clone(),
            created_at: self.created_at,
            updated_at: self.ended_at.unwrap_or(self.created_at),
            reserve_expiry: None,
        }
    }
}

/// One validated submission. `fingerprint` is computed by the server from the
/// normalized fields, so key-order/whitespace in the raw body cannot diverge.
#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub idempotency_key: String,
    pub fingerprint: String,
    pub model: String,
    pub role: String,
    pub prompt: String,
    pub ttl_seconds: u64,
    pub workspace: String,
    pub account: Option<String>,
}

fn fingerprint_of(req_fields: &[Value]) -> String {
    let canonical = serde_json::to_string(&Value::Array(req_fields.to_vec()))
        .unwrap_or_else(|_| "[]".to_string());
    duetforge_core::content_hash(canonical.as_bytes())
}

// ---------------------------------------------------------------------------
// backend trait (ledger/chat crates implement this over SQLite)

/// Synchronous store contract. Handlers poll [`JobBackend::get`] while waiting
/// (rusqlite is synchronous too; polling slices mirror `WAIT_SLICE`
/// bounded waits). Implementations must enforce, in `submit`: key format,
/// same-key different-fingerprint → [`ForgeError::ContentConflict`], and
/// `limits::MAX_OPEN_JOBS` open jobs → [`ForgeError::TooManyOpenJobs`].
/// `cancel` of a running job and `finish` into a suspending state must suspend
/// the job's account assignment (`_worker_hold(..., "uncertain")` on
/// cancel-while-running; report-time holds for the three PAUSES states).
pub trait JobBackend: Send + Sync {
    fn submit(&self, req: &SubmitRequest) -> Result<(StoredJob, bool), ForgeError>;
    fn get(&self, job_id: &str) -> Result<StoredJob, ForgeError>;
    fn cancel(&self, job_id: &str) -> Result<StoredJob, ForgeError>;
    /// Worker report path: record `state` (+ output for completed).
    fn finish(
        &self,
        job_id: &str,
        state: StoredState,
        output: Option<String>,
    ) -> Result<StoredJob, ForgeError>;
    /// Keyless-chat association: same canonical request joins/replays per the
    /// 10-minute result and 60-second failure windows.
    fn auto_key(&self, fingerprint: &str) -> Result<String, ForgeError>;
    /// Record that a keyless failure was actually returned to a client.
    /// Starts the 60 s failure-repeat window. Default: no-op.
    fn mark_told(&self, _key: &str) {}
    fn account_names(&self) -> Vec<String> {
        vec!["default".to_string()]
    }
    /// All stored jobs, oldest first (list route / quota accounting).
    /// Default: empty (backends that cannot enumerate).
    fn list_jobs(&self) -> Vec<StoredJob> {
        Vec::new()
    }
    /// Hold an account's assignment (`manual` via the owner API, or a
    /// provider stop reason). Default: no-op.
    fn suspend_account(&self, _account: &str, _reason: &str) -> Result<(), ForgeError> {
        Ok(())
    }
    /// Explicitly clear an account hold after operator reconciliation.
    /// Default: no-op.
    fn resume_account(&self, _account: &str) -> Result<(), ForgeError> {
        Ok(())
    }
    /// Current hold reason for an account, if held.
    fn account_suspended_reason(&self, _account: &str) -> Option<String> {
        None
    }
    /// Dispatches (accepted assignments) in the rolling 5h cap window.
    fn dispatch_count_5h(&self, _account: &str) -> i64 {
        0
    }
    /// Server is stopping; wake any backend-side waiters. Default: no-op.
    fn halt(&self) {}
}

impl<T: JobBackend + ?Sized> JobBackend for Arc<T> {
    fn submit(&self, req: &SubmitRequest) -> Result<(StoredJob, bool), ForgeError> {
        (**self).submit(req)
    }
    fn get(&self, job_id: &str) -> Result<StoredJob, ForgeError> {
        (**self).get(job_id)
    }
    fn cancel(&self, job_id: &str) -> Result<StoredJob, ForgeError> {
        (**self).cancel(job_id)
    }
    fn finish(
        &self,
        job_id: &str,
        state: StoredState,
        output: Option<String>,
    ) -> Result<StoredJob, ForgeError> {
        (**self).finish(job_id, state, output)
    }
    fn auto_key(&self, fingerprint: &str) -> Result<String, ForgeError> {
        (**self).auto_key(fingerprint)
    }
    fn mark_told(&self, key: &str) {
        (**self).mark_told(key)
    }
    fn account_names(&self) -> Vec<String> {
        (**self).account_names()
    }
    fn list_jobs(&self) -> Vec<StoredJob> {
        (**self).list_jobs()
    }
    fn suspend_account(&self, account: &str, reason: &str) -> Result<(), ForgeError> {
        (**self).suspend_account(account, reason)
    }
    fn resume_account(&self, account: &str) -> Result<(), ForgeError> {
        (**self).resume_account(account)
    }
    fn account_suspended_reason(&self, account: &str) -> Option<String> {
        (**self).account_suspended_reason(account)
    }
    fn dispatch_count_5h(&self, account: &str) -> i64 {
        (**self).dispatch_count_5h(account)
    }
    fn halt(&self) {
        (**self).halt()
    }
}

// ---------------------------------------------------------------------------
// in-memory backend

struct AutoRec {
    key: String,
    used_at: i64,
    told_at: Option<i64>,
}

struct MemInner {
    jobs: HashMap<String, StoredJob>,
    by_key: HashMap<String, String>,
    auto: HashMap<String, AutoRec>,
    suspended: HashMap<String, String>,
}

/// Thread-safe in-memory [`JobBackend`] with the ledger semantics for
/// submit/get/cancel/finish/auto-key. Used by tests and standalone serving;
/// durable deployments use the ledger crate's implementation.
pub struct InMemoryBackend {
    inner: Mutex<MemInner>,
    accounts: Vec<String>,
    transport: String,
}

impl Default for InMemoryBackend {
    fn default() -> Self {
        Self::new(vec!["default".to_string()])
    }
}

impl InMemoryBackend {
    pub fn new(accounts: Vec<String>) -> Self {
        InMemoryBackend {
            inner: Mutex::new(MemInner {
                jobs: HashMap::new(),
                by_key: HashMap::new(),
                auto: HashMap::new(),
                suspended: HashMap::new(),
            }),
            accounts,
            transport: "connector".to_string(),
        }
    }

    pub fn with_transport(mut self, transport: impl Into<String>) -> Self {
        self.transport = transport.into();
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// All stored jobs, oldest first. Worker/test driving helper.
    pub fn list(&self) -> Vec<StoredJob> {
        let inner = self.lock();
        let mut jobs: Vec<StoredJob> = inner.jobs.values().cloned().collect();
        jobs.sort_by(|a, b| (a.created_at, a.id.clone()).cmp(&(b.created_at, b.id.clone())));
        jobs
    }

    pub fn complete(&self, job_id: &str, output: &str) -> Result<StoredJob, ForgeError> {
        self.finish(job_id, StoredState::Completed, Some(output.to_string()))
    }

    pub fn fail(&self, job_id: &str, error: &str) -> Result<StoredJob, ForgeError> {
        let job = self.finish(job_id, StoredState::Failed, None)?;
        let mut inner = self.lock();
        if let Some(stored) = inner.jobs.get_mut(job_id) {
            stored.error = Some(error.to_string());
        }
        Ok(job)
    }

    /// Test/worker-simulation state transition (e.g. mark running so a cancel
    /// exercises the suspend path). Final returns the stored job unchanged.
    pub fn set_state(&self, job_id: &str, state: StoredState) -> Result<StoredJob, ForgeError> {
        let mut inner = self.lock();
        let (account, is_final) = match inner.jobs.get(job_id) {
            Some(j) => (j.account.clone(), j.is_final()),
            None => return Err(ForgeError::NotFound(job_id.to_string())),
        };
        if !is_final && state.suspends_assignment() {
            inner.suspended.insert(
                account.unwrap_or_else(|| "default".into()),
                state.wire().to_string(),
            );
        }
        let job = inner
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| ForgeError::NotFound(job_id.to_string()))?;
        if !is_final {
            job.state = state;
            if state == StoredState::Running && job.accepted_at.is_none() {
                job.accepted_at = Some(now_secs());
            }
        }
        Ok(job.clone())
    }

    pub fn mark_running(&self, job_id: &str) -> Result<StoredJob, ForgeError> {
        self.set_state(job_id, StoredState::Running)
    }

    pub fn is_suspended(&self, account: &str) -> bool {
        self.lock().suspended.contains_key(account)
    }

    pub fn suspended_accounts(&self) -> Vec<String> {
        let mut v: Vec<String> = self.lock().suspended.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn resume_account(&self, account: &str) {
        self.lock().suspended.remove(account);
    }
}

impl JobBackend for InMemoryBackend {
    fn submit(&self, req: &SubmitRequest) -> Result<(StoredJob, bool), ForgeError> {
        if !valid_idempotency_key(&req.idempotency_key) {
            return Err(ForgeError::Other("invalid_idempotency_key".to_string()));
        }
        if req.prompt.len() > limits::INPUT_MAX_BYTES {
            return Err(ForgeError::InputTooLarge {
                limit: limits::INPUT_MAX_BYTES,
                got: req.prompt.len(),
            });
        }
        let mut inner = self.lock();
        if let Some(existing_id) = inner.by_key.get(&req.idempotency_key) {
            let existing = inner
                .jobs
                .get(existing_id)
                .ok_or_else(|| ForgeError::NotFound(existing_id.clone()))?;
            if existing.fingerprint != req.fingerprint {
                return Err(ForgeError::ContentConflict);
            }
            return Ok((existing.clone(), false));
        }
        let open = inner.jobs.values().filter(|j| j.state.is_open()).count();
        if open >= limits::MAX_OPEN_JOBS {
            return Err(ForgeError::TooManyOpenJobs {
                max: limits::MAX_OPEN_JOBS,
            });
        }
        let now = now_secs();
        let job = StoredJob {
            id: uuid::Uuid::new_v4().to_string(),
            model: req.model.clone(),
            role: req.role.clone(),
            workspace: req.workspace.clone(),
            transport: self.transport.clone(),
            account: req.account.clone(),
            state: StoredState::Queued,
            input: req.prompt.clone(),
            answer: None,
            error: None,
            created_at: now,
            deadline: now + req.ttl_seconds as i64,
            accepted_at: None,
            ended_at: None,
            fingerprint: req.fingerprint.clone(),
        };
        inner
            .by_key
            .insert(req.idempotency_key.clone(), job.id.clone());
        inner.jobs.insert(job.id.clone(), job.clone());
        Ok((job, true))
    }

    fn get(&self, job_id: &str) -> Result<StoredJob, ForgeError> {
        self.lock()
            .jobs
            .get(job_id)
            .cloned()
            .ok_or_else(|| ForgeError::NotFound(job_id.to_string()))
    }

    fn cancel(&self, job_id: &str) -> Result<StoredJob, ForgeError> {
        let mut inner = self.lock();
        let (account, was_running, is_final) = match inner.jobs.get(job_id) {
            Some(j) => (
                j.account.clone(),
                j.state == StoredState::Running,
                j.is_final(),
            ),
            None => return Err(ForgeError::NotFound(job_id.to_string())),
        };
        // Cancel while running: the remote outcome is unknown, so the
        // account's assignment is suspended (ledger.cancel).
        if !is_final && was_running {
            inner.suspended.insert(
                account.unwrap_or_else(|| "default".into()),
                "uncertain".into(),
            );
        }
        let job = inner
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| ForgeError::NotFound(job_id.to_string()))?;
        if !job.is_final() {
            job.state = StoredState::Cancelled;
            job.ended_at = Some(now_secs());
            job.answer = None;
        }
        Ok(job.clone())
    }

    fn finish(
        &self,
        job_id: &str,
        state: StoredState,
        output: Option<String>,
    ) -> Result<StoredJob, ForgeError> {
        if state == StoredState::Completed {
            if let Some(out) = &output {
                if out.len() > limits::ANSWER_MAX_BYTES {
                    return Err(ForgeError::AnswerTooLarge {
                        limit: limits::ANSWER_MAX_BYTES,
                        got: out.len(),
                    });
                }
            }
        }
        let mut inner = self.lock();
        let (account, is_final) = match inner.jobs.get(job_id) {
            Some(j) => (j.account.clone(), j.is_final()),
            None => return Err(ForgeError::NotFound(job_id.to_string())),
        };
        if is_final {
            let job = inner
                .jobs
                .get(job_id)
                .ok_or_else(|| ForgeError::NotFound(job_id.to_string()))?;
            return Ok(job.clone());
        }
        if state.suspends_assignment() {
            inner.suspended.insert(
                account.unwrap_or_else(|| "default".into()),
                state.wire().to_string(),
            );
        }
        let job = inner
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| ForgeError::NotFound(job_id.to_string()))?;
        job.state = state;
        job.answer = if state == StoredState::Completed {
            output
        } else {
            None
        };
        job.ended_at = Some(now_secs());
        Ok(job.clone())
    }

    fn auto_key(&self, fingerprint: &str) -> Result<String, ForgeError> {
        let now = now_secs();
        let mut inner = self.lock();
        if let Some(rec) = inner.auto.get(fingerprint) {
            let job = inner.by_key.get(&rec.key).and_then(|id| inner.jobs.get(id));
            let keep = match job {
                None => true, // unfinished submit under way, or no job yet
                Some(j) if !j.is_final() => true,
                Some(j) => {
                    let failed = j.state != StoredState::Completed;
                    if failed {
                        match rec.told_at {
                            None => true,
                            Some(told) => now - told < limits::FAILURE_CACHE_SECS as i64,
                        }
                    } else {
                        match j.ended_at {
                            Some(ended) => now - ended < limits::RESULT_CACHE_SECS as i64,
                            None => true,
                        }
                    }
                }
            };
            if keep {
                let key = rec.key.clone();
                if let Some(rec) = inner.auto.get_mut(fingerprint) {
                    rec.used_at = now;
                }
                return Ok(key);
            }
        }
        // Forget keys unused past the GC horizon whose job is no longer open.
        let cutoff = now - limits::LEDGER_GC_SECS as i64;
        let stale: Vec<String> = inner
            .auto
            .iter()
            .filter(|(_, rec)| {
                rec.used_at < cutoff
                    && !inner
                        .by_key
                        .get(&rec.key)
                        .and_then(|id| inner.jobs.get(id))
                        .map(|j| j.state.is_open())
                        .unwrap_or(false)
            })
            .map(|(base, _)| base.clone())
            .collect();
        for base in stale {
            inner.auto.remove(&base);
        }
        let key = format!("auto.{}", uuid::Uuid::new_v4().simple());
        inner.auto.insert(
            fingerprint.to_string(),
            AutoRec {
                key: key.clone(),
                used_at: now,
                told_at: None,
            },
        );
        Ok(key)
    }

    fn mark_told(&self, key: &str) {
        let now = now_secs();
        let mut inner = self.lock();
        for rec in inner.auto.values_mut() {
            if rec.key == key {
                rec.used_at = rec.used_at.max(now);
                rec.told_at = Some(match rec.told_at {
                    Some(t) => t.min(now),
                    None => now,
                });
            }
        }
    }

    fn account_names(&self) -> Vec<String> {
        self.accounts.clone()
    }

    fn list_jobs(&self) -> Vec<StoredJob> {
        self.list()
    }

    fn suspend_account(&self, account: &str, reason: &str) -> Result<(), ForgeError> {
        // A manual hold survives provider stops (`_hold_account`).
        let mut inner = self.lock();
        let keep_manual = reason != "manual"
            && inner.suspended.get(account).map(|r| r.as_str()) == Some("manual");
        if !keep_manual {
            inner
                .suspended
                .insert(account.to_string(), reason.to_string());
        }
        Ok(())
    }

    fn resume_account(&self, account: &str) -> Result<(), ForgeError> {
        self.lock().suspended.remove(account);
        Ok(())
    }

    fn account_suspended_reason(&self, account: &str) -> Option<String> {
        self.lock().suspended.get(account).cloned()
    }

    fn dispatch_count_5h(&self, account: &str) -> i64 {
        let since = now_secs() - limits::DUET_CAP_WINDOW_HOURS * 3600;
        self.lock()
            .jobs
            .values()
            .filter(|j| {
                j.account.as_deref().unwrap_or("default") == account
                    && j.accepted_at.is_some_and(|t| t > since)
            })
            .count() as i64
    }
}

// ---------------------------------------------------------------------------
// config & app state

#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// When set, every route requires `Authorization: Bearer <owner_key>`.
    pub owner_key: Option<String>,
    /// Non-streaming wait before 504 (`--chat-wait`, 0..=600).
    pub chat_wait_secs: u64,
    /// SSE `: waiting` comment interval (default 15s).
    pub keepalive: Duration,
    /// Max simultaneously held SSE streams (default 8).
    pub max_streams: usize,
    /// Accept chat without `Idempotency-Key` (auto-key join/replay).
    pub keyless_chat: bool,
    /// Legacy `server serve` behaviour: keyed non-streaming chat still
    /// pending after the wait returns 202 + job instead of 504. Default off
    /// (2api / API.md semantics, which the task specifies).
    pub legacy_pending_202: bool,
    /// Backend polling slice while waiting on a job.
    pub poll_interval: Duration,
    /// When non-empty, `Host` must be in this list (case-insensitive).
    pub allowed_hosts: Vec<String>,
    pub transport: String,
    /// Per-account rolling-5h dispatch cap (`--account-cap`); `None` = unlimited.
    pub account_cap: Option<u32>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            owner_key: None,
            chat_wait_secs: limits::DEFAULT_CHAT_WAIT_SECS,
            keepalive: Duration::from_secs(limits::SSE_KEEPALIVE_SECS),
            max_streams: limits::MAX_STREAMS,
            keyless_chat: false,
            legacy_pending_202: false,
            poll_interval: Duration::from_millis(50),
            allowed_hosts: Vec::new(),
            transport: "connector".to_string(),
            account_cap: None,
        }
    }
}

impl ServerConfig {
    pub fn validate(&self) -> Result<(), ForgeError> {
        if self.chat_wait_secs > 600 {
            return Err(ForgeError::Other(
                "chat_wait must be a whole number from 0 to 600".to_string(),
            ));
        }
        if self.keepalive.is_zero() {
            return Err(ForgeError::Other("keepalive must be positive".to_string()));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct AppState {
    backend: Arc<dyn JobBackend>,
    config: ServerConfig,
    stopping: Arc<AtomicBool>,
    streams: Arc<Semaphore>,
}

impl AppState {
    pub fn new(backend: Arc<dyn JobBackend>, config: ServerConfig) -> Result<AppState, ForgeError> {
        config.validate()?;
        let max_streams = config.max_streams;
        Ok(AppState {
            backend,
            config,
            stopping: Arc::new(AtomicBool::new(false)),
            streams: Arc::new(Semaphore::new(max_streams)),
        })
    }

    pub fn backend(&self) -> &Arc<dyn JobBackend> {
        &self.backend
    }
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
    /// Held-stream semaphore (exposed for tests/ops: permit accounting).
    pub fn stream_semaphore(&self) -> &Arc<Semaphore> {
        &self.streams
    }
    /// Begin shutdown: held streams emit a final `still_running` error event,
    /// waiters return with the stored state (`Ledger.halt` + drain).
    pub fn begin_shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.backend.halt();
    }
    /// Wait until every held-stream permit is back, up to `timeout`.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        loop {
            if self.streams.available_permits() >= self.config.max_streams {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            tokio::time::sleep(self.config.poll_interval.min(Duration::from_millis(10))).await;
        }
    }
}

// ---------------------------------------------------------------------------
// error envelope (error_body + HINTS subset)

fn hint(code: &str) -> String {
    let text = match code {
        "unauthorized" => {
            "Use the owner key as a Bearer token on this port."
        }
        "invalid_browser_binding" => {
            "Use the dedicated browser profile created by the entry point."
        }
        "browser_account_unsupported" => {
            "Use a browser account listed by GET /v1/accounts or register it with setup."
        }
        "invalid_account" => {
            "Use a worker account from GET /v1/accounts with 1 to 32 lowercase ID characters."
        }
        "unknown_account" => "Check the active accounts with GET /v1/accounts.",
        "accounts_paused" => {
            "Each worker account is held. Inspect GET /v1/accounts before resuming one."
        }
        "account_dispatch_cap" => {
            "This account reached its local five-hour dispatch cap. Wait for the window."
        }
        "invalid_idempotency_key" => {
            "Send Idempotency-Key with 1 to 96 characters from a-z, A-Z, 0-9 and ._:-."
        }
        "idempotency_conflict" => {
            "This key already holds a different request. Use a new key for a new request."
        }
        "invalid_model_or_role" => "Use model duetforge and role worker, reviewer or researcher.",
        "invalid_prompt" => "Send a non-empty prompt of at most 32768 UTF-8 bytes.",
        "context_length_exceeded" => {
            "The transcript exceeds 32768 UTF-8 bytes. Shorten or summarize it."
        }
        "still_running" => {
            "The job is not finished. Send the same request again to keep waiting for it."
        }
        "tools_unsupported" => "Text only. Remove tools and tool_choice.",
        "text_messages_only" => {
            "Send text messages with the role system, developer, user or assistant."
        }
        "invalid_stream_options" => {
            "Send stream_options only with stream=true, as an object with include_usage."
        }
        "response_format_unsupported" => {
            "Text only. Remove response_format or set its type to text."
        }
        "unsupported_chat_fields" => {
            "Send model, messages, stream and the controls that GET /v1/capabilities lists."
        }
        "queue_full" => "Wait for unfinished jobs to end.",
        "job_not_found" => "Use the id returned when the job was created.",
        "manual" => "Dispatch is paused. Resume it when you are ready.",
        "uncertain" => {
            "A delivery could not be confirmed. Check the app for the earlier job, then resume dispatch."
        }
        "quota_exhausted" => {
            "The provider reported its limit. Check the account, then resume dispatch."
        }
        "login_required" => "Sign in to the app again, then resume dispatch.",
        "local_dispatch_cap" => {
            "The local five-hour dispatch cap is reached. Wait, or restart with a higher cap."
        }
        "failed" | "cancelled" | "expired" => {
            "The job ended without an answer. Nothing is sent again on its own. \
             Use a new key to try again; a request without a key may try again after a minute."
        }
        "invalid_request" => {
            "A field is missing, unknown or of the wrong type. Compare the request with the README example for this path."
        }
        "invalid_messages" => "Send messages as a list of 1 to 128 items.",
        "invalid_message_content" => {
            "Each message needs non-empty text content without NUL characters."
        }
        "last_user_message_required" => "The last message must have the role user.",
        "invalid_ttl" => "ttl_seconds must be a whole number from 5 to 86400.",
        "invalid_workspace" => "workspace must be none, read, write or exec.",
        "unknown_model" => "Use model duetforge.",
        "invalid_wait" => {
            "The only query on this path is wait, a whole number from 0 to 25 seconds."
        }
        "not_found" => "No such path on this listener.",
        "json_only" => "Send Content-Type: application/json.",
        "oversize" => "Send a non-empty body of at most 512 KiB.",
        "malformed_json" => {
            "The body must be one JSON object without duplicate keys or non-finite numbers."
        }
        "browser_origin_forbidden" => {
            "Requests from a browser page are refused. Call the server from a local program, without an Origin header."
        }
        "invalid_host" => "Address the server as 127.0.0.1 with its port.",
        "invalid_output" => "A completed report needs non-empty output of at most 65536 UTF-8 bytes.",
        "internal_error" => "Check stored state.",
        _ => return code.replace('_', " "),
    };
    text.to_string()
}

fn error_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        _ if status >= 500 => "api_error",
        _ => "invalid_request_error",
    }
}

pub fn error_body(status: u16, code: &str, extra: &[(&str, Value)]) -> Value {
    let mut inner = Map::new();
    inner.insert("code".to_string(), Value::String(code.to_string()));
    inner.insert(
        "type".to_string(),
        Value::String(error_type(status).to_string()),
    );
    inner.insert("message".to_string(), Value::String(hint(code)));
    for (k, v) in extra {
        inner.insert(k.to_string(), v.clone());
    }
    let mut outer = Map::new();
    outer.insert("error".to_string(), Value::Object(inner));
    Value::Object(outer)
}

/// Build a JSON error response with `send()` header rules:
/// `X-Should-Retry: false` on >=400 (and 202), `WWW-Authenticate: Bearer` on 401.
fn error_response(
    status: u16,
    code: &str,
    extra: &[(&str, Value)],
    headers: &[(&str, &str)],
) -> Response {
    let mut map = HeaderMap::new();
    map.insert("Cache-Control", HeaderValue::from_static("no-store"));
    if status >= 400 {
        map.insert("X-Should-Retry", HeaderValue::from_static("false"));
    }
    if status == 401 {
        map.insert("WWW-Authenticate", HeaderValue::from_static("Bearer"));
    }
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            axum::http::header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(n, v);
        }
    }
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status_code, map, Json(error_body(status, code, extra))).into_response()
}

/// ForgeError → HTTP via `duetforge_core::status::of` (core maps
/// `ContentConflict` to 409 since integration; parity). `code_hint`
/// overrides the wire code where the endpoint names it differently
/// (e.g. prompt-too-large is `invalid_prompt` for jobs).
fn forge_error_response(err: &ForgeError, code_hint: Option<&str>) -> Response {
    // Backend-internal codes that are really client errors keep their identity
    // (defense in depth; handlers pre-validate).
    if let ForgeError::Other(msg) = err {
        if msg == "invalid_idempotency_key" {
            return error_response(400, "invalid_idempotency_key", &[], &[]);
        }
        // Ledger-backed backends surface paused/unknown accounts as Other
        // strings; keep their wire codes instead of 500.
        if msg == "accounts_paused" {
            return error_response(403, "accounts_paused", &[], &[]);
        }
        if msg == "unknown_account" {
            return error_response(404, "unknown_account", &[], &[]);
        }
    }
    let code = match err {
        ForgeError::ContentConflict => "idempotency_conflict",
        ForgeError::InputTooLarge { .. } => code_hint.unwrap_or("invalid_prompt"),
        ForgeError::AnswerTooLarge { .. } => "invalid_output",
        ForgeError::TooManyOpenJobs { .. } => "queue_full",
        ForgeError::NotFound(_) => "job_not_found",
        ForgeError::StillRunning => "still_running",
        ForgeError::StreamLimit { .. } => "stream_limit",
        ForgeError::QuotaExhausted => "quota_exhausted",
        ForgeError::LoginRequired => "login_required",
        ForgeError::Ledger(_) | ForgeError::Other(_) => "internal_error",
    };
    // HTTP status comes from core (ContentConflict → 409 there since
    // integration; the explicit branch is kept as defense in depth).
    let status = if matches!(err, ForgeError::ContentConflict) {
        409u16
    } else {
        duetforge_core::status::of(err)
    };
    error_response(status, code, &[], &[])
}

/// `failure(job)`: (status, body) for a chat job with no answer.
pub fn failure_for(job: &StoredJob) -> (u16, Value) {
    if !job.is_final() {
        return (
            504,
            error_body(
                504,
                "still_running",
                &[("job_id", Value::String(job.id.clone()))],
            ),
        );
    }
    let code_str = job.state.wire();
    let status = match job.state {
        StoredState::QuotaExhausted => 429,
        StoredState::Cancelled => 409,
        _ => 502,
    };
    (
        status,
        error_body(
            status,
            code_str,
            &[("job_id", Value::String(job.id.clone()))],
        ),
    )
}

fn failure_response(job: &StoredJob, headers: &[(&str, String)]) -> Response {
    let (status, body) = failure_for(job);
    let mut map = HeaderMap::new();
    map.insert("Cache-Control", HeaderValue::from_static("no-store"));
    if status == 504 {
        map.insert("X-Should-Retry", HeaderValue::from_static("true"));
        map.insert("Retry-After", HeaderValue::from_static("1"));
    } else if status >= 400 {
        map.insert("X-Should-Retry", HeaderValue::from_static("false"));
    }
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            axum::http::header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(n, v);
        }
    }
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status_code, map, Json(body)).into_response()
}

// ---------------------------------------------------------------------------
// request helpers

fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if headers.contains_key("Origin") {
        return Err(error_response(403, "browser_origin_forbidden", &[], &[]));
    }
    if !state.config.allowed_hosts.is_empty() {
        let host = headers
            .get("Host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        if !state
            .config
            .allowed_hosts
            .iter()
            .any(|h| h.to_lowercase() == host)
        {
            return Err(error_response(403, "invalid_host", &[], &[]));
        }
    }
    if let Some(expected) = &state.config.owner_key {
        let auth = headers.get("Authorization").and_then(|v| v.to_str().ok());
        let ok = matches!(auth, Some(a) if a.is_ascii() && a.strip_prefix("Bearer ").map(|t| t == expected.as_str()).unwrap_or(false));
        if !ok {
            return Err(error_response(401, "unauthorized", &[], &[]));
        }
    }
    Ok(())
}

fn json_content_type_ok(headers: &HeaderMap) -> bool {
    // Present-but-wrong is 415 (). Absent is tolerated (tower/no-header
    // clients); documented divergence from `read_object`.
    match headers.get("Content-Type") {
        None => true,
        Some(v) => {
            let s = v.to_str().unwrap_or("");
            s.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        }
    }
}

/// Parse a POST body that must be one JSON object. Empty → 413 (
/// `0 < size` check), >512 KiB → 413, bad JSON → 400 malformed, non-object → 400.
fn parse_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    if body.is_empty() || body.len() > REQUEST_MAX_BYTES {
        return Err(error_response(413, "oversize", &[], &[]));
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Err(error_response(400, "malformed_json", &[], &[])),
    };
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(error_response(400, "invalid_request", &[], &[])),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Idempotency-Key: header wins; body field is the fallback (stripped by caller).
fn resolve_key(headers: &HeaderMap, body: &mut Map<String, Value>) -> Option<String> {
    if let Some(k) = header_str(headers, "Idempotency-Key") {
        body.remove("idempotency_key");
        body.remove("idempotencyKey");
        return Some(k.to_string());
    }
    if let Some(Value::String(s)) = body.remove("idempotency_key") {
        body.remove("idempotencyKey");
        return Some(s);
    }
    if let Some(Value::String(s)) = body.remove("idempotencyKey") {
        return Some(s);
    }
    None
}

fn job_headers(job_id: &str) -> Vec<(&'static str, String)> {
    vec![
        ("X-Job-Id", job_id.to_string()),
        ("Location", format!("/v1/jobs/{job_id}")),
    ]
}

async fn wait_final(
    state: &AppState,
    job_id: &str,
    timeout: Duration,
) -> Result<StoredJob, ForgeError> {
    let start = Instant::now();
    loop {
        let job = state.backend.get(job_id)?;
        if job.is_final() || state.is_stopping() {
            return Ok(job);
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return Ok(job);
        }
        let remaining = timeout - elapsed;
        tokio::time::sleep(state.config.poll_interval.min(remaining)).await;
    }
}

// ---------------------------------------------------------------------------
// POST /jobs

async fn post_job(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if !json_content_type_ok(&headers) {
        return error_response(415, "json_only", &[], &[]);
    }
    let mut map = match parse_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let key = resolve_key(&headers, &mut map);
    let allowed = [
        "model",
        "role",
        "prompt",
        "ttl_seconds",
        "workspace",
        "account",
    ];
    if map.keys().any(|k| !allowed.contains(&k.as_str())) {
        return error_response(400, "invalid_request", &[], &[]);
    }
    // model (absent → canonical default; lenient superset of, noted)
    let model = match map.get("model") {
        None => MODEL.to_string(),
        Some(Value::String(s)) => match canonical_model(s) {
            Some(m) => m,
            None => return error_response(400, "invalid_model_or_role", &[], &[]),
        },
        Some(_) => return error_response(400, "invalid_model_or_role", &[], &[]),
    };
    let role = match map.get("role") {
        None => "worker".to_string(),
        Some(Value::String(s)) if ["worker", "reviewer", "researcher"].contains(&s.as_str()) => {
            s.clone()
        }
        Some(_) => return error_response(400, "invalid_model_or_role", &[], &[]),
    };
    let prompt = match map.get("prompt") {
        Some(Value::String(s)) if valid_text(s, limits::INPUT_MAX_BYTES) => s.clone(),
        Some(Value::String(s)) if s.len() > limits::INPUT_MAX_BYTES => {
            return forge_error_response(
                &ForgeError::InputTooLarge {
                    limit: limits::INPUT_MAX_BYTES,
                    got: s.len(),
                },
                Some("invalid_prompt"),
            );
        }
        _ => return error_response(400, "invalid_prompt", &[], &[]),
    };
    let ttl: u64 = match map.get("ttl_seconds") {
        None => DEFAULT_TTL_SECS,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if (limits::WINDOW_MIN_SECS..=limits::WINDOW_MAX_SECS).contains(&v) => v,
            _ => return error_response(400, "invalid_ttl", &[], &[]),
        },
        Some(_) => return error_response(400, "invalid_ttl", &[], &[]),
    };
    let workspace = match map.get("workspace") {
        None => "none".to_string(),
        Some(Value::String(s)) if ["none", "read", "write", "exec"].contains(&s.as_str()) => {
            s.clone()
        }
        _ => return error_response(400, "invalid_workspace", &[], &[]),
    };
    let account: Option<String> = match map.get("account") {
        None => None,
        Some(Value::String(s)) => {
            if !valid_account(s) {
                return error_response(400, "invalid_account", &[], &[]);
            }
            Some(s.clone())
        }
        Some(_) => return error_response(400, "invalid_account", &[], &[]),
    };
    if let Some(acc) = &account {
        if !state.backend.account_names().contains(acc) {
            return error_response(404, "unknown_account", &[], &[]);
        }
    }
    let key = match key {
        Some(k) if valid_idempotency_key(&k) => k,
        _ => return error_response(400, "invalid_idempotency_key", &[], &[]),
    };
    let mut fields = vec![
        Value::String(model.clone()),
        Value::String(role.clone()),
        Value::String(prompt.clone()),
        Value::Number(ttl.into()),
        Value::String(workspace.clone()),
    ];
    if let Some(acc) = &account {
        fields.push(Value::String(acc.clone()));
    }
    let req = SubmitRequest {
        fingerprint: fingerprint_of(&fields),
        idempotency_key: key,
        model,
        role,
        prompt,
        ttl_seconds: ttl,
        workspace,
        account,
    };
    match state.backend.submit(&req) {
        Ok((job, fresh)) => {
            let status = if fresh {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            let mut map_h = HeaderMap::new();
            map_h.insert("Cache-Control", HeaderValue::from_static("no-store"));
            (status, map_h, Json(job.public_view())).into_response()
        }
        Err(e) => forge_error_response(&e, Some("invalid_prompt")),
    }
}

// ---------------------------------------------------------------------------
// GET /jobs/{id} · POST /jobs/{id}/cancel

async fn get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    // Sole allowed query: wait=<0..=25>, exactly once (regex on path).
    let wait_secs: u64 = match query.as_deref() {
        None | Some("") => 0,
        Some(q) => {
            let mut parts = q.split('&');
            let first = parts.next().unwrap_or("");
            let valid_shape = parts.next().is_none();
            let digits = first.strip_prefix("wait=").unwrap_or("");
            let parsed: Option<u64> = if valid_shape
                && !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                digits.parse().ok()
            } else {
                None
            };
            match parsed {
                Some(w) if w <= 25 => w,
                _ => return error_response(400, "invalid_wait", &[], &[]),
            }
        }
    };
    match wait_final(&state, &id, Duration::from_secs(wait_secs)).await {
        Ok(job) => {
            let mut map_h = HeaderMap::new();
            map_h.insert("Cache-Control", HeaderValue::from_static("no-store"));
            (StatusCode::OK, map_h, Json(job.public_view())).into_response()
        }
        Err(e) => forge_error_response(&e, None),
    }
}

async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if !json_content_type_ok(&headers) {
        return error_response(415, "json_only", &[], &[]);
    }
    // Empty body or `{}` only (`require(data == {})`; empty tolerated
    // for clients that send no body on POST...cancel).
    if !body.iter().all(|b| b.is_ascii_whitespace()) && !body.is_empty() {
        match parse_object(&body) {
            Ok(m) if m.is_empty() => {}
            Ok(_) => return error_response(400, "invalid_request", &[], &[]),
            Err(resp) => return resp,
        }
    }
    match state.backend.cancel(&id) {
        Ok(job) => {
            let mut map_h = HeaderMap::new();
            map_h.insert("Cache-Control", HeaderValue::from_static("no-store"));
            (StatusCode::OK, map_h, Json(job.public_view())).into_response()
        }
        Err(e) => forge_error_response(&e, None),
    }
}

// ---------------------------------------------------------------------------
// chat parsing (chat)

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

struct ParsedChat {
    model: Option<String>,
    prompt: String,
    stream: bool,
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Strict mode is the `chat.parse`; lenient mode (`/chat` aliases)
/// additionally accepts `{"prompt": …}` / `{"input": …}` and missing model.
fn parse_chat(
    map: &Map<String, Value>,
    strict: bool,
    force_stream: bool,
) -> Result<ParsedChat, Response> {
    let err = |status: u16, code: &str| error_response(status, code, &[], &[]);
    if strict {
        let mut allowed: Vec<&str> = vec![
            "model",
            "messages",
            "stream",
            "n",
            "stream_options",
            "tools",
            "tool_choice",
            "response_format",
        ];
        allowed.extend(CHAT_IGNORED.iter().copied());
        if map.keys().any(|k| !allowed.contains(&k.as_str())) {
            return Err(err(400, "unsupported_chat_fields"));
        }
    }
    // tools / response_format gates (both modes, when fields are present)
    let tools_ok = match map.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        Some(_) => false,
    };
    let tool_choice_ok = match map.get("tool_choice") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s == "none" || s == "auto",
        Some(_) => false,
    };
    if !tools_ok || !tool_choice_ok {
        return Err(err(400, "tools_unsupported"));
    }
    let rf_ok = match map.get("response_format") {
        None | Some(Value::Null) => true,
        Some(Value::Object(o)) => {
            o.len() == 1 && matches!(o.get("type"), Some(Value::String(t)) if t == "text")
        }
        Some(_) => false,
    };
    if !rf_ok {
        return Err(err(400, "response_format_unsupported"));
    }
    let stream = match map.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(err(400, "invalid_request")),
    };
    let stream = stream || force_stream;
    if let Some(n) = map.get("n") {
        let ok = matches!(n, Value::Number(num) if num.as_i64() == Some(1) && !num.is_f64());
        if !ok {
            return Err(err(400, "invalid_request"));
        }
    }
    if let Some(opts) = map.get("stream_options") {
        let ok = stream
            && matches!(opts, Value::Object(o) if o.keys().all(|k| k=="include_usage") && o.values().all(|v| matches!(v, Value::Bool(_))));
        if !ok {
            return Err(err(400, "invalid_stream_options"));
        }
    }
    let model = match map.get("model") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(err(400, "invalid_model_or_role")),
        None => None,
    };

    // Lenient prompt/input shortcuts (non-strict routes only).
    if !strict && !map.contains_key("messages") {
        for field in ["prompt", "input"] {
            if let Some(Value::String(s)) = map.get(field) {
                if !valid_text(s, limits::INPUT_MAX_BYTES) {
                    return Err(err(400, "invalid_prompt"));
                }
                return Ok(ParsedChat {
                    model,
                    prompt: s.clone(),
                    stream,
                });
            }
        }
        if map.contains_key("prompt") || map.contains_key("input") {
            return Err(err(400, "invalid_prompt"));
        }
    }

    let messages = match map.get("messages") {
        Some(Value::Array(a)) if (1..=128).contains(&a.len()) => a.clone(),
        _ => return Err(err(400, "invalid_messages")),
    };
    let mut turns: Vec<(String, String)> = Vec::new();
    for part in &messages {
        let obj = match part {
            Value::Object(o)
                if o.len() == 2 && o.contains_key("role") && o.contains_key("content") =>
            {
                o
            }
            _ => return Err(err(400, "text_messages_only")),
        };
        let role = match obj.get("role") {
            Some(Value::String(r))
                if ["system", "developer", "user", "assistant"].contains(&r.as_str()) =>
            {
                r.clone()
            }
            _ => return Err(err(400, "text_messages_only")),
        };
        let content = text_of(obj.get("content"));
        let content = match content {
            Some(c) if valid_text(&c, 1 << 20) => c,
            _ => return Err(err(400, "invalid_message_content")),
        };
        turns.push((role, content));
    }
    if turns.last().map(|(r, _)| r.as_str()) != Some("user") {
        return Err(err(400, "last_user_message_required"));
    }
    // Manual serialization: dumps role-then-content with compact
    // separators and ensure_ascii=False.
    let mut serialized = String::from("[");
    for (i, (role, content)) in turns.iter().enumerate() {
        if i > 0 {
            serialized.push(',');
        }
        serialized.push_str(&format!(
            "{{\"role\":{},\"content\":{}}}",
            json_string(role),
            json_string(content)
        ));
    }
    serialized.push(']');
    let prompt = format!("{INTRO}{serialized}");
    if prompt.len() > limits::INPUT_MAX_BYTES {
        return Err(err(400, "context_length_exceeded"));
    }
    Ok(ParsedChat {
        model,
        prompt,
        stream,
    })
}

fn text_of(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(parts)) => {
            if parts.is_empty() {
                return None;
            }
            let mut texts = Vec::new();
            for p in parts {
                match p {
                    Value::Object(o)
                        if o.len() == 2
                            && matches!(o.get("type"), Some(Value::String(t)) if t == "text")
                            && matches!(o.get("text"), Some(Value::String(_))) =>
                    {
                        if let Some(Value::String(t)) = o.get("text") {
                            texts.push(t.clone());
                        }
                    }
                    _ => return None,
                }
            }
            Some(texts.join("\n"))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// chat completion bodies (chat completion / stream_error)

fn completion_json(job: &StoredJob) -> Value {
    let mut meta = Map::new();
    meta.insert(
        "id".to_string(),
        Value::String(format!("chatcmpl-{}", job.id)),
    );
    meta.insert("model".to_string(), Value::String(job.model.clone()));
    meta.insert("created".to_string(), Value::Number(job.created_at.into()));
    meta.insert(
        "object".to_string(),
        Value::String("chat.completion".to_string()),
    );
    let choice = serde_json::json!({
        "index": 0,
        "message": {"role": "assistant", "content": job.answer.clone().unwrap_or_default()},
        "finish_reason": "stop",
    });
    meta.insert("choices".to_string(), Value::Array(vec![choice]));
    Value::Object(meta)
}

fn sse_frame(job: &StoredJob, delta: Value, finish: Option<&str>) -> String {
    let mut frame = Map::new();
    frame.insert(
        "id".to_string(),
        Value::String(format!("chatcmpl-{}", job.id)),
    );
    frame.insert("model".to_string(), Value::String(job.model.clone()));
    frame.insert("created".to_string(), Value::Number(job.created_at.into()));
    frame.insert(
        "object".to_string(),
        Value::String("chat.completion.chunk".to_string()),
    );
    let choice = serde_json::json!({
        "index": 0,
        "delta": delta,
        "finish_reason": finish,
    });
    frame.insert("choices".to_string(), Value::Array(vec![choice]));
    format!(
        "data: {}\n\n",
        serde_json::to_string(&Value::Object(frame)).unwrap_or_else(|_| "{}".to_string())
    )
}

/// Buffered whole-answer SSE: role frame, content frame, finish, `[DONE]`.
fn completion_sse_bytes(job: &StoredJob) -> Bytes {
    let mut out = String::new();
    out.push_str(&sse_frame(
        job,
        serde_json::json!({"role": "assistant"}),
        None,
    ));
    out.push_str(&sse_frame(
        job,
        serde_json::json!({"content": job.answer.clone().unwrap_or_default()}),
        None,
    ));
    out.push_str(&sse_frame(job, serde_json::json!({}), Some("stop")));
    out.push_str("data: [DONE]\n\n");
    Bytes::from(out)
}

fn stream_error_bytes(status: u16, code: &str, job_id: &str) -> Bytes {
    let body = error_body(
        status,
        code,
        &[("job_id", Value::String(job_id.to_string()))],
    );
    Bytes::from(format!(
        "data: {}\n\n",
        serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string())
    ))
}

fn sse_headers(job_id: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        "Content-Type",
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    h.insert("Connection", HeaderValue::from_static("close"));
    h.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    h.insert(
        "X-Job-Id",
        HeaderValue::from_str(job_id).unwrap_or(HeaderValue::from_static("")),
    );
    h.insert(
        "Location",
        HeaderValue::from_str(&format!("/v1/jobs/{job_id}"))
            .unwrap_or(HeaderValue::from_static("/v1/jobs/")),
    );
    h
}

fn buffered_sse_response(job: &StoredJob) -> Response {
    (
        StatusCode::OK,
        sse_headers(&job.id),
        Body::from(completion_sse_bytes(job)),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// held SSE stream

struct HoldState {
    backend: Arc<dyn JobBackend>,
    job_id: String,
    keyless_key: Option<String>,
    stopping: Arc<AtomicBool>,
    poll: Duration,
    keepalive: Duration,
    // Held for the stream's lifetime; dropped (permit returned) on drop/end.
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    last_emit: Option<Instant>,
    done: bool,
}

async fn hold_step(mut s: HoldState) -> Option<(Result<Bytes, Infallible>, HoldState)> {
    if s.done {
        return None;
    }
    loop {
        match s.backend.get(&s.job_id) {
            Ok(job) if job.is_final() => {
                s.done = true;
                if job.state == StoredState::Completed {
                    return Some((Ok(completion_sse_bytes(&job)), s));
                }
                let (status, _) = failure_for(&job);
                let code = job.state.wire();
                if let Some(k) = &s.keyless_key {
                    s.backend.mark_told(k);
                }
                return Some((Ok(stream_error_bytes(status, code, &job.id)), s));
            }
            Ok(job) => {
                if s.stopping.load(Ordering::SeqCst) {
                    s.done = true;
                    return Some((Ok(stream_error_bytes(504, "still_running", &job.id)), s));
                }
                let now = Instant::now();
                let due = match s.last_emit {
                    None => true,
                    Some(last) => now.duration_since(last) >= s.keepalive,
                };
                if due {
                    s.last_emit = Some(now);
                    return Some((Ok(Bytes::from_static(b": waiting\n")), s));
                }
                tokio::time::sleep(s.poll).await;
            }
            Err(_) => {
                s.done = true;
                return Some((Ok(stream_error_bytes(500, "internal_error", &s.job_id)), s));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// POST chat

#[derive(Clone, Copy, PartialEq)]
enum ChatRoute {
    /// `/v1/chat/completions` — strict the semantics.
    V1,
    /// `/chat` — lenient; body `stream` honoured.
    Chat,
    /// `/chat/stream` — lenient; streaming forced.
    ChatStream,
}

async fn chat_inner(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    route: ChatRoute,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if !json_content_type_ok(&headers) {
        return error_response(415, "json_only", &[], &[]);
    }
    let mut map = match parse_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let header_key = resolve_key(&headers, &mut map);
    let strict = route == ChatRoute::V1;
    let force_stream = route == ChatRoute::ChatStream;
    let parsed = match parse_chat(&map, strict, force_stream) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // model: absent → canonical default (lenient, incl. strict route);
    // present-but-unknown → 400 (submit validation order preserved
    // by resolving the key first below for the keyless/no-key cases).
    let model = match &parsed.model {
        None => MODEL.to_string(),
        Some(m) => match canonical_model(m) {
            Some(c) => c,
            None => {
                // Submit() validates the key before normalize():
                // a missing/malformed key error wins over a bad model.
                let key_bad = match &header_key {
                    None => !state.config.keyless_chat,
                    Some(k) => !valid_idempotency_key(k),
                };
                if key_bad {
                    return error_response(400, "invalid_idempotency_key", &[], &[]);
                }
                return error_response(400, "invalid_model_or_role", &[], &[]);
            }
        },
    };
    // account pin (X-Worker-Account; product mode)
    let account: Option<String> = match header_str(&headers, "X-Worker-Account") {
        None => None,
        Some(a) => {
            if !valid_account(a) {
                return error_response(400, "invalid_account", &[], &[]);
            }
            Some(a.to_string())
        }
    };
    if let Some(acc) = &account {
        if !state.backend.account_names().contains(acc) {
            return error_response(404, "unknown_account", &[], &[]);
        }
    }

    // fingerprint over normalized job fields (worker/none/3600), account iff present
    let mut fields = vec![
        Value::String(model.clone()),
        Value::String("worker".to_string()),
        Value::String(parsed.prompt.clone()),
        Value::Number(DEFAULT_TTL_SECS.into()),
        Value::String("none".to_string()),
    ];
    if let Some(acc) = &account {
        fields.push(Value::String(acc.clone()));
    }
    let fingerprint = fingerprint_of(&fields);

    let keyless = header_key.is_none() && state.config.keyless_chat;
    let key: String = match &header_key {
        Some(k) => {
            if !valid_idempotency_key(k) {
                return error_response(400, "invalid_idempotency_key", &[], &[]);
            }
            k.clone()
        }
        None => {
            if keyless {
                match state.backend.auto_key(&fingerprint) {
                    Ok(k) => k,
                    Err(e) => return forge_error_response(&e, None),
                }
            } else {
                return error_response(400, "invalid_idempotency_key", &[], &[]);
            }
        }
    };
    let keyless_key = if keyless { Some(key.clone()) } else { None };

    let req = SubmitRequest {
        idempotency_key: key,
        fingerprint,
        model,
        role: "worker".to_string(),
        prompt: parsed.prompt,
        ttl_seconds: DEFAULT_TTL_SECS,
        workspace: "none".to_string(),
        account,
    };
    let (submitted, _fresh) = match state.backend.submit(&req) {
        Ok(v) => v,
        Err(e) => return forge_error_response(&e, Some("context_length_exceeded")),
    };
    let jh = job_headers(&submitted.id);

    if parsed.stream {
        if submitted.is_final() {
            // Already stored: completed → buffered SSE; failure → HTTP error
            // (/README: pre-stored failures do not open a stream).
            return if submitted.state == StoredState::Completed {
                buffered_sse_response(&submitted)
            } else {
                let resp = failure_response(&submitted, &jh);
                if keyless_key.is_some() && submitted.state != StoredState::Completed {
                    if let Some(k) = &keyless_key {
                        state.backend.mark_told(k);
                    }
                }
                resp
            };
        }
        match state.streams.clone().try_acquire_owned() {
            Ok(permit) => {
                return held_response(state, submitted, keyless_key, permit);
            }
            Err(_) => {
                // Overflow: fall through to the non-streaming wait below.
                // Completed inside the wait → buffered SSE; else 504 JSON.
                let waited = wait_final(
                    &state,
                    &submitted.id,
                    Duration::from_secs(state.config.chat_wait_secs),
                )
                .await;
                return match waited {
                    Ok(job) if job.state == StoredState::Completed => buffered_sse_response(&job),
                    Ok(job) => failure_response(&job, &jh),
                    Err(e) => forge_error_response(&e, None),
                };
            }
        }
    }

    // Non-streaming: wait chat_wait, then complete / 202-legacy / failure.
    let waited = match wait_final(
        &state,
        &submitted.id,
        Duration::from_secs(state.config.chat_wait_secs),
    )
    .await
    {
        Ok(j) => j,
        Err(e) => return forge_error_response(&e, None),
    };
    if waited.state == StoredState::Completed {
        let mut h = HeaderMap::new();
        h.insert("Cache-Control", HeaderValue::from_static("no-store"));
        for (n, v) in &jh {
            if let (Ok(name), Ok(val)) = (
                axum::http::header::HeaderName::from_bytes(n.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                h.insert(name, val);
            }
        }
        return (StatusCode::OK, h, Json(completion_json(&waited))).into_response();
    }
    if state.config.legacy_pending_202 && !keyless && !waited.is_final() {
        let mut h = HeaderMap::new();
        h.insert("Cache-Control", HeaderValue::from_static("no-store"));
        h.insert("X-Should-Retry", HeaderValue::from_static("false"));
        for (n, v) in &jh {
            if let (Ok(name), Ok(val)) = (
                axum::http::header::HeaderName::from_bytes(n.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                h.insert(name, val);
            }
        }
        return (StatusCode::ACCEPTED, h, Json(waited.public_view())).into_response();
    }
    let (status, _) = failure_for(&waited);
    let resp = failure_response(&waited, &jh);
    if keyless && status != 504 {
        if let Some(k) = &keyless_key {
            state.backend.mark_told(k);
        }
    }
    resp
}

fn held_response(
    state: AppState,
    submitted: StoredJob,
    keyless_key: Option<String>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let hold = HoldState {
        backend: state.backend.clone(),
        job_id: submitted.id.clone(),
        keyless_key,
        stopping: state.stopping.clone(),
        poll: state.config.poll_interval,
        keepalive: state.config.keepalive,
        _permit: Some(permit),
        last_emit: None,
        done: false,
    };
    let stream = futures::stream::unfold(hold, hold_step);
    (
        StatusCode::OK,
        sse_headers(&submitted.id),
        Body::from_stream(stream),
    )
        .into_response()
}

async fn post_chat_v1(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    chat_inner(state, headers, body, ChatRoute::V1).await
}
async fn post_chat(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    chat_inner(state, headers, body, ChatRoute::Chat).await
}
async fn post_chat_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    chat_inner(state, headers, body, ChatRoute::ChatStream).await
}

// ---------------------------------------------------------------------------
// discovery: health / models / capabilities

async fn get_health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let mut h = HeaderMap::new();
    h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    (
        StatusCode::OK,
        h,
        Json(serde_json::json!({
            "object": format!("{MODEL}.health"),
            "status": "running",
            "version": version(),
            "provider": MODEL,
        })),
    )
        .into_response()
}

async fn get_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let mut h = HeaderMap::new();
    h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    (
        StatusCode::OK,
        h,
        Json(serde_json::json!({
            "object": "list",
            "data": [{"id": MODEL, "object": "model", "created": 0, "owned_by": "local"}],
        })),
    )
        .into_response()
}

async fn get_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if canonical_model(&id).is_none() {
        return error_response(404, "unknown_model", &[], &[]);
    }
    let mut h = HeaderMap::new();
    h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    (
        StatusCode::OK,
        h,
        Json(serde_json::json!({
            "id": id, "object": "model", "created": 0, "owned_by": "local",
        })),
    )
        .into_response()
}

async fn get_capabilities(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let mut h = HeaderMap::new();
    h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    let accounts = state.backend.account_names();
    (
        StatusCode::OK,
        h,
        Json(serde_json::json!({
            "object": format!("{MODEL}.capabilities"),
            "version": version(),
            "idempotency": {"header": "Idempotency-Key", "required": true, "unknown_outcome": "not_resent"},
            "limits": {
                "prompt_bytes": limits::INPUT_MAX_BYTES,
                "output_bytes": limits::ANSWER_MAX_BYTES,
                "ttl_seconds": [limits::WINDOW_MIN_SECS, limits::WINDOW_MAX_SECS],
                "active_jobs": limits::MAX_OPEN_JOBS,
                "request_bytes": REQUEST_MAX_BYTES,
            },
            "chat_controls_ignored": CHAT_IGNORED,
            "keyless_chat": {
                "enabled": state.config.keyless_chat,
                "replay_seconds": limits::RESULT_CACHE_SECS,
                "failure_seconds": limits::FAILURE_CACHE_SECS,
                "same_request": "joins_or_replays",
                "stream": "held_sse_with_comments",
                "unfinished": "504_still_running",
            },
            "transport": state.config.transport,
            "chat": "text_only",
            "worker_accounts": accounts,
            "stream": "buffered_sse",
            "tools": false,
            "usage": false,
            "chat_wait_seconds": state.config.chat_wait_secs,
            "fallback": false,
            "model_aliases": MODEL_ALIASES,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// accounts / quota / job list (owner API; `accounts_view`/`quota`)

fn account_row(state: &AppState, account: &str) -> Value {
    let jobs = state.backend.list_jobs();
    let owner = |j: &StoredJob| j.account.clone().unwrap_or_else(|| "default".to_string());
    let mut paused = state.backend.account_suspended_reason(account);
    let dispatches = state.backend.dispatch_count_5h(account);
    if paused.is_none() {
        if let Some(cap) = state.config.account_cap {
            if dispatches >= cap as i64 {
                paused = Some("account_dispatch_cap".to_string());
            }
        }
    }
    serde_json::json!({
        "account": account,
        "paused": paused,
        "dispatches_5h": dispatches,
        "cap_5h": state.config.account_cap,
        "queued": jobs.iter().filter(|j| owner(j) == account && j.state == StoredState::Queued).count(),
        "in_flight": jobs.iter().filter(|j| owner(j) == account && matches!(j.state, StoredState::Reserved | StoredState::Running)).count(),
    })
}

fn route_paused(state: &AppState) -> Option<String> {
    let accounts = state.backend.account_names();
    if accounts.is_empty() {
        return None;
    }
    let reasons: Vec<String> = accounts
        .iter()
        .filter_map(|a| state.backend.account_suspended_reason(a))
        .collect();
    if reasons.len() < accounts.len() {
        return None;
    }
    let first = reasons[0].clone();
    if reasons.iter().all(|r| *r == first) {
        Some(first)
    } else {
        Some("accounts_paused".to_string())
    }
}

fn json_ok(body: Value) -> Response {
    let mut h = HeaderMap::new();
    h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    (StatusCode::OK, h, Json(body)).into_response()
}

async fn get_accounts(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let data: Vec<Value> = state
        .backend
        .account_names()
        .iter()
        .map(|a| account_row(&state, a))
        .collect();
    json_ok(serde_json::json!({
        "object": "list",
        "paused": route_paused(&state),
        "data": data,
    }))
}

async fn get_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(account): Path<String>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if !valid_account(&account) || !state.backend.account_names().contains(&account) {
        return error_response(404, "unknown_account", &[], &[]);
    }
    json_ok(account_row(&state, &account))
}

async fn post_account_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((account, action)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if !json_content_type_ok(&headers) {
        return error_response(415, "json_only", &[], &[]);
    }
    if !body.iter().all(|b| b.is_ascii_whitespace()) && !body.is_empty() {
        match parse_object(&body) {
            Ok(m) if m.is_empty() => {}
            Ok(_) => return error_response(400, "invalid_request", &[], &[]),
            Err(resp) => return resp,
        }
    }
    if !valid_account(&account) || !state.backend.account_names().contains(&account) {
        return error_response(404, "unknown_account", &[], &[]);
    }
    let result = match action.as_str() {
        "pause" => state.backend.suspend_account(&account, "manual"),
        "resume" => state.backend.resume_account(&account),
        _ => return error_response(404, "not_found", &[], &[]),
    };
    match result {
        Ok(()) => json_ok(account_row(&state, &account)),
        Err(e) => forge_error_response(&e, None),
    }
}

async fn get_quota(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let accounts = state.backend.account_names();
    let jobs = state.backend.list_jobs();
    let since = now_secs() - limits::DUET_CAP_WINDOW_HOURS * 3600;
    let dispatches: i64 = jobs
        .iter()
        .filter(|j| j.accepted_at.is_some_and(|t| t > since))
        .count() as i64;
    let oldest = jobs
        .iter()
        .filter_map(|j| j.accepted_at)
        .filter(|t| *t > since)
        .min();
    let mut active_counts: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    for j in &jobs {
        if j.state.is_open() {
 *active_counts.entry(j.state.wire().to_string()).or_insert(0) += 1;
        }
    }
    let mut active = Map::new();
    for (k, v) in active_counts {
        active.insert(k, Value::from(v));
    }
    json_ok(serde_json::json!({
        MODEL: {
            "transport": state.config.transport,
            "paused": route_paused(&state),
            "remote_remaining": Value::Null,
            "accounts": {
                "total": accounts.len(),
                "paused": accounts.iter().filter(|a| state.backend.account_suspended_reason(a).is_some()).count(),
            },
            "local_dispatches_5h": dispatches,
            "local_cap_5h": state.config.account_cap,
            "active": Value::Object(active),
            "different_transport_queued": 0,
            "oldest_dispatch_leaves_at": oldest.map(|t| t + limits::DUET_CAP_WINDOW_HOURS * 3600),
        }
    }))
}

async fn list_jobs_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let data: Vec<Value> = state
        .backend
        .list_jobs()
        .iter()
        .map(|j| j.public_view())
        .collect();
    json_ok(serde_json::json!({"object": "list", "data": data}))
}

// ---------------------------------------------------------------------------
// router & serve

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/jobs", get(list_jobs_handler).post(post_job))
        .route("/v1/jobs", get(list_jobs_handler).post(post_job))
        .route("/v1/accounts", get(get_accounts))
        .route("/v1/accounts/{account}", get(get_account))
        .route(
            "/v1/accounts/{account}/{action}",
            post(post_account_control),
        )
        .route("/v1/quota", get(get_quota))
        .route("/jobs/{id}", get(get_job))
        .route("/v1/jobs/{id}", get(get_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/v1/jobs/{id}/cancel", post(cancel_job))
        .route("/chat", post(post_chat))
        .route("/chat/stream", post(post_chat_stream))
        .route("/v1/chat/completions", post(post_chat_v1))
        .route("/v1/chat/completions/stream", post(post_chat_stream))
        .route("/health", get(get_health))
        .route("/v1/health", get(get_health))
        .route("/v1/models", get(get_models))
        .route("/v1/models/{id}", get(get_model))
        .route("/v1/capabilities", get(get_capabilities))
        .route("/capabilities", get(get_capabilities))
        .with_state(state)
        .layer(DefaultBodyLimit::max(1024 * 1024))
}

/// Bind and serve until the listener errors. Shutdown signalling:
/// clone the [`AppState`] before calling and invoke
/// [`AppState::begin_shutdown`] + [`AppState::drain`] from a signal handler.
pub async fn serve(state: AppState, addr: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(state)).await
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_canonicalization() {
        assert_eq!(canonical_model("duetforge").as_deref(), Some("duetforge"));
        assert_eq!(canonical_model("Duetomation").as_deref(), Some("duetforge"));
        assert_eq!(canonical_model("duet2api").as_deref(), Some("duetforge"));
        assert_eq!(canonical_model("gpt-4o"), None);
        assert_eq!(canonical_model(""), None);
    }

    #[test]
    fn key_and_account_formats() {
        assert!(valid_idempotency_key("abc-123._:X"));
        assert!(!valid_idempotency_key(""));
        assert!(!valid_idempotency_key("bad/key"));
        assert!(!valid_idempotency_key(&"a".repeat(97)));
        assert!(valid_idempotency_key(&"a".repeat(96)));
        assert!(valid_account("default"));
        assert!(valid_account("team-a_1"));
        assert!(!valid_account("Team"));
        assert!(!valid_account("-lead"));
        assert!(!valid_account(&"a".repeat(33)));
    }

    fn job(state: StoredState) -> StoredJob {
        StoredJob {
            id: "job-1".into(),
            model: MODEL.into(),
            role: "worker".into(),
            workspace: "none".into(),
            transport: "connector".into(),
            account: None,
            state,
            input: "p".into(),
            answer: Some("a".into()),
            error: None,
            created_at: 10,
            deadline: 20,
            accepted_at: None,
            ended_at: None,
            fingerprint: "fp".into(),
        }
    }

    #[test]
    fn failure_mapping_matches_python() {
        assert_eq!(failure_for(&job(StoredState::Queued)).0, 504);
        assert_eq!(failure_for(&job(StoredState::QuotaExhausted)).0, 429);
        assert_eq!(failure_for(&job(StoredState::Cancelled)).0, 409);
        assert_eq!(failure_for(&job(StoredState::Failed)).0, 502);
        assert_eq!(failure_for(&job(StoredState::LoginRequired)).0, 502);
        let (_, body) = failure_for(&job(StoredState::Queued));
        assert_eq!(body["error"]["code"], "still_running");
        assert_eq!(body["error"]["job_id"], "job-1");
        assert_eq!(body["error"]["type"], "api_error");
    }

    #[test]
    fn error_envelope_types() {
        assert_eq!(
            error_body(401, "unauthorized", &[])["error"]["type"],
            "authentication_error"
        );
        assert_eq!(
            error_body(403, "x", &[])["error"]["type"],
            "permission_error"
        );
        assert_eq!(
            error_body(429, "queue_full", &[])["error"]["type"],
            "rate_limit_error"
        );
        assert_eq!(
            error_body(400, "invalid_request", &[])["error"]["type"],
            "invalid_request_error"
        );
        assert_eq!(
            error_body(504, "still_running", &[])["error"]["type"],
            "api_error"
        );
        // message is a next-step hint, never the bare code
        let m = error_body(400, "invalid_ttl", &[])["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(!m.is_empty() && m != "invalid_ttl");
    }

    #[test]
    fn forge_error_status_uses_core_map_with_409_correction() {
        // core status::of(ContentConflict) == 409 (integration fix); server emits 409.
        assert_eq!(
            duetforge_core::status::of(&ForgeError::ContentConflict),
            409
        );
        assert_eq!(
            duetforge_core::status::of(&ForgeError::NotFound("x".into())),
            404
        );
        assert_eq!(duetforge_core::status::of(&ForgeError::StillRunning), 504);
        assert_eq!(
            duetforge_core::status::of(&ForgeError::TooManyOpenJobs { max: 100 }),
            429
        );
    }

    #[test]
    fn public_view_hides_input_and_ticket() {
        let v = job(StoredState::Running).public_view();
        assert!(v.get("input").is_none(), "{v}");
        assert!(v.get("prompt").is_none(), "{v}");
        assert!(v.get("ticket").is_none(), "{v}");
        assert_eq!(v["state"], "running");
        assert_eq!(v["dispatch_started"], false);
    }

    #[test]
    fn sse_completion_frames_shape() {
        let bytes = completion_sse_bytes(&job(StoredState::Completed));
        let text = String::from_utf8(bytes.to_vec()).unwrap_or_default();
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
        assert_eq!(text.matches("data: ").count(), 4);
        assert!(
            text.contains("\"role\":\"assistant\"") || text.contains("\"role\": \"assistant\"")
        );
    }

    #[test]
    fn parse_chat_transcript_and_canonical_order() {
        let map: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "model": "duetforge",
            "messages": [
                {"role": "user", "content": "a"},
                {"role": "assistant", "content": [{"type": "text", "text": "x"}, {"type": "text", "text": "y"}]},
                {"role": "user", "content": "b"}
            ]
        }))
        .ok()
        .and_then(|v| if let Value::Object(m) = v { Some(m) } else { None })
        .unwrap_or_default();
        let parsed = parse_chat(&map, true, false).expect("parse ok");
        assert!(parsed.prompt.starts_with(INTRO));
        assert!(
            parsed
                .prompt
                .contains("{\"role\":\"assistant\",\"content\":\"x\\ny\"}"),
            "{}",
            parsed.prompt
        );
        assert!(!parsed.stream);
    }
}

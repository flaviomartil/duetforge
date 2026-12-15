//! Wave-2 integration composition: one durable store behind every surface.
//!
//! - [`LedgerStore`] implements the server `JobBackend`, the responses
//!   `JobSink`, and the worker `WorkerLedger` over a single
//!   `duetforge_ledger::Ledger`, so a job submitted through any surface is
//!   visible (and durable) through all of them. Auto-key (keyless)
//!   identity lives here too, on top of the ledger's replay windows.
//! - [`BrowserRunner`] / [`ApiRunner`] execute worker jobs through the
//!   browser CDP driver (`ask`) or the internal API client
//!   (send + thread poll, conservative: unconfirmed answers are
//!   `Uncertain`, never fabricated).
//! - [`BrowserChatBackend`] / [`ApiChatBackend`] give the chat engine the
//!   same executors; [`LedgerForgeBackend`] wires the MCP `forge_*` tools
//!   to the ledger + chat engine.
//! - [`BrowserMcpTransport`] adapts the real browser driver to the MCP
//!   `DuetTransport` trait (replacing the api crate's pending placeholder
//!   in browser mode).
//!
//! Known lossy seams (core `Job` has no model/role/workspace/ttl fields):
//! stored jobs reconstructed from ledger rows use model `duetforge`,
//! role `worker`, workspace `none`, deadline `created + 3600s`, and the
//! ledger account string is always present. `Expired` has no core
//! state and records as `Failed("expired")`.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duetforge_core::{limits, ForgeError, Job, JobState, Mode};
use duetforge_ledger::Ledger;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// state mapping

fn stored_state(s: JobState) -> duetforge_server::StoredState {
    use duetforge_server::StoredState as S;
    match s {
        JobState::Pending => S::Queued,
        JobState::Reserved => S::Reserved,
        JobState::Running => S::Running,
        JobState::Done => S::Completed,
        JobState::Failed => S::Failed,
        JobState::Cancelled => S::Cancelled,
        JobState::Uncertain => S::Uncertain,
        JobState::QuotaExhausted => S::QuotaExhausted,
        JobState::LoginRequired => S::LoginRequired,
    }
}

fn core_state(s: duetforge_server::StoredState) -> Option<JobState> {
    use duetforge_server::StoredState as S;
    Some(match s {
        S::Queued => JobState::Pending,
        S::Reserved => JobState::Reserved,
        S::Running => JobState::Running,
        S::Completed => JobState::Done,
        S::Failed => JobState::Failed,
        S::Cancelled => JobState::Cancelled,
        S::Uncertain => JobState::Uncertain,
        S::QuotaExhausted => JobState::QuotaExhausted,
        S::LoginRequired => JobState::LoginRequired,
        S::Expired => return None,
    })
}

fn worker_state(s: JobState) -> duetforge_worker::ledger::State {
    use duetforge_worker::ledger::State as W;
    match s {
        JobState::Pending => W::Queued,
        JobState::Reserved => W::Offered,
        JobState::Running => W::Running,
        JobState::Done => W::Completed,
        JobState::Failed => W::Failed,
        JobState::Cancelled => W::Cancelled,
        JobState::Uncertain => W::Uncertain,
        JobState::QuotaExhausted => W::QuotaExhausted,
        JobState::LoginRequired => W::LoginRequired,
    }
}

fn suspend_reason_str(r: duetforge_worker::ledger::SuspendReason) -> &'static str {
    use duetforge_worker::ledger::SuspendReason as R;
    match r {
        R::Uncertain => "uncertain",
        R::QuotaExhausted => "quota_exhausted",
        R::LoginRequired => "login_required",
        R::Manual => "manual",
    }
}

fn suspend_reason_parse(s: &str) -> duetforge_worker::ledger::SuspendReason {
    use duetforge_worker::ledger::SuspendReason as R;
    match s {
        "uncertain" => R::Uncertain,
        "quota_exhausted" => R::QuotaExhausted,
        "login_required" => R::LoginRequired,
        _ => R::Manual,
    }
}

/// Server fingerprint: digest of normalized fields
/// `[model, role, prompt, ttl, workspace (, account)]` — identical to the
/// server handlers and the chat engine, so the same key+prompt dedupes
/// across the jobs, chat, Responses and MCP surfaces.
pub fn fingerprint_for(model: &str, prompt: &str, account: Option<&str>) -> String {
    let mut fields = vec![
        Value::String(model.to_string()),
        Value::String("worker".to_string()),
        Value::String(prompt.to_string()),
        Value::Number(duetforge_server::DEFAULT_TTL_SECS.into()),
        Value::String("none".to_string()),
    ];
    if let Some(a) = account {
        fields.push(Value::String(a.to_string()));
    }
    let canonical = serde_json::to_string(&Value::Array(fields)).unwrap_or_else(|_| "[]".into());
    duetforge_core::content_hash(canonical.as_bytes())
}

fn paused_error(e: ForgeError) -> ForgeError {
    match &e {
        ForgeError::Other(m) if m.starts_with("account_suspended:") => {
            ForgeError::Other("accounts_paused".to_string())
        }
        _ => e,
    }
}

// ---------------------------------------------------------------------------
// the shared durable store

#[derive(Clone)]
struct AutoRec {
    key: String,
    used_at: i64,
    told_at: Option<i64>,
}

#[derive(Clone)]
struct TicketRec {
    account: String,
    ticket: String,
    accept_by: i64,
    accepted: bool,
}

/// One ledger behind the server backend, the Responses sink, the worker
/// reservation loop and the MCP forge tools.
#[derive(Clone)]
pub struct LedgerStore {
    ledger: Ledger,
    transport: String,
    accounts: Vec<String>,
    account_cap: Option<u32>,
    duet_cap: Option<u32>,
    auto: Arc<Mutex<HashMap<String, AutoRec>>>,
    tickets: Arc<Mutex<HashMap<String, TicketRec>>>,
    route_paused: Arc<Mutex<Option<String>>>,
}

impl LedgerStore {
    pub fn new(
        ledger: Ledger,
        transport: impl Into<String>,
        accounts: Vec<String>,
        account_cap: Option<u32>,
        duet_cap: Option<u32>,
    ) -> Self {
        LedgerStore {
            ledger,
            transport: transport.into(),
            accounts,
            account_cap,
            duet_cap,
            auto: Arc::new(Mutex::new(HashMap::new())),
            tickets: Arc::new(Mutex::new(HashMap::new())),
            route_paused: Arc::new(Mutex::new(None)),
        }
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn now(&self) -> i64 {
        self.ledger.now()
    }

    fn to_stored(&self, job: &Job) -> duetforge_server::StoredJob {
        duetforge_server::StoredJob {
            id: job.id.clone(),
            model: "duetforge".to_string(),
            role: "worker".to_string(),
            workspace: "none".to_string(),
            transport: self.transport.clone(),
            account: Some(job.account.clone()),
            state: stored_state(job.state),
            input: job.input.clone(),
            answer: job.answer.clone(),
            error: job.error.clone(),
            created_at: job.created_at,
            deadline: job.created_at + duetforge_server::DEFAULT_TTL_SECS as i64,
            accepted_at: self.ledger.assigned_at(&job.id).ok().flatten(),
            ended_at: self.ledger.ended_at(&job.id).ok().flatten(),
            fingerprint: job.content_hash.clone(),
        }
    }

    fn snapshot_of(&self, job: &Job) -> duetforge_responses::JobSnapshot {
        let mut snap = duetforge_responses::JobSnapshot::from_core_job(job);
        snap.model = Some("duetforge".to_string());
        snap
    }

    fn worker_snapshot(&self, job: &Job) -> duetforge_worker::ledger::JobSnapshot {
        let assigned = self.ledger.assigned_at(&job.id).ok().flatten();
        duetforge_worker::ledger::JobSnapshot {
            id: job.id.clone(),
            account: Some(job.account.clone()),
            state: worker_state(job.state),
            created_at: job.created_at,
            deadline: job.created_at + duetforge_server::DEFAULT_TTL_SECS as i64,
            accepted_at: assigned,
            ended_at: self.ledger.ended_at(&job.id).ok().flatten(),
            reserve_expiry: job.reserve_expiry,
            output: job.answer.clone(),
            error: job.error.clone(),
            is_write: false,
            dispatch_started: assigned.is_some(),
        }
    }

    fn submit_inner(
        &self,
        key: &str,
        fingerprint: &str,
        prompt: &str,
        account: Option<&str>,
    ) -> Result<(duetforge_server::StoredJob, bool), ForgeError> {
        if let Some(a) = account {
            if !self.accounts.iter().any(|x| x == a) {
                return Err(ForgeError::Other("unknown_account".to_string()));
            }
        }
        let account_str = account.unwrap_or("default");
        let outcome = self
            .ledger
            .get_or_create_job_with_account(Some(key), fingerprint, prompt, account_str)
            .map_err(paused_error)?;
        let fresh = outcome.is_created();
        let job = outcome.job();
        Ok((self.to_stored(&job), fresh))
    }

    /// Replay-window keep test for an auto-key candidate job.
    fn auto_keep(&self, job: &Job, told_at: Option<i64>, now: i64) -> bool {
        let ended = match self.ledger.ended_at(&job.id) {
            Ok(Some(t)) => t,
            Ok(None) => return true, // unfinished: always joins
            Err(_) => return true,
        };
        if job.state == JobState::Done {
            now - ended < limits::RESULT_CACHE_SECS as i64
        } else {
            match told_at.or_else(|| self.ledger.delivered_at(&job.id).ok().flatten()) {
                None => true,
                Some(d) => now - d < limits::FAILURE_CACHE_SECS as i64,
            }
        }
    }

    fn auto_key_for(&self, base: &str) -> Result<String, ForgeError> {
        let now = self.now();
        // Deterministic first candidate: survives restarts inside the
        // replay window (the ledger keyed lookup finds the same job).
        let det = format!(
            "auto.{}",
            duetforge_core::content_hash(base.as_bytes())
                .chars()
                .take(32)
                .collect::<String>()
        );
        {
            let mut map = self.auto.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rec) = map.get_mut(base) {
                let keep = match self.ledger.get_by_idempotency_key(&rec.key) {
                    Ok(Some(job)) => self.auto_keep(&job, rec.told_at, now),
                    _ => true, // not submitted yet / lookup raced: keep
                };
                if keep {
                    rec.used_at = now;
                    return Ok(rec.key.clone());
                }
            }
        }
        if let Ok(Some(job)) = self.ledger.get_by_idempotency_key(&det) {
            if self.auto_keep(&job, None, now) {
                let mut map = self.auto.lock().unwrap_or_else(|p| p.into_inner());
                map.insert(
                    base.to_string(),
                    AutoRec {
                        key: det.clone(),
                        used_at: now,
                        told_at: None,
                    },
                );
                return Ok(det);
            }
        }
        // Mint: deterministic key when the base is brand new, else a fresh
        // key (the previous job's replay window has expired).
        let mut map = self.auto.lock().unwrap_or_else(|p| p.into_inner());
        let key = match map.get(base) {
            None => det,
            Some(_) => format!("auto.{}", uuid::Uuid::new_v4().simple()),
        };
        // Prune keys unused past the GC horizon (best-effort hygiene).
        let cutoff = now - limits::LEDGER_GC_SECS as i64;
        map.retain(|_, r| r.used_at >= cutoff);
        map.insert(
            base.to_string(),
            AutoRec {
                key: key.clone(),
                used_at: now,
                told_at: None,
            },
        );
        Ok(key)
    }

    fn mark_told_inner(&self, key: &str) {
        let now = self.now();
        {
            let mut map = self.auto.lock().unwrap_or_else(|p| p.into_inner());
            for rec in map.values_mut() {
                if rec.key == key {
                    rec.used_at = rec.used_at.max(now);
                    rec.told_at = Some(rec.told_at.map_or(now, |t| t.min(now)));
                }
            }
        }
        // Durable half: the ledger failure-repeat window keys off
        // delivered_at, stamped only now that a failure was returned.
        if let Ok(Some(job)) = self.ledger.get_by_idempotency_key(key) {
            let _ = self.ledger.mark_delivered(&job.id);
        }
    }

    fn total_dispatches_5h(&self) -> i64 {
        self.accounts
            .iter()
            .map(|a| self.ledger.recent_assignment_count(a, 5).unwrap_or(0))
            .sum()
    }
}

// ---------------------------------------------------------------------------
// server JobBackend

impl duetforge_server::JobBackend for LedgerStore {
    fn submit(
        &self,
        req: &duetforge_server::SubmitRequest,
    ) -> Result<(duetforge_server::StoredJob, bool), ForgeError> {
        self.submit_inner(
            &req.idempotency_key,
            &req.fingerprint,
            &req.prompt,
            req.account.as_deref(),
        )
    }

    fn get(&self, job_id: &str) -> Result<duetforge_server::StoredJob, ForgeError> {
        Ok(self.to_stored(&self.ledger.get_job(job_id)?))
    }

    fn cancel(&self, job_id: &str) -> Result<duetforge_server::StoredJob, ForgeError> {
        Ok(self.to_stored(&self.ledger.cancel_job(job_id)?))
    }

    fn finish(
        &self,
        job_id: &str,
        state: duetforge_server::StoredState,
        output: Option<String>,
    ) -> Result<duetforge_server::StoredJob, ForgeError> {
        use duetforge_server::StoredState as S;
        let job = match state {
            S::Completed => {
                let out = output.ok_or_else(|| ForgeError::Other("invalid_output".into()))?;
                self.ledger.record_result(job_id, &out, false)?
            }
            S::Failed => self.ledger.record_failure(job_id, "failed", false)?,
            S::Cancelled => self.ledger.cancel_job(job_id)?,
            S::Expired => self.ledger.record_failure(job_id, "expired", false)?,
            S::Uncertain | S::QuotaExhausted | S::LoginRequired => {
                let core = core_state(state).expect("suspending states map");
                self.ledger
                    .record_outcome(job_id, core, None, Some(state.wire()), false)?
            }
            S::Queued | S::Reserved | S::Running => {
                let core = core_state(state).expect("open states map");
                self.ledger.set_state(job_id, core)?
            }
        };
        Ok(self.to_stored(&job))
    }

    fn auto_key(&self, fingerprint: &str) -> Result<String, ForgeError> {
        self.auto_key_for(fingerprint)
    }

    fn mark_told(&self, key: &str) {
        self.mark_told_inner(key)
    }

    fn account_names(&self) -> Vec<String> {
        self.accounts.clone()
    }

    fn list_jobs(&self) -> Vec<duetforge_server::StoredJob> {
        match self.ledger.list_jobs(None, None, 0) {
            Ok(jobs) => jobs.iter().map(|j| self.to_stored(j)).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn suspend_account(&self, account: &str, reason: &str) -> Result<(), ForgeError> {
        self.ledger.suspend_account(account, reason)
    }

    fn resume_account(&self, account: &str) -> Result<(), ForgeError> {
        self.ledger.resume_account(account)
    }

    fn account_suspended_reason(&self, account: &str) -> Option<String> {
        self.ledger.suspended_reason(account).ok().flatten()
    }

    fn dispatch_count_5h(&self, account: &str) -> i64 {
        self.ledger.recent_assignment_count(account, 5).unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// responses JobSink

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn problem_of(e: &ForgeError) -> duetforge_responses::Problem {
    use duetforge_responses::Problem;
    match e {
        ForgeError::ContentConflict => Problem::new(409, "idempotency_conflict"),
        ForgeError::InputTooLarge { .. } => Problem::new(400, "invalid_prompt"),
        ForgeError::TooManyOpenJobs { .. } => Problem::new(429, "queue_full"),
        ForgeError::QuotaExhausted => Problem::new(429, "quota_exhausted"),
        ForgeError::LoginRequired => Problem::new(403, "login_required"),
        ForgeError::NotFound(_) => Problem::new(404, "job_not_found"),
        ForgeError::Other(m) if m == "accounts_paused" => Problem::new(403, "accounts_paused"),
        ForgeError::Other(m) if m == "unknown_account" => Problem::new(404, "unknown_account"),
        ForgeError::Other(m) if m == "invalid_idempotency_key" => {
            Problem::new(400, "invalid_idempotency_key")
        }
        _ => Problem::new(500, "internal_error"),
    }
}

fn canonical_model_value(m: &Value) -> Option<String> {
    match m.as_str() {
        Some("duetforge") | Some("duetomation") | Some("duet2api") => Some("duetforge".into()),
        _ => None,
    }
}

impl LedgerStore {
    fn check_sink_account(
        &self,
        account: Option<&str>,
    ) -> Result<Option<String>, duetforge_responses::Problem> {
        use duetforge_responses::Problem;
        match account {
            None => Ok(None),
            Some(a) => {
                if !duetforge_ledger::valid_account(a) {
                    return Err(Problem::new(400, "invalid_account"));
                }
                if !self.accounts.iter().any(|x| x == a) {
                    return Err(Problem::new(404, "unknown_account"));
                }
                Ok(Some(a.to_string()))
            }
        }
    }
}

impl duetforge_responses::JobSink for LedgerStore {
    fn submit<'a>(
        &'a self,
        req: &'a duetforge_responses::SubmitRequest,
    ) -> BoxFut<'a, Result<duetforge_responses::JobSnapshot, duetforge_responses::Problem>> {
        Box::pin(async move {
            use duetforge_responses::Problem;
            if !duetforge_responses::valid_idempotency_key(&req.idempotency_key) {
                return Err(Problem::new(400, "invalid_idempotency_key"));
            }
            let model = canonical_model_value(&req.model)
                .ok_or_else(|| Problem::new(400, "invalid_model_or_role"))?;
            let account = self.check_sink_account(req.account.as_deref())?;
            let fingerprint = fingerprint_for(&model, &req.prompt, account.as_deref());
            let (stored, _) = self
                .submit_inner(
                    &req.idempotency_key,
                    &fingerprint,
                    &req.prompt,
                    account.as_deref(),
                )
                .map_err(|e| problem_of(&e))?;
            Ok(self.snapshot_of(&stored.to_core_job()))
        })
    }

    fn get<'a>(
        &'a self,
        job_id: &'a str,
        wait_secs: u64,
    ) -> BoxFut<'a, Result<duetforge_responses::JobSnapshot, duetforge_responses::Problem>> {
        Box::pin(async move {
            use duetforge_responses::Problem;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
            loop {
                match self.ledger.get_job(job_id) {
                    Ok(job) => {
                        let snap = self.snapshot_of(&job);
                        if snap.is_final() || tokio::time::Instant::now() >= deadline {
                            return Ok(snap);
                        }
                    }
                    Err(ForgeError::NotFound(_)) => {
                        return Err(Problem::new(404, "job_not_found"));
                    }
                    Err(e) => return Err(problem_of(&e)),
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
    }

    fn cancel<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFut<'a, Result<duetforge_responses::JobSnapshot, duetforge_responses::Problem>> {
        Box::pin(async move {
            let job = self.ledger.cancel_job(job_id).map_err(|e| problem_of(&e))?;
            Ok(self.snapshot_of(&job))
        })
    }

    fn auto_key<'a>(
        &'a self,
        req: &'a duetforge_responses::AutoKeyRequest,
    ) -> BoxFut<'a, Result<String, duetforge_responses::Problem>> {
        Box::pin(async move {
            let account = self.check_sink_account(req.account.as_deref())?;
            let base =
                duetforge_responses::digest_value(&duetforge_responses::submit_request_value(
                    &req.model,
                    &req.prompt,
                    account.as_deref(),
                ));
            self.auto_key_for(&base).map_err(|e| problem_of(&e))
        })
    }

    fn told<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<(), duetforge_responses::Problem>> {
        Box::pin(async move {
            self.mark_told_inner(key);
            Ok(())
        })
    }

    fn bind_response<'a>(
        &'a self,
        job_id: &'a str,
        settings: &'a duetforge_responses::ResponseSettings,
        auto_key: Option<&'a str>,
    ) -> BoxFut<
        'a,
        Result<
            (duetforge_responses::ResponseSettings, Option<String>),
            duetforge_responses::Problem,
        >,
    > {
        Box::pin(async move {
            use duetforge_responses::Problem;
            let settings_json =
                serde_json::to_string(&settings.value()).unwrap_or_else(|_| "{}".to_string());
            match self.ledger.bind_response(
                job_id,
                &settings_json,
                &settings.fingerprint(),
                auto_key,
            ) {
                Ok((stored_json, _, ak)) => {
                    let parsed: duetforge_responses::ResponseSettings =
                        serde_json::from_str(&stored_json).unwrap_or_else(|_| settings.clone());
                    Ok((parsed, ak))
                }
                Err(ForgeError::ContentConflict) => {
                    Err(Problem::new(409, "response_metadata_conflict"))
                }
                Err(ForgeError::NotFound(_)) => Err(Problem::new(404, "job_not_found")),
                Err(e) => Err(problem_of(&e)),
            }
        })
    }

    fn load_response<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFut<
        'a,
        Result<
            (duetforge_responses::ResponseSettings, Option<String>),
            duetforge_responses::Problem,
        >,
    > {
        Box::pin(async move {
            use duetforge_responses::Problem;
            match self.ledger.load_response(job_id) {
                Ok(Some((json_s, _, ak))) => {
                    let parsed: duetforge_responses::ResponseSettings =
                        serde_json::from_str(&json_s)
                            .map_err(|_| Problem::new(500, "internal_error"))?;
                    Ok((parsed, ak))
                }
                Ok(None) => Err(Problem::new(404, "response_not_found")),
                Err(e) => Err(problem_of(&e)),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// worker WorkerLedger (local browser/api execution loop)

fn worker_err_of(e: &ForgeError, job_id: &str) -> duetforge_worker::error::WorkerError {
    use duetforge_worker::error::WorkerError as W;
    match e {
        ForgeError::NotFound(_) => W::NotFound(job_id.to_string()),
        ForgeError::ContentConflict => W::StaleResult,
        ForgeError::AnswerTooLarge { limit, got } => W::AnswerTooLarge {
            limit: *limit,
            got: *got,
        },
        ForgeError::TooManyOpenJobs { max } => W::QueueFull { max: *max },
        ForgeError::Other(m) if m.contains("invalid_answer") || m.contains("invalid_output") => {
            W::InvalidOutput("invalid_output")
        }
        ForgeError::Other(m) if m == "invalid_idempotency_key" => {
            W::InvalidInput("invalid_idempotency_key")
        }
        _ => W::InvalidConfig(e.to_string()),
    }
}

impl duetforge_worker::ledger::WorkerLedger for LedgerStore {
    fn now(&self) -> i64 {
        self.ledger.now()
    }

    fn submit(
        &self,
        req: duetforge_worker::ledger::SubmitRequest,
    ) -> Result<duetforge_worker::ledger::JobSnapshot, duetforge_worker::error::WorkerError> {
        use duetforge_worker::error::WorkerError as W;
        duetforge_worker::ledger::validate_window(req.ttl_secs)?;
        let account = req.account.clone().unwrap_or_else(|| "default".to_string());
        if !self.accounts.contains(&account) {
            return Err(W::UnknownAccount(account));
        }
        let key = format!("worker.{}", uuid::Uuid::new_v4().simple());
        let fingerprint = fingerprint_for("duetforge", &req.input, req.account.as_deref());
        let job = self
            .ledger
            .get_or_create_job_with_account(Some(&key), &fingerprint, &req.input, &account)
            .map_err(|e| worker_err_of(&e, ""))?;
        let mut snap = self.worker_snapshot(&job.job());
        snap.deadline = snap.created_at + req.ttl_secs as i64;
        Ok(snap)
    }

    fn expire_now(&self) -> Vec<duetforge_worker::ledger::SweepEvent> {
        use duetforge_worker::ledger::SweepEvent;
        let now = self.now();
        let mut events = Vec::new();
        if let Ok(reserved) = self.ledger.list_jobs(None, Some(JobState::Reserved), 0) {
            for job in &reserved {
                if job.reserve_expiry.is_some_and(|t| t < now) {
                    events.push(SweepEvent::ReservationExpired {
                        job_id: job.id.clone(),
                        account: Some(job.account.clone()),
                    });
                }
            }
        }
        let _ = self.ledger.expire_reservations();
        events
    }

    fn reserve(
        &self,
        account: &str,
    ) -> Result<duetforge_worker::ledger::Offer, duetforge_worker::error::WorkerError> {
        use duetforge_server::JobBackend as _;
        use duetforge_worker::error::WorkerError as W;
        use duetforge_worker::ledger::{Offer, ReservedJob, UnavailableReason};
        self.expire_now();
        if !self.accounts.iter().any(|a| a == account) {
            return Err(W::UnknownAccount(account.to_string()));
        }
        if let Some(rp) = self
            .route_paused
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Ok(Offer::Unavailable {
                reason: suspend_reason_parse(&rp).into(),
            });
        }
        if let Some(reason) = self.ledger.suspended_reason(account).ok().flatten() {
            return Ok(Offer::Unavailable {
                reason: suspend_reason_parse(&reason).into(),
            });
        }
        if let Some(cap) = self.duet_cap {
            if self.total_dispatches_5h() >= cap as i64 {
                return Ok(Offer::Unavailable {
                    reason: UnavailableReason::LocalDispatchCap,
                });
            }
        }
        if let Some(cap) = self.account_cap {
            if self.dispatch_count_5h(account) >= cap as i64 {
                return Ok(Offer::Unavailable {
                    reason: UnavailableReason::AccountDispatchCap,
                });
            }
        }
        // Renewal: an unaccepted reservation for this account re-offers
        // with a fresh ticket and the same accept-by (lost-answer recovery).
        if let Ok(reserved) = self
            .ledger
            .list_jobs(Some(account), Some(JobState::Reserved), 0)
        {
            if let Some(job) = reserved.first() {
                let accept_by = job.reserve_expiry.unwrap_or_else(|| self.now() + 120);
                let ticket = uuid::Uuid::new_v4().to_string();
                self.tickets
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(
                        job.id.clone(),
                        TicketRec {
                            account: account.to_string(),
                            ticket: ticket.clone(),
                            accept_by,
                            accepted: false,
                        },
                    );
                return Ok(Offer::Available(ReservedJob {
                    id: job.id.clone(),
                    account: account.to_string(),
                    ticket,
                    accept_by,
                    renewed: true,
                }));
            }
        }
        if let Ok(running) = self
            .ledger
            .list_jobs(Some(account), Some(JobState::Running), 0)
        {
            if !running.is_empty() {
                return Ok(Offer::Unavailable {
                    reason: UnavailableReason::Busy,
                });
            }
        }
        let pending = self
            .ledger
            .pending_jobs(account, 1)
            .map_err(|e| worker_err_of(&e, ""))?;
        let Some(job) = pending.first() else {
            return Ok(Offer::Unavailable {
                reason: UnavailableReason::Empty,
            });
        };
        let accept_by = (job.created_at + duetforge_server::DEFAULT_TTL_SECS as i64)
            .min(self.now() + limits::RESERVE_BODY_WINDOW_SECS as i64);
        self.ledger
            .mark_reserved(&job.id, accept_by)
            .map_err(|e| worker_err_of(&e, &job.id))?;
        let ticket = uuid::Uuid::new_v4().to_string();
        self.tickets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                job.id.clone(),
                TicketRec {
                    account: account.to_string(),
                    ticket: ticket.clone(),
                    accept_by,
                    accepted: false,
                },
            );
        Ok(Offer::Available(ReservedJob {
            id: job.id.clone(),
            account: account.to_string(),
            ticket,
            accept_by,
            renewed: false,
        }))
    }

    fn accept(
        &self,
        account: &str,
        job_id: &str,
        ticket: &str,
    ) -> Result<duetforge_worker::ledger::AcceptedJob, duetforge_worker::error::WorkerError> {
        use duetforge_worker::error::WorkerError as W;
        self.expire_now();
        let mut tickets = self.tickets.lock().unwrap_or_else(|p| p.into_inner());
        let Some(rec) = tickets.get(job_id).cloned_rec() else {
            return Err(W::WrongTicket);
        };
        if rec.account != account || rec.ticket != ticket || self.now() > rec.accept_by {
            return Err(W::WrongTicket);
        }
        if rec.accepted {
            return Err(W::AlreadyDispatched(job_id.to_string()));
        }
        if let Ok(Some(reason)) = self.ledger.suspended_reason(account) {
            return Err(W::DispatchPaused(reason));
        }
        if self
            .route_paused
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            return Err(W::DispatchPaused("accounts_paused".to_string()));
        }
        let job = self
            .ledger
            .get_job(job_id)
            .map_err(|e| worker_err_of(&e, job_id))?;
        if job.state != JobState::Reserved {
            return Err(W::WrongTicket);
        }
        self.ledger
            .mark_running(job_id)
            .map_err(|e| worker_err_of(&e, job_id))?;
        if let Some(r) = tickets.get_mut(job_id) {
            r.accepted = true;
        }
        Ok(duetforge_worker::ledger::AcceptedJob {
            id: job.id.clone(),
            account: account.to_string(),
            input: job.input.clone(),
            deadline: job.created_at + duetforge_server::DEFAULT_TTL_SECS as i64,
            ticket: ticket.to_string(),
        })
    }

    fn finish(
        &self,
        account: &str,
        job_id: &str,
        ticket: &str,
        outcome: duetforge_worker::ledger::Outcome,
        output: Option<String>,
        error: Option<String>,
    ) -> Result<duetforge_worker::ledger::FinishReport, duetforge_worker::error::WorkerError> {
        use duetforge_worker::error::WorkerError as W;
        use duetforge_worker::ledger::{FinishReport, Outcome};
        let rec = {
            let tickets = self.tickets.lock().unwrap_or_else(|p| p.into_inner());
            tickets.get(job_id).cloned_rec()
        };
        let Some(rec) = rec else {
            return Err(W::WrongTicket);
        };
        if rec.account != account || rec.ticket != ticket {
            return Err(W::WrongTicket);
        }
        if !rec.accepted {
            return Err(W::NotReceived);
        }
        let was_ended = self.ledger.ended_at(job_id).ok().flatten().is_some();
        let result = match outcome {
            Outcome::Completed => {
                let out = output.ok_or(W::InvalidOutput("invalid_output"))?;
                self.ledger.record_result(job_id, &out, false)
            }
            Outcome::Failed => {
                self.ledger
                    .record_failure(job_id, error.as_deref().unwrap_or("failed"), false)
            }
            Outcome::Uncertain => self.ledger.record_outcome(
                job_id,
                JobState::Uncertain,
                None,
                Some("uncertain"),
                false,
            ),
            Outcome::QuotaExhausted => self.ledger.record_outcome(
                job_id,
                JobState::QuotaExhausted,
                None,
                Some("quota_exhausted"),
                false,
            ),
            Outcome::LoginRequired => self.ledger.record_outcome(
                job_id,
                JobState::LoginRequired,
                None,
                Some("login_required"),
                false,
            ),
        };
        let job = result.map_err(|e| worker_err_of(&e, job_id))?;
        Ok(FinishReport {
            id: job.id,
            state: worker_state(job.state),
            replay: was_ended,
        })
    }

    fn cancel(
        &self,
        job_id: &str,
    ) -> Result<duetforge_worker::ledger::JobSnapshot, duetforge_worker::error::WorkerError> {
        let job = self
            .ledger
            .cancel_job(job_id)
            .map_err(|e| worker_err_of(&e, job_id))?;
        self.tickets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(job_id);
        Ok(self.worker_snapshot(&job))
    }

    fn get(
        &self,
        job_id: &str,
    ) -> Result<duetforge_worker::ledger::JobSnapshot, duetforge_worker::error::WorkerError> {
        let job = self
            .ledger
            .get_job(job_id)
            .map_err(|e| worker_err_of(&e, job_id))?;
        Ok(self.worker_snapshot(&job))
    }

    fn suspend(
        &self,
        account: &str,
        reason: duetforge_worker::ledger::SuspendReason,
    ) -> Result<(), duetforge_worker::error::WorkerError> {
        use duetforge_worker::error::WorkerError as W;
        if !self.accounts.iter().any(|a| a == account) {
            return Err(W::UnknownAccount(account.to_string()));
        }
        self.ledger
            .suspend_account(account, suspend_reason_str(reason))
            .map_err(|e| worker_err_of(&e, account))
    }

    fn resume_account(&self, account: &str) -> Result<(), duetforge_worker::error::WorkerError> {
        use duetforge_worker::error::WorkerError as W;
        if !self.accounts.iter().any(|a| a == account) {
            return Err(W::UnknownAccount(account.to_string()));
        }
        self.ledger
            .resume_account(account)
            .map_err(|e| worker_err_of(&e, account))
    }

    fn pause_route(&self, reason: duetforge_worker::ledger::SuspendReason) {
        *self.route_paused.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(suspend_reason_str(reason).to_string());
    }

    fn resume_route(&self) {
        *self.route_paused.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn is_suspended(&self, account: &str) -> Option<duetforge_worker::ledger::SuspendReason> {
        self.ledger
            .suspended_reason(account)
            .ok()
            .flatten()
            .map(|r| suspend_reason_parse(&r))
    }

    fn quota(&self) -> duetforge_worker::ledger::QuotaView {
        use duetforge_server::JobBackend as _;
        use duetforge_worker::ledger::{AccountView, QuotaView};
        let since = self.now() - limits::DUET_CAP_WINDOW_HOURS * 3600;
        let oldest = self
            .ledger
            .list_jobs(None, None, 0)
            .unwrap_or_default()
            .iter()
            .filter_map(|j| self.ledger.assigned_at(&j.id).ok().flatten())
            .filter(|t| *t > since)
            .min();
        let accounts: Vec<AccountView> = self
            .accounts
            .iter()
            .map(|a| {
                let dispatches = self.dispatch_count_5h(a).max(0) as usize;
                let mut paused: Option<duetforge_worker::ledger::UnavailableReason> =
                    self.is_suspended(a).map(Into::into);
                if paused.is_none() {
                    if let Some(cap) = self.account_cap {
                        if dispatches >= cap as usize {
                            paused = Some(
                                duetforge_worker::ledger::UnavailableReason::AccountDispatchCap,
                            );
                        }
                    }
                }
                AccountView {
                    account: a.clone(),
                    paused,
                    dispatches_5h: dispatches,
                    cap_5h: self.account_cap,
                    queued_pinned: self.ledger.pending_jobs(a, 0).map(|v| v.len()).unwrap_or(0),
                    in_flight: self
                        .ledger
                        .list_jobs(Some(a), Some(JobState::Reserved), 0)
                        .map(|v| v.len())
                        .unwrap_or(0)
                        + self
                            .ledger
                            .list_jobs(Some(a), Some(JobState::Running), 0)
                            .map(|v| v.len())
                            .unwrap_or(0),
                }
            })
            .collect();
        QuotaView {
            paused: self
                .route_paused
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
                .map(|r| suspend_reason_parse(&r).into()),
            remote_remaining: None,
            local_dispatches_5h: accounts.iter().map(|a| a.dispatches_5h).sum(),
            local_cap_5h: self.duet_cap,
            oldest_dispatch_leaves_at: oldest.map(|t| t + limits::DUET_CAP_WINDOW_HOURS * 3600),
            accounts,
        }
    }

    fn accounts(&self) -> Vec<String> {
        self.accounts.clone()
    }
}

trait ClonedRec {
    fn cloned_rec(&self) -> Option<TicketRec>;
}
impl ClonedRec for Option<&TicketRec> {
    fn cloned_rec(&self) -> Option<TicketRec> {
        self.map(|r| TicketRec {
            account: r.account.clone(),
            ticket: r.ticket.clone(),
            accept_by: r.accept_by,
            accepted: r.accepted,
        })
    }
}

// ---------------------------------------------------------------------------
// executors: browser ask + api send/poll

/// Outcome of one api-mode execution (send + thread poll).
#[derive(Debug, Clone, PartialEq)]
pub enum ApiAskOutcome {
    Completed(String),
    Failed(String),
    Uncertain(String),
    QuotaExhausted,
    LoginRequired,
}

fn map_api_err(e: duetforge_api::ApiError) -> ApiAskOutcome {
    match e.into_forge() {
        ForgeError::LoginRequired => ApiAskOutcome::LoginRequired,
        ForgeError::QuotaExhausted => ApiAskOutcome::QuotaExhausted,
        other => ApiAskOutcome::Failed(other.to_string()),
    }
}

fn thread_messages(data: &Value) -> Vec<Value> {
    if let Some(arr) = data.as_array() {
        return arr.clone();
    }
    for key in ["messages", "items", "thread", "results"] {
        if let Some(arr) = data.get(key).and_then(|v| v.as_array()) {
            return arr.clone();
        }
    }
    if let Some(inner) = data.get("data") {
        return thread_messages(inner);
    }
    Vec::new()
}

fn msg_text(item: &Value) -> Option<String> {
    for key in ["content", "text", "body", "message"] {
        match item.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Some(s.clone()),
            Some(Value::Array(parts)) => {
                let joined: Vec<String> = parts
                    .iter()
                    .filter_map(|p| {
                        p.get("text")
                            .or_else(|| p.get("content"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .or_else(|| p.as_str().map(str::to_string))
                    })
                    .collect();
                if !joined.is_empty() {
                    return Some(joined.join("\n"));
                }
            }
            _ => {}
        }
    }
    None
}

fn msg_role(item: &Value) -> String {
    for key in ["role", "sender", "from", "type"] {
        if let Some(s) = item.get(key).and_then(|v| v.as_str()) {
            return s.to_lowercase();
        }
    }
    if let Some(a) = item.get("author") {
        for key in ["role", "type", "name"] {
            if let Some(s) = a.get(key).and_then(|v| v.as_str()) {
                return s.to_lowercase();
            }
        }
    }
    String::new()
}

fn extract_answer(data: &Value, prompt: &str) -> Option<String> {
    let mut best: Option<String> = None;
    for item in thread_messages(data) {
        let Some(text) = msg_text(&item) else {
            continue;
        };
        if text.trim().is_empty() || text == prompt {
            continue;
        }
        let role = msg_role(&item);
        let userish = role.contains("user") || role.contains("human") || role.contains("client");
        if userish {
            continue;
        }
        // Last non-user, non-prompt text wins (newest message last in the
        // thread payloads the internal API returns).
        best = Some(text);
    }
    best
}

/// Send a prompt through the internal API and poll the thread for the
/// answer. Conservative: if no answer text can be proven before the
/// deadline the outcome is `Uncertain` — the message may have been sent.
pub async fn api_ask(
    client: &duetforge_api::ApiClient<duetforge_api::ReqwestExecutor>,
    prompt: &str,
    timeout_secs: u64,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> ApiAskOutcome {
    use duetforge_api::DuetTransport as _;
    if cancelled() {
        return ApiAskOutcome::Uncertain("cancelled".into());
    }
    match client.send_message(None, prompt).await {
        Err(e) => return map_api_err(e),
        Ok(res) if !res.ok => {
            return match res.status {
                0 | 401 => ApiAskOutcome::LoginRequired,
                429 => ApiAskOutcome::QuotaExhausted,
                _ => ApiAskOutcome::Failed(
                    res.error
                        .unwrap_or_else(|| format!("send failed: {}", res.status)),
                ),
            };
        }
        Ok(_) => {}
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        if cancelled() {
            return ApiAskOutcome::Uncertain("cancelled".into());
        }
        if tokio::time::Instant::now() >= deadline {
            return ApiAskOutcome::Uncertain("api_answer_timeout".into());
        }
        match client.read_thread(None, 32).await {
            Ok(res) if res.ok => {
                if let Some(data) = &res.data {
                    if let Some(answer) = extract_answer(data, prompt) {
                        return ApiAskOutcome::Completed(answer);
                    }
                }
            }
            Ok(res) if res.status == 0 || res.status == 401 => {
                return ApiAskOutcome::LoginRequired;
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(client.task_poll_ms().max(200))).await;
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Worker runner over a browser driver (`ask` engine). Concrete-type
/// impls (the driver trait's native async futures are only provably
/// `Send` concretely, as with the api client).
pub struct BrowserRunner<D> {
    pub driver: Arc<D>,
}

macro_rules! impl_browser_runner {
    ($t:ty) => {
        impl duetforge_worker::runner::JobRunner for BrowserRunner<$t> {
            fn run(
                &self,
                job: duetforge_worker::runner::RunJob,
                cancel: duetforge_worker::runner::CancelToken,
            ) -> impl Future<Output = duetforge_worker::runner::RunOutcome> + Send {
                let driver = self.driver.clone();
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    use duetforge_browser::Outcome;
                    use duetforge_worker::runner::RunOutcome;
                    let timeout = (job.deadline - now_secs()).clamp(1, 3600) as f64;
                    let flag = move || cancel.is_cancelled();
                    if let Err(e) = driver.start().await {
                        return RunOutcome::Failed(e.to_string());
                    }
                    let reply = driver.ask(&job.id, &job.input, timeout, &flag).await;
                    match reply.outcome {
                        Outcome::Completed => match reply.output {
                            Some(out) if !out.trim().is_empty() => RunOutcome::Completed(out),
                            _ => RunOutcome::Uncertain,
                        },
                        Outcome::Failed => {
                            RunOutcome::Failed(reply.code.unwrap_or_else(|| "failed".into()))
                        }
                        Outcome::Uncertain => RunOutcome::Uncertain,
                        Outcome::LoginRequired => RunOutcome::LoginRequired,
                        Outcome::QuotaExhausted => RunOutcome::QuotaExhausted,
                    }
                }
            }
        }
    };
}

impl_browser_runner!(duetforge_browser::cdp_driver::CdpDriver);
impl_browser_runner!(duetforge_browser::mock::MockDriver);

/// Worker runner over the internal API client. Concrete executor: the
/// api trait's native `async fn` futures are only provably `Send` for
/// the concrete reqwest executor (see cli cros-crate note).
pub struct ApiRunner {
    pub client: Arc<duetforge_api::ApiClient<duetforge_api::ReqwestExecutor>>,
}

impl duetforge_worker::runner::JobRunner for ApiRunner {
    fn run(
        &self,
        job: duetforge_worker::runner::RunJob,
        cancel: duetforge_worker::runner::CancelToken,
    ) -> impl Future<Output = duetforge_worker::runner::RunOutcome> + Send {
        let client = self.client.clone();
        async move {
            use duetforge_worker::runner::RunOutcome;
            let timeout = (job.deadline - now_secs()).clamp(1, 3600) as u64;
            let flag = move || cancel.is_cancelled();
            match api_ask(&client, &job.input, timeout, &flag).await {
                ApiAskOutcome::Completed(a) => RunOutcome::Completed(a),
                ApiAskOutcome::Failed(c) => RunOutcome::Failed(c),
                ApiAskOutcome::Uncertain(_) => RunOutcome::Uncertain,
                ApiAskOutcome::QuotaExhausted => RunOutcome::QuotaExhausted,
                ApiAskOutcome::LoginRequired => RunOutcome::LoginRequired,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// chat-engine backends

fn chat_error_for(outcome: &ApiAskOutcome) -> duetforge_chat::ChatError {
    use duetforge_chat::ChatError;
    match outcome {
        ApiAskOutcome::Failed(c) => ChatError::new(c.clone(), 502),
        ApiAskOutcome::Uncertain(_) => ChatError::new("uncertain", 503),
        ApiAskOutcome::QuotaExhausted => ChatError::new("quota_exhausted", 429),
        ApiAskOutcome::LoginRequired => ChatError::new("login_required", 401),
        ApiAskOutcome::Completed(_) => ChatError::new("failed", 502),
    }
}

/// Chat backend over the browser driver.
pub struct BrowserChatBackend {
    pub driver: Arc<duetforge_browser::cdp_driver::CdpDriver>,
}

impl duetforge_chat::ChatBackend for BrowserChatBackend {
    fn run<'a>(
        &'a self,
        request: &'a duetforge_chat::BackendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String, duetforge_chat::ChatError>> + Send + 'a>> {
        Box::pin(async move {
            use duetforge_browser::driver::BrowserDriver as _;
            use duetforge_browser::Outcome;
            let never = || false;
            let reply = self
                .driver
                .ask(&request.job_id, &request.prompt, 600.0, &never)
                .await;
            match reply.outcome {
                Outcome::Completed => match reply.output {
                    Some(out) if !out.trim().is_empty() => Ok(out),
                    _ => Err(duetforge_chat::ChatError::new("uncertain", 503)),
                },
                Outcome::Failed => Err(duetforge_chat::ChatError::new(
                    reply.code.unwrap_or_else(|| "failed".into()),
                    502,
                )),
                Outcome::Uncertain => Err(duetforge_chat::ChatError::new("uncertain", 503)),
                Outcome::LoginRequired => {
                    Err(duetforge_chat::ChatError::new("login_required", 401))
                }
                Outcome::QuotaExhausted => {
                    Err(duetforge_chat::ChatError::new("quota_exhausted", 429))
                }
            }
        })
    }
}

/// Chat backend over the internal API client (concrete executor, as above).
pub struct ApiChatBackend {
    pub client: Arc<duetforge_api::ApiClient<duetforge_api::ReqwestExecutor>>,
}

impl duetforge_chat::ChatBackend for ApiChatBackend {
    fn run<'a>(
        &'a self,
        request: &'a duetforge_chat::BackendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String, duetforge_chat::ChatError>> + Send + 'a>> {
        Box::pin(async move {
            let never = || false;
            match api_ask(&self.client, &request.prompt, 600, &never).await {
                ApiAskOutcome::Completed(a) => Ok(a),
                other => Err(chat_error_for(&other)),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// MCP ForgeBackend over the ledger (+ chat engine)

/// `forge_*` tools backend: submits/status/list go to the durable ledger
/// shared with `serve`; chat goes through the chat engine (join/replay
/// semantics) when one is supplied, else ledger submit + poll.
pub struct LedgerForgeBackend {
    pub store: LedgerStore,
    pub chat_engine: Option<Arc<duetforge_chat::ChatEngine>>,
}

fn forge_view(job: &Job) -> duetforge_mcp::transport::ForgeJobView {
    job.into()
}

impl duetforge_mcp::transport::ForgeBackend for LedgerForgeBackend {
    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn submit_job<'a>(
        &'a self,
        input: &'a str,
        account: Option<&'a str>,
        idempotency_key: Option<&'a str>,
    ) -> impl Future<Output = Result<duetforge_mcp::transport::ForgeSubmitOutcome, ForgeError>> + Send + 'a
    {
        async move {
            let account_str = account.unwrap_or("default");
            let key = idempotency_key
                .map(str::to_string)
                .unwrap_or_else(|| format!("mcp.{}", uuid::Uuid::new_v4().simple()));
            let fingerprint = fingerprint_for("duetforge", input, account);
            let outcome = self
                .store
                .ledger
                .get_or_create_job_with_account(Some(&key), &fingerprint, input, account_str)
                .map_err(paused_error)?;
            let fresh = outcome.is_created();
            Ok(duetforge_mcp::transport::ForgeSubmitOutcome {
                job: forge_view(&outcome.job()),
                deduplicated: !fresh,
            })
        }
    }

    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn chat<'a>(
        &'a self,
        message: &'a str,
        conversation_id: Option<&'a str>,
        idempotency_key: Option<&'a str>,
        timeout_sec: Option<u64>,
    ) -> impl Future<Output = Result<duetforge_mcp::transport::ForgeChatOutcome, ForgeError>> + Send + 'a
    {
        async move {
            let timeout = timeout_sec.unwrap_or(30);
            if let Some(engine) = &self.chat_engine {
                let data = json!({
                    "model": "duetforge",
                    "messages": [{"role": "user", "content": message}],
                    "stream": false,
                });
                // A conversation id scopes keyless identity per conversation
                // (the engine groups by canonical transcript; the id keeps
                // distinct conversations from sharing one key namespace).
                let scoped_key = match (idempotency_key, conversation_id) {
                    (Some(k), _) => Some(k.to_string()),
                    (None, Some(conv)) => Some(format!(
                        "forgechat.{}.{}",
                        duetforge_core::content_hash(conv.as_bytes())
                            .chars()
                            .take(16)
                            .collect::<String>(),
                        duetforge_core::content_hash(message.as_bytes())
                            .chars()
                            .take(16)
                            .collect::<String>()
                    )),
                    (None, None) => None,
                };
                let opts = duetforge_chat::SendOptions {
                    idempotency_key: scoped_key,
                    keyless: Some(true),
                    wait: Some(duetforge_chat::WaitPolicy::Timeout(Duration::from_secs(
                        timeout,
                    ))),
                };
                let outcome = engine
                    .send_chat(&data, &opts)
                    .await
                    .map_err(ForgeError::from)?;
                return chat_outcome_of(&outcome.job, conversation_id);
            }
            // Ledger fallback: submit and poll (execution happens in a
            // `serve` process sharing this ledger, if one is running).
            let key = idempotency_key
                .map(str::to_string)
                .unwrap_or_else(|| format!("mcpchat.{}", uuid::Uuid::new_v4().simple()));
            let fingerprint = fingerprint_for("duetforge", message, None);
            let outcome = self
                .store
                .ledger
                .get_or_create_job_with_account(Some(&key), &fingerprint, message, "default")
                .map_err(paused_error)?;
            let job_id = outcome.job().id;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
            loop {
                let job = self.store.ledger.get_job(&job_id)?;
                if !job.state.is_open() {
                    return chat_outcome_of(&job, conversation_id);
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(ForgeError::StillRunning);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn job_status<'a>(
        &'a self,
        job_id: &'a str,
    ) -> impl Future<Output = Result<duetforge_mcp::transport::ForgeJobView, ForgeError>> + Send + 'a
    {
        async move {
            let job = self.store.ledger.get_job(job_id)?;
            Ok(forge_view(&job))
        }
    }

    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn list_jobs<'a>(
        &'a self,
        state: Option<&'a str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<duetforge_mcp::transport::ForgeJobView>, ForgeError>> + Send + 'a
    {
        async move {
            let mut jobs = self.store.ledger.list_jobs(None, None, 0)?;
            jobs.reverse(); // newest first
            if let Some(want) = state {
                jobs.retain(|j| forge_view(j).state == want);
            }
            if limit > 0 {
                jobs.truncate(limit as usize);
            }
            Ok(jobs.iter().map(forge_view).collect())
        }
    }
}

fn chat_outcome_of(
    job: &Job,
    conversation_id: Option<&str>,
) -> Result<duetforge_mcp::transport::ForgeChatOutcome, ForgeError> {
    use duetforge_mcp::transport::ForgeChatOutcome;
    match job.state {
        JobState::Done => {
            let answer = job
                .answer
                .clone()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| ForgeError::Other("uncertain".into()))?;
            Ok(ForgeChatOutcome {
                job_id: job.id.clone(),
                conversation_id: conversation_id
                    .map(str::to_string)
                    .or_else(|| job.idempotency_key.clone()),
                state: "done".to_string(),
                answer,
            })
        }
        JobState::QuotaExhausted => Err(ForgeError::QuotaExhausted),
        JobState::LoginRequired => Err(ForgeError::LoginRequired),
        _ => Err(ForgeError::Other(
            job.error.clone().unwrap_or_else(|| "job failed".into()),
        )),
    }
}

// ---------------------------------------------------------------------------
// browser MCP transport (real driver behind the MCP trait)

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b_ok<T: serde::Serialize>(v: T) -> duetforge_mcp::transport::ToolOutcome {
    duetforge_mcp::transport::ToolOutcome::ok(serde_json::to_value(v).unwrap_or(Value::Null))
}

// result_large_err: `duetforge_mcp::transport::ToolOutcome` is the public
// error type for MCP tool responses; wrapping it in a smaller type would
// change the public API.
#[allow(clippy::result_large_err)]
fn b_err<T>(
    r: Result<T, duetforge_browser::error::BrowserError>,
) -> Result<T, duetforge_mcp::transport::ToolOutcome> {
    r.map_err(|e| duetforge_mcp::transport::ToolOutcome::err(e.to_string()))
}

/// MCP transport over a concrete browser driver. The driver is shared
/// (Arc) with the chat backend / worker runner in the same process.
pub struct BrowserMcpTransport<D> {
    pub driver: Arc<D>,
    pub store: duetforge_api::SessionStore,
}

macro_rules! impl_browser_transport {
    ($t:ty) => {
        impl duetforge_mcp::transport::DuetTransport for BrowserMcpTransport<$t> {
            fn mode(&self) -> Mode {
                Mode::Browser
            }

            fn status<'a>(&'a self) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    Ok(b_ok(self.driver.status().await))
                }
            }

            fn login<'a>(&'a self, wait_ms: Option<u64>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    let secs = wait_ms.map(|ms| ms / 1000).unwrap_or(120);
                    match self.driver.login(Duration::from_secs(secs)).await {
                        Ok(res) => Ok(duetforge_mcp::transport::ToolOutcome {
                            ok: res.ok,
                            error: if res.ok { None } else { Some("login_required".into()) },
                            status: None,
                            url: Some(res.url),
                            data: Some(json!({"saved": res.saved})),
                            inline_base64: None,
                        }),
                        Err(e) => Ok(duetforge_mcp::transport::ToolOutcome::err(e.to_string())),
                    }
                }
            }

            fn import_cookies<'a>(&'a self, path: &'a str) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    // Persist to the shared session file first (api parity),
                    // then inject into the live browser when possible.
                    let outcome = duetforge_api::import_chrome_cookie_export(
                        std::path::Path::new(path),
                        &self.store,
                    );
                    if !outcome.ok {
                        return Ok(duetforge_mcp::transport::ToolOutcome::err(
                            outcome.error.unwrap_or_else(|| "cookie import failed".into()),
                        ));
                    }
                    let raw = match std::fs::read_to_string(path) {
                        Ok(r) => r,
                        Err(e) => {
                            return Ok(duetforge_mcp::transport::ToolOutcome::err(format!(
                                "cookies saved to session file; re-read failed: {e}"
                            )))
                        }
                    };
                    match duetforge_browser::cookies::parse_chrome_cookie_export(&raw) {
                        Ok(cookies) => match self.driver.import_cookies(&cookies).await {
                            Ok(count) => Ok(b_ok(json!({
                                "cookie_count": outcome.cookie_count,
                                "injected": count,
                                "authenticated": outcome.authenticated,
                            }))),
                            Err(e) => Ok(duetforge_mcp::transport::ToolOutcome::err(format!(
                                "cookies saved to session file; browser injection failed: {e}"
                            ))),
                        },
                        Err(e) => Ok(duetforge_mcp::transport::ToolOutcome::err(e)),
                    }
                }
            }

            fn logout<'a>(&'a self) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    self.store.clear();
                    match self.driver.close().await {
                        Ok(()) => Ok(duetforge_mcp::transport::ToolOutcome::ok(json!({"logged_out": true}))),
                        Err(e) => Ok(duetforge_mcp::transport::ToolOutcome::err(e.to_string())),
                    }
                }
            }

            fn list_channels<'a>(&'a self) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.list_channels().await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn create_channel<'a>(&'a self, _name: &'a str, _objective: Option<&'a str>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    Ok(duetforge_mcp::transport::ToolOutcome::err(
                        "create_channel requires api mode",
                    ))
                }
            }

            fn send_message<'a>(&'a self, message: &'a str, channel_id: Option<&'a str>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.send_message(message, channel_id).await) {
                        Ok(r) => Ok(b_ok(json!({"sent": r.sent, "messages": r.messages}))),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn read_thread<'a>(&'a self, channel_id: Option<&'a str>, limit: u64) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
                    match b_err(self.driver.read_thread(channel_id, limit).await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn search_history<'a>(&'a self, query: &'a str, limit: u64) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
                    match b_err(self.driver.search_history(query, limit).await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn list_tasks<'a>(&'a self, status: Option<&'a str>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.list_tasks(status).await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn get_task<'a>(&'a self, id: &'a str) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.get_task(id).await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn list_approvals<'a>(&'a self) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.list_approvals().await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn respond_to_approval<'a>(&'a self, id: &'a str, approve: bool, note: Option<&'a str>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.respond_to_approval(id, approve, note).await) {
                        Ok((responded, detail)) => Ok(b_ok(json!({"responded": responded, "detail": detail}))),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn get_brief<'a>(&'a self, date: Option<&'a str>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.get_brief(date).await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn list_connectors<'a>(&'a self) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.list_connectors().await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn set_preferences<'a>(&'a self, _prefs: &'a serde_json::Map<String, Value>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    Ok(duetforge_mcp::transport::ToolOutcome::err(
                        "set_preferences requires api mode",
                    ))
                }
            }

            fn screenshot<'a>(&'a self, path: Option<&'a str>, inline: bool) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match self.driver.screenshot(false).await {
                        Ok(bytes) => {
                            let mut data = json!({"bytes": bytes.len()});
                            if let Some(p) = path {
                                match std::fs::write(p, &bytes) {
                                    Ok(()) => data["path"] = json!(p),
                                    Err(e) => {
                                        return Ok(duetforge_mcp::transport::ToolOutcome::err(
                                            format!("screenshot write failed: {e}"),
                                        ))
                                    }
                                }
                            }
                            Ok(duetforge_mcp::transport::ToolOutcome {
                                ok: true,
                                error: None,
                                status: None,
                                url: None,
                                data: Some(data),
                                inline_base64: if inline { Some(base64_encode(&bytes)) } else { None },
                            })
                        }
                        Err(e) => Ok(duetforge_mcp::transport::ToolOutcome::err(e.to_string())),
                    }
                }
            }

            fn dump_page<'a>(&'a self, url: Option<&'a str>) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.dump_page(url).await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn calibrate<'a>(&'a self) -> impl Future<Output = Result<duetforge_mcp::transport::ToolOutcome, ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    match b_err(self.driver.probe_selectors().await) {
                        Ok(v) => Ok(b_ok(v)),
                        Err(o) => Ok(o),
                    }
                }
            }

            fn dispose<'a>(&'a self) -> impl Future<Output = Result<(), ForgeError>> + Send + 'a {
                async move {
                    use duetforge_browser::driver::BrowserDriver as _;
                    self.driver.close().await.map_err(|e| ForgeError::Other(e.to_string()))
                }
            }
        }
    };
}

impl_browser_transport!(duetforge_browser::cdp_driver::CdpDriver);
impl_browser_transport!(duetforge_browser::mock::MockDriver);

// ---------------------------------------------------------------------------
// driver config + responses guard

/// Build a browser driver config from core config + serve/login overrides.
pub fn browser_driver_config(
    core: &duetforge_core::Config,
    chromium: Option<PathBuf>,
    url: Option<String>,
    headless_flag: bool,
) -> duetforge_browser::driver::DriverConfig {
    use duetforge_browser::driver::{DriverConfig, Provider};
    let provider = std::env::var("DUETFORGE_PROVIDER")
        .ok()
        .and_then(|s| Provider::parse(&s).ok())
        .unwrap_or(Provider::Duetomation);
    let home = core.home.clone();
    let mut cfg = DriverConfig::new(
        provider,
        home.join("browser-profile"),
        home.join("receipts"),
    );
    cfg.chromium = chromium;
    if let Some(u) = url {
        cfg.channel = duetforge_browser::driver::href_channel(&u);
        cfg.url = u;
    }
    cfg.headless = headless_flag;
    cfg.apply_core_args(&core.chromium_args);
    cfg.session_file = Some(home.join("session.json"));
    cfg
}

/// Auth/origin guard for the mounted Responses subtree (the server crate
/// guards its own handlers inline; the responses crate delegates auth to
/// the integrator). Owner key from state; `None` = loopback-open.
pub async fn responses_guard(
    axum::extract::State(owner_key): axum::extract::State<Option<String>>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let deny = |status: StatusCode, code: &str, ty: &str| {
        let hint = match code {
            "browser_origin_forbidden" => "Requests from a browser page are refused.",
            _ => "Use the owner key as a Bearer token on this port.",
        };
        (
            status,
            axum::Json(json!({"error": {"code": code, "type": ty, "message": hint}})),
        )
            .into_response()
    };
    if req.headers().contains_key("Origin") {
        return deny(
            StatusCode::FORBIDDEN,
            "browser_origin_forbidden",
            "permission_error",
        );
    }
    if let Some(expected) = &owner_key {
        let auth = req
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok());
        let ok = matches!(auth, Some(a) if a.strip_prefix("Bearer ").map(|t| t == expected.as_str()).unwrap_or(false));
        if !ok {
            let mut resp = deny(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "authentication_error",
            );
            resp.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Bearer"),
            );
            return resp;
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use duetforge_chat::{ChatBackend, ChatError};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fake_clock(t: Arc<std::sync::Mutex<i64>>) -> duetforge_ledger::Clock {
        Arc::new(move || *t.lock().unwrap())
    }

    fn store_at(now: Arc<std::sync::Mutex<i64>>) -> LedgerStore {
        let ledger = Ledger::in_memory_with_clock(fake_clock(now)).unwrap();
        LedgerStore::new(
            ledger,
            "connector",
            vec!["default".into(), "team-a".into()],
            None,
            None,
        )
    }

    fn server_req(key: &str, prompt: &str) -> duetforge_server::SubmitRequest {
        duetforge_server::SubmitRequest {
            idempotency_key: key.into(),
            fingerprint: fingerprint_for("duetforge", prompt, None),
            model: "duetforge".into(),
            role: "worker".into(),
            prompt: prompt.into(),
            ttl_seconds: 3600,
            workspace: "none".into(),
            account: None,
        }
    }

    #[test]
    fn server_backend_dedupe_conflict_and_finish() {
        use duetforge_server::JobBackend as _;
        let store = store_at(Arc::new(std::sync::Mutex::new(100_000)));
        let (job, fresh) = store.submit(&server_req("k1", "hello")).unwrap();
        assert!(fresh);
        let (again, fresh2) = store.submit(&server_req("k1", "hello")).unwrap();
        assert!(!fresh2);
        assert_eq!(again.id, job.id);
        let conflict = server_req("k1", "different");
        assert!(matches!(
            store.submit(&conflict),
            Err(ForgeError::ContentConflict)
        ));
        let done = store
            .finish(
                &job.id,
                duetforge_server::StoredState::Completed,
                Some("answer".into()),
            )
            .unwrap();
        assert_eq!(done.answer.as_deref(), Some("answer"));
        assert_eq!(store.list_jobs().len(), 1);
    }

    #[tokio::test]
    async fn sink_submit_get_bind_and_auto_key_windows() {
        use duetforge_responses::JobSink as _;
        let clock = Arc::new(std::sync::Mutex::new(100_000i64));
        let store = store_at(clock.clone());
        let req = duetforge_responses::SubmitRequest {
            idempotency_key: "rk1".into(),
            model: json!("duetomation"),
            prompt: "prompt one".into(),
            account: None,
            consent: None,
        };
        let snap = duetforge_responses::JobSink::submit(&store, &req)
            .await
            .unwrap();
        assert_eq!(snap.state_str(), "queued");
        let settings = duetforge_responses::ResponseSettings {
            background: true,
            instructions: Some("be brief".into()),
            metadata: Default::default(),
        };
        let (bound, _) = store
            .bind_response(&snap.id, &settings, None)
            .await
            .unwrap();
        assert_eq!(bound, settings);
        let (loaded, _) = store.load_response(&snap.id).await.unwrap();
        assert_eq!(loaded, settings);
        let other = duetforge_responses::ResponseSettings {
            background: false,
            ..settings.clone()
        };
        let err = store
            .bind_response(&snap.id, &other, None)
            .await
            .unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (409, "response_metadata_conflict")
        );
        // durable across a fresh store view over the same ledger clone
        let store2 = LedgerStore::new(
            store.ledger.clone(),
            "connector",
            vec!["default".into(), "team-a".into()],
            None,
            None,
        );
        let (loaded2, _) = store2.load_response(&snap.id).await.unwrap();
        assert_eq!(loaded2, settings);
        // auto-key: joins while unfinished; after finish+delivered failure, window closes
        let areq = duetforge_responses::AutoKeyRequest {
            model: json!("duetomation"),
            prompt: "keyless prompt".into(),
            account: None,
        };
        let k1 = duetforge_responses::JobSink::auto_key(&store, &areq)
            .await
            .unwrap();
        let k2 = duetforge_responses::JobSink::auto_key(&store, &areq)
            .await
            .unwrap();
        assert_eq!(k1, k2);
        // submit under the auto key and finish as failure, told at t
        let sreq = duetforge_responses::SubmitRequest {
            idempotency_key: k1.clone(),
            model: json!("duetomation"),
            prompt: "keyless prompt".into(),
            account: None,
            consent: None,
        };
        let jsnap = duetforge_responses::JobSink::submit(&store, &sreq)
            .await
            .unwrap();
        use duetforge_server::JobBackend as _;
        store
            .finish(&jsnap.id, duetforge_server::StoredState::Failed, None)
            .unwrap();
        store.told(&k1).await.unwrap();
        let k3 = duetforge_responses::JobSink::auto_key(&store, &areq)
            .await
            .unwrap();
        assert_eq!(k3, k1, "failure repeats inside the 60s told window");
        *clock.lock().unwrap() += 61;
        let k4 = duetforge_responses::JobSink::auto_key(&store, &areq)
            .await
            .unwrap();
        assert_ne!(k4, k1, "failure window expired: a fresh key is minted");
    }

    #[test]
    fn worker_reserve_accept_finish_cycle() {
        use duetforge_worker::ledger::WorkerLedger as _;
        let store = store_at(Arc::new(std::sync::Mutex::new(200_000)));
        let sub = store
            .submit(duetforge_worker::ledger::SubmitRequest {
                input: "work please".into(),
                ttl_secs: 3600,
                account: None,
                is_write: false,
            })
            .unwrap();
        let offer = store.reserve("default").unwrap();
        assert!(offer.available(), "{offer:?}");
        let duetforge_worker::ledger::Offer::Available(res) = offer else {
            panic!()
        };
        let accepted = store.accept("default", &res.id, &res.ticket).unwrap();
        assert_eq!(accepted.input, "work please");
        let report = store
            .finish(
                "default",
                &res.id,
                &res.ticket,
                duetforge_worker::ledger::Outcome::Completed,
                Some("done answer".into()),
                None,
            )
            .unwrap();
        assert!(!report.replay);
        let snap = store.get(&sub.id).unwrap();
        assert_eq!(snap.output.as_deref(), Some("done answer"));
        let err = store
            .finish(
                "default",
                &res.id,
                "wrong-ticket",
                duetforge_worker::ledger::Outcome::Completed,
                Some("done answer".into()),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code(), "stale_or_wrong_ticket");
    }

    struct EchoBackend {
        calls: Arc<AtomicUsize>,
        results: Arc<Mutex<VecDeque<Result<String, ChatError>>>>,
    }
    impl ChatBackend for EchoBackend {
        fn run<'a>(
            &'a self,
            _req: &'a duetforge_chat::BackendRequest,
        ) -> Pin<Box<dyn Future<Output = Result<String, ChatError>> + Send + 'a>> {
            let calls = self.calls.clone();
            let results = self.results.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok("echo answer".into()))
            })
        }
    }

    #[tokio::test]
    async fn forge_backend_submit_status_list_chat() {
        use duetforge_mcp::transport::ForgeBackend as _;
        let store = store_at(Arc::new(std::sync::Mutex::new(300_000)));
        let backend = EchoBackend {
            calls: Arc::new(AtomicUsize::new(0)),
            results: Arc::new(Mutex::new(VecDeque::new())),
        };
        let engine = Arc::new(duetforge_chat::ChatEngine::with_keyless(
            Arc::new(backend),
            true,
        ));
        let forge = LedgerForgeBackend {
            store: store.clone(),
            chat_engine: Some(engine),
        };
        let out = forge
            .submit_job("forge prompt", None, Some("fk1"))
            .await
            .unwrap();
        assert!(!out.deduplicated);
        let again = forge
            .submit_job("forge prompt", None, Some("fk1"))
            .await
            .unwrap();
        assert!(again.deduplicated);
        assert_eq!(again.job.id, out.job.id);
        let status = forge.job_status(&out.job.id).await.unwrap();
        assert_eq!(status.state, "pending");
        let list = forge.list_jobs(Some("pending"), 10).await.unwrap();
        assert_eq!(list.len(), 1);
        let chat = forge
            .chat("hello there", None, None, Some(5))
            .await
            .unwrap();
        assert_eq!(chat.answer, "echo answer");
    }

    fn mock_driver() -> Arc<duetforge_browser::mock::MockDriver> {
        use duetforge_browser::driver::{DriverConfig, Provider};
        let base = std::env::temp_dir().join(format!("df-it-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&base).unwrap();
        let cfg = DriverConfig::new(
            Provider::Duetomation,
            base.join("profile"),
            base.join("receipts"),
        );
        Arc::new(duetforge_browser::mock::MockDriver::healthy_duet(cfg))
    }

    #[tokio::test]
    async fn browser_transport_over_mock_driver() {
        use duetforge_browser::driver::BrowserDriver as _;
        use duetforge_mcp::transport::DuetTransport as _;
        let driver = mock_driver();
        driver.start().await.unwrap();
        let store = duetforge_api::SessionStore::new(
            std::env::temp_dir().join(format!("df-sess-{}.json", uuid::Uuid::new_v4().simple())),
        );
        let transport = BrowserMcpTransport {
            driver: driver.clone(),
            store,
        };
        let status = transport.status().await.unwrap();
        assert!(status.ok, "{status:?}");
        let channels = transport.list_channels().await.unwrap();
        assert!(channels.ok, "{channels:?}");
        let sent = transport.send_message("hi", None).await.unwrap();
        assert!(sent.ok, "{sent:?}");
        let shot = transport.screenshot(None, true).await.unwrap();
        assert!(shot.ok, "{shot:?}");
        assert!(shot.inline_base64.as_deref().is_some_and(|s| !s.is_empty()));
        let dup = transport.dump_page(None).await.unwrap();
        assert!(dup.ok, "{dup:?}");
        let create = transport.create_channel("x", None).await.unwrap();
        assert!(!create.ok, "browser-mode create_channel must stay api-only");
    }

    #[tokio::test]
    async fn worker_loop_completes_job_via_mock_browser() {
        use duetforge_browser::driver::BrowserDriver as _;
        use duetforge_worker::WorkerLedger as _;
        let driver = mock_driver();
        driver.start().await.unwrap();
        let store = Arc::new(store_at(Arc::new(std::sync::Mutex::new(now_secs()))));
        store
            .submit(duetforge_worker::ledger::SubmitRequest {
                input: "browser work".into(),
                ttl_secs: 3600,
                account: None,
                is_write: false,
            })
            .unwrap();
        let runner = Arc::new(BrowserRunner { driver });
        let worker = duetforge_worker::Worker::new(
            store.clone(),
            runner,
            duetforge_worker::WorkerConfig::new("default"),
        )
        .unwrap();
        let step = worker.run_once().await.unwrap();
        assert!(
            matches!(step, duetforge_worker::StepOutcome::Completed { .. }),
            "{step:?}"
        );
        let jobs = store.ledger.list_jobs(None, None, 0).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, JobState::Done, "{jobs:?}");
        assert!(jobs[0].answer.as_deref().is_some_and(|a| !a.is_empty()));
    }

    #[test]
    fn base64_roundtrip_shape() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    }
}

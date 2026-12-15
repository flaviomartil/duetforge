//! Reservation ledger trait + in-memory implementation.
//!
//! Behavioral implementation of the `Ledger` reservation core of
//! `ledger` as used by `worker`
//! (`offer` / `accept` / `finish` / `cancel` / `_expire` / `_usage` /
//! `_accounts`), narrowed to what the Rust worker loop needs:
//!
//! * one job per account (offered or running) — `busy`;
//! * reservation (lease) 120s without a body → back to queued (`_expire`),
//!   expiry = `min(deadline, now + 120)`;
//! * job window (`ttl_seconds`) validated 5..=86400 at submit;
//! * `uncertain | quota_exhausted | login_required` finishes, and cancel of a
//!   running job, suspend the owning account; the hold is per-account and is
//!   only cleared by an explicit resume after reconciliation;
//! * route cap (`duet_cap`) and per-account cap over a rolling 5h window,
//!   counting *dispatches only* (`accepted_at > now - 18000`);
//!   `remote_remaining` is always `None` (host-inferred cap, never a
//!   provider-reported remaining count).
//!
//! The durable rusqlite implementation belongs to `duetforge-ledger`; it
//! implements this same [`WorkerLedger`] trait behind the integrator. The
//! in-memory store here is the test implementation.

use crate::clock::Clock;
use crate::error::WorkerError;
use duetforge_core::{limits, JobState as CoreJobState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

/// Seconds a reservation may go without being accepted (`LEASE = 120`).
pub const RESERVE_LEASE_SECS: i64 = limits::RESERVE_BODY_WINDOW_SECS as i64;
/// Rolling cap window in seconds (`WINDOW = 18000`, 5h).
pub const CAP_WINDOW_SECS: i64 = limits::DUET_CAP_WINDOW_HOURS * 3600;
/// Max worker accounts in a pool (`MAX_ACCOUNTS = 32`).
pub const MAX_ACCOUNTS: usize = 32;
/// Default (original) worker account (`DEFAULT_ACCOUNT`).
pub const DEFAULT_ACCOUNT: &str = "default";
/// Max open (queued+offered+running) jobs (`ACTIVE_JOBS = 100`).
pub const MAX_OPEN_JOBS: usize = limits::MAX_OPEN_JOBS;

/// Validate a job window in seconds: 5..=86400 (`TTL_SECONDS`).
pub fn validate_window(secs: u64) -> Result<(), WorkerError> {
    if !(limits::WINDOW_MIN_SECS..=limits::WINDOW_MAX_SECS).contains(&secs) {
        return Err(WorkerError::InvalidWindow {
            secs,
            min: limits::WINDOW_MIN_SECS,
            max: limits::WINDOW_MAX_SECS,
        });
    }
    Ok(())
}

/// `ACCOUNT_NAME = [a-z0-9][a-z0-9_-]{0,31}` (full match, 1..=32 chars).
pub fn valid_account(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 32 {
        return false;
    }
    let first_ok = b[0].is_ascii_lowercase() || b[0].is_ascii_digit();
    first_ok
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// `valid_text(value, maximum)`: non-blank string, no NUL, ≤ maximum
/// UTF-8 bytes. Returns the value unchanged on success.
fn valid_text(value: &str, maximum: usize, err: WorkerError) -> Result<&str, WorkerError> {
    if value.trim().is_empty() || value.contains('\0') || value.len() > maximum {
        return Err(err);
    }
    Ok(value)
}

// --------------------------------------------------------------------- states

/// Job lifecycle, mirroring the `state` strings one-to-one.
///
/// `Offered` is `offered` (reserved, no body delivered yet);
/// `Expired` is `expired` (queued past its deadline, never sent).
/// These do not map 1:1 onto core's `JobState` (no `Expired` there) —
/// see [`State::to_core`] and the crate-level divergence note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Offered,
    Running,
    Completed,
    Failed,
    Cancelled,
    Expired,
    Uncertain,
    QuotaExhausted,
    LoginRequired,
}

impl State {
    pub fn as_str(&self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Offered => "offered",
            State::Running => "running",
            State::Completed => "completed",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Expired => "expired",
            State::Uncertain => "uncertain",
            State::QuotaExhausted => "quota_exhausted",
            State::LoginRequired => "login_required",
        }
    }

    /// `FINAL` states.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            State::Completed
                | State::Failed
                | State::Uncertain
                | State::Cancelled
                | State::Expired
                | State::QuotaExhausted
                | State::LoginRequired
        )
    }

    /// Open = not final (counts queued+offered+running as active).
    pub fn is_open(&self) -> bool {
        matches!(self, State::Queued | State::Offered | State::Running)
    }

    /// `PAUSES`: entering this state suspends the account assignment.
    pub fn suspends_assignment(&self) -> bool {
        matches!(
            self,
            State::Uncertain | State::QuotaExhausted | State::LoginRequired
        )
    }

    /// Map onto core `JobState`. `Expired` has no core counterpart and maps
    /// to `Failed` (lossy — flagged for the integrator; core extension needed
    /// if the HTTP layer must distinguish never-sent-expired from failed).
    pub fn to_core(&self) -> CoreJobState {
        match self {
            State::Queued => CoreJobState::Pending,
            State::Offered => CoreJobState::Reserved,
            State::Running => CoreJobState::Running,
            State::Completed => CoreJobState::Done,
            State::Failed | State::Expired => CoreJobState::Failed,
            State::Cancelled => CoreJobState::Cancelled,
            State::Uncertain => CoreJobState::Uncertain,
            State::QuotaExhausted => CoreJobState::QuotaExhausted,
            State::LoginRequired => CoreJobState::LoginRequired,
        }
    }
}

/// Outcome a worker reports for a running job (`OUTCOMES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Failed,
    Uncertain,
    QuotaExhausted,
    LoginRequired,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Completed => "completed",
            Outcome::Failed => "failed",
            Outcome::Uncertain => "uncertain",
            Outcome::QuotaExhausted => "quota_exhausted",
            Outcome::LoginRequired => "login_required",
        }
    }

    pub fn to_state(&self) -> State {
        match self {
            Outcome::Completed => State::Completed,
            Outcome::Failed => State::Failed,
            Outcome::Uncertain => State::Uncertain,
            Outcome::QuotaExhausted => State::QuotaExhausted,
            Outcome::LoginRequired => State::LoginRequired,
        }
    }

    /// `PAUSES`.
    pub fn suspends_assignment(&self) -> bool {
        matches!(
            self,
            Outcome::Uncertain | Outcome::QuotaExhausted | Outcome::LoginRequired
        )
    }

    pub fn suspend_reason(&self) -> Option<SuspendReason> {
        match self {
            Outcome::Uncertain => Some(SuspendReason::Uncertain),
            Outcome::QuotaExhausted => Some(SuspendReason::QuotaExhausted),
            Outcome::LoginRequired => Some(SuspendReason::LoginRequired),
            _ => None,
        }
    }
}

/// Reason an account (or the whole route) is held. Same strings as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspendReason {
    Uncertain,
    QuotaExhausted,
    LoginRequired,
    Manual,
}

impl SuspendReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            SuspendReason::Uncertain => "uncertain",
            SuspendReason::QuotaExhausted => "quota_exhausted",
            SuspendReason::LoginRequired => "login_required",
            SuspendReason::Manual => "manual",
        }
    }
}

/// Why [`Offer::Unavailable`] was returned. Same strings as `offer`
/// reasons / `_usage` paused values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    Empty,
    Busy,
    Uncertain,
    QuotaExhausted,
    LoginRequired,
    Manual,
    /// Route cap (`duet_cap`) reached: `local_dispatch_cap`.
    LocalDispatchCap,
    /// Per-account cap (`account_cap`) reached: `account_dispatch_cap`.
    AccountDispatchCap,
    /// Every account in the pool is paused, for differing reasons.
    AccountsPaused,
}

impl UnavailableReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            UnavailableReason::Empty => "empty",
            UnavailableReason::Busy => "busy",
            UnavailableReason::Uncertain => "uncertain",
            UnavailableReason::QuotaExhausted => "quota_exhausted",
            UnavailableReason::LoginRequired => "login_required",
            UnavailableReason::Manual => "manual",
            UnavailableReason::LocalDispatchCap => "local_dispatch_cap",
            UnavailableReason::AccountDispatchCap => "account_dispatch_cap",
            UnavailableReason::AccountsPaused => "accounts_paused",
        }
    }
}

impl From<SuspendReason> for UnavailableReason {
    fn from(r: SuspendReason) -> Self {
        match r {
            SuspendReason::Uncertain => UnavailableReason::Uncertain,
            SuspendReason::QuotaExhausted => UnavailableReason::QuotaExhausted,
            SuspendReason::LoginRequired => UnavailableReason::LoginRequired,
            SuspendReason::Manual => UnavailableReason::Manual,
        }
    }
}

// --------------------------------------------------------------------- types

#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub input: String,
    /// Job window (deadline) in seconds, 5..=86400. Default-when-unset is a
    /// caller concern (the default 3600); the store validates strictly.
    pub ttl_secs: u64,
    /// Pin to one account; `None` = first available account at reserve.
    pub account: Option<String>,
    /// Workspace-write jobs serialize against each other (`offer`
    /// write filter). Exec-lock exclusion lives in the workspace crate.
    pub is_write: bool,
}

impl SubmitRequest {
    pub fn new(input: impl Into<String>, ttl_secs: u64) -> Self {
        Self {
            input: input.into(),
            ttl_secs,
            account: None,
            is_write: false,
        }
    }
    pub fn pinned(input: impl Into<String>, ttl_secs: u64, account: impl Into<String>) -> Self {
        Self {
            input: input.into(),
            ttl_secs,
            account: Some(account.into()),
            is_write: false,
        }
    }
}

/// Public snapshot of a job (`public()`): never the input body,
/// never the ticket. The output appears only once finished with one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub id: String,
    /// Owning account once assigned (reserved/accepted/pinned).
    pub account: Option<String>,
    pub state: State,
    pub created_at: i64,
    pub deadline: i64,
    pub accepted_at: Option<i64>,
    pub ended_at: Option<i64>,
    /// Reservation expiry while `Offered` (`offer_until`).
    pub reserve_expiry: Option<i64>,
    pub output: Option<String>,
    pub error: Option<String>,
    pub is_write: bool,
    /// True once the job has been accepted (dispatched) at least once.
    pub dispatch_started: bool,
}

impl JobSnapshot {
    /// `owner_of`: rows without an account belong to `default`.
    pub fn owner(&self) -> &str {
        self.account.as_deref().unwrap_or(DEFAULT_ACCOUNT)
    }
    pub fn to_core_state(&self) -> CoreJobState {
        self.state.to_core()
    }
}

/// Successful reservation. Deliberately carries **no input body** — the body
/// is delivered exactly once, by [`WorkerLedger::accept`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReservedJob {
    pub id: String,
    pub account: String,
    /// Private ticket; only its hash is stored. Never log/return it onward.
    pub ticket: String,
    /// Accept-by timestamp: `min(deadline, reserved_at + 120s)`.
    pub accept_by: i64,
    /// True when this re-reserve renewed an existing reservation for the
    /// same account (lost-answer recovery in multi-account pools): same job,
    /// same `accept_by`, fresh ticket, old ticket dead.
    pub renewed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "available", rename_all = "snake_case")]
pub enum Offer {
    Available(ReservedJob),
    Unavailable { reason: UnavailableReason },
}

impl Offer {
    pub fn available(&self) -> bool {
        matches!(self, Offer::Available(_))
    }
    pub fn reason(&self) -> Option<UnavailableReason> {
        match self {
            Offer::Unavailable { reason } => Some(*reason),
            Offer::Available(_) => None,
        }
    }
}

/// Body delivered once by accept. The stored copy is cleared on accept
/// (sets `prompt=NULL` in the same UPDATE), so a job body can be
/// received exactly once.
#[derive(Debug, Clone, PartialEq)]
pub struct AcceptedJob {
    pub id: String,
    pub account: String,
    pub input: String,
    pub deadline: i64,
    /// Loop-private: needed to report the outcome. Not handed to runners
    /// (see `crate::runner::RunJob`).
    pub ticket: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FinishReport {
    pub id: String,
    pub state: State,
    /// True when the same outcome+output was reported again (idempotent replay).
    pub replay: bool,
}

/// What one expiry sweep changed. The worker loop turns these into events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SweepEvent {
    /// Reservation lapsed with no body delivered: job back to queued.
    /// Only this pre-delivery step may be retried (by any eligible account
    /// the job is pinned/assigned to — the assignment is kept).
    ReservationExpired {
        job_id: String,
        account: Option<String>,
    },
    /// Queued job past its deadline: expired, never dispatched.
    JobExpired { job_id: String },
    /// Running job past its deadline: uncertain + account suspended.
    RunningDeadlineUncertain { job_id: String, account: String },
}

/// Per-account quota view (`_accounts` row).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountView {
    pub account: String,
    pub paused: Option<UnavailableReason>,
    pub dispatches_5h: usize,
    pub cap_5h: Option<u32>,
    pub queued_pinned: usize,
    pub in_flight: usize,
}

impl AccountView {
    pub fn paused_str(&self) -> Option<&'static str> {
        self.paused.map(|r| r.as_str())
    }
}

/// Route quota view (`_usage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaView {
    /// Route-level pause reason, if the route as a whole cannot dispatch.
    pub paused: Option<UnavailableReason>,
    /// Always `None`: the cap is host-inferred, the provider remaining
    /// count is unobservable (hard-codes `remote_remaining=None`).
    pub remote_remaining: Option<u32>,
    pub local_dispatches_5h: usize,
    pub local_cap_5h: Option<u32>,
    pub oldest_dispatch_leaves_at: Option<i64>,
    pub accounts: Vec<AccountView>,
}

impl QuotaView {
    pub fn paused_str(&self) -> Option<&'static str> {
        self.paused.map(|r| r.as_str())
    }
    pub fn account(&self, name: &str) -> Option<&AccountView> {
        self.accounts.iter().find(|a| a.account == name)
    }
}

// --------------------------------------------------------------------- trait

/// The ledger surface the worker loop drives. All methods run the expiry
/// sweep first (`_expire` at the top of every transaction), so time
/// based transitions are always observed before any decision.
pub trait WorkerLedger: Send + Sync {
    fn now(&self) -> i64;

    /// Enqueue a job. Validates window/input/account, enforces the
    /// 100-open-jobs bound. (Idempotency-key dedupe is the durable ledger
    /// crate's `submit`; the in-memory store always creates a fresh job.)
    fn submit(&self, req: SubmitRequest) -> Result<JobSnapshot, WorkerError>;

    /// Run the expiry sweep now; returns what changed, in job order.
    fn expire_now(&self) -> Vec<SweepEvent>;

    /// Reserve (offer) the next eligible queued job for `account`.
    /// Returns no body. Unknown account is an error; busy/empty/paused/cap
    /// are [`Offer::Unavailable`], never errors.
    fn reserve(&self, account: &str) -> Result<Offer, WorkerError>;

    /// Accept a reservation: proof by ticket + owning account, holds and
    /// caps rechecked, body delivered exactly once, dispatch counted.
    fn accept(&self, account: &str, job_id: &str, ticket: &str)
        -> Result<AcceptedJob, WorkerError>;

    /// Report the outcome of a running job. Suspends the account on
    /// uncertain/quota/login. Re-reporting the same outcome+output replays;
    /// anything else on a final job is fenced as a conflict.
    fn finish(
        &self,
        account: &str,
        job_id: &str,
        ticket: &str,
        outcome: Outcome,
        output: Option<String>,
        error: Option<String>,
    ) -> Result<FinishReport, WorkerError>;

    /// Cancel a job. Queued/offered: plain cancel. Running: suspends the
    /// owner as `uncertain` (the remote may or may not have completed).
    /// Final jobs are returned unchanged.
    fn cancel(&self, job_id: &str) -> Result<JobSnapshot, WorkerError>;

    fn get(&self, job_id: &str) -> Result<JobSnapshot, WorkerError>;

    /// Suspend one account's assignment (worker-hold insert semantics of
    /// `_hold_account`: a manual hold never overwrites an existing
    /// hold; any other reason replaces whatever is there).
    fn suspend(&self, account: &str, reason: SuspendReason) -> Result<(), WorkerError>;

    /// Clear one account's hold. The caller asserts reconciliation is done
    /// (provider conversation checked); this never retries the old job.
    fn resume_account(&self, account: &str) -> Result<(), WorkerError>;

    /// Route-wide hold (`_route_hold`: manual overwrites; a
    /// non-manual reason never overwrites an existing manual hold).
    fn pause_route(&self, reason: SuspendReason);
    fn resume_route(&self);

    fn is_suspended(&self, account: &str) -> Option<SuspendReason>;

    fn quota(&self) -> QuotaView;
    fn accounts(&self) -> Vec<String>;
}

// --------------------------------------------------------------------- store

#[derive(Debug, Clone)]
pub struct LedgerConfig {
    /// Account pool. 1..=32 unique valid names, must contain `default`.
    pub accounts: Vec<String>,
    /// Route cap (`--duet-cap`): max dispatches per rolling 5h, None = unlimited.
    pub duet_cap: Option<u32>,
    /// Per-account cap (`--account-cap`) over the same window.
    pub account_cap: Option<u32>,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self {
            accounts: vec![DEFAULT_ACCOUNT.to_string()],
            duet_cap: None,
            account_cap: None,
        }
    }
}

#[derive(Debug)]
struct JobRecord {
    id: String,
    account: Option<String>,
    state: State,
    input: Option<String>,
    output: Option<String>,
    error: Option<String>,
    created_at: i64,
    deadline: i64,
    reserve_expiry: Option<i64>,
    ticket_hash: Option<String>,
    accepted_at: Option<i64>,
    ended_at: Option<i64>,
    completion_hash: Option<String>,
    is_write: bool,
}

impl JobRecord {
    fn owner(&self) -> &str {
        self.account.as_deref().unwrap_or(DEFAULT_ACCOUNT)
    }
    fn snapshot(&self) -> JobSnapshot {
        JobSnapshot {
            id: self.id.clone(),
            account: self.account.clone(),
            state: self.state,
            created_at: self.created_at,
            deadline: self.deadline,
            accepted_at: self.accepted_at,
            ended_at: self.ended_at,
            reserve_expiry: self.reserve_expiry,
            output: self.output.clone(),
            error: self.error.clone(),
            is_write: self.is_write,
            dispatch_started: self.accepted_at.is_some(),
        }
    }
}

#[derive(Debug)]
struct Inner {
    jobs: Vec<JobRecord>,
    account_holds: HashMap<String, SuspendReason>,
    route_hold: Option<SuspendReason>,
}

/// In-memory [`WorkerLedger`] with an injectable clock. Single-process,
/// mutex-guarded; every public method is one short critical section and
/// never runs user code (runners) under the lock.
#[derive(Debug)]
pub struct InMemoryLedger<C: Clock> {
    clock: C,
    cfg: LedgerConfig,
    inner: Mutex<Inner>,
}

impl<C: Clock> InMemoryLedger<C> {
    pub fn new(clock: C, cfg: LedgerConfig) -> Result<Self, WorkerError> {
        validate_pool(&cfg)?;
        if let Some(cap) = cfg.duet_cap {
            if cap == 0 {
                return Err(WorkerError::InvalidConfig("duet_cap must be >= 1".into()));
            }
        }
        if let Some(cap) = cfg.account_cap {
            if cap == 0 {
                return Err(WorkerError::InvalidConfig(
                    "account_cap must be >= 1".into(),
                ));
            }
        }
        Ok(Self {
            clock,
            cfg,
            inner: Mutex::new(Inner {
                jobs: Vec::new(),
                account_holds: HashMap::new(),
                route_hold: None,
            }),
        })
    }

    pub fn with_defaults(clock: C) -> Self {
        // `LedgerConfig::default()` is valid by construction (pool `["default"]`,
        // no caps), so build directly instead of going through validation.
        Self {
            clock,
            cfg: LedgerConfig::default(),
            inner: Mutex::new(Inner {
                jobs: Vec::new(),
                account_holds: HashMap::new(),
                route_hold: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    // -- expiry -----------------------------------------------------------

    /// `_expire`. Order matters: lapsed reservations requeue first,
    /// then queued deadlines expire, then running deadlines go uncertain.
    fn expire_locked(inner: &mut Inner, now: i64) -> Vec<SweepEvent> {
        let mut events = Vec::new();
        for job in inner.jobs.iter_mut() {
            if job.state == State::Offered && job.reserve_expiry.is_some_and(|e| e <= now) {
                job.state = State::Queued;
                job.reserve_expiry = None;
                job.ticket_hash = None;
                events.push(SweepEvent::ReservationExpired {
                    job_id: job.id.clone(),
                    account: job.account.clone(),
                });
            }
        }
        for job in inner.jobs.iter_mut() {
            if job.state == State::Queued && job.deadline <= now {
                job.state = State::Expired;
                job.input = None;
                job.ended_at = Some(now);
                events.push(SweepEvent::JobExpired {
                    job_id: job.id.clone(),
                });
            }
        }
        let mut overdue: Vec<(String, String)> = Vec::new();
        for job in inner.jobs.iter_mut() {
            if job.state == State::Running && job.deadline <= now {
                job.state = State::Uncertain;
                job.ended_at = Some(now);
                job.ticket_hash = None;
                job.input = None;
                overdue.push((job.id.clone(), job.owner().to_string()));
            }
        }
        for (job_id, account) in overdue {
            hold_account(inner, &account, SuspendReason::Uncertain);
            events.push(SweepEvent::RunningDeadlineUncertain { job_id, account });
        }
        events
    }

    // -- quota helpers (lock held) ----------------------------------------

    fn dispatches_route(inner: &Inner, now: i64) -> (usize, Option<i64>) {
        let since = now - CAP_WINDOW_SECS;
        let mut count = 0usize;
        let mut oldest: Option<i64> = None;
        for job in &inner.jobs {
            if let Some(at) = job.accepted_at {
                if at > since {
                    count += 1;
                    oldest = Some(oldest.map_or(at, |o: i64| o.min(at)));
                }
            }
        }
        (count, oldest)
    }

    fn dispatches_account(inner: &Inner, account: &str, now: i64) -> usize {
        let since = now - CAP_WINDOW_SECS;
        inner
            .jobs
            .iter()
            .filter(|j| j.owner() == account && j.accepted_at.is_some_and(|at| at > since))
            .count()
    }

    fn account_paused(&self, inner: &Inner, account: &str, now: i64) -> Option<UnavailableReason> {
        if let Some(reason) = inner.account_holds.get(account) {
            return Some((*reason).into());
        }
        if let Some(cap) = self.cfg.account_cap {
            if Self::dispatches_account(inner, account, now) >= cap as usize {
                return Some(UnavailableReason::AccountDispatchCap);
            }
        }
        None
    }

    /// `_usage` paused computation (minus the billing gate, which
    /// belongs to the durable ledger/server layer).
    fn route_paused(&self, inner: &Inner, now: i64) -> Option<UnavailableReason> {
        let mut paused: Option<UnavailableReason> = inner.route_hold.map(Into::into);
        if paused.is_none() {
            let stopped: Vec<UnavailableReason> = self
                .cfg
                .accounts
                .iter()
                .filter_map(|a| self.account_paused(inner, a, now))
                .collect();
            if stopped.len() == self.cfg.accounts.len() && !stopped.is_empty() {
                paused = Some(if stopped.iter().all(|r| *r == stopped[0]) {
                    stopped[0]
                } else {
                    UnavailableReason::AccountsPaused
                });
            }
        }
        if paused.is_none() {
            if let Some(cap) = self.cfg.duet_cap {
                let (count, _) = Self::dispatches_route(inner, now);
                if count >= cap as usize {
                    paused = Some(UnavailableReason::LocalDispatchCap);
                }
            }
        }
        paused
    }

    fn find_job<'a>(inner: &'a Inner, job_id: &str) -> Option<&'a JobRecord> {
        inner.jobs.iter().find(|j| j.id == job_id)
    }

    /// `_proof`: transport is fixed in this crate; account must be
    /// in the pool, ticket hash must match, owner must be the caller.
    /// Returns the job's index on success.
    fn proof_idx(
        &self,
        inner: &Inner,
        account: &str,
        job_id: &str,
        ticket: &str,
    ) -> Result<usize, WorkerError> {
        let known = self.cfg.accounts.iter().any(|a| a == account);
        let idx = inner.jobs.iter().position(|j| j.id == job_id);
        let ok = known
            && idx.is_some_and(|i| {
                let r = &inner.jobs[i];
                r.ticket_hash.is_some()
                    && r.ticket_hash.as_deref() == Some(ticket_hash(ticket).as_str())
                    && r.owner() == account
            });
        match idx {
            Some(i) if ok => Ok(i),
            _ => Err(WorkerError::WrongTicket),
        }
    }
}

/// `_hold_account` ON CONFLICT semantics: insert if absent; a new
/// `manual` never overwrites an existing hold; any other reason replaces.
fn hold_account(inner: &mut Inner, account: &str, reason: SuspendReason) {
    use std::collections::hash_map::Entry;
    match inner.account_holds.entry(account.to_string()) {
        Entry::Vacant(e) => {
            e.insert(reason);
        }
        Entry::Occupied(mut e) => {
            if reason != SuspendReason::Manual {
                e.insert(reason);
            }
        }
    }
}

/// `_route_hold`: manual overwrites; non-manual never replaces manual.
fn hold_route(inner: &mut Inner, reason: SuspendReason) {
    let replace = match inner.route_hold {
        None => true,
        Some(SuspendReason::Manual) => reason == SuspendReason::Manual,
        Some(_) => true,
    };
    if replace {
        inner.route_hold = Some(reason);
    }
}

fn ticket_hash(ticket: &str) -> String {
    duetforge_core::content_hash(ticket.as_bytes())
}

fn completion_hash(outcome: Outcome, output: Option<&str>) -> String {
    //: digest([outcome, output]) — canonical JSON of the pair.
    let canonical = serde_json::json!([outcome.as_str(), output]).to_string();
    duetforge_core::content_hash(canonical.as_bytes())
}

fn validate_pool(cfg: &LedgerConfig) -> Result<(), WorkerError> {
    if cfg.accounts.is_empty() || cfg.accounts.len() > MAX_ACCOUNTS {
        return Err(WorkerError::InvalidAccount(format!(
            "pool size {} outside 1..={MAX_ACCOUNTS}",
            cfg.accounts.len()
        )));
    }
    for name in &cfg.accounts {
        if !valid_account(name) {
            return Err(WorkerError::InvalidAccount(name.clone()));
        }
    }
    let mut seen = std::collections::HashSet::new();
    for name in &cfg.accounts {
        if !seen.insert(name.clone()) {
            return Err(WorkerError::InvalidAccount(format!(
                "duplicate account {name}"
            )));
        }
    }
    if !cfg.accounts.iter().any(|a| a == DEFAULT_ACCOUNT) {
        return Err(WorkerError::InvalidAccount(
            "pool must contain the default account".into(),
        ));
    }
    Ok(())
}

impl<C: Clock> WorkerLedger for InMemoryLedger<C> {
    fn now(&self) -> i64 {
        self.clock.now_secs()
    }

    fn submit(&self, req: SubmitRequest) -> Result<JobSnapshot, WorkerError> {
        validate_window(req.ttl_secs)?;
        valid_text(
            &req.input,
            limits::INPUT_MAX_BYTES,
            WorkerError::InvalidInput("invalid_prompt"),
        )?;
        if let Some(account) = &req.account {
            if !valid_account(account) {
                return Err(WorkerError::InvalidAccount(account.clone()));
            }
            if !self.cfg.accounts.iter().any(|a| a == account) {
                return Err(WorkerError::UnknownAccount(account.clone()));
            }
        }
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);
        let open = inner.jobs.iter().filter(|j| j.state.is_open()).count();
        if open >= MAX_OPEN_JOBS {
            return Err(WorkerError::QueueFull { max: MAX_OPEN_JOBS });
        }
        let job = JobRecord {
            id: uuid::Uuid::new_v4().to_string(),
            account: req.account.clone(),
            state: State::Queued,
            input: Some(req.input),
            output: None,
            error: None,
            created_at: now,
            deadline: now + req.ttl_secs as i64,
            reserve_expiry: None,
            ticket_hash: None,
            accepted_at: None,
            ended_at: None,
            completion_hash: None,
            is_write: req.is_write,
        };
        let snapshot = job.snapshot();
        inner.jobs.push(job);
        Ok(snapshot)
    }

    fn expire_now(&self) -> Vec<SweepEvent> {
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now)
    }

    fn reserve(&self, account: &str) -> Result<Offer, WorkerError> {
        if !self.cfg.accounts.iter().any(|a| a == account) {
            return Err(WorkerError::UnknownAccount(account.to_string()));
        }
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);

        // Paused check first (`offer`): route, then this account.
        if let Some(reason) = self.route_paused(&inner, now) {
            return Ok(Offer::Unavailable { reason });
        }
        if let Some(reason) = self.account_paused(&inner, account, now) {
            return Ok(Offer::Unavailable { reason });
        }

        // One job per account (offered or running).
        let mine_idx = inner.jobs.iter().position(|j| {
            matches!(j.state, State::Offered | State::Running) && j.owner() == account
        });
        if let Some(idx) = mine_idx {
            let job = &inner.jobs[idx];
            // Lost-answer renewal: same account re-reserving its offered job
            // in a multi-account pool gets the same reservation with a fresh
            // ticket and the same accept_by; the old ticket dies. Single
            // account pools keep the plain `busy`.
            if job.state == State::Offered && self.cfg.accounts.len() > 1 {
                let ticket = uuid::Uuid::new_v4().simple().to_string();
                let accept_by = job.reserve_expiry.unwrap_or(now);
                let id = job.id.clone();
                inner.jobs[idx].ticket_hash = Some(ticket_hash(&ticket));
                inner.jobs[idx].account = Some(account.to_string());
                return Ok(Offer::Available(ReservedJob {
                    id,
                    account: account.to_string(),
                    ticket,
                    accept_by,
                    renewed: true,
                }));
            }
            return Ok(Offer::Unavailable {
                reason: UnavailableReason::Busy,
            });
        }

        // Oldest eligible queued job (FIFO by creation sequence).
        let write_in_flight = inner
            .jobs
            .iter()
            .any(|j| j.is_write && matches!(j.state, State::Offered | State::Running));
        let candidate_idx = inner.jobs.iter().position(|j| {
            j.state == State::Queued
                && j.account.as_deref().is_none_or(|a| a == account)
                && !(j.is_write && write_in_flight)
        });
        let Some(idx) = candidate_idx else {
            return Ok(Offer::Unavailable {
                reason: UnavailableReason::Empty,
            });
        };
        let ticket = uuid::Uuid::new_v4().simple().to_string();
        let job = &mut inner.jobs[idx];
        let accept_by = job.deadline.min(now + RESERVE_LEASE_SECS);
        job.state = State::Offered;
        job.reserve_expiry = Some(accept_by);
        job.ticket_hash = Some(ticket_hash(&ticket));
        job.account = Some(account.to_string());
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
    ) -> Result<AcceptedJob, WorkerError> {
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);
        // Proof first (also covers unknown job ids: `_proof` fails
        // stale_or_wrong_ticket rather than job_not_found here).
        let idx = self.proof_idx(&inner, account, job_id, ticket)?;
        let job = &inner.jobs[idx];
        if job.state != State::Offered {
            return Err(WorkerError::AlreadyDispatched(
                job.state.as_str().to_string(),
            ));
        }
        // Holds and caps rechecked at dispatch (`accept`).
        if let Some(reason) = self.route_paused(&inner, now) {
            return Err(WorkerError::DispatchPaused(reason.as_str().to_string()));
        }
        if let Some(reason) = self.account_paused(&inner, account, now) {
            return Err(WorkerError::DispatchPaused(reason.as_str().to_string()));
        }
        let job = &mut inner.jobs[idx];
        job.state = State::Running;
        job.accepted_at = Some(now);
        job.reserve_expiry = None;
        // Body delivered exactly once: clear the stored copy now.
        let input = job.input.take().unwrap_or_default();
        Ok(AcceptedJob {
            id: job.id.clone(),
            account: account.to_string(),
            input,
            deadline: job.deadline,
            ticket: ticket.to_string(),
        })
    }

    fn finish(
        &self,
        account: &str,
        job_id: &str,
        ticket: &str,
        outcome: Outcome,
        output: Option<String>,
        error: Option<String>,
    ) -> Result<FinishReport, WorkerError> {
        // Validation before any state work (`finish` head).
        if outcome == Outcome::Completed {
            let out = output.as_deref().unwrap_or("");
            if out.len() > limits::ANSWER_MAX_BYTES {
                return Err(WorkerError::AnswerTooLarge {
                    limit: limits::ANSWER_MAX_BYTES,
                    got: out.len(),
                });
            }
            valid_text(
                out,
                limits::ANSWER_MAX_BYTES,
                WorkerError::InvalidOutput("invalid_output"),
            )?;
        } else if output.is_some() {
            return Err(WorkerError::OutputNotAllowed);
        }
        let hash = completion_hash(outcome, output.as_deref());

        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);
        let idx = self.proof_idx(&inner, account, job_id, ticket)?;
        let job = &inner.jobs[idx];
        if job.state != State::Running {
            if job.state == State::Offered {
                return Err(WorkerError::NotReceived);
            }
            // Final (or not-yet-dispatched): exact replay or fenced conflict.
            if job.completion_hash.as_deref() == Some(hash.as_str()) {
                return Ok(FinishReport {
                    id: job_id.to_string(),
                    state: job.state,
                    replay: true,
                });
            }
            return Err(WorkerError::StaleResult);
        }
        let job = &mut inner.jobs[idx];
        job.state = outcome.to_state();
        job.output = if outcome == Outcome::Completed {
            output
        } else {
            None
        };
        job.error = if outcome == Outcome::Completed {
            None
        } else {
            error
        };
        job.ended_at = Some(now);
        job.completion_hash = Some(hash);
        job.input = None;
        // ticket_hash kept (like) so an exact re-report can replay;
        // a divergent one is fenced by the completion hash above.
        if let Some(reason) = outcome.suspend_reason() {
            hold_account(&mut inner, account, reason);
        }
        Ok(FinishReport {
            id: job_id.to_string(),
            state: outcome.to_state(),
            replay: false,
        })
    }

    fn cancel(&self, job_id: &str) -> Result<JobSnapshot, WorkerError> {
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);
        let Some(idx) = inner.jobs.iter().position(|j| j.id == job_id) else {
            return Err(WorkerError::NotFound(job_id.to_string()));
        };
        let job = &mut inner.jobs[idx];
        if !job.state.is_final() {
            if job.state == State::Running {
                let owner = job.owner().to_string();
                job.state = State::Cancelled;
                job.ended_at = Some(now);
                job.ticket_hash = None;
                job.input = None;
                hold_account(&mut inner, &owner, SuspendReason::Uncertain);
            } else {
                job.state = State::Cancelled;
                job.ended_at = Some(now);
                job.ticket_hash = None;
                job.input = None;
                job.reserve_expiry = None;
            }
        }
        Ok(inner.jobs[idx].snapshot())
    }

    fn get(&self, job_id: &str) -> Result<JobSnapshot, WorkerError> {
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);
        Self::find_job(&inner, job_id)
            .map(|j| j.snapshot())
            .ok_or_else(|| WorkerError::NotFound(job_id.to_string()))
    }

    fn suspend(&self, account: &str, reason: SuspendReason) -> Result<(), WorkerError> {
        if !self.cfg.accounts.iter().any(|a| a == account) {
            return Err(WorkerError::UnknownAccount(account.to_string()));
        }
        let mut inner = self.lock();
        let _ = Self::expire_locked(&mut inner, self.clock.now_secs());
        hold_account(&mut inner, account, reason);
        Ok(())
    }

    fn resume_account(&self, account: &str) -> Result<(), WorkerError> {
        if !self.cfg.accounts.iter().any(|a| a == account) {
            return Err(WorkerError::UnknownAccount(account.to_string()));
        }
        let mut inner = self.lock();
        inner.account_holds.remove(account);
        Ok(())
    }

    fn pause_route(&self, reason: SuspendReason) {
        let mut inner = self.lock();
        hold_route(&mut inner, reason);
    }

    fn resume_route(&self) {
        let mut inner = self.lock();
        inner.route_hold = None;
    }

    fn is_suspended(&self, account: &str) -> Option<SuspendReason> {
        self.lock().account_holds.get(account).copied()
    }

    fn quota(&self) -> QuotaView {
        let mut inner = self.lock();
        let now = self.clock.now_secs();
        Self::expire_locked(&mut inner, now);
        let (route_count, oldest) = Self::dispatches_route(&inner, now);
        let accounts = self
            .cfg
            .accounts
            .iter()
            .map(|name| {
                let queued_pinned = inner
                    .jobs
                    .iter()
                    .filter(|j| {
                        j.state == State::Queued && j.account.as_deref() == Some(name.as_str())
                    })
                    .count();
                let in_flight = inner
                    .jobs
                    .iter()
                    .filter(|j| {
                        j.owner() == name.as_str()
                            && matches!(j.state, State::Offered | State::Running)
                    })
                    .count();
                AccountView {
                    account: name.clone(),
                    paused: self.account_paused(&inner, name, now),
                    dispatches_5h: Self::dispatches_account(&inner, name, now),
                    cap_5h: self.cfg.account_cap,
                    queued_pinned,
                    in_flight,
                }
            })
            .collect();
        QuotaView {
            paused: self.route_paused(&inner, now),
            remote_remaining: None,
            local_dispatches_5h: route_count,
            local_cap_5h: self.cfg.duet_cap,
            oldest_dispatch_leaves_at: oldest.map(|o| o + CAP_WINDOW_SECS),
            accounts,
        }
    }

    fn accounts(&self) -> Vec<String> {
        self.cfg.accounts.clone()
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::clock::FakeClock;

    fn ledger(clock: FakeClock, cfg: LedgerConfig) -> InMemoryLedger<FakeClock> {
        InMemoryLedger::new(clock, cfg).expect("valid test config")
    }

    #[test]
    fn account_name_rules_match_python() {
        assert!(valid_account("default"));
        assert!(valid_account("a"));
        assert!(valid_account("a-1_b"));
        assert!(valid_account(&"a".repeat(32)));
        assert!(!valid_account(""));
        assert!(!valid_account("UPPER"));
        assert!(!valid_account("../owner"));
        assert!(!valid_account(&"a".repeat(33)));
        assert!(!valid_account("-lead"));
        assert!(!valid_account("_lead"));
    }

    #[test]
    fn window_bounds() {
        assert!(validate_window(4).is_err());
        assert!(validate_window(5).is_ok());
        assert!(validate_window(86_400).is_ok());
        assert!(validate_window(86_401).is_err());
        assert_eq!(validate_window(4).unwrap_err().code(), "invalid_ttl");
    }

    #[test]
    fn pool_validation() {
        let clock = FakeClock::new(0);
        let bad = LedgerConfig {
            accounts: vec!["red".into()],
            ..Default::default()
        };
        assert!(InMemoryLedger::new(clock.clone(), bad).is_err());
        let dup = LedgerConfig {
            accounts: vec!["default".into(), "default".into()],
            ..Default::default()
        };
        assert!(InMemoryLedger::new(clock.clone(), dup).is_err());
        let many = LedgerConfig {
            accounts: std::iter::once("default".to_string())
                .chain((0..32).map(|i| format!("a{i}")))
                .collect(),
            ..Default::default()
        };
        assert!(InMemoryLedger::new(clock, many).is_err()); // 33 > 32
    }

    #[test]
    fn reserve_expiry_is_min_of_deadline_and_lease() {
        let clock = FakeClock::new(1_000);
        let db = ledger(clock.clone(), LedgerConfig::default());
        let job = db.submit(SubmitRequest::new("hello", 300)).unwrap();
        let offer = db.reserve("default").unwrap();
        match offer {
            Offer::Available(r) => {
                assert_eq!(r.id, job.id);
                assert_eq!(r.accept_by, 1_000 + RESERVE_LEASE_SECS);
                assert!(!r.renewed);
            }
            _ => panic!("expected available"),
        }
        // ttl 5 < lease 120: expiry is the deadline.
        let clock2 = FakeClock::new(1_000);
        let db2 = ledger(clock2, LedgerConfig::default());
        db2.submit(SubmitRequest::new("short", 5)).unwrap();
        match db2.reserve("default").unwrap() {
            Offer::Available(r) => assert_eq!(r.accept_by, 1_005),
            _ => panic!("expected available"),
        }
    }

    #[test]
    fn manual_account_hold_not_overwritten_by_manual_but_replaced_by_quota() {
        // _hold_account: excluded.reason='manual' never updates.
        let clock = FakeClock::new(0);
        let db = ledger(clock, LedgerConfig::default());
        db.suspend("default", SuspendReason::QuotaExhausted)
            .unwrap();
        db.suspend("default", SuspendReason::Manual).unwrap();
        assert_eq!(
            db.is_suspended("default"),
            Some(SuspendReason::QuotaExhausted)
        );
        db.suspend("default", SuspendReason::LoginRequired).unwrap();
        assert_eq!(
            db.is_suspended("default"),
            Some(SuspendReason::LoginRequired)
        );
    }
}

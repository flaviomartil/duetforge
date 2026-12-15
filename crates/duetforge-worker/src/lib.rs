//! duetforge-worker — reservation/execute/cancel loop, per-account suspend.
//!
//! Behavioral `worker` (connector surface:
//! reserve → receive → report) over the reservation core of
//! `ledger` (`offer`/`accept`/`finish`/`cancel`/
//! `_expire`/`_usage`), plus `OPERATIONS.md` recovery rules. See AGENTS.md
//! for the port contract and the non-negotiable limits.
//!
//! # Model
//!
//! * One [`Worker`] loop per account, all sharing one [`WorkerLedger`]
//!   store (the durable rusqlite ledger implements the same trait; this
//!   crate ships [`InMemoryLedger`] as the test store).
//! * The loop reserves (`reserve`, 120s lease, no body), accepts (body
//!   delivered exactly once, dispatch counted for the 5h caps), executes
//!   via the injected [`JobRunner`] (api/browser), and reports the outcome.
//! * `uncertain | quota_exhausted | login_required` outcomes, external
//!   cancel of a running job, a running job passing its deadline, and
//!   shutdown-during-run suspend the account's assignment. The causing job
//!   is final and never retried; resume is an explicit operator action
//!   after reconciliation ([`Worker::resume_account`]).
//! * Caps: route `--duet-cap` and per-account `--account-cap` over the
//!   rolling 5h window count dispatches only. `remote_remaining` is
//!   always `None` — the cap is host-inferred.
//!
//! # Interpretation note (window vs lease)
//!
//! The task statement phrases reserve as `reserve(account, window)` with
//! the window in 5..=86400s. In the spec those are two distinct
//! constants: the job *window* (`ttl_seconds`, 5..=86400, validated at
//! submit — here [`SubmitRequest::ttl_secs`] via [`validate_window`]) and
//! the reservation *lease* (120s, `min(deadline, now+120)` at reserve).
//! This crate ports both constants as-is rather than collapsing them.
//!
//! # Divergences from the spec (also in the agent output)
//!
//! * No billing gate (`plan_consent` / `duet_credit_source_unverified`),
//!   workspace tools, runs table, or HTTP/MCP transport: those belong to
//!   the ledger/server/workspace/connect crates. The store therefore has
//!   no consent check in submit/offer/accept/finish.
//! * `State::Expired` has no core `JobState` counterpart; mapping to core
//!   is lossy (`Expired → Failed`) pending a core extension.
//! * Write-job serialization covers offered/running write jobs only; the
//!   Exec-lock exclusion (`workspace_exec` in flight) belongs to
//!   the workspace crate and is not modeled here.
//! * Multi-account ticket renewal on re-reserve applies only when the pool
//!   has >1 accounts, exactly as `offer` gates it on `len > 1`.

pub mod clock;
pub mod error;
pub mod ledger;
pub mod runner;
pub mod worker;

pub use clock::{Clock, FakeClock, SystemClock};
pub use error::WorkerError;
pub use ledger::{
    valid_account, validate_window, AcceptedJob, AccountView, FinishReport, InMemoryLedger,
    JobSnapshot, LedgerConfig, Offer, Outcome, QuotaView, ReservedJob, State, SubmitRequest,
    SuspendReason, SweepEvent, UnavailableReason, WorkerLedger, CAP_WINDOW_SECS, DEFAULT_ACCOUNT,
    MAX_ACCOUNTS, MAX_OPEN_JOBS, RESERVE_LEASE_SECS,
};
pub use runner::{CancelSource, CancelToken, JobRunner, RunJob, RunOutcome};
pub use worker::{StepOutcome, Worker, WorkerConfig, WorkerEvent, WorkerStats};

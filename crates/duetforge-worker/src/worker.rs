//! The worker loop: reserve → accept → execute → report, per account.
//!
//! Semantics (matching `ledger` offer/accept/finish/cancel + the
//! connector guide in `worker`):
//!
//! * **One job per account.** While this account holds an offered or
//!   running job, `reserve` reports `busy`; suspended/capped/empty are
//!   reported as waiting reasons, never as errors and never polled hot.
//! * **120s without a body → re-wait.** A reservation that is not accepted
//!   within the lease (`min(deadline, now+120)`) lapses back to queued with
//!   its ticket dead; the same job may be reserved again later. Nothing was
//!   delivered, so this is the only retryable step.
//! * **Execute via [`JobRunner`]** (api/browser injected by the caller).
//!   The runner never sees the ticket; the loop reports the outcome.
//! * **Cancel semantics:** a runner outcome of `uncertain`,
//!   `quota_exhausted` or `login_required`, an external cancel of a running
//!   job, a running job passing its deadline, and a shutdown during a run
//!   all suspend this account's assignment. The old job is final either
//!   way and is **never retried**; resuming requires explicit
//!   reconciliation via [`Worker::resume_account`].
//! * **Duplicate-cap:** route (`duet_cap`) and per-account caps over the
//!   rolling 5h window live in the ledger store; the loop only surfaces
//!   them as waiting reasons. `remote_remaining` stays `null` the backend.
//! * **Graceful shutdown:** [`Worker::shutdown`] stops the loop between
//!   jobs at once. During a run it fires the job's cancel token, waits up
//!   to `shutdown_grace` for the runner to return, then cancels the job in
//!   the ledger — which suspends the account as `uncertain`, because a
//!   mid-flight remote call cannot be proven not-delivered. Any outcome
//!   the runner produced in that window is fenced and discarded.

use crate::error::WorkerError;
use crate::ledger::{
    valid_account, AcceptedJob, Offer, Outcome, SuspendReason, SweepEvent, UnavailableReason,
    WorkerLedger,
};
use crate::runner::{CancelToken, JobRunner, RunJob, RunOutcome};
use duetforge_core::limits;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// Why a running job was cancelled locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    External,
    Shutdown,
}

/// Lifecycle events emitted by the loop (bounded channel in tests,
/// unbounded in production wiring; emission never blocks the loop).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkerEvent {
    Reserved {
        job_id: String,
        account: String,
        accept_by: i64,
        renewed: bool,
    },
    Accepted {
        job_id: String,
        account: String,
    },
    Started {
        job_id: String,
        account: String,
    },
    Completed {
        job_id: String,
        account: String,
        replay: bool,
    },
    Failed {
        job_id: String,
        account: String,
        error: String,
    },
    Suspended {
        job_id: Option<String>,
        account: String,
        reason: SuspendReason,
    },
    Resumed {
        account: String,
    },
    RoutePaused {
        reason: SuspendReason,
    },
    RouteResumed,
    Cancelled {
        job_id: String,
        account: String,
        reason: CancelReason,
    },
    Waiting {
        account: String,
        reason: UnavailableReason,
    },
    AcceptRejected {
        job_id: String,
        account: String,
        error: String,
    },
    FinishRejected {
        job_id: String,
        account: String,
        error: String,
    },
    ReservationExpired {
        job_id: String,
        account: Option<String>,
    },
    JobExpired {
        job_id: String,
    },
    RunningDeadlineUncertain {
        job_id: String,
        account: String,
    },
    ShutdownRequested {
        job_id: String,
    },
    Shutdown {
        stats: WorkerStats,
    },
}

/// Counters returned by [`Worker::run`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerStats {
    pub completed: u64,
    pub replayed: u64,
    pub failed: u64,
    pub suspended: u64,
    pub cancelled: u64,
    pub uncertain_deadline: u64,
    pub fenced: u64,
    pub waiting_cycles: u64,
}

impl WorkerStats {
    pub fn executed(&self) -> u64 {
        self.completed
            + self.replayed
            + self.failed
            + self.suspended
            + self.cancelled
            + self.uncertain_deadline
            + self.fenced
    }
}

/// Result of one [`Worker::run_once`] step.
#[derive(Debug)]
pub enum StepOutcome {
    Waiting(UnavailableReason),
    Completed {
        job_id: String,
    },
    Failed {
        job_id: String,
        error: String,
    },
    Suspended {
        job_id: String,
        account: String,
        reason: SuspendReason,
    },
    Cancelled {
        job_id: String,
        account: String,
    },
    DeadlineUncertain {
        job_id: String,
        account: String,
    },
    AcceptRejected {
        job_id: String,
        error: WorkerError,
    },
    FinishRejected {
        job_id: String,
        error: WorkerError,
    },
    ShutdownDuringRun {
        job_id: String,
        account: String,
    },
}

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Account this loop serves. Must be in the ledger pool.
    pub account: String,
    /// Sleep between reserve attempts when unavailable.
    pub poll_interval: Duration,
    /// While a job runs, how often to check for external cancel, deadline
    /// sweep, and shutdown. Also bounds shutdown latency during a run.
    pub cancel_check_interval: Duration,
    /// On shutdown during a run: cooperative-cancel wait before the job is
    /// cancelled in the ledger. Zero = cancel immediately.
    pub shutdown_grace: Duration,
}

impl WorkerConfig {
    pub fn new(account: impl Into<String>) -> Self {
        Self {
            account: account.into(),
            poll_interval: Duration::from_millis(200),
            cancel_check_interval: Duration::from_millis(50),
            shutdown_grace: Duration::from_secs(5),
        }
    }

    pub fn with_poll_interval(mut self, d: Duration) -> Self {
        self.poll_interval = d;
        self
    }
    pub fn with_cancel_check_interval(mut self, d: Duration) -> Self {
        self.cancel_check_interval = d;
        self
    }
    pub fn with_shutdown_grace(mut self, d: Duration) -> Self {
        self.shutdown_grace = d;
        self
    }

    pub fn validate(&self) -> Result<(), WorkerError> {
        if !valid_account(&self.account) {
            return Err(WorkerError::InvalidAccount(self.account.clone()));
        }
        if self.poll_interval.is_zero() {
            return Err(WorkerError::InvalidConfig(
                "poll_interval must be > 0".into(),
            ));
        }
        if self.cancel_check_interval.is_zero() {
            return Err(WorkerError::InvalidConfig(
                "cancel_check_interval must be > 0".into(),
            ));
        }
        Ok(())
    }
}

/// Internal per-iteration result (richer than the public [`StepOutcome`]
/// only by carrying the replay flag).
#[derive(Debug)]
enum OneStep {
    Waiting(UnavailableReason),
    Completed {
        job_id: String,
        replay: bool,
    },
    Failed {
        job_id: String,
        error: String,
    },
    Suspended {
        job_id: String,
        account: String,
        reason: SuspendReason,
    },
    Cancelled {
        job_id: String,
        account: String,
    },
    DeadlineUncertain {
        job_id: String,
        account: String,
    },
    AcceptRejected {
        job_id: String,
        error: WorkerError,
    },
    FinishRejected {
        job_id: String,
        error: WorkerError,
    },
    ShutdownDuringRun {
        job_id: String,
        account: String,
    },
}

#[derive(Debug)]
enum ExecEnd {
    Finished(RunOutcome),
    CancelledExternally,
    DeadlineUncertain,
    ShutdownDuringRun,
}

/// Single-account worker loop over a [`WorkerLedger`] store and a
/// [`JobRunner`]. Run one `Worker` per account; accounts share the store
/// (and may share one runner instance that many workers call into only
/// for their own account's jobs).
pub struct Worker<L: WorkerLedger, R: JobRunner> {
    store: Arc<L>,
    runner: Arc<R>,
    config: WorkerConfig,
    events: Option<mpsc::Sender<WorkerEvent>>,
    shutdown_tx: watch::Sender<bool>,
}

impl<L: WorkerLedger, R: JobRunner> Worker<L, R> {
    pub fn new(store: Arc<L>, runner: Arc<R>, config: WorkerConfig) -> Result<Self, WorkerError> {
        Self::build(store, runner, config, None)
    }

    /// Like [`Self::new`] but returns the event receiver.
    pub fn with_events(
        store: Arc<L>,
        runner: Arc<R>,
        config: WorkerConfig,
    ) -> Result<(Self, mpsc::Receiver<WorkerEvent>), WorkerError> {
        let (tx, rx) = mpsc::channel(1024);
        Ok((Self::build(store, runner, config, Some(tx))?, rx))
    }

    fn build(
        store: Arc<L>,
        runner: Arc<R>,
        config: WorkerConfig,
        events: Option<mpsc::Sender<WorkerEvent>>,
    ) -> Result<Self, WorkerError> {
        config.validate()?;
        if !store.accounts().iter().any(|a| a == &config.account) {
            return Err(WorkerError::UnknownAccount(config.account.clone()));
        }
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Self {
            store,
            runner,
            config,
            events,
            shutdown_tx,
        })
    }

    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }
    pub fn account(&self) -> &str {
        &self.config.account
    }
    pub fn store(&self) -> &Arc<L> {
        &self.store
    }

    /// Signal graceful shutdown. Safe to call from another task (or a
    /// signal handler bridge); the running loop notices within
    /// `cancel_check_interval` at worst, and immediately when idle.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn is_shutdown(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Explicit resume after reconciliation (the operator checked the
    /// provider conversation/account). Clears this (or any pool) account's
    /// hold; the job that caused the hold stays final and is not retried.
    pub fn resume_account(&self, account: &str) -> Result<(), WorkerError> {
        self.store.resume_account(account)?;
        self.emit(WorkerEvent::Resumed {
            account: account.to_string(),
        });
        Ok(())
    }

    /// Manual per-account pause (operator action, not a worker outcome).
    pub fn suspend_account(&self, account: &str) -> Result<(), WorkerError> {
        self.store.suspend(account, SuspendReason::Manual)?;
        self.emit(WorkerEvent::Suspended {
            job_id: None,
            account: account.to_string(),
            reason: SuspendReason::Manual,
        });
        Ok(())
    }

    pub fn pause_route(&self, reason: SuspendReason) {
        self.store.pause_route(reason);
        self.emit(WorkerEvent::RoutePaused { reason });
    }

    pub fn resume_route(&self) {
        self.store.resume_route();
        self.emit(WorkerEvent::RouteResumed);
    }

    fn emit(&self, event: WorkerEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.try_send(event);
        }
    }

    fn emit_sweeps(&self, sweeps: Vec<SweepEvent>) {
        for sweep in sweeps {
            match sweep {
                SweepEvent::ReservationExpired { job_id, account } => {
                    self.emit(WorkerEvent::ReservationExpired { job_id, account })
                }
                SweepEvent::JobExpired { job_id } => self.emit(WorkerEvent::JobExpired { job_id }),
                SweepEvent::RunningDeadlineUncertain { job_id, account } => {
                    self.emit(WorkerEvent::RunningDeadlineUncertain { job_id, account })
                }
            }
        }
    }

    /// One reserve→accept→execute→report iteration, without the waiting
    /// sleeps of [`Self::run`]. Shutdown is not monitored in this mode
    /// (external cancel and deadlines still are, via the ledger sweep).
    pub async fn run_once(&self) -> Result<StepOutcome, WorkerError> {
        Ok(match self.process_one(None).await? {
            OneStep::Waiting(r) => StepOutcome::Waiting(r),
            OneStep::Completed { job_id, .. } => StepOutcome::Completed { job_id },
            OneStep::Failed { job_id, error } => StepOutcome::Failed { job_id, error },
            OneStep::Suspended {
                job_id,
                account,
                reason,
            } => StepOutcome::Suspended {
                job_id,
                account,
                reason,
            },
            OneStep::Cancelled { job_id, account } => StepOutcome::Cancelled { job_id, account },
            OneStep::DeadlineUncertain { job_id, account } => {
                StepOutcome::DeadlineUncertain { job_id, account }
            }
            OneStep::AcceptRejected { job_id, error } => {
                StepOutcome::AcceptRejected { job_id, error }
            }
            OneStep::FinishRejected { job_id, error } => {
                StepOutcome::FinishRejected { job_id, error }
            }
            OneStep::ShutdownDuringRun { job_id, account } => {
                StepOutcome::ShutdownDuringRun { job_id, account }
            }
        })
    }

    /// Main loop. Returns final stats once shutdown completes.
    pub async fn run(&self) -> WorkerStats {
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut stats = WorkerStats::default();
        while !*shutdown_rx.borrow() {
            match self.process_one(Some(shutdown_rx.clone())).await {
                Ok(OneStep::Waiting(reason)) => {
                    stats.waiting_cycles += 1;
                    self.emit(WorkerEvent::Waiting {
                        account: self.config.account.clone(),
                        reason,
                    });
                    if self
                        .sleep_or_shutdown(self.config.poll_interval, &mut shutdown_rx)
                        .await
                    {
                        break;
                    }
                }
                Ok(OneStep::Completed { replay, .. }) => {
                    if replay {
                        stats.replayed += 1;
                    } else {
                        stats.completed += 1;
                    }
                }
                Ok(OneStep::Failed { .. }) => stats.failed += 1,
                Ok(OneStep::Suspended { .. }) => {
                    stats.suspended += 1;
                    if self
                        .sleep_or_shutdown(self.config.poll_interval, &mut shutdown_rx)
                        .await
                    {
                        break;
                    }
                }
                Ok(OneStep::Cancelled { .. }) => stats.cancelled += 1,
                Ok(OneStep::DeadlineUncertain { .. }) => stats.uncertain_deadline += 1,
                Ok(OneStep::AcceptRejected { .. } | OneStep::FinishRejected { .. }) => {
                    stats.fenced += 1;
                    if self
                        .sleep_or_shutdown(self.config.poll_interval, &mut shutdown_rx)
                        .await
                    {
                        break;
                    }
                }
                Ok(OneStep::ShutdownDuringRun { .. }) => {
                    stats.cancelled += 1;
                    break;
                }
                Err(e) => {
                    tracing::warn!(account = %self.config.account, error = %e, "worker step failed; backing off");
                    if self
                        .sleep_or_shutdown(self.config.poll_interval, &mut shutdown_rx)
                        .await
                    {
                        break;
                    }
                }
            }
        }
        self.emit(WorkerEvent::Shutdown { stats });
        stats
    }

    async fn sleep_or_shutdown(&self, dur: Duration, rx: &mut watch::Receiver<bool>) -> bool {
        if *rx.borrow() {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(dur) => *rx.borrow(),
            changed = rx.changed() => changed.is_err() || *rx.borrow(),
        }
    }

    async fn process_one(
        &self,
        shutdown_rx: Option<watch::Receiver<bool>>,
    ) -> Result<OneStep, WorkerError> {
        let account = self.config.account.clone();
        self.emit_sweeps(self.store.expire_now());

        let reserved = match self.store.reserve(&account)? {
            Offer::Available(r) => r,
            Offer::Unavailable { reason } => return Ok(OneStep::Waiting(reason)),
        };
        self.emit(WorkerEvent::Reserved {
            job_id: reserved.id.clone(),
            account: account.clone(),
            accept_by: reserved.accept_by,
            renewed: reserved.renewed,
        });

        let accepted = match self.store.accept(&account, &reserved.id, &reserved.ticket) {
            Ok(a) => a,
            Err(e) => {
                // E.g. a cap was tripped by another account between reserve
                // and accept. The reservation lapses back to queued after
                // the lease; nothing was delivered.
                self.emit(WorkerEvent::AcceptRejected {
                    job_id: reserved.id.clone(),
                    account: account.clone(),
                    error: e.code().to_string(),
                });
                tracing::debug!(job = %reserved.id, error = %e, "accept rejected");
                return Ok(OneStep::AcceptRejected {
                    job_id: reserved.id,
                    error: e,
                });
            }
        };
        self.emit(WorkerEvent::Accepted {
            job_id: accepted.id.clone(),
            account: account.clone(),
        });
        self.emit(WorkerEvent::Started {
            job_id: accepted.id.clone(),
            account: account.clone(),
        });

        let end = self.execute_job(&accepted, shutdown_rx).await;
        let job_id = accepted.id.clone();

        match end {
            ExecEnd::Finished(outcome) => Ok(self.report(&accepted, outcome)),
            ExecEnd::CancelledExternally => {
                self.emit(WorkerEvent::Cancelled {
                    job_id: job_id.clone(),
                    account: account.clone(),
                    reason: CancelReason::External,
                });
                Ok(OneStep::Cancelled { job_id, account })
            }
            ExecEnd::DeadlineUncertain => {
                self.emit(WorkerEvent::Suspended {
                    job_id: Some(job_id.clone()),
                    account: account.clone(),
                    reason: SuspendReason::Uncertain,
                });
                Ok(OneStep::DeadlineUncertain { job_id, account })
            }
            ExecEnd::ShutdownDuringRun => {
                // Cancel in the ledger: running → cancelled + uncertain hold.
                let _ = self.store.cancel(&job_id);
                self.emit(WorkerEvent::Cancelled {
                    job_id: job_id.clone(),
                    account: account.clone(),
                    reason: CancelReason::Shutdown,
                });
                self.emit(WorkerEvent::Suspended {
                    job_id: Some(job_id.clone()),
                    account: account.clone(),
                    reason: SuspendReason::Uncertain,
                });
                Ok(OneStep::ShutdownDuringRun { job_id, account })
            }
        }
    }

    /// Report a runner outcome through the ledger; maps oversize/invalid
    /// completed answers to a stored `failed` (the job must not be left
    /// running, and the answer is never truncated into a fake success).
    fn report(&self, accepted: &AcceptedJob, outcome: RunOutcome) -> OneStep {
        let account = accepted.account.clone();
        let job_id = accepted.id.clone();
        let (ledger_outcome, output, error): (Outcome, Option<String>, Option<String>) =
            match &outcome {
                RunOutcome::Completed(text) => (Outcome::Completed, Some(text.clone()), None),
                RunOutcome::Failed(msg) => (Outcome::Failed, None, Some(truncate_error(msg))),
                RunOutcome::Uncertain => (Outcome::Uncertain, None, None),
                RunOutcome::QuotaExhausted => (Outcome::QuotaExhausted, None, None),
                RunOutcome::LoginRequired => (Outcome::LoginRequired, None, None),
            };
        match self.store.finish(
            &account,
            &job_id,
            &accepted.ticket,
            ledger_outcome,
            output,
            error,
        ) {
            Ok(report) => {
                if report.replay {
                    self.emit(WorkerEvent::Completed {
                        job_id: job_id.clone(),
                        account: account.clone(),
                        replay: true,
                    });
                    return OneStep::Completed {
                        job_id,
                        replay: true,
                    };
                }
                match ledger_outcome {
                    Outcome::Completed => {
                        self.emit(WorkerEvent::Completed {
                            job_id: job_id.clone(),
                            account: account.clone(),
                            replay: false,
                        });
                        OneStep::Completed {
                            job_id,
                            replay: false,
                        }
                    }
                    Outcome::Failed => {
                        let msg = match &outcome {
                            RunOutcome::Failed(m) => truncate_error(m),
                            _ => "failed".to_string(),
                        };
                        self.emit(WorkerEvent::Failed {
                            job_id: job_id.clone(),
                            account: account.clone(),
                            error: msg.clone(),
                        });
                        OneStep::Failed { job_id, error: msg }
                    }
                    other => {
                        let reason = other.suspend_reason().unwrap_or(SuspendReason::Uncertain);
                        self.emit(WorkerEvent::Suspended {
                            job_id: Some(job_id.clone()),
                            account: account.clone(),
                            reason,
                        });
                        OneStep::Suspended {
                            job_id,
                            account,
                            reason,
                        }
                    }
                }
            }
            Err(WorkerError::AnswerTooLarge { .. } | WorkerError::InvalidOutput(_)) => {
                // Runner produced an unusable completion. Store it failed
                // (fenced if the job moved on meanwhile) instead of leaving
                // the job running or, worse, truncating the answer.
                let msg = "invalid_output: completed answer failed validation".to_string();
                let _ = self.store.finish(
                    &account,
                    &job_id,
                    &accepted.ticket.clone(),
                    Outcome::Failed,
                    None,
                    Some(msg.clone()),
                );
                self.emit(WorkerEvent::Failed {
                    job_id: job_id.clone(),
                    account: account.clone(),
                    error: msg.clone(),
                });
                OneStep::Failed { job_id, error: msg }
            }
            Err(e) => {
                self.emit(WorkerEvent::FinishRejected {
                    job_id: job_id.clone(),
                    account: account.clone(),
                    error: e.code().to_string(),
                });
                tracing::debug!(job = %job_id, error = %e, "finish fenced");
                OneStep::FinishRejected { job_id, error: e }
            }
        }
    }

    /// Drive the runner future while watching, on a tick, for: shutdown,
    /// ledger deadline sweep (running → uncertain), and external cancel.
    /// On any interruption the per-job token fires first; the runner
    /// future is then dropped (cooperative stop) or abandoned after the
    /// shutdown grace.
    async fn execute_job(
        &self,
        accepted: &AcceptedJob,
        shutdown_rx: Option<watch::Receiver<bool>>,
    ) -> ExecEnd {
        let (token, source) = CancelToken::pair();
        let run_job: RunJob = RunJob::from_accepted(accepted);
        let mut fut = Box::pin(self.runner.run(run_job, token));
        loop {
            tokio::select! {
                biased;
                out = &mut fut => return ExecEnd::Finished(out),
                _ = tokio::time::sleep(self.config.cancel_check_interval) => {
                    if let Some(rx) = &shutdown_rx {
                        if *rx.borrow() {
                            source.cancel();
                            self.emit(WorkerEvent::ShutdownRequested {
                                job_id: accepted.id.clone(),
                            });
                            if !self.config.shutdown_grace.is_zero() {
                                let _ = tokio::time::timeout(self.config.shutdown_grace, &mut fut).await;
                            }
                            return ExecEnd::ShutdownDuringRun;
                        }
                    }
                    let sweeps = self.store.expire_now();
                    let deadline_hit = sweeps.iter().any(|s| {
                        matches!(s, SweepEvent::RunningDeadlineUncertain { job_id, .. } if *job_id == accepted.id)
                    });
                    self.emit_sweeps(sweeps);
                    if deadline_hit {
                        source.cancel();
                        return ExecEnd::DeadlineUncertain;
                    }
                    match self.store.get(&accepted.id) {
                        Ok(snap) if snap.state == crate::ledger::State::Cancelled => {
                            source.cancel();
                            return ExecEnd::CancelledExternally;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn truncate_error(msg: &str) -> String {
    const MAX: usize = 1024;
    if msg.len() <= MAX {
        return msg.to_string();
    }
    let mut end = MAX;
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    msg[..end].to_string()
}

/// Re-exported core limit for callers sizing buffers.
pub const ANSWER_MAX_BYTES: usize = limits::ANSWER_MAX_BYTES;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation() {
        assert!(WorkerConfig::new("default").validate().is_ok());
        assert!(WorkerConfig::new("Bad Name").validate().is_err());
        let zero = WorkerConfig::new("default").with_poll_interval(Duration::ZERO);
        assert!(zero.validate().is_err());
    }

    #[test]
    fn truncate_is_char_safe() {
        let long = "글".repeat(600); // 1800 bytes, 600 chars
        let t = truncate_error(&long);
        assert!(t.len() <= 1024);
        assert_eq!(t.chars().count(), 341); // 341*3 = 1023 bytes <= 1024
    }
}

//! Execution side of the worker loop: the [`JobRunner`] trait the api and
//! browser drivers implement, the [`RunOutcome`] they report back, and the
//! cooperative [`CancelToken`] used to stop a running job.
//!
//! Equivalent: the connector worker executes a received assignment
//! itself and `report`s an outcome (`worker` GUIDE + `ledger.finish`);
//! the browser driver maps its internal states onto the same outcomes
//! (`browser_bridge`: failed/uncertain/login_required/quota_exhausted).
//! The Rust port inverts control: the ledger hands the body to the runner
//! exactly once (accept), the runner executes, the loop reports the outcome.

use crate::ledger::AcceptedJob;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What the runner receives: the job body, and nothing else private.
/// In particular the ticket stays with the worker loop (: the ticket
/// is private to `receive`/`report`; the executing model never sees it
/// returned anywhere else).
#[derive(Debug, Clone, PartialEq)]
pub struct RunJob {
    pub id: String,
    pub account: String,
    pub input: String,
    /// Unix-seconds deadline; the ledger sweeps running jobs past it to
    /// `uncertain`, so runners may treat it as a hard bound.
    pub deadline: i64,
}

impl RunJob {
    pub fn from_accepted(job: &AcceptedJob) -> Self {
        Self {
            id: job.id.clone(),
            account: job.account.clone(),
            input: job.input.clone(),
            deadline: job.deadline,
        }
    }
}

/// Terminal outcome of one execution, reported through `ledger.finish`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RunOutcome {
    Completed(String),
    Failed(String),
    Uncertain,
    QuotaExhausted,
    LoginRequired,
}

impl RunOutcome {
    pub fn to_ledger_outcome(&self) -> crate::ledger::Outcome {
        use crate::ledger::Outcome as O;
        match self {
            RunOutcome::Completed(_) => O::Completed,
            RunOutcome::Failed(_) => O::Failed,
            RunOutcome::Uncertain => O::Uncertain,
            RunOutcome::QuotaExhausted => O::QuotaExhausted,
            RunOutcome::LoginRequired => O::LoginRequired,
        }
    }
}

/// Provider execution injected into the worker loop (api client in
/// `Mode::Api`, browser driver in `Mode::Browser`).
///
/// Implementations must:
/// * execute exactly this one job (the loop guarantees 1 job/account);
/// * observe `cancel` cooperatively — when it fires, stop as soon as
///   possible and return promptly (any outcome returned after a cancel is
///   fenced by the ledger and discarded);
/// * never retry a second provider call on failure: reporting
///   `Uncertain`/`QuotaExhausted`/`LoginRequired` suspends the account
///   instead (no auto-retry anywhere in the stack).
pub trait JobRunner: Send + Sync {
    fn run(
        &self,
        job: RunJob,
        cancel: CancelToken,
    ) -> impl std::future::Future<Output = RunOutcome> + Send;
}

/// Cooperative cancellation flag pair. Clone the token into the runner;
/// fire the source from the loop (external cancel, deadline sweep, or
/// shutdown). Polling via [`CancelToken::is_cancelled`] is enough for most
/// drivers; [`CancelToken::cancelled`] awaits the flip.
#[derive(Debug, Clone)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl CancelToken {
    /// Create a (token, trigger) pair.
    pub fn pair() -> (Self, CancelSource) {
        let flag = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        (
            Self {
                flag: flag.clone(),
                notify: notify.clone(),
            },
            CancelSource { flag, notify },
        )
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves once cancelled (immediately if already cancelled).
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            self.notify.notified().await;
        }
    }
}

/// Firing end of a [`CancelToken`].
#[derive(Debug, Clone)]
pub struct CancelSource {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl CancelSource {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn token_fires_and_is_seen_by_clones() {
        let (token, source) = CancelToken::pair();
        let clone = token.clone();
        assert!(!clone.is_cancelled());
        source.cancel();
        assert!(token.is_cancelled());
        token.cancelled().await; // already fired: returns at once
        assert!(clone.is_cancelled());
    }
}

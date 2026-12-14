//! Parity tests matching `test_ledger`
//! and `test_accounts` (reserve/expire/cancel/caps/holds), plus the
//! worker-loop behaviors (execute/cancel-during-run/shutdown) from
//! `OPERATIONS.md`. Fake clock everywhere: time moves only when a test
//! advances it, exactly like the `self.now += …`.

use duetforge_worker::ledger::{State, WorkerLedger};
use duetforge_worker::{
    valid_account, validate_window, AccountView, CancelToken, FakeClock, InMemoryLedger, JobRunner,
    LedgerConfig, Offer, Outcome, ReservedJob, RunJob, RunOutcome, SubmitRequest, SuspendReason,
    UnavailableReason, Worker, WorkerConfig, WorkerError, WorkerEvent, CAP_WINDOW_SECS,
    RESERVE_LEASE_SECS,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T0: i64 = 200_000;

fn store(clock: FakeClock, cfg: LedgerConfig) -> Arc<InMemoryLedger<FakeClock>> {
    Arc::new(InMemoryLedger::new(clock, cfg).expect("valid test config"))
}

fn default_store(clock: FakeClock) -> Arc<InMemoryLedger<FakeClock>> {
    store(clock, LedgerConfig::default())
}

fn pool(accounts: &[&str]) -> LedgerConfig {
    LedgerConfig {
        accounts: accounts.iter().map(|a| a.to_string()).collect(),
        duet_cap: None,
        account_cap: None,
    }
}

fn reserve_ok<L: WorkerLedger>(db: &L, account: &str) -> ReservedJob {
    match db.reserve(account).expect("reserve call") {
        Offer::Available(r) => {
            assert_eq!(r.account, account);
            r
        }
        Offer::Unavailable { reason } => {
            panic!("expected available reserve, got {}", reason.as_str())
        }
    }
}

fn reason_of<L: WorkerLedger>(db: &L, account: &str) -> UnavailableReason {
    match db.reserve(account).expect("reserve call") {
        Offer::Unavailable { reason } => reason,
        Offer::Available(r) => panic!("expected unavailable, got job {}", r.id),
    }
}

fn submit<L: WorkerLedger>(db: &L, input: &str, ttl: u64) -> String {
    db.submit(SubmitRequest::new(input, ttl))
        .expect("submit")
        .id
}

// --------------------------------------------------------------------- store

#[test]
fn reserve_carries_no_body_and_sets_lease() {
    let clock = FakeClock::new(T0);
    let db = default_store(clock);
    let job = submit(&*db, "secret prompt", 300);

    let offer = db.reserve("default").unwrap();
    //: reserve returns no task text ("input" not in offer).
    let wire = serde_json::to_string(&offer).unwrap();
    assert!(!wire.contains("input"), "reserve leaked a body: {wire}");
    let r = match offer {
        Offer::Available(r) => r,
        _ => unreachable!(),
    };
    assert_eq!(r.id, job);
    assert_eq!(r.accept_by, T0 + RESERVE_LEASE_SECS); // min(deadline T0+300, T0+120)
    assert!(!r.renewed);
    assert!(!r.ticket.is_empty());

    let snap = db.get(&job).unwrap();
    assert_eq!(snap.state, State::Offered);
    assert_eq!(snap.reserve_expiry, Some(T0 + RESERVE_LEASE_SECS));
    assert_eq!(snap.account.as_deref(), Some("default"));
    assert!(!snap.dispatch_started);
    // Snapshot never exposes the body either.
    assert!(!serde_json::to_string(&snap)
        .unwrap()
        .contains("secret prompt"));
}

#[test]
fn submit_validation_bounds() {
    let db = default_store(FakeClock::new(T0));
    // Window 5..=86400 (TTL_SECONDS).
    assert!(validate_window(5).is_ok() && validate_window(86_400).is_ok());
    for ttl in [0u64, 4, 86_401] {
        let e = db.submit(SubmitRequest::new("x", ttl)).unwrap_err();
        assert_eq!(e.code(), "invalid_ttl");
        assert_eq!(e.http_status(), 400);
    }
    // Prompt: non-blank, no NUL, <= 32768 bytes (valid_text).
    for bad in ["", "   ", "a\0b"] {
        assert_eq!(
            db.submit(SubmitRequest::new(bad, 300)).unwrap_err().code(),
            "invalid_prompt"
        );
    }
    let too_big = "a".repeat(32_769);
    assert_eq!(
        db.submit(SubmitRequest::new(too_big, 300))
            .unwrap_err()
            .code(),
        "invalid_prompt"
    );
    let at_limit = "a".repeat(32_768);
    assert!(db.submit(SubmitRequest::new(at_limit, 300)).is_ok());
    // Account pinning: invalid name vs unknown account.
    let e = db
        .submit(SubmitRequest::pinned("x", 300, "../owner"))
        .unwrap_err();
    assert_eq!(e.code(), "invalid_account");
    assert!(!valid_account("../owner"));
    let e = db
        .submit(SubmitRequest::pinned("x", 300, "ghost"))
        .unwrap_err();
    assert_eq!(e.code(), "unknown_account");
    assert_eq!(e.http_status(), 404);
}

#[test]
fn reservation_without_body_requeues_after_exactly_120s() {
    let clock = FakeClock::new(T0);
    let db = default_store(clock.clone());
    let job = submit(&*db, "task", 300);
    let first = reserve_ok(&*db, "default");

    clock.advance(RESERVE_LEASE_SECS - 1);
    assert_eq!(db.get(&job).unwrap().state, State::Offered);

    clock.advance(1); // now == offer_until: `_expire` uses <=
    let snap = db.get(&job).unwrap();
    assert_eq!(snap.state, State::Queued);
    assert_eq!(snap.reserve_expiry, None);

    // The old ticket is dead (cleared), a re-reserve issues a fresh one
    // for the same job with a fresh lease — the only retryable step.
    let err = db.accept("default", &job, &first.ticket).unwrap_err();
    assert_eq!(err.code(), "stale_or_wrong_ticket");
    assert_eq!(err.http_status(), 409);
    let second = reserve_ok(&*db, "default");
    assert_eq!(second.id, job);
    assert_ne!(second.ticket, first.ticket);
    assert_eq!(
        second.accept_by,
        T0 + RESERVE_LEASE_SECS + RESERVE_LEASE_SECS
    );
    let accepted = db.accept("default", &job, &second.ticket).unwrap();
    assert_eq!(accepted.input, "task");
    // Delivered exactly once: a second accept is already-dispatched.
    let err = db.accept("default", &job, &second.ticket).unwrap_err();
    assert_eq!(err.code(), "already_dispatched");
}

#[test]
fn short_ttl_reservation_expires_to_expired_not_queued() {
    let clock = FakeClock::new(T0);
    let db = default_store(clock.clone());
    // ttl 5 < lease 120: accept_by is the deadline (T0+5).
    let job = submit(&*db, "short lived", 5);
    let r = reserve_ok(&*db, "default");
    assert_eq!(r.accept_by, T0 + 5);
    clock.advance(5);
    // Offer lapses straight past queued into expired (same sweep).
    let snap = db.get(&job).unwrap();
    assert_eq!(snap.state, State::Expired);
    assert!(!snap.dispatch_started);
    assert_eq!(reason_of(&*db, "default"), UnavailableReason::Empty);
    // A never-reserved queued job expires the same way.
    let clock2 = FakeClock::new(T0);
    let db2 = default_store(clock2.clone());
    let job2 = submit(&*db2, "never picked", 5);
    clock2.advance(5);
    assert_eq!(db2.get(&job2).unwrap().state, State::Expired);
}

#[test]
fn running_past_deadline_becomes_uncertain_and_suspends() {
    let clock = FakeClock::new(T0);
    let db = default_store(clock.clone());
    let job = submit(&*db, "run me", 300);
    let r = reserve_ok(&*db, "default");
    db.accept("default", &job, &r.ticket).unwrap();

    clock.advance(299);
    assert_eq!(db.get(&job).unwrap().state, State::Running);
    clock.advance(1); // deadline itself
    let snap = db.get(&job).unwrap();
    assert_eq!(snap.state, State::Uncertain);
    assert_eq!(db.is_suspended("default"), Some(SuspendReason::Uncertain));

    // A late finish is fenced: the ticket was cleared by the sweep.
    let err = db
        .finish(
            "default",
            &job,
            &r.ticket,
            Outcome::Completed,
            Some("late".into()),
            None,
        )
        .unwrap_err();
    assert_eq!(err.http_status(), 409);
    assert_eq!(db.get(&job).unwrap().state, State::Uncertain);

    // Resume requires the explicit reconciliation call, and never retries
    // the uncertain job: the next reserve takes the *new* job.
    let next = submit(&*db, "next", 300);
    assert_eq!(reason_of(&*db, "default"), UnavailableReason::Uncertain);
    db.resume_account("default").unwrap();
    assert_eq!(db.is_suspended("default"), None);
    assert_eq!(reserve_ok(&*db, "default").id, next);
    assert_eq!(db.get(&job).unwrap().state, State::Uncertain);
}

#[test]
fn one_job_per_account_and_multi_pool_ticket_renewal() {
    // Single-account pool: second reserve while offered is plain busy.
    let db = default_store(FakeClock::new(T0));
    submit(&*db, "one", 300);
    submit(&*db, "two", 300);
    let _first = reserve_ok(&*db, "default");
    assert_eq!(reason_of(&*db, "default"), UnavailableReason::Busy);
}

#[test]
fn multi_account_renewal_same_job_same_expiry_new_ticket() {
    // Test_accounts: renewal is same id + same accept_by, new ticket;
    // the old ticket stops working; another account gets the other job.
    let clock = FakeClock::new(T0);
    let db = store(clock.clone(), pool(&["default", "red", "blue"]));
    let j1 = submit(&*db, "first", 3600);
    let j2 = submit(&*db, "second", 3600);

    let red1 = reserve_ok(&*db, "red");
    assert_eq!(red1.id, j1);
    clock.advance(5);
    let red2 = reserve_ok(&*db, "red");
    assert_eq!(red2.id, j1);
    assert!(red2.renewed);
    assert_eq!(red2.accept_by, red1.accept_by); // unchanged by the renewal
    assert_ne!(red2.ticket, red1.ticket);
    let err = db.accept("red", &j1, &red1.ticket).unwrap_err();
    assert_eq!(err.code(), "stale_or_wrong_ticket");

    assert_eq!(reserve_ok(&*db, "blue").id, j2);
    db.accept("red", &j1, &red2.ticket).unwrap();
    // Running, so re-reserve is busy even in a multi-account pool.
    assert_eq!(reason_of(&*db, "red"), UnavailableReason::Busy);
    // Proof by the wrong account fails as stale_or_wrong_ticket (409),
    // as does an unknown job id at accept (_proof).
    let err = db.accept("blue", &j1, &red2.ticket).unwrap_err();
    assert_eq!(err.code(), "stale_or_wrong_ticket");
    let err = db.accept("red", "no-such-job", &red2.ticket).unwrap_err();
    assert_eq!(err.code(), "stale_or_wrong_ticket");
}

#[test]
fn expired_reservation_keeps_its_account_pin() {
    //: expiry kept both original accounts — the lapsed job is not
    // offered to a different account; its owner re-reserves it later.
    let clock = FakeClock::new(T0);
    let db = store(clock.clone(), pool(&["default", "red", "blue"]));
    let pinned = db
        .submit(SubmitRequest::pinned("for red", 3600, "red"))
        .unwrap()
        .id;
    let fresh = submit(&*db, "open", 3600);
    let r = reserve_ok(&*db, "red");
    assert_eq!(r.id, pinned);

    clock.advance(RESERVE_LEASE_SECS);
    assert_eq!(db.get(&pinned).unwrap().state, State::Queued);
    assert_eq!(db.get(&pinned).unwrap().account.as_deref(), Some("red"));

    // Blue gets the unpinned job, never red's lapsed one.
    assert_eq!(reserve_ok(&*db, "blue").id, fresh);
    // Red re-reserves its own job and can accept it.
    let r2 = reserve_ok(&*db, "red");
    assert_eq!(r2.id, pinned);
    assert_eq!(
        db.accept("red", &pinned, &r2.ticket).unwrap().input,
        "for red"
    );
    let _ = clock;
}

#[test]
fn cancel_semantics_queued_offered_running_final() {
    let clock = FakeClock::new(T0);
    let db = default_store(clock);

    // Queued: plain cancel, no pause (test_ticket_expiry_and_cancellation).
    let queued = submit(&*db, "q", 300);
    let snap = db.cancel(&queued).unwrap();
    assert_eq!(snap.state, State::Cancelled);
    assert!(!snap.dispatch_started);
    assert_eq!(db.is_suspended("default"), None);
    assert_eq!(db.quota().paused, None);

    // Offered: cancel kills the ticket, still no suspend.
    let offered = submit(&*db, "o", 300);
    let r = reserve_ok(&*db, "default");
    assert_eq!(db.cancel(&offered).unwrap().state, State::Cancelled);
    assert_eq!(db.is_suspended("default"), None);
    assert!(db.accept("default", &offered, &r.ticket).is_err());

    // Running: cancel suspends the owner as uncertain (remote may have run).
    let running = submit(&*db, "run", 300);
    let r = reserve_ok(&*db, "default");
    db.accept("default", &running, &r.ticket).unwrap();
    assert_eq!(db.cancel(&running).unwrap().state, State::Cancelled);
    assert_eq!(db.is_suspended("default"), Some(SuspendReason::Uncertain));
    assert_eq!(reason_of(&*db, "default"), UnavailableReason::Uncertain);
    // Late finish fenced; job stays cancelled.
    assert!(db
        .finish(
            "default",
            &running,
            &r.ticket,
            Outcome::Completed,
            Some("late".into()),
            None
        )
        .is_err());
    assert_eq!(db.get(&running).unwrap().state, State::Cancelled);

    // Final cancel is an unchanged no-op; unknown id is 404.
    assert_eq!(db.cancel(&running).unwrap().state, State::Cancelled);
    let e = db.cancel("nope").unwrap_err();
    assert_eq!(e.code(), "job_not_found");
    assert_eq!(e.http_status(), 404);
}

#[test]
fn finish_outcomes_suspend_matrix_and_replay_fencing() {
    for (outcome, state, reason) in [
        (
            Outcome::Uncertain,
            State::Uncertain,
            Some(SuspendReason::Uncertain),
        ),
        (
            Outcome::QuotaExhausted,
            State::QuotaExhausted,
            Some(SuspendReason::QuotaExhausted),
        ),
        (
            Outcome::LoginRequired,
            State::LoginRequired,
            Some(SuspendReason::LoginRequired),
        ),
        (Outcome::Completed, State::Completed, None),
        (Outcome::Failed, State::Failed, None),
    ] {
        let db = default_store(FakeClock::new(T0));
        let job = submit(&*db, "task", 300);
        let r = reserve_ok(&*db, "default");
        db.accept("default", &job, &r.ticket).unwrap();
        let output = (outcome == Outcome::Completed).then(|| "the answer".to_string());
        let report = db
            .finish(
                "default",
                &job,
                &r.ticket,
                outcome,
                output.clone(),
                Some("boom".into()),
            )
            .unwrap();
        assert!(!report.replay);
        assert_eq!(report.state, state);
        assert_eq!(db.is_suspended("default"), reason, "outcome {outcome:?}");
        if outcome == Outcome::Completed {
            assert_eq!(db.get(&job).unwrap().output.as_deref(), Some("the answer"));
        }
        // Exact re-report replays; divergent re-report is fenced (409).
        let again = db
            .finish(
                "default",
                &job,
                &r.ticket,
                outcome,
                output,
                Some("boom".into()),
            )
            .unwrap();
        assert!(again.replay, "outcome {outcome:?}");
    }

    // Divergent replay and not-yet-received finish.
    let db = default_store(FakeClock::new(T0));
    let job = submit(&*db, "task", 300);
    let r = reserve_ok(&*db, "default");
    let e = db
        .finish(
            "default",
            &job,
            &r.ticket,
            Outcome::Completed,
            Some("early".into()),
            None,
        )
        .unwrap_err();
    assert_eq!(e.code(), "not_received"); // offered, never accepted
    db.accept("default", &job, &r.ticket).unwrap();
    db.finish(
        "default",
        &job,
        &r.ticket,
        Outcome::Completed,
        Some("v1".into()),
        None,
    )
    .unwrap();
    let e = db
        .finish(
            "default",
            &job,
            &r.ticket,
            Outcome::Completed,
            Some("v2".into()),
            None,
        )
        .unwrap_err();
    assert_eq!(e.code(), "stale_or_conflicting_result");
    assert_eq!(db.get(&job).unwrap().output.as_deref(), Some("v1"));
}

#[test]
fn finish_output_validation_keeps_job_running() {
    let db = default_store(FakeClock::new(T0));
    let job = submit(&*db, "task", 300);
    let r = reserve_ok(&*db, "default");
    db.accept("default", &job, &r.ticket).unwrap();

    for bad in ["", "   "] {
        let e = db
            .finish(
                "default",
                &job,
                &r.ticket,
                Outcome::Completed,
                Some(bad.into()),
                None,
            )
            .unwrap_err();
        assert_eq!(e.code(), "invalid_output");
        assert_eq!(db.get(&job).unwrap().state, State::Running);
    }
    let oversize = "a".repeat(65_537);
    let e = db
        .finish(
            "default",
            &job,
            &r.ticket,
            Outcome::Completed,
            Some(oversize),
            None,
        )
        .unwrap_err();
    assert!(matches!(e, WorkerError::AnswerTooLarge { .. }));
    assert_eq!(db.get(&job).unwrap().state, State::Running);

    let e = db
        .finish(
            "default",
            &job,
            &r.ticket,
            Outcome::Failed,
            Some("nope".into()),
            None,
        )
        .unwrap_err();
    assert_eq!(e.code(), "output_not_allowed");
    assert_eq!(db.get(&job).unwrap().state, State::Running);

    // Exactly 64 KiB is valid.
    let exact = "a".repeat(65_536);
    db.finish(
        "default",
        &job,
        &r.ticket,
        Outcome::Completed,
        Some(exact),
        None,
    )
    .unwrap();
    assert_eq!(db.get(&job).unwrap().state, State::Completed);
}

#[test]
fn route_cap_counts_dispatches_only_and_rolls_off_at_window() {
    // Test_local_cap_counts_only_dispatches.
    let clock = FakeClock::new(T0);
    let cfg = LedgerConfig {
        duet_cap: Some(1),
        ..LedgerConfig::default()
    };
    let db = store(clock.clone(), cfg);
    let j1 = submit(&*db, "first", 3600);
    let j2 = submit(&*db, "second", 20_000);

    let r = reserve_ok(&*db, "default");
    assert_eq!(db.quota().local_dispatches_5h, 0); // reserve is not a dispatch
    assert_eq!(db.quota().remote_remaining, None); // host-inferred, always null
    db.accept("default", &j1, &r.ticket).unwrap();
    assert_eq!(db.quota().local_dispatches_5h, 1);
    db.finish(
        "default",
        &j1,
        &r.ticket,
        Outcome::Completed,
        Some("ok".into()),
        None,
    )
    .unwrap();

    let q = db.quota();
    assert_eq!(q.paused, Some(UnavailableReason::LocalDispatchCap));
    assert_eq!(q.local_cap_5h, Some(1));
    assert_eq!(q.oldest_dispatch_leaves_at, Some(T0 + CAP_WINDOW_SECS));
    assert_eq!(
        reason_of(&*db, "default"),
        UnavailableReason::LocalDispatchCap
    );

    clock.advance(CAP_WINDOW_SECS); // accepted_at == now-WINDOW: rolled off (strict >)
    assert_eq!(db.quota().local_dispatches_5h, 0);
    assert_eq!(reserve_ok(&*db, "default").id, j2);
}

#[test]
fn account_and_route_caps_rechecked_at_accept() {
    // Test_account_and_route_caps_recheck_at_accept_and_roll_off_together.
    let clock = FakeClock::new(T0);
    let cfg = LedgerConfig {
        accounts: vec!["default".into(), "red".into(), "blue".into()],
        duet_cap: Some(2),
        account_cap: Some(1),
    };
    let db = store(clock.clone(), cfg);
    let mut ids = std::collections::HashMap::new();
    for name in ["default", "red", "blue"] {
        ids.insert(
            name,
            db.submit(SubmitRequest::pinned("private task", 86_400, name))
                .unwrap()
                .id,
        );
    }
    // Reserve all three first (each takes its pinned job).
    let mut tickets = std::collections::HashMap::new();
    for name in ["default", "red", "blue"] {
        let r = reserve_ok(&*db, name);
        assert_eq!(r.id, ids[name]);
        tickets.insert(name, r.ticket);
    }
    for name in ["red", "blue"] {
        db.accept(name, &ids[name], &tickets[name]).unwrap();
        db.finish(
            name,
            &ids[name],
            &tickets[name],
            Outcome::Completed,
            Some("done".into()),
            None,
        )
        .unwrap();
    }
    // red is at its per-account cap; the route is at its cap (2 dispatches).
    assert_eq!(reason_of(&*db, "red"), UnavailableReason::LocalDispatchCap);
    let e = db
        .accept("default", &ids["default"], &tickets["default"])
        .unwrap_err();
    assert_eq!(e.code(), "dispatch_paused");

    let q = db.quota();
    let dispatches: Vec<usize> = ["default", "red", "blue"]
        .iter()
        .map(|n| q.account(n).unwrap().dispatches_5h)
        .collect();
    assert_eq!(dispatches, vec![0, 1, 1]);
    let red: &AccountView = q.account("red").unwrap();
    assert_eq!(red.paused, Some(UnavailableReason::AccountDispatchCap));
    assert_eq!(red.cap_5h, Some(1));

    // After one window the caps roll off; the lapsed reservation is
    // re-reserved and accepted normally.
    clock.advance(CAP_WINDOW_SECS);
    assert_eq!(db.quota().paused, None);
    let r = reserve_ok(&*db, "default");
    assert_eq!(r.id, ids["default"]);
    assert_eq!(
        db.accept("default", &r.id, &r.ticket).unwrap().input,
        "private task"
    );
}

#[test]
fn queue_full_at_100_open_jobs() {
    let db = default_store(FakeClock::new(T0));
    for _ in 0..100 {
        submit(&*db, "filler", 3600);
    }
    let e = db
        .submit(SubmitRequest::new("one too many", 3600))
        .unwrap_err();
    assert_eq!(e.code(), "queue_full");
    assert_eq!(e.http_status(), 429);
}

#[test]
fn manual_route_hold_precedence_and_resume() {
    let db = store(FakeClock::new(T0), pool(&["default", "red"]));
    submit(&*db, "task", 300);
    db.pause_route(SuspendReason::Manual);
    assert_eq!(reason_of(&*db, "default"), UnavailableReason::Manual);
    // A non-manual route hold never overwrites an existing manual (_route_hold).
    db.pause_route(SuspendReason::Uncertain);
    assert_eq!(db.quota().paused_str(), Some("manual"));
    db.resume_route();
    // Now the account-level hold (set while route was manual) surfaces.
    db.suspend("red", SuspendReason::QuotaExhausted).unwrap();
    assert_eq!(reason_of(&*db, "red"), UnavailableReason::QuotaExhausted);
    // Other account unaffected, and default never reserved red's pin etc.
    assert!(db.reserve("default").unwrap().available());
    db.resume_account("red").unwrap();
    assert_eq!(db.is_suspended("red"), None);
}

#[test]
fn write_jobs_serialize_against_each_other() {
    let db = store(FakeClock::new(T0), pool(&["default", "red"]));
    let mut w = SubmitRequest::new("write one", 3600);
    w.is_write = true;
    let w1 = db.submit(w).unwrap().id;
    let mut w2req = SubmitRequest::new("write two", 3600);
    w2req.is_write = true;
    let w2 = db.submit(w2req).unwrap().id;

    let r = reserve_ok(&*db, "default");
    assert_eq!(r.id, w1);
    // While a write job is offered, no second write job is offered.
    assert_eq!(reason_of(&*db, "red"), UnavailableReason::Empty);
    db.accept("default", &w1, &r.ticket).unwrap();
    db.finish(
        "default",
        &w1,
        &r.ticket,
        Outcome::Completed,
        Some("done".into()),
        None,
    )
    .unwrap();
    assert_eq!(reserve_ok(&*db, "red").id, w2);
}

// --------------------------------------------------------------------- loop

struct EchoRunner;

impl JobRunner for EchoRunner {
    async fn run(&self, job: RunJob, _cancel: CancelToken) -> RunOutcome {
        RunOutcome::Completed(format!("echo:{}", job.input))
    }
}

struct FixedRunner {
    outcome: RunOutcome,
}

impl JobRunner for FixedRunner {
    async fn run(&self, _job: RunJob, _cancel: CancelToken) -> RunOutcome {
        self.outcome.clone()
    }
}

/// First call reports quota_exhausted, later calls complete.
struct QuotaThenEcho {
    calls: Arc<AtomicUsize>,
}

impl JobRunner for QuotaThenEcho {
    async fn run(&self, job: RunJob, _cancel: CancelToken) -> RunOutcome {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            RunOutcome::QuotaExhausted
        } else {
            RunOutcome::Completed(format!("echo:{}", job.input))
        }
    }
}

/// Blocks until its cancel token fires, then returns `outcome`
/// (modeling a driver that aborts late — the loop must fence it).
struct GateRunner {
    outcome: RunOutcome,
    started: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<RunJob>>>,
}

impl JobRunner for GateRunner {
    async fn run(&self, job: RunJob, cancel: CancelToken) -> RunOutcome {
        self.seen.lock().unwrap().push(job);
        self.started.store(true, Ordering::SeqCst);
        cancel.cancelled().await;
        self.outcome.clone()
    }
}

fn fast_config(account: &str) -> WorkerConfig {
    WorkerConfig::new(account)
        .with_poll_interval(Duration::from_millis(5))
        .with_cancel_check_interval(Duration::from_millis(5))
        .with_shutdown_grace(Duration::from_millis(50))
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn collect_events(
    mut rx: tokio::sync::mpsc::Receiver<WorkerEvent>,
) -> Arc<Mutex<Vec<WorkerEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            sink.lock().unwrap().push(ev);
        }
    });
    events
}

fn has_event(events: &Arc<Mutex<Vec<WorkerEvent>>>, pred: impl Fn(&WorkerEvent) -> bool) -> bool {
    events.lock().unwrap().iter().any(&pred)
}

#[tokio::test]
async fn loop_completes_jobs_sequentially_one_per_account() {
    let db = default_store(FakeClock::new(T0));
    let j1 = submit(&*db, "first", 3600);
    let j2 = submit(&*db, "second", 3600);
    let (worker, rx) =
        Worker::with_events(db.clone(), Arc::new(EchoRunner), fast_config("default")).unwrap();
    let events = collect_events(rx);
    let worker = Arc::new(worker);
    let handle = {
        let w = worker.clone();
        tokio::spawn(async move { w.run().await })
    };

    wait_until("second job completed", || {
        db.get(&j2)
            .map(|s| s.state == State::Completed)
            .unwrap_or(false)
    })
    .await;
    assert_eq!(db.get(&j1).unwrap().output.as_deref(), Some("echo:first"));
    assert_eq!(db.get(&j2).unwrap().output.as_deref(), Some("echo:second"));
    assert!(has_event(
        &events,
        |e| matches!(e, WorkerEvent::Completed { job_id, .. } if *job_id == j1)
    ));

    worker.shutdown();
    let stats = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("worker did not stop")
        .expect("worker task panicked");
    assert_eq!(stats.completed, 2);
    assert!(has_event(&events, |e| matches!(
        e,
        WorkerEvent::Shutdown { .. }
    )));
}

#[tokio::test]
async fn loop_quota_suspends_until_explicit_resume_and_never_retries() {
    let db = default_store(FakeClock::new(T0));
    let j1 = submit(&*db, "limited", 3600);
    let j2 = submit(&*db, "after resume", 3600);
    let (worker, rx) = Worker::with_events(
        db.clone(),
        Arc::new(QuotaThenEcho {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        fast_config("default"),
    )
    .unwrap();
    let events = collect_events(rx);
    let worker = Arc::new(worker);
    let handle = {
        let w = worker.clone();
        tokio::spawn(async move { w.run().await })
    };

    wait_until("first job quota_exhausted", || {
        db.get(&j1)
            .map(|s| s.state == State::QuotaExhausted)
            .unwrap_or(false)
            && db.is_suspended("default") == Some(SuspendReason::QuotaExhausted)
    })
    .await;
    assert!(has_event(&events, |e| matches!(
        e,
        WorkerEvent::Suspended {
            reason: SuspendReason::QuotaExhausted,
            ..
        }
    )));
    // While suspended the second job is not touched.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(db.get(&j2).unwrap().state, State::Queued);

    // Explicit resume (operator reconciled) — old job stays final.
    worker.resume_account("default").unwrap();
    wait_until("second job completed", || {
        db.get(&j2)
            .map(|s| s.state == State::Completed)
            .unwrap_or(false)
    })
    .await;
    assert_eq!(db.get(&j1).unwrap().state, State::QuotaExhausted);

    worker.shutdown();
    let stats = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("no stop")
        .expect("worker panicked");
    assert_eq!(stats.suspended, 1);
    assert_eq!(stats.completed, 1);
}

#[tokio::test]
async fn external_cancel_during_run_fences_the_runner() {
    let db = default_store(FakeClock::new(T0));
    let job = submit(&*db, "long task", 3600);
    let runner = Arc::new(GateRunner {
        outcome: RunOutcome::Failed("aborted by cancel".into()),
        started: Arc::new(AtomicBool::new(false)),
        seen: Arc::new(Mutex::new(Vec::new())),
    });
    let (worker, rx) =
        Worker::with_events(db.clone(), runner.clone(), fast_config("default")).unwrap();
    let events = collect_events(rx);
    let worker = Arc::new(worker);
    let handle = {
        let w = worker.clone();
        tokio::spawn(async move { w.run().await })
    };

    wait_until("runner started", || runner.started.load(Ordering::SeqCst)).await;
    assert_eq!(runner.seen.lock().unwrap()[0].id, job);

    // Owner cancels while running: job cancelled + account suspended.
    db.cancel(&job).unwrap();
    assert_eq!(db.is_suspended("default"), Some(SuspendReason::Uncertain));

    wait_until("cancelled event", || {
        has_event(&events, |e| {
            matches!(
                e,
                WorkerEvent::Cancelled {
                    reason: duetforge_worker::worker::CancelReason::External,
                    ..
                }
            )
        })
    })
    .await;
    // The runner's late "failed" outcome must not overwrite the cancel.
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(db.get(&job).unwrap().state, State::Cancelled);
    assert_eq!(db.get(&job).unwrap().error, None);

    worker.shutdown();
    let stats = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("no stop")
        .expect("worker panicked");
    assert_eq!(stats.cancelled, 1);
}

#[tokio::test]
async fn shutdown_during_run_discards_late_answer_and_suspends_uncertain() {
    let db = default_store(FakeClock::new(T0));
    let job = submit(&*db, "in flight", 3600);
    let runner = Arc::new(GateRunner {
        outcome: RunOutcome::Completed("late answer".into()),
        started: Arc::new(AtomicBool::new(false)),
        seen: Arc::new(Mutex::new(Vec::new())),
    });
    let (worker, rx) =
        Worker::with_events(db.clone(), runner.clone(), fast_config("default")).unwrap();
    let events = collect_events(rx);
    let worker = Arc::new(worker);
    let handle = {
        let w = worker.clone();
        tokio::spawn(async move { w.run().await })
    };

    wait_until("runner started", || runner.started.load(Ordering::SeqCst)).await;
    worker.shutdown();
    let stats = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("worker did not stop on shutdown")
        .expect("worker panicked");
    assert_eq!(stats.cancelled, 1);

    // Mid-flight remote work cannot be proven not-delivered: cancelled
    // locally, answer discarded, account held uncertain for reconciliation.
    let snap = db.get(&job).unwrap();
    assert_eq!(snap.state, State::Cancelled);
    assert_eq!(snap.output, None);
    assert_eq!(db.is_suspended("default"), Some(SuspendReason::Uncertain));
    assert!(has_event(&events, |e| matches!(
        e,
        WorkerEvent::ShutdownRequested { .. }
    )));
    assert!(has_event(&events, |e| matches!(
        e,
        WorkerEvent::Cancelled {
            reason: duetforge_worker::worker::CancelReason::Shutdown,
            ..
        }
    )));
    assert!(has_event(&events, |e| matches!(
        e,
        WorkerEvent::Shutdown { .. }
    )));
}

#[tokio::test]
async fn idle_shutdown_is_prompt_and_run_once_reports_waiting() {
    let db = default_store(FakeClock::new(T0));
    let worker = Worker::new(db.clone(), Arc::new(EchoRunner), fast_config("default")).unwrap();
    match worker.run_once().await.unwrap() {
        duetforge_worker::StepOutcome::Waiting(r) => assert_eq!(r, UnavailableReason::Empty),
        other => panic!("expected Waiting(Empty), got {other:?}"),
    }
    let worker = Arc::new(worker);
    let handle = {
        let w = worker.clone();
        tokio::spawn(async move { w.run().await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    worker.shutdown();
    let stats = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("idle worker did not stop")
        .expect("panicked");
    assert_eq!(stats.executed(), 0);
}

#[tokio::test]
async fn oversize_completion_is_stored_failed_not_truncated() {
    let db = default_store(FakeClock::new(T0));
    let job = submit(&*db, "verbose", 3600);
    let runner = Arc::new(FixedRunner {
        outcome: RunOutcome::Completed("a".repeat(65_537)),
    });
    let worker = Worker::new(db.clone(), runner, fast_config("default")).unwrap();
    match worker.run_once().await.unwrap() {
        duetforge_worker::worker::StepOutcome::Failed { job_id, .. } => assert_eq!(job_id, job),
        other => panic!("expected Failed, got {other:?}"),
    }
    let snap = db.get(&job).unwrap();
    assert_eq!(snap.state, State::Failed);
    assert_eq!(snap.output, None);
    assert_eq!(db.is_suspended("default"), None); // failure does not suspend
}

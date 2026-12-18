//! Parity tests against ledger semantics:
//! dedupe + conflict, Idempotency-Key precedence, replay windows
//! (result 600s / failure 60s from first delivery), delivered-tracking,
//! open-job ceiling, duet-cap assignment windows, account holds, GC.

use duetforge_core::{content_hash, limits, ForgeError, JobState};
use duetforge_ledger::{Clock, GetOrCreate, Ledger};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn fake_clock(start: i64) -> (Clock, Arc<Mutex<i64>>) {
    let now = Arc::new(Mutex::new(start));
    let c = now.clone();
    (Arc::new(move || *c.lock().unwrap()), now)
}

fn set(t: &Arc<Mutex<i64>>, v: i64) {
    *t.lock().unwrap() = v;
}

fn hash(body: &str) -> String {
    content_hash(body.as_bytes())
}

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "duetforge-ledger-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file_ledger(start: i64) -> (TempDir, PathBuf, Arc<Mutex<i64>>, Ledger) {
    let dir = TempDir::new();
    let path = dir.0.join("ledger.sqlite");
    let (clock, now) = fake_clock(start);
    let ledger = Ledger::create_with_clock(&path, clock).unwrap();
    (dir, path, now, ledger)
}

// --------------------------------------------------------------- dedupe

#[test]
fn same_key_same_content_returns_existing_job() {
    let (clock, _now) = fake_clock(1_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let body = "do the thing";
    let first = ledger
        .get_or_create_job(Some("key-1"), &hash(body), body)
        .unwrap();
    assert!(first.is_created());
    let id = first.job().id;
    match ledger
        .get_or_create_job(Some("key-1"), &hash(body), body)
        .unwrap()
    {
        GetOrCreate::Existing(j) => assert_eq!(j.id, id),
        other => panic!("expected Existing, got {other:?}"),
    }
}

#[test]
fn same_key_divergent_content_is_conflict() {
    let ledger = Ledger::in_memory().unwrap();
    ledger
        .get_or_create_job(Some("k"), &hash("one"), "one")
        .unwrap();
    let err = ledger
        .get_or_create_job(Some("k"), &hash("two"), "two")
        .unwrap_err();
    assert!(matches!(err, ForgeError::ContentConflict), "got {err:?}");
}

#[test]
fn idempotency_key_takes_precedence_over_content_hash() {
    let ledger = Ledger::in_memory().unwrap();
    let body = "identical body";
    let a = ledger
        .get_or_create_job(Some("key-a"), &hash(body), body)
        .unwrap()
        .job();
    // Same body/hash but a different explicit key: a new job — the header
    // key, not the hash, owns dedupe when present (submit).
    let b = ledger
        .get_or_create_job(Some("key-b"), &hash(body), body)
        .unwrap()
        .job();
    assert_ne!(a.id, b.id);
    // Without a key, the hash dedupes back onto the latest matching job.
    let c = ledger.get_or_create_job(None, &hash(body), body).unwrap();
    assert!(
        matches!(c, GetOrCreate::Existing(ref j) if j.id == b.id),
        "got {c:?}"
    );
}

#[test]
fn no_key_dedupes_by_content_hash() {
    let ledger = Ledger::in_memory().unwrap();
    let a = ledger
        .get_or_create_job_for_body(None, "keyless request")
        .unwrap();
    assert!(a.is_created());
    let b = ledger
        .get_or_create_job_for_body(None, "keyless request")
        .unwrap();
    assert!(matches!(b, GetOrCreate::Existing(_)));
}

#[test]
fn invalid_idempotency_key_rejected() {
    let ledger = Ledger::in_memory().unwrap();
    let err = ledger
        .get_or_create_job(Some("two words"), &hash("x"), "x")
        .unwrap_err();
    assert!(
        matches!(err, ForgeError::Other(ref m) if m.contains("invalid_idempotency_key")),
        "got {err:?}"
    );
    let err = ledger
        .get_or_create_job(Some(""), &hash("x"), "x")
        .unwrap_err();
    assert!(matches!(err, ForgeError::Other(_)), "got {err:?}");
}

#[test]
fn concurrent_submit_same_key_creates_one_job() {
    let ledger = Ledger::in_memory().unwrap();
    let body = "race me";
    let mut handles = Vec::new();
    for _ in 0..8 {
        let l = ledger.clone();
        handles.push(std::thread::spawn(move || {
            l.get_or_create_job(Some("race"), &hash(body), body)
                .unwrap()
                .job()
                .id
        }));
    }
    let ids: std::collections::HashSet<String> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(ids.len(), 1);
    assert_eq!(ledger.open_jobs_count().unwrap(), 1);
}

// --------------------------------------------------------------- limits

#[test]
fn input_limit_32kib() {
    let ledger = Ledger::in_memory().unwrap();
    let too_big = "a".repeat(limits::INPUT_MAX_BYTES + 1);
    let err = ledger
        .get_or_create_job_for_body(Some("big"), &too_big)
        .unwrap_err();
    assert!(
        matches!(
            err,
            ForgeError::InputTooLarge {
                limit: 32768,
                got: 32769
            }
        ),
        "got {err:?}"
    );
    let exact = "a".repeat(limits::INPUT_MAX_BYTES);
    assert!(ledger
        .get_or_create_job_for_body(Some("exact"), &exact)
        .unwrap()
        .is_created());
    // UTF-8 bytes, not chars: 3-byte chars count triple (len(encode())).
    let wide = "글".repeat(20000); // 60000 bytes > 32768
    assert!(matches!(
        ledger
            .get_or_create_job_for_body(Some("wide"), &wide)
            .unwrap_err(),
        ForgeError::InputTooLarge { .. }
    ));
    for bad in ["", "   ", "\u{0}nul"] {
        assert!(
            ledger.get_or_create_job_for_body(Some("bad"), bad).is_err(),
            "accepted {bad:?}"
        );
    }
}

#[test]
fn answer_limit_64kib() {
    let ledger = Ledger::in_memory().unwrap();
    let job = ledger
        .get_or_create_job_for_body(Some("j"), "prompt")
        .unwrap()
        .job();
    let too_big = "b".repeat(limits::ANSWER_MAX_BYTES + 1);
    let err = ledger.record_result(&job.id, &too_big, true).unwrap_err();
    assert!(
        matches!(
            err,
            ForgeError::AnswerTooLarge {
                limit: 65536,
                got: 65537
            }
        ),
        "got {err:?}"
    );
    let exact = "b".repeat(limits::ANSWER_MAX_BYTES);
    let done = ledger.record_result(&job.id, &exact, true).unwrap();
    assert_eq!(done.state, JobState::Done);
}

#[test]
fn answer_limit_64kib_counts_utf8_bytes_not_chars() {
    let ledger = Ledger::in_memory().unwrap();
    let job = ledger
        .get_or_create_job_for_body(Some("j"), "prompt")
        .unwrap()
        .job();
    // "é" is two bytes in UTF-8, so this fixture is exactly at the byte
    // limit while holding only half as many characters. A limit checked
    // in characters instead of bytes would wrongly accept one more byte.
    let exact = "é".repeat(limits::ANSWER_MAX_BYTES / 2);
    assert_eq!(exact.len(), 65_536);
    assert_eq!(exact.chars().count(), 32_768);

    let too_big = format!("{exact}a");
    let err = ledger.record_result(&job.id, &too_big, true).unwrap_err();
    assert!(
        matches!(
            err,
            ForgeError::AnswerTooLarge {
                limit: 65536,
                got: 65537
            }
        ),
        "got {err:?}"
    );

    // The rejected write leaves the job usable: the exact-limit answer
    // still records on the same job.
    let done = ledger.record_result(&job.id, &exact, true).unwrap();
    assert_eq!(done.state, JobState::Done);
}

#[test]
fn open_jobs_ceiling_100() {
    let ledger = Ledger::in_memory().unwrap();
    let mut first_id = None;
    for i in 0..limits::MAX_OPEN_JOBS {
        let body = format!("job number {i}");
        let j = ledger
            .get_or_create_job_for_body(Some(&format!("k{i}")), &body)
            .unwrap()
            .job();
        if i == 0 {
            first_id = Some(j.id);
        }
    }
    assert_eq!(ledger.open_jobs_count().unwrap(), 100);
    let err = ledger
        .get_or_create_job_for_body(Some("one-more"), "overflow")
        .unwrap_err();
    assert!(
        matches!(err, ForgeError::TooManyOpenJobs { max: 100 }),
        "got {err:?}"
    );
    // A retry of an existing open job still joins at the ceiling.
    let again = ledger
        .get_or_create_job_for_body(Some("k0"), "job number 0")
        .unwrap();
    assert!(matches!(again, GetOrCreate::Existing(ref j) if Some(&j.id) == first_id.as_ref()));
    // Finishing one frees a slot (core open = not done/failed/cancelled).
    let first = first_id.unwrap();
    ledger.record_result(&first, "fin", true).unwrap();
    assert_eq!(ledger.count_open_jobs().unwrap(), 99);
    assert!(ledger
        .get_or_create_job_for_body(Some("one-more"), "overflow")
        .unwrap()
        .is_created());
}

// --------------------------------------------------------------- results / replay

#[test]
fn record_result_and_delivered_tracking() {
    let (clock, now) = fake_clock(5_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let job = ledger
        .get_or_create_job_for_body(Some("j"), "prompt")
        .unwrap()
        .job();
    // Client closed before reading: answer stored, nothing consumed.
    let done = ledger.record_result(&job.id, "answer", false).unwrap();
    assert_eq!(done.state, JobState::Done);
    assert_eq!(done.answer.as_deref(), Some("answer"));
    assert_eq!(ledger.delivered_at(&job.id).unwrap(), None);
    set(&now, 5_100);
    ledger.mark_delivered(&job.id).unwrap();
    assert_eq!(ledger.delivered_at(&job.id).unwrap(), Some(5_100));
    // First delivery wins; later marks never move the window start.
    set(&now, 5_200);
    ledger.mark_delivered(&job.id).unwrap();
    assert_eq!(ledger.delivered_at(&job.id).unwrap(), Some(5_100));
}

#[test]
fn terminal_replay_same_result_and_conflict_on_divergent() {
    let ledger = Ledger::in_memory().unwrap();
    let job = ledger
        .get_or_create_job_for_body(Some("j"), "prompt")
        .unwrap()
        .job();
    ledger.record_result(&job.id, "answer", false).unwrap();
    // Same answer again (now delivered) replays cleanly.
    let again = ledger.record_result(&job.id, "answer", true).unwrap();
    assert_eq!(again.answer.as_deref(), Some("answer"));
    assert!(ledger.delivered_at(&job.id).unwrap().is_some());
    // Divergent terminal write conflicts (stale_or_conflicting_result).
    let err = ledger.record_result(&job.id, "stale", true).unwrap_err();
    assert!(matches!(err, ForgeError::ContentConflict), "got {err:?}");
    let err = ledger.record_failure(&job.id, "boom", true).unwrap_err();
    assert!(matches!(err, ForgeError::ContentConflict), "got {err:?}");
}

#[test]
fn completed_result_replays_600s_then_keyless_creates_new() {
    let (clock, now) = fake_clock(10_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let body = "keyless prompt";
    let job = ledger.get_or_create_job_for_body(None, body).unwrap().job();
    ledger.record_result(&job.id, "answer", true).unwrap();
    set(&now, 10_000 + 599);
    let joined = ledger.get_or_create_job_for_body(None, body).unwrap();
    assert!(
        matches!(joined, GetOrCreate::Existing(ref j) if j.id == job.id),
        "got {joined:?}"
    );
    set(&now, 10_000 + 600);
    match ledger.get_or_create_job_for_body(None, body).unwrap() {
        GetOrCreate::Created(j) => assert_ne!(j.id, job.id),
        other => panic!("expected new job after replay window, got {other:?}"),
    }
}

#[test]
fn explicit_key_replays_beyond_replay_window() {
    let (clock, now) = fake_clock(10_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let body = "keyed prompt";
    let job = ledger
        .get_or_create_job(Some("keep"), &hash(body), body)
        .unwrap()
        .job();
    ledger.record_result(&job.id, "answer", true).unwrap();
    set(&now, 10_000 + 601);
    // Submit() with an explicit key returns the old job regardless
    // of the auto-key replay window (only GC forgets it).
    let again = ledger
        .get_or_create_job(Some("keep"), &hash(body), body)
        .unwrap();
    assert!(
        matches!(again, GetOrCreate::Existing(ref j) if j.id == job.id),
        "got {again:?}"
    );
}

#[test]
fn failed_replays_60s_from_first_delivery() {
    let (clock, now) = fake_clock(20_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let body = "will fail";
    let job = ledger.get_or_create_job_for_body(None, body).unwrap().job();
    ledger
        .record_failure(&job.id, "provider exploded", true)
        .unwrap();
    set(&now, 20_000 + 59);
    let joined = ledger.get_or_create_job_for_body(None, body).unwrap();
    assert!(
        matches!(joined, GetOrCreate::Existing(ref j) if j.id == job.id),
        "got {joined:?}"
    );
    set(&now, 20_000 + 60);
    match ledger.get_or_create_job_for_body(None, body).unwrap() {
        GetOrCreate::Created(j) => assert_ne!(j.id, job.id),
        other => panic!("expected new job after failure window, got {other:?}"),
    }
}

#[test]
fn undelivered_failure_never_starts_its_window() {
    let (clock, now) = fake_clock(30_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let body = "fail quietly";
    let job = ledger.get_or_create_job_for_body(None, body).unwrap().job();
    // Client closed before the failure write flushed: not consumed, and
    // the 60s repetition window has not started (told_at = NULL).
    ledger.record_failure(&job.id, "boom", false).unwrap();
    set(&now, 30_000 + 3_600);
    let joined = ledger.get_or_create_job_for_body(None, body).unwrap();
    assert!(
        matches!(joined, GetOrCreate::Existing(ref j) if j.id == job.id),
        "got {joined:?}"
    );
    // First actual delivery starts the window from that moment.
    ledger.mark_delivered(&job.id).unwrap();
    set(&now, 30_000 + 3_600 + 60);
    match ledger.get_or_create_job_for_body(None, body).unwrap() {
        GetOrCreate::Created(j) => assert_ne!(j.id, job.id),
        other => panic!("expected new job 60s after first delivery, got {other:?}"),
    }
}

#[test]
fn unknown_job_is_not_found() {
    let ledger = Ledger::in_memory().unwrap();
    assert!(matches!(
        ledger.get_job("nope").unwrap_err(),
        ForgeError::NotFound(_)
    ));
    assert!(matches!(
        ledger.record_result("nope", "a", true).unwrap_err(),
        ForgeError::NotFound(_)
    ));
    assert!(matches!(
        ledger.record_failure("nope", "e", true).unwrap_err(),
        ForgeError::NotFound(_)
    ));
}

// --------------------------------------------------------------- accounts / cap

#[test]
fn recent_assignments_rolling_window_for_duet_cap() {
    let (clock, now) = fake_clock(100_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let mk = |key: &str, account: &str| {
        ledger
            .get_or_create_job_with_account(Some(key), &hash(key), key, account)
            .unwrap()
            .job()
    };
    let a = mk("a", "team-a");
    ledger.mark_running(&a.id).unwrap(); // assigned at 100_000
    set(&now, 100_100);
    let b = mk("b", "team-a");
    ledger.mark_running(&b.id).unwrap(); // 100_100
    set(&now, 100_000 + 17_999);
    let c = mk("c", "team-a");
    ledger.mark_running(&c.id).unwrap(); // 117_999
    let d = mk("d", "default");
    ledger.mark_running(&d.id).unwrap();
    set(&now, 100_000 + 18_000); // exactly 5h after a: strict > excludes a
    let recent = ledger.recent_assignments("team-a", 5).unwrap();
    let ids: Vec<String> = recent.iter().map(|j| j.id.clone()).collect();
    assert_eq!(
        ids,
        vec![c.id.clone(), b.id.clone()],
        "newest first, boundary excluded"
    );
    assert_eq!(ledger.recent_assignment_count("team-a", 5).unwrap(), 2);
    assert_eq!(ledger.recent_assignment_count("team-a", 1).unwrap(), 1); // only c, 1s old
    assert_eq!(ledger.recent_assignment_count("default", 5).unwrap(), 1);
    assert_eq!(ledger.ended_at(&a.id).unwrap(), None);
    assert_eq!(ledger.assigned_at(&a.id).unwrap(), Some(100_000));
    assert!(ledger.recent_assignments("team-a", 0).is_err());
}

#[test]
fn suspend_resume_account() {
    let ledger = Ledger::in_memory().unwrap();
    ledger.suspend_account("team-a", "quota_exhausted").unwrap();
    assert_eq!(
        ledger.suspended_reason("team-a").unwrap().as_deref(),
        Some("quota_exhausted")
    );
    assert!(ledger.is_suspended("team-a").unwrap());
    let err = ledger
        .get_or_create_job_with_account(Some("n1"), &hash("n1"), "n1", "team-a")
        .unwrap_err();
    assert!(matches!(err, ForgeError::QuotaExhausted), "got {err:?}");
    ledger.resume_account("team-a").unwrap();
    assert!(!ledger.is_suspended("team-a").unwrap());
    assert!(ledger
        .get_or_create_job_with_account(Some("n1"), &hash("n1"), "n1", "team-a")
        .unwrap()
        .is_created());
}

#[test]
fn manual_hold_survives_worker_reports() {
    let ledger = Ledger::in_memory().unwrap();
    ledger.suspend_account("team-a", "manual").unwrap();
    ledger.suspend_account("team-a", "quota_exhausted").unwrap();
    assert_eq!(
        ledger.suspended_reason("team-a").unwrap().as_deref(),
        Some("manual")
    );
    ledger.suspend_account("team-a", "manual").unwrap();
    assert_eq!(
        ledger.suspended_reason("team-a").unwrap().as_deref(),
        Some("manual")
    );
}

#[test]
fn suspending_outcome_auto_suspends_account() {
    let ledger = Ledger::in_memory().unwrap();
    let job = ledger
        .get_or_create_job_with_account(Some("q"), &hash("q"), "q", "team-a")
        .unwrap()
        .job();
    ledger.mark_running(&job.id).unwrap();
    ledger
        .record_outcome(&job.id, JobState::QuotaExhausted, None, None, true)
        .unwrap();
    assert_eq!(
        ledger.suspended_reason("team-a").unwrap().as_deref(),
        Some("quota_exhausted")
    );
    let err = ledger
        .get_or_create_job_with_account(Some("q2"), &hash("q2"), "q2", "team-a")
        .unwrap_err();
    assert!(matches!(err, ForgeError::QuotaExhausted), "got {err:?}");
    // Other accounts unaffected.
    assert!(ledger
        .get_or_create_job_with_account(Some("q3"), &hash("q3"), "q3", "team-b")
        .unwrap()
        .is_created());
}

#[test]
fn invalid_account_rejected() {
    let ledger = Ledger::in_memory().unwrap();
    let err = ledger
        .get_or_create_job_with_account(Some("k"), &hash("b"), "b", "Bad Name")
        .unwrap_err();
    assert!(
        matches!(err, ForgeError::Other(ref m) if m.contains("invalid_account")),
        "got {err:?}"
    );
    assert!(ledger.suspend_account("UPPER", "manual").is_err());
}

// --------------------------------------------------------------- lifecycle

#[test]
fn reservation_expiry_returns_to_pending() {
    let (clock, now) = fake_clock(200_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let job = ledger
        .get_or_create_job_for_body(Some("r"), "prompt")
        .unwrap()
        .job();
    ledger.mark_reserved(&job.id, 200_120).unwrap();
    assert_eq!(ledger.expire_reservations().unwrap(), 0);
    set(&now, 200_120);
    assert_eq!(ledger.expire_reservations().unwrap(), 1);
    let back = ledger.get_job(&job.id).unwrap();
    assert_eq!(back.state, JobState::Pending);
    assert_eq!(back.reserve_expiry, None);
    ledger.mark_running(&job.id).unwrap();
    assert_eq!(ledger.assigned_at(&job.id).unwrap(), Some(200_120));
}

#[test]
fn cancel_running_suspends_but_cancel_pending_does_not() {
    let ledger = Ledger::in_memory().unwrap();
    let running = ledger
        .get_or_create_job_with_account(Some("cr"), &hash("cr"), "cr", "team-a")
        .unwrap()
        .job();
    ledger.mark_running(&running.id).unwrap();
    let cancelled = ledger.cancel_job(&running.id).unwrap();
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert_eq!(
        ledger.suspended_reason("team-a").unwrap().as_deref(),
        Some("uncertain")
    );

    let pending = ledger
        .get_or_create_job_with_account(Some("cp"), &hash("cp"), "cp", "team-b")
        .unwrap()
        .job();
    ledger.cancel_job(&pending.id).unwrap();
    assert!(!ledger.is_suspended("team-b").unwrap());
}

#[test]
fn gc_expired_two_day_horizon() {
    let (clock, now) = fake_clock(300_000);
    let ledger = Ledger::in_memory_with_clock(clock).unwrap();
    let done = ledger
        .get_or_create_job_for_body(Some("done"), "old result")
        .unwrap()
        .job();
    ledger.record_result(&done.id, "answer", true).unwrap(); // ended 300_000
    let open = ledger
        .get_or_create_job_for_body(Some("open"), "still open")
        .unwrap()
        .job();
    set(&now, 300_000 + 172_800);
    assert_eq!(ledger.gc_expired().unwrap(), 0); // strict < cutoff
    set(&now, 300_000 + 172_801);
    assert_eq!(ledger.gc_expired().unwrap(), 1);
    assert!(matches!(
        ledger.get_job(&done.id).unwrap_err(),
        ForgeError::NotFound(_)
    ));
    assert_eq!(ledger.get_job(&open.id).unwrap().state, JobState::Pending);
}

// --------------------------------------------------------------- durability

#[test]
fn survives_restart_and_open_existing_refuses_missing() {
    let (_dir, path, now, ledger) = file_ledger(400_000);
    let body = "durable prompt";
    let job = ledger
        .get_or_create_job(Some("durable"), &hash(body), body)
        .unwrap()
        .job();
    ledger.record_result(&job.id, "stored", true).unwrap();
    drop(ledger);

    let (clock, _n) = fake_clock(400_010);
    let reopened = Ledger::open_existing_with_clock(&path, clock).unwrap();
    let again = reopened
        .get_or_create_job(Some("durable"), &hash(body), body)
        .unwrap();
    assert!(matches!(again, GetOrCreate::Existing(ref j) if j.id == job.id));
    assert_eq!(
        reopened.get_job(&job.id).unwrap().answer.as_deref(),
        Some("stored")
    );

    let missing = path.with_file_name("missing.sqlite");
    assert!(Ledger::open_existing(&missing).is_err());
    assert!(
        !missing.exists(),
        "open_existing must not create/reset a lost ledger"
    );
    drop(reopened);
    let _ = now;
}

#[test]
fn hardlinked_ledger_fails_closed() {
    #[cfg(unix)]
    {
        let (_dir, path, _now, ledger) = file_ledger(500_000);
        let job = ledger
            .get_or_create_job_for_body(Some("h"), "prompt")
            .unwrap()
            .job();
        let link = path.with_extension("linked");
        std::fs::hard_link(&path, &link).unwrap();
        // Identity (nlink) changed under the open ledger: every op fails.
        assert!(ledger.get_job(&job.id).is_err());
        let _ = std::fs::remove_file(&link);
    }
}

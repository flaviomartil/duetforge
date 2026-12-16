//! Browser queue tests, modelled on browser_queue semantics:
//! serial execution, non-retrying asks, read-probe retry, profile
//! binding fence, cancel-during-send -> uncertain, health sanitisation.

mod common;

use common::Scratch;
use duetforge_browser::bridge::{factory_from, BridgeConfig, BrowserBridge};
use duetforge_browser::driver::{DriverConfig, Provider};
use duetforge_browser::error::Outcome;
use duetforge_browser::mock::{MockDriver, MockState};
use duetforge_browser::queue::{binding, BrowserQueue, OutcomeSink};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct RecordingSink {
    finished: Mutex<Vec<(String, String, Option<String>)>>,
}

#[async_trait::async_trait]
impl OutcomeSink for RecordingSink {
    async fn finish(&self, job_id: &str, outcome: Outcome, output: Option<&str>) {
        self.finished.lock().unwrap().push((
            job_id.to_string(),
            outcome.as_str().to_string(),
            output.map(|s| s.to_string()),
        ));
    }
}

fn temp_home(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "duetforge-queue-test-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::canonicalize(&base).unwrap()
}

fn setup(
    tag: &str,
    state: MockState,
) -> (
    PathBuf,
    Arc<MockDriver>,
    Arc<BrowserBridge>,
    Arc<RecordingSink>,
    BrowserQueue,
) {
    let home = temp_home(tag);
    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        home.join("profile"),
        home.join("receipts"),
    );
    cfg.channel = Some("chan_12345678".to_string());
    cfg.stable_ms = 0;
    let mock = Arc::new(MockDriver::with_state(cfg, state));
    let mut bcfg = BridgeConfig::new(
        Provider::Duetomation,
        home.clone(),
        std::env::current_exe().unwrap(),
    );
    bcfg.url = Some("https://claude.ai/duet/chan_12345678".into());
    let bridge = Arc::new(BrowserBridge::new(bcfg, factory_from(mock.clone())).unwrap());
    let sink = Arc::new(RecordingSink::default());
    let queue = BrowserQueue::new(bridge.clone(), sink.clone(), 100);
    (home, mock, bridge, sink, queue)
}

#[tokio::test]
async fn serial_execution_and_completion_recording() {
    let state = MockState {
        ask_delay_ms: 60,
        ..Default::default()
    };
    let (_home, mock, _bridge, sink, queue) = setup("serial", state);
    queue.start().await;

    let h1 = queue.submit_ask("job-a", "first", 10.0).await.unwrap();
    let h2 = queue.submit_ask("job-b", "second", 10.0).await.unwrap();
    let r1 = tokio::time::timeout(Duration::from_secs(60), h1.reply)
        .await
        .unwrap()
        .unwrap();
    let r2 = tokio::time::timeout(Duration::from_secs(60), h2.reply)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r1.outcome, Outcome::Completed);
    assert_eq!(r2.outcome, Outcome::Completed);
    assert_eq!(mock.max_concurrent_asks(), 1, "browser ops must be serial");
    assert_eq!(mock.call_count("send_click"), 2);

    {
        let finished = sink.finished.lock().unwrap();
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[0].0, "job-a");
        assert_eq!(finished[0].1, "completed");
        assert_eq!(finished[0].2.as_deref(), Some("mock answer"));
        assert_eq!(finished[1].0, "job-b");
    }

    // reply_seen_at recorded after completion.
    let st = queue.status().await;
    assert!(st.reply_seen_at.is_some());

    queue.close().await;
}

#[tokio::test]
async fn ask_is_never_retried_after_uncertain() {
    // browser_queue test_driver_exception_is_uncertain_and_not_retried
    let state = MockState {
        send_click_ok: false,
        ..Default::default()
    };
    let (_home, mock, _bridge, sink, queue) = setup("noretry", state);
    let runner = queue.runner();
    let _handle = queue.submit_ask("job-x", "prompt", 10.0).await.unwrap();
    assert!(
        runner.once().await.unwrap(),
        "once() should execute the ask"
    );
    assert_eq!(mock.call_count("compose"), 1);
    assert_eq!(mock.call_count("send_click"), 1);
    {
        let finished = sink.finished.lock().unwrap();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].1, "uncertain");
        assert_eq!(finished[0].2, None);
    }
    // Receipt replay also never re-sends.
    let again = queue.submit_ask("job-x", "prompt", 10.0).await.unwrap();
    assert!(runner.once().await.unwrap());
    let r = again.reply.await.unwrap();
    assert_eq!(r.outcome, Outcome::Uncertain);
    assert_eq!(mock.call_count("send_click"), 1);
}

#[tokio::test]
async fn screenshot_probe_retries_once() {
    let state = MockState {
        fail_next_screenshot: true,
        ..Default::default()
    };
    let (_home, mock, _bridge, _sink, queue) = setup("shotretry", state);
    let runner = queue.runner();
    let rx = queue.submit_screenshot(true).await.unwrap();
    assert!(runner.once().await.unwrap());
    let shot = rx.await.unwrap().unwrap();
    assert_eq!(shot, vec![0x89, b'P', b'N', b'G']);
    assert_eq!(
        mock.call_count("screenshot"),
        2,
        "read probe retries exactly once"
    );
}

#[tokio::test]
async fn cancelled_queued_ask_records_uncertain_without_provider_call() {
    // queue: cancelled before crossing the fence at runner layer ->
    // outcome uncertain, job never reaches the provider UI.
    let (_home, mock, _bridge, sink, queue) = setup("cancelq", MockState::default());
    let runner = queue.runner();
    let handle = queue.submit_ask("job-c", "prompt", 10.0).await.unwrap();
    handle
        .cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(runner.once().await.unwrap());
    assert_eq!(mock.call_count("compose"), 0);
    let finished = sink.finished.lock().unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].1, "uncertain");
}

#[tokio::test]
async fn binding_fences_replaced_profile() {
    // browser_queue test_route_identity_binds_provider_profile_and_url
    let (home, _mock, bridge, _sink, queue) = setup("binding", MockState::default());
    bridge.prepare().unwrap();
    let profile = bridge.profile_path();
    let b1 = binding(Provider::Duetomation, &profile, None);
    let b2 = binding(Provider::Duetomation, &profile, None);
    assert_eq!(b1, b2);
    assert_ne!(
        binding(
            Provider::Duetomation,
            &profile,
            Some("https://example.test/a")
        ),
        binding(
            Provider::Duetomation,
            &profile,
            Some("https://example.test/b")
        )
    );
    let _ = home;

    let runner = queue.runner();
    // Prime: first once() binds identity after preparing the profile.
    assert!(!runner.once().await.unwrap());
    // Replace the profile directory (new inode) -> binding changes.
    let renamed = profile.with_file_name("old-profile");
    std::fs::rename(&profile, &renamed).unwrap();
    std::fs::create_dir(&profile).unwrap();
    assert_ne!(b1, binding(Provider::Duetomation, &profile, None));
    assert!(!runner.once().await.unwrap());
    let st = runner.status().await;
    assert_eq!(st.code, "browser_profile_changed");
}

#[tokio::test]
async fn health_state_is_sanitised() {
    let (_home, _mock, _bridge, _sink, queue) = setup("health", MockState::default());
    let st = queue.health_check().await;
    assert!(st.ready, "health code: {}", st.code);
    assert_eq!(st.code, "ready");
    assert_eq!(st.transport, "browser");
    assert_eq!(st.provider, "duetomation");
    assert!(st.checked_at > 0);
    queue.close().await;
}

#[tokio::test]
async fn queue_full_is_rejected_immediately() {
    let home = temp_home("full");
    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        home.join("profile"),
        home.join("receipts"),
    );
    cfg.channel = Some("chan_12345678".to_string());
    cfg.stable_ms = 0;
    let mock = Arc::new(MockDriver::healthy_duet(cfg));
    let mut bcfg = BridgeConfig::new(
        Provider::Duetomation,
        home.clone(),
        std::env::current_exe().unwrap(),
    );
    bcfg.url = Some("https://claude.ai/duet/chan_12345678".into());
    let bridge = Arc::new(BrowserBridge::new(bcfg, factory_from(mock)).unwrap());
    let sink = Arc::new(RecordingSink::default());
    let queue = BrowserQueue::new(bridge, sink, 1);
    assert!(queue.submit_ask("j1", "p", 10.0).await.is_ok());
    match queue.submit_ask("j2", "p", 10.0).await {
        Err(e) => assert_eq!(e.code(), "browser_queue_full"),
        Ok(_) => panic!("expected browser_queue_full"),
    }
}

#[tokio::test]
async fn not_ready_bridge_does_not_consume_ask() {
    // browser_queue test_login_not_ready_does_not_accept_job
    let mut state = MockState::default();
    state.facts.login = true;
    let (_home, mock, _bridge, _sink, queue) = setup("notready", state);
    let runner = queue.runner();
    let _handle = queue.submit_ask("job-n", "prompt", 10.0).await.unwrap();
    // status() reports login_required -> not ready -> op stays queued.
    assert!(!runner.once().await.unwrap());
    assert_eq!(mock.call_count("compose"), 0);
    // Once facts clear, the same queued ask executes.
    mock.mutate(|s| s.facts.login = false);
    assert!(runner.once().await.unwrap());
    assert_eq!(mock.call_count("compose"), 1);
}

fn unbound(tag: &str) -> (Scratch, Arc<MockDriver>, Arc<RecordingSink>, BrowserQueue) {
    let dir = Scratch::new(tag);
    let home = dir.path().to_path_buf();
    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        home.join("profile"),
        home.join("receipts"),
    );
    cfg.stable_ms = 0;
    let mut state = MockState::default();
    state.facts.href = "https://claude.ai/duet".into();
    let mock = Arc::new(MockDriver::with_state(cfg, state));
    let mut bcfg = BridgeConfig::new(
        Provider::Duetomation,
        home.clone(),
        std::env::current_exe().unwrap(),
    );
    bcfg.url = Some("https://claude.ai/duet".into());
    let bridge = Arc::new(BrowserBridge::new(bcfg, factory_from(mock.clone())).unwrap());
    let sink = Arc::new(RecordingSink::default());
    let queue = BrowserQueue::new(bridge, sink.clone(), 100);
    (dir, mock, sink, queue)
}

#[tokio::test]
async fn unbound_ask_fails_before_dispatch_and_the_read_behind_it_runs() {
    let (_dir, mock, sink, queue) = unbound("queue-unbound-order");
    let runner = queue.runner();

    let ask = queue.submit_ask("job-1", "hello", 10.0).await.unwrap();
    let shot = queue.submit_screenshot(false).await.unwrap();

    assert!(runner.once().await.unwrap(), "the ask is answered at once");
    let reply = ask.reply.await.unwrap();
    assert_eq!(reply.outcome, Outcome::Failed);
    assert_eq!(reply.code.as_deref(), Some("browser_channel_required"));
    assert!(reply.output.is_none());

    assert!(
        runner.once().await.unwrap(),
        "the read behind it still runs"
    );
    assert!(shot.await.unwrap().is_ok());

    assert!(!runner.once().await.unwrap());
    assert_eq!(mock.call_count("send_click"), 0);
    assert_eq!(
        *sink.finished.lock().unwrap(),
        vec![("job-1".to_string(), "failed".to_string(), None)]
    );
}

#[tokio::test]
async fn unbound_ask_does_not_leave_its_caller_or_the_queue_waiting() {
    let (_dir, mock, sink, queue) = unbound("queue-unbound-loop");
    queue.start().await;

    let first = queue.submit_ask("job-a", "one", 10.0).await.unwrap();
    let shot = queue.submit_screenshot(false).await.unwrap();
    let second = queue.submit_ask("job-b", "two", 10.0).await.unwrap();
    let dump = queue.submit_dump(None).await.unwrap();

    let wait = Duration::from_secs(20);
    for ask in [first, second] {
        let reply = tokio::time::timeout(wait, ask.reply)
            .await
            .expect("ask caller left waiting")
            .unwrap();
        assert_eq!(reply.outcome, Outcome::Failed);
        assert_eq!(reply.code.as_deref(), Some("browser_channel_required"));
    }
    assert!(tokio::time::timeout(wait, shot)
        .await
        .expect("read left waiting")
        .unwrap()
        .is_ok());
    assert!(tokio::time::timeout(wait, dump)
        .await
        .expect("read left waiting")
        .unwrap()
        .is_ok());
    assert_eq!(mock.call_count("send_click"), 0);
    assert_eq!(sink.finished.lock().unwrap().len(), 2);
    queue.close().await;
}

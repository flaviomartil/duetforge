//! Bridge + turn-engine tests over the mock driver.
//! Ports: browser_bridge ask validation/cancel/busy behaviour and
//! browser_driver.mjs ask-loop outcomes (completed / uncertain after
//! click / login_required / draft / replay).

mod common;

use common::Scratch;
use duetforge_browser::bridge::{factory_from, BridgeConfig, BrowserBridge, MAX_ENVELOPE};
use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider};
use duetforge_browser::error::Outcome;
use duetforge_browser::mock::{MockDriver, MockState};
use duetforge_browser::receipts::{Phase, Receipts};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn temp_home(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "duetforge-bridge-test-{}-{}",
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

fn chromium() -> PathBuf {
    // The test binary itself: an existing executable file (bridge only
    // stat()s it; the mock never launches it).
    std::env::current_exe().unwrap()
}

fn mock_cfg(home: &std::path::Path) -> DriverConfig {
    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        home.join("profile"),
        home.join("receipts"),
    );
    cfg.channel = Some("chan_12345678".to_string());
    cfg.stable_ms = 0;
    cfg
}

fn bridge_with(home: &std::path::Path, mock: Arc<MockDriver>) -> Arc<BrowserBridge> {
    let mut cfg = BridgeConfig::new(Provider::Duetomation, home.to_path_buf(), chromium());
    cfg.url = Some("https://claude.ai/duet/chan_12345678".into());
    Arc::new(BrowserBridge::new(cfg, factory_from(mock)).unwrap())
}

fn never() -> impl Fn() -> bool {
    || false
}

#[tokio::test]
async fn ask_completed_roundtrip() {
    let home = temp_home("completed");
    let mock = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    let bridge = bridge_with(&home, mock.clone());

    let st = bridge.status().await;
    assert!(st.ready, "status code: {}", st.code);
    assert_eq!(st.code, "ready");
    assert_eq!(st.provider, "duetomation");
    assert_eq!(st.channel.as_deref(), Some("chan_12345678"));
    assert!(st.account_identity_verified);

    let r = bridge.ask("job-1", "hello duet", 10.0, &never()).await;
    assert_eq!(r.outcome, Outcome::Completed);
    assert_eq!(r.output.as_deref(), Some("mock answer"));
    assert_eq!(mock.call_count("send_click"), 1);

    // Receipt reached completed phase on disk.
    let receipts = Receipts::new(home.join("receipts"), "duetomation");
    let rec = receipts.get("job-1", "hello duet").unwrap().unwrap();
    assert_eq!(rec.phase, Phase::Completed);
}

#[tokio::test]
async fn ask_replay_after_completion_does_not_reclick() {
    let home = temp_home("replay");
    let mock = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    let bridge = bridge_with(&home, mock.clone());
    let r1 = bridge.ask("job-9", "same prompt", 10.0, &never()).await;
    assert_eq!(r1.outcome, Outcome::Completed);
    let r2 = bridge.ask("job-9", "same prompt", 10.0, &never()).await;
    assert_eq!(r2.outcome, Outcome::Completed);
    assert_eq!(r2.output.as_deref(), Some("mock answer"));
    assert_eq!(
        mock.call_count("send_click"),
        1,
        "replay must not click again"
    );
}

#[tokio::test]
async fn ask_send_unconfirmed_is_uncertain_and_never_retried_by_replay() {
    let home = temp_home("unconfirmed");
    let state = MockState {
        send_click_ok: false,
        ..Default::default()
    };
    let mock = Arc::new(MockDriver::with_state(mock_cfg(&home), state));
    let bridge = bridge_with(&home, mock.clone());

    let r = bridge.ask("job-2", "prompt", 10.0, &never()).await;
    assert_eq!(r.outcome, Outcome::Uncertain);
    assert_eq!(r.code.as_deref(), Some("browser_send_unconfirmed"));
    assert!(r.output.is_none());
    assert_eq!(mock.call_count("send_click"), 1);

    // Replay: receipt says click_started -> uncertain without clicking.
    let r2 = bridge.ask("job-2", "prompt", 10.0, &never()).await;
    assert_eq!(r2.outcome, Outcome::Uncertain);
    assert_eq!(mock.call_count("send_click"), 1);
}

#[tokio::test]
async fn ask_login_and_quota_facts_map_to_outcomes() {
    let home = temp_home("loginfacts");
    let mut state = MockState::default();
    state.facts.login = true;
    let mock = Arc::new(MockDriver::with_state(mock_cfg(&home), state));
    let bridge = bridge_with(&home, mock.clone());
    let r = bridge.ask("job-l", "prompt", 10.0, &never()).await;
    assert_eq!(r.outcome, Outcome::LoginRequired);
    assert_eq!(mock.call_count("compose"), 0);

    let home2 = temp_home("quota");
    let mut state2 = MockState::default();
    state2.facts.quota = true;
    let mock2 = Arc::new(MockDriver::with_state(mock_cfg(&home2), state2));
    let bridge2 = bridge_with(&home2, mock2);
    let r2 = bridge2.ask("job-q", "prompt", 10.0, &never()).await;
    assert_eq!(r2.outcome, Outcome::QuotaExhausted);
}

#[tokio::test]
async fn ask_draft_present_fails_before_click() {
    let home = temp_home("draft");
    let mut state = MockState::default();
    state.facts.draft = true;
    let mock = Arc::new(MockDriver::with_state(mock_cfg(&home), state));
    let bridge = bridge_with(&home, mock.clone());
    let r = bridge.ask("job-d", "prompt", 10.0, &never()).await;
    assert_eq!(r.outcome, Outcome::Failed);
    assert_eq!(r.code.as_deref(), Some("browser_draft_present"));
    assert_eq!(mock.call_count("send_click"), 0);
}

#[tokio::test]
async fn ask_validation_envelope_and_identity() {
    let home = temp_home("validate");
    let mock = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    let bridge = bridge_with(&home, mock.clone());

    // UTF-8 envelope boundary (bridge test_utf8_envelope_boundary):
    // 3-byte syllables * (49152/3) == exactly MAX_ENVELOPE -> accepted.
    let prompt = "한".repeat(MAX_ENVELOPE / 3);
    assert_eq!(prompt.len(), MAX_ENVELOPE);
    let r = bridge.ask("job-big", &prompt, 10.0, &never()).await;
    assert_eq!(r.outcome, Outcome::Completed, "code: {:?}", r.code);
    assert_eq!(mock.call_count("compose"), 1);

    let over = format!("{prompt}a");
    let r = bridge.ask("job-over", &over, 10.0, &never()).await;
    assert_eq!(r.outcome, Outcome::Failed);
    // Oversize is rejected before the driver is touched.
    assert_eq!(mock.call_count("compose"), 1);

    for (id, p, t) in [
        ("bad job!", "prompt", 10.0),
        ("", "prompt", 10.0),
        ("ok", "   ", 10.0),
        ("ok", "prompt", 0.0),
        ("ok", "prompt", 86401.0),
        ("ok", "prompt", f64::NAN),
    ] {
        let r = bridge.ask(id, p, t, &never()).await;
        assert_eq!(r.outcome, Outcome::Failed, "id={id} t={t}");
    }
    let with_nul = bridge.ask("ok", "a\0b", 10.0, &never()).await;
    assert_eq!(with_nul.outcome, Outcome::Failed);
}

#[tokio::test]
async fn ask_cancelled_before_dispatch_fails_without_starting_turn() {
    let home = temp_home("cancelpre");
    let mock = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    let bridge = bridge_with(&home, mock.clone());
    let flag = AtomicBool::new(true);
    let cancelled = || flag.load(std::sync::atomic::Ordering::SeqCst);
    let r = bridge.ask("job-c", "prompt", 10.0, &cancelled).await;
    assert_eq!(r.outcome, Outcome::Failed);
    assert_eq!(mock.call_count("compose"), 0);
}

#[tokio::test]
async fn concurrent_ask_is_busy_failed() {
    let home = temp_home("busy");
    let state = MockState {
        ask_delay_ms: 400,
        ..Default::default()
    };
    let mock = Arc::new(MockDriver::with_state(mock_cfg(&home), state));
    let bridge = bridge_with(&home, mock.clone());

    let b2 = bridge.clone();
    let first = tokio::spawn(async move { b2.ask("job-b1", "prompt one", 10.0, &never()).await });
    // Give the first turn time to take the turn lock.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let second = bridge.ask("job-b2", "prompt two", 10.0, &never()).await;
    assert_eq!(second.outcome, Outcome::Failed);
    assert_eq!(second.code.as_deref(), Some("browser_busy"));
    let first = first.await.unwrap();
    assert_eq!(first.outcome, Outcome::Completed);
}

#[tokio::test]
async fn status_after_driver_close_needs_restart() {
    let home = temp_home("closedstatus");
    let mock = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    let bridge = bridge_with(&home, mock.clone());
    assert!(bridge.status().await.ready);
    mock.close().await.unwrap();
    let st = bridge.status().await;
    assert!(!st.ready);
    assert_eq!(st.code, "browser_driver_disconnected");
    assert!(st.restart_required);
}

#[tokio::test]
async fn restart_with_fresh_driver_preserves_receipt_replay() {
    let home = temp_home("restart");
    let receipts_dir = home.join("receipts");
    // Factory mints a new mock per start (shared receipts on disk).
    let factory: duetforge_browser::bridge::DriverFactory = {
        let receipts_dir = receipts_dir.clone();
        Arc::new(move |mut cfg| {
            cfg.receipts_dir = receipts_dir.clone();
            cfg.stable_ms = 0;
            Arc::new(MockDriver::healthy_duet(cfg)) as Arc<dyn BrowserDriver>
        })
    };
    let mut bcfg = BridgeConfig::new(Provider::Duetomation, home.clone(), chromium());
    bcfg.url = Some("https://claude.ai/duet/chan_12345678".into());
    let bridge = Arc::new(BrowserBridge::new(bcfg, factory).unwrap());

    let r1 = bridge.ask("job-r", "prompt", 10.0, &never()).await;
    assert_eq!(r1.outcome, Outcome::Completed);

    let st = bridge.restart().await;
    assert!(st.ready, "restart status code: {}", st.code);

    // Same job+prompt replays from the preserved receipt.
    let r2 = bridge.ask("job-r", "prompt", 10.0, &never()).await;
    assert_eq!(r2.outcome, Outcome::Completed);
    assert_eq!(r2.output.as_deref(), Some("mock answer"));

    bridge.close().await;
    let st2 = bridge.status().await;
    assert!(!st2.ready);
    assert_eq!(st2.code, "browser_closed");
    assert!(st2.restart_required);
}

#[tokio::test]
async fn invalid_bridge_config_rejected() {
    let home = temp_home("badcfg");
    // Bogus chromium path.
    let cfg = BridgeConfig::new(
        Provider::Duetomation,
        home.clone(),
        PathBuf::from("/nonexistent/chromium"),
    );
    let mock = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    match BrowserBridge::new(cfg, factory_from(mock)) {
        Err(e) => assert_eq!(e.code(), "chromium_missing"),
        Ok(_) => panic!("expected chromium_missing"),
    }
    // Bad account.
    let mut cfg2 = BridgeConfig::new(Provider::Duetomation, home.clone(), chromium());
    cfg2.account = "../default".into();
    let mock2 = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    match BrowserBridge::new(cfg2, factory_from(mock2)) {
        Err(e) => assert_eq!(e.code(), "invalid_account"),
        Ok(_) => panic!("expected invalid_account"),
    }
    // Bad URL.
    let mut cfg3 = BridgeConfig::new(Provider::Duetomation, home.clone(), chromium());
    cfg3.url = Some("https://claude.ai/duet/tasks".into());
    let mock3 = Arc::new(MockDriver::healthy_duet(mock_cfg(&home)));
    match BrowserBridge::new(cfg3, factory_from(mock3)) {
        Err(e) => assert_eq!(e.code(), "browser_url_refused"),
        Ok(_) => panic!("expected browser_url_refused"),
    }
}

fn window_bridge(failures: &[&str]) -> (Scratch, Arc<BrowserBridge>) {
    let dir = Scratch::new("bridge-window");
    let state = MockState {
        start_failures: failures.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    };
    let mock = Arc::new(MockDriver::with_state(mock_cfg(dir.path()), state));
    let bridge = bridge_with(dir.path(), mock);
    (dir, bridge)
}

#[tokio::test]
async fn a_missing_window_does_not_close_the_bridge() {
    let (_dir, bridge) = window_bridge(&["browser_window_required"]);

    let st = bridge.status().await;
    assert!(!st.ready);
    assert_eq!(st.code, "browser_window_required");
    assert!(
        !st.restart_required,
        "nothing to restart, a window is needed"
    );
    assert!(!bridge.is_closed());

    let st = bridge.status().await;
    assert!(st.ready, "{st:?}");
}

#[tokio::test]
async fn tools_work_again_once_a_window_exists() {
    let (_dir, bridge) = window_bridge(&["browser_window_required"]);

    let err = bridge.list_channels().await.unwrap_err();
    assert_eq!(err.code(), "browser_window_required");
    assert_eq!(bridge.list_channels().await.unwrap().len(), 1);
}

#[tokio::test]
async fn any_other_start_failure_still_closes_the_bridge() {
    let (_dir, bridge) = window_bridge(&["browser_page_not_ready"]);

    let st = bridge.status().await;
    assert_eq!(st.code, "browser_page_not_ready");
    assert!(bridge.is_closed());
    assert_eq!(bridge.status().await.code, "browser_closed");
}

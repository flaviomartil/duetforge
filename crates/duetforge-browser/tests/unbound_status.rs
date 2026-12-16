//! Status of a driver with no bound channel (MCP and CLI use): it reports
//! whether the session is usable instead of demanding a channel.

mod common;

use common::Scratch;
use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider};
use duetforge_browser::mock::{MockDriver, MockState};

fn driver(mutate: impl FnOnce(&mut MockState)) -> (MockDriver, Scratch) {
    let dir = Scratch::new("unbound-status");
    let cfg = DriverConfig::new(
        Provider::Duetomation,
        dir.path().join("profile"),
        dir.path().join("receipts"),
    );
    let mut state = MockState::default();
    mutate(&mut state);
    (MockDriver::with_state(cfg, state), dir)
}

#[tokio::test]
async fn rendered_duet_root_without_channel_is_ready() {
    let (driver, _dir) = driver(|s| {
        s.facts.href = "https://claude.ai/duet".into();
    });
    let status = driver.status().await;
    assert!(status.ready, "{status:?}");
    assert_eq!(status.code, "ready");
    assert!(!status.account_identity_verified);
    assert!(status.channel.is_none());
}

#[tokio::test]
async fn duet_root_that_is_not_rendered_is_not_ready() {
    let (driver, _dir) = driver(|s| {
        s.facts.href = "https://claude.ai/duet".into();
        s.facts.ready = false;
        s.facts.composer = false;
    });
    let status = driver.status().await;
    assert!(!status.ready, "{status:?}");
    assert_eq!(status.code, "browser_page_not_ready");
}

#[tokio::test]
async fn duet_root_with_a_composer_that_is_not_usable_yet_is_not_ready() {
    let (driver, _dir) = driver(|s| {
        s.facts.href = "https://claude.ai/duet".into();
        s.facts.ready = false;
    });
    let status = driver.status().await;
    assert!(!status.ready, "{status:?}");
    assert_eq!(status.code, "browser_page_not_ready");
}

#[tokio::test]
async fn channel_page_is_ready_and_verifies_identity() {
    let (driver, _dir) = driver(|_| {});
    let status = driver.status().await;
    assert!(status.ready, "{status:?}");
    assert_eq!(status.code, "ready");
    assert!(status.account_identity_verified);
    assert_eq!(status.channel.as_deref(), Some("chan_12345678"));
}

#[tokio::test]
async fn channel_page_that_is_generating_is_provider_busy() {
    let (driver, _dir) = driver(|s| s.duet_working = Some(true));
    let status = driver.status().await;
    assert!(!status.ready, "{status:?}");
    assert_eq!(status.code, "browser_provider_busy");
    assert!(status.account_identity_verified);
    assert_eq!(status.channel.as_deref(), Some("chan_12345678"));
}

#[tokio::test]
async fn failures_keep_their_specific_codes() {
    for (code, mutate) in [
        (
            "login_required",
            Box::new(|s: &mut MockState| s.facts.login = true) as Box<dyn FnOnce(&mut MockState)>,
        ),
        (
            "browser_human_check_required",
            Box::new(|s: &mut MockState| s.facts.challenge = true),
        ),
        (
            "browser_draft_present",
            Box::new(|s: &mut MockState| s.facts.draft = true),
        ),
        (
            "browser_page_not_ready",
            Box::new(|s: &mut MockState| s.facts.ready = false),
        ),
    ] {
        let (driver, _dir) = driver(mutate);
        let status = driver.status().await;
        assert!(!status.ready, "{code}: {status:?}");
        assert_eq!(status.code, code);
    }
}

#[tokio::test]
async fn driver_derived_status_is_marked_as_such() {
    let (driver, _dir) = driver(|_| {});
    let status = serde_json::to_value(driver.status().await).unwrap();
    assert_eq!(status["source"], "driver");
}

//! Status of a driver with no bound channel (MCP and CLI use): it reports
//! whether the session is usable instead of demanding a channel.

use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider};
use duetforge_browser::mock::{MockDriver, MockState};

fn driver(mutate: impl FnOnce(&mut MockState)) -> MockDriver {
    let base = std::env::temp_dir().join(format!(
        "duetforge-unbound-status-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let cfg = DriverConfig::new(
        Provider::Duetomation,
        base.join("profile"),
        base.join("receipts"),
    );
    let mut state = MockState::default();
    mutate(&mut state);
    MockDriver::with_state(cfg, state)
}

#[tokio::test]
async fn duet_root_without_channel_is_ready() {
    let driver = driver(|s| {
        s.facts.href = "https://claude.ai/duet".into();
        s.facts.ready = false;
        s.facts.composer = false;
    });
    let status = driver.status().await;
    assert!(status.ready, "{status:?}");
    assert_eq!(status.code, "ready");
    assert!(!status.account_identity_verified);
    assert!(status.channel.is_none());
}

#[tokio::test]
async fn channel_page_is_ready_and_verifies_identity() {
    let driver = driver(|_| {});
    let status = driver.status().await;
    assert!(status.ready, "{status:?}");
    assert_eq!(status.code, "ready");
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
        let status = driver(mutate).status().await;
        assert!(!status.ready, "{code}: {status:?}");
        assert_eq!(status.code, code);
    }
}

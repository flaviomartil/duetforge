//! Live smoke test against a real Chromium (ignored by default).
//! Run: cargo test -p duetforge-browser --test live_chrome -- --ignored --nocapture

use duetforge_browser::cdp_driver::CdpDriver;
use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider};
use std::path::PathBuf;

#[tokio::test]
#[ignore = "requires a local chromium binary"]
async fn live_chromium_launch_evaluate_screenshot() {
    let chromium = [
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.exists())
    .expect("no chromium binary found");
    let base = std::env::temp_dir().join(format!("duetforge-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("profile")).unwrap();
    std::fs::create_dir_all(base.join("receipts")).unwrap();

    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        base.join("profile"),
        base.join("receipts"),
    );
    cfg.chromium = Some(chromium);
    cfg.url = "about:blank".to_string();
    cfg.headless = true;
    cfg.chromium_args = vec!["--no-sandbox".to_string(), "--disable-gpu".to_string()];

    let driver = CdpDriver::new(cfg);
    driver.start().await.expect("launch");
    let v = driver.evaluate("1 + 2").await.expect("evaluate");
    assert_eq!(v, serde_json::json!(3));
    let shot = driver.screenshot(false).await.expect("screenshot");
    assert!(!shot.is_empty(), "png bytes expected");
    driver.close().await.expect("close");
    let _ = std::fs::remove_dir_all(&base);
}

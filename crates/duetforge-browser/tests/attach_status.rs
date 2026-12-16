//! Status of a driver attached to a browser it has not touched yet.
//! A scripted DevTools HTTP endpoint stands in for the browser and records
//! every request, so the tests also prove the probe stays read-only.

mod common;

use common::{devtools_reply, List, Scratch};
use duetforge_browser::cdp_driver::CdpDriver;
use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider, Status};
use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PROBE: [&str; 2] = ["GET /json/version HTTP/1.1", "GET /json/list HTTP/1.1"];

struct FakeBrowser {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeBrowser {
    fn spawn(browser: &str, pages: serde_json::Value) -> Self {
        Self::spawn_with(browser, pages, List::Normal)
    }

    fn spawn_with(browser: &str, pages: serde_json::Value, list: List) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let version = json!({"Browser": browser, "Protocol-Version": "1.3"}).to_string();
        let body = pages.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, version, body) = (log.clone(), version.clone(), body.clone());
                std::thread::spawn(move || serve(stream, &log, &version, &body, list));
            }
        });
        FakeBrowser { port, requests }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(mut stream: TcpStream, log: &Mutex<Vec<String>>, version: &str, list: &str, mode: List) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let first = head.lines().next().unwrap_or("").to_string();
    log.lock().unwrap().push(first.clone());
    if !first.ends_with("HTTP/1.1") {
        return;
    }
    let path = first.split_whitespace().nth(1).unwrap_or("");
    if let Some(reply) = devtools_reply(path, mode, version, list) {
        let _ = stream.write_all(reply.as_bytes());
    }
}

fn driver(endpoint: &str, channel: Option<&str>) -> (CdpDriver, Scratch) {
    let dir = Scratch::new("attach-status");
    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        dir.path().join("profile"),
        dir.path().join("receipts"),
    );
    cfg.attach = Some(endpoint.to_string());
    cfg.channel = channel.map(str::to_string);
    (CdpDriver::new(cfg), dir)
}

fn page(url: &str, title: &str) -> serde_json::Value {
    json!({"type": "page", "url": url, "title": title, "id": "P1"})
}

fn assert_read_only(browser: &FakeBrowser) {
    let seen = browser.requests();
    assert!(!seen.is_empty());
    for line in seen {
        assert!(PROBE.contains(&line.as_str()), "unexpected request: {line}");
    }
}

async fn status_of(browser: &FakeBrowser) -> Status {
    let (driver, _dir) = driver(&browser.endpoint(), None);
    driver.status().await
}

#[tokio::test]
async fn reports_ready_when_the_browser_answers_with_a_duet_page() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([
            page("https://claude.ai/duet/chan_abcdefgh", "bott - Claude Duet"),
            {"type": "browser_ui", "url": "chrome://omnibox-popup.top-chrome/", "title": ""},
        ]),
    );
    let status = status_of(&browser).await;
    assert!(status.ready, "{status:?}");
    assert_eq!(status.code, "ready");
    assert_eq!(status.provider, "duetomation");
    assert!(!status.restart_required);
    assert!(
        !status.account_identity_verified,
        "identity needs a provider read; the probe must not claim it"
    );
    assert_eq!(
        serde_json::to_value(&status).unwrap()["source"],
        "endpoint_probe"
    );
    assert_read_only(&browser);
}

#[tokio::test]
async fn reports_login_required_when_the_page_sits_on_the_login_route() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page("https://claude.ai/login?returnTo=%2Fduet", "Claude")]),
    );
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "login_required");
    assert_read_only(&browser);
}

#[tokio::test]
async fn reports_human_check_when_the_page_is_behind_a_challenge() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page("https://claude.ai/duet", "Just a moment...")]),
    );
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_human_check_required");
    assert_read_only(&browser);
}

#[tokio::test]
async fn finds_a_challenge_from_the_url_when_the_title_is_localized() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page(
            "https://claude.ai/duet?__cf_chl_rt_tk=abc",
            "Um momento\u{2026}"
        )]),
    );
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_human_check_required");
}

#[tokio::test]
async fn reports_page_not_ready_when_no_provider_page_is_open() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([page("about:blank", "")]));
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_page_not_ready");
    assert_read_only(&browser);
}

#[tokio::test]
async fn a_provider_page_outside_the_duet_route_is_not_a_session() {
    for url in [
        "https://claude.ai/chat/0e1f2a3b",
        "https://claude.ai/new",
        "https://claude.ai/settings",
    ] {
        let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([page(url, "Claude")]));
        let status = status_of(&browser).await;
        assert!(!status.ready, "{url}: {status:?}");
        assert_eq!(status.code, "browser_page_not_ready", "{url}");
    }
}

#[tokio::test]
async fn reports_a_failed_navigation_for_a_browser_error_page_of_the_provider() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page("chrome-error://chromewebdata/", "claude.ai")]),
    );
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_navigation_failed");
}

#[tokio::test]
async fn an_unrelated_browser_error_page_does_not_decide_the_code() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([
            page("chrome-error://chromewebdata/", "example.org"),
            page("about:blank", ""),
        ]),
    );
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_page_not_ready");
}

#[tokio::test]
async fn reports_a_missing_window_for_a_headed_browser_without_pages() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([]));
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_window_required");
    assert_read_only(&browser);
}

#[tokio::test]
async fn a_headless_browser_without_pages_needs_no_window() {
    let browser = FakeBrowser::spawn("HeadlessChrome/159.0.0.0", json!([]));
    let status = status_of(&browser).await;
    assert_eq!(status.code, "browser_page_not_ready");
}

#[tokio::test]
async fn reports_unavailable_when_nothing_listens_on_the_endpoint() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let (driver, _dir) = driver(&format!("http://127.0.0.1:{port}"), None);
    let status = driver.status().await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_driver_unavailable");
    assert_eq!(
        serde_json::to_value(&status).unwrap()["source"],
        "endpoint_probe"
    );
}

#[tokio::test]
async fn reports_invalid_response_when_the_endpoint_is_not_a_browser() {
    let browser = FakeBrowser::spawn("", json!([]));
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_driver_invalid_response");
}

#[tokio::test]
async fn reports_a_protocol_timeout_when_the_endpoint_never_answers() {
    let browser = FakeBrowser::spawn_with("Chrome/159.0.0.0", json!([]), List::Hangs);
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_protocol_timeout");
}

#[tokio::test]
async fn refuses_an_endpoint_with_credentials_without_connecting() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([page("about:blank", "")]));
    let userinfo = ["name", "word"].join(":");
    let endpoint = format!("http://{userinfo}@127.0.0.1:{}", browser.port);
    let (driver, _dir) = driver(&endpoint, None);
    let status = driver.status().await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_url_refused");
    let err = driver.start().await.unwrap_err();
    assert_eq!(err.code(), "browser_url_refused");
    assert!(browser.requests().is_empty());
}

#[tokio::test]
async fn refuses_credentials_on_any_scheme_before_attaching() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([page("about:blank", "")]));
    let userinfo = ["name", "word"].join(":");
    for scheme in ["https", "wss"] {
        let endpoint = format!("{scheme}://{userinfo}@127.0.0.1:{}", browser.port);
        let (driver, _dir) = driver(&endpoint, None);
        assert_eq!(driver.status().await.code, "browser_url_refused");
        let err = driver.start().await.unwrap_err();
        assert_eq!(err.code(), "browser_url_refused", "{scheme}");
        assert!(!err.to_string().contains("word"), "{err}");
    }
    assert!(browser.requests().is_empty());
}

#[tokio::test]
async fn bound_channel_driver_is_not_started_yet() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page("https://claude.ai/duet/chan_abcdefgh", "bott")]),
    );
    let (driver, _dir) = driver(&browser.endpoint(), Some("chan_abcdefgh"));
    let status = driver.status().await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_starting");
    assert_read_only(&browser);
}

#[tokio::test]
async fn status_is_not_a_probe_once_the_driver_is_closed() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page("https://claude.ai/duet", "Duet")]),
    );
    let (driver, _dir) = driver(&browser.endpoint(), None);
    driver.close().await.unwrap();
    let status = driver.status().await;
    assert_eq!(status.code, "browser_closed");
    assert!(status.restart_required);
    assert_eq!(serde_json::to_value(&status).unwrap()["source"], "driver");
    assert!(browser.requests().is_empty());
}

#[tokio::test]
async fn start_refuses_to_open_a_window_and_says_what_to_do() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([]));
    let (driver, _dir) = driver(&browser.endpoint(), None);
    let err = driver.start().await.unwrap_err();
    assert_eq!(err.code(), "browser_window_required");
    assert!(err.to_string().contains("open a browser window"), "{err}");
    assert_eq!(browser.requests(), PROBE);
}

#[tokio::test]
async fn login_gives_the_same_instruction_when_no_window_is_open() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([]));
    let (driver, _dir) = driver(&browser.endpoint(), None);
    let err = driver.login(Duration::from_secs(1)).await.unwrap_err();
    assert_eq!(err.code(), "browser_window_required");
    assert!(err.to_string().contains("open a browser window"), "{err}");
    assert_eq!(browser.requests(), PROBE);
}

#[tokio::test]
async fn start_does_not_go_on_after_an_unusable_probe_reply() {
    for list in [List::NotFound, List::Chunked, List::Oversize] {
        let browser = FakeBrowser::spawn_with(
            "Chrome/159.0.0.0",
            json!([page("https://claude.ai/duet", "Duet")]),
            list,
        );
        let (driver, _dir) = driver(&browser.endpoint(), None);
        let err = driver.start().await.unwrap_err();
        assert_eq!(err.code(), "browser_driver_invalid_response");
        assert_eq!(browser.requests(), PROBE, "no attach after a bad probe");
    }
}

#[tokio::test]
async fn start_does_not_go_on_after_a_probe_timeout() {
    let browser = FakeBrowser::spawn_with(
        "Chrome/159.0.0.0",
        json!([page("https://claude.ai/duet", "Duet")]),
        List::Hangs,
    );
    let (driver, _dir) = driver(&browser.endpoint(), None);
    let err = driver.start().await.unwrap_err();
    assert_eq!(err.code(), "browser_protocol_timeout");
    assert_eq!(browser.requests(), PROBE, "no attach after a bad probe");
}

#[tokio::test]
async fn reads_a_body_that_arrives_after_the_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            let path = String::from_utf8_lossy(&head)
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            let body = if path == "/json/version" {
                json!({"Browser": "Chrome/159.0.0.0"}).to_string()
            } else {
                json!([page("https://claude.ai/duet", "Duet")]).to_string()
            };
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            std::thread::sleep(Duration::from_millis(60));
            let _ = stream.write_all(body.as_bytes());
        }
    });
    let (driver, _dir) = driver(&format!("http://127.0.0.1:{port}"), None);
    let status = driver.status().await;
    assert!(status.ready, "{status:?}");
}

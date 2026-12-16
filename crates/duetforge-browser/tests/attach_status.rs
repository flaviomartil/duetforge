//! Status of a driver attached to a browser it has not touched yet.
//! A scripted DevTools HTTP endpoint stands in for the browser and records
//! every request, so the tests also prove the probe stays read-only.

use duetforge_browser::cdp_driver::CdpDriver;
use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider, Status};
use duetforge_browser::error::BrowserError;
use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

struct FakeBrowser {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeBrowser {
    fn spawn(browser: &str, pages: serde_json::Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let version = json!({"Browser": browser, "Protocol-Version": "1.3"}).to_string();
        let list = pages.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &log, &version, &list);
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

fn serve(mut stream: TcpStream, log: &Mutex<Vec<String>>, version: &str, list: &str) {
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
    let (status, body) = match first.split_whitespace().nth(1) {
        Some("/json/version") => ("200 OK", version),
        Some("/json/list") => ("200 OK", list),
        _ => ("404 Not Found", "{}"),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type:application/json; charset=UTF-8\r\nContent-Length:{}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

fn driver(endpoint: &str, channel: Option<&str>) -> CdpDriver {
    let base = std::env::temp_dir().join(format!(
        "duetforge-attach-status-{}-{}",
        std::process::id(),
        endpoint.rsplit(':').next().unwrap()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let mut cfg = DriverConfig::new(
        Provider::Duetomation,
        base.join("profile"),
        base.join("receipts"),
    );
    cfg.attach = Some(endpoint.to_string());
    cfg.channel = channel.map(str::to_string);
    CdpDriver::new(cfg)
}

fn page(url: &str, title: &str) -> serde_json::Value {
    json!({"type": "page", "url": url, "title": title, "id": "P1"})
}

fn assert_read_only(browser: &FakeBrowser) {
    let seen = browser.requests();
    assert!(!seen.is_empty());
    for line in seen {
        assert!(
            line == "GET /json/version HTTP/1.1" || line == "GET /json/list HTTP/1.1",
            "unexpected request: {line}"
        );
    }
}

async fn status_of(browser: &FakeBrowser) -> Status {
    driver(&browser.endpoint(), None).status().await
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
async fn reports_page_not_ready_when_no_provider_page_is_open() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([page("about:blank", "")]));
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_page_not_ready");
    assert_read_only(&browser);
}

#[tokio::test]
async fn reports_unavailable_when_nothing_listens_on_the_endpoint() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let status = driver(&format!("http://127.0.0.1:{port}"), None)
        .status()
        .await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_driver_unavailable");
}

#[tokio::test]
async fn reports_invalid_response_when_the_endpoint_is_not_a_browser() {
    let browser = FakeBrowser::spawn("", json!([]));
    let status = status_of(&browser).await;
    assert!(!status.ready);
    assert_eq!(status.code, "browser_driver_invalid_response");
}

#[tokio::test]
async fn bound_channel_driver_is_not_started_yet() {
    let browser = FakeBrowser::spawn(
        "Chrome/159.0.0.0",
        json!([page("https://claude.ai/duet/chan_abcdefgh", "bott")]),
    );
    let status = driver(&browser.endpoint(), Some("chan_abcdefgh"))
        .status()
        .await;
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
    let driver = driver(&browser.endpoint(), None);
    driver.close().await.unwrap();
    let status = driver.status().await;
    assert_eq!(status.code, "browser_closed");
    assert!(status.restart_required);
    assert!(browser.requests().is_empty());
}

#[tokio::test]
async fn start_refuses_to_open_a_window_in_a_headed_browser_without_pages() {
    let browser = FakeBrowser::spawn("Chrome/159.0.0.0", json!([]));
    let err = driver(&browser.endpoint(), None).start().await.unwrap_err();
    assert!(matches!(err, BrowserError::PageNotReady), "{err}");
    assert_read_only(&browser);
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
            std::thread::sleep(std::time::Duration::from_millis(60));
            let _ = stream.write_all(body.as_bytes());
        }
    });
    let status = driver(&format!("http://127.0.0.1:{port}"), None)
        .status()
        .await;
    assert!(status.ready, "{status:?}");
}

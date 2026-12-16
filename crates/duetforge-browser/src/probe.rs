//! Read-only probe of an attached browser over its DevTools HTTP endpoint.

use crate::driver::{href_parts, is_login_path, Provider};
use crate::error::{BrowserError, Result};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_BODY: usize = 1 << 20;

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct ProbePage {
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) title: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct VersionDoc {
    #[serde(rename = "Browser", default)]
    browser: String,
}

#[derive(Debug, Default)]
pub(crate) struct Latch(AtomicBool);

impl Latch {
    pub(crate) fn first(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }

    pub(crate) fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AttachProbe {
    pub(crate) browser: String,
    pub(crate) pages: Vec<ProbePage>,
}

pub(crate) fn parse_endpoint(endpoint: &str) -> Result<Option<(String, u16)>> {
    let endpoint = endpoint.trim();
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("", endpoint));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(BrowserError::UrlRefused);
    }
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("ws")) {
        return Ok(None);
    }
    let Some((host, port)) = authority.rsplit_once(':') else {
        return Ok(None);
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = port.parse::<u16>().ok().filter(|p| *p > 0);
    Ok(match (host.is_empty(), port) {
        (false, Some(port)) => Some((host.to_string(), port)),
        _ => None,
    })
}

async fn get(host: &str, port: u16, path: &str) -> Result<Vec<u8>> {
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|_| BrowserError::DriverUnavailable)?;
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|_| BrowserError::DriverUnavailable)?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let (head_len, body_len) = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok());
            if head.contains("transfer-encoding:") || length.is_some_and(|n| n > MAX_BODY) {
                return Err(BrowserError::InvalidResponse);
            }
            if length.is_some_and(|n| raw.len() >= at + 4 + n) {
                break (at + 4, length);
            }
        }
        if raw.len() > MAX_BODY {
            return Err(BrowserError::InvalidResponse);
        }
        match stream.read(&mut chunk).await {
            Ok(0) => match raw.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(at) => break (at + 4, None),
                None => return Err(BrowserError::DriverUnavailable),
            },
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => return Err(BrowserError::DriverUnavailable),
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_len]);
    let ok = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        == Some("200");
    if !ok {
        return Err(BrowserError::InvalidResponse);
    }
    let body = &raw[head_len..];
    Ok(match body_len {
        Some(n) => body[..n.min(body.len())].to_vec(),
        None => body.to_vec(),
    })
}

async fn fetch_inner(host: &str, port: u16) -> Result<AttachProbe> {
    let version: VersionDoc = serde_json::from_slice(&get(host, port, "/json/version").await?)
        .map_err(|_| BrowserError::InvalidResponse)?;
    if version.browser.is_empty() {
        return Err(BrowserError::InvalidResponse);
    }
    let pages: Vec<ProbePage> = serde_json::from_slice(&get(host, port, "/json/list").await?)
        .map_err(|_| BrowserError::InvalidResponse)?;
    Ok(AttachProbe {
        browser: version.browser,
        pages,
    })
}

pub(crate) async fn fetch(endpoint: &str, timeout: Duration) -> Option<Result<AttachProbe>> {
    let (host, port) = match parse_endpoint(endpoint) {
        Ok(Some(found)) => found,
        Ok(None) => return None,
        Err(e) => return Some(Err(e)),
    };
    Some(
        tokio::time::timeout(timeout, fetch_inner(&host, port))
            .await
            .unwrap_or(Err(BrowserError::ProtocolTimeout)),
    )
}

fn is_challenge_title(title: &str) -> bool {
    let low = title.to_lowercase();
    low.contains("just a moment") || low.contains("attention required")
}

fn is_challenge(url: &str, path: &str, title: &str) -> bool {
    is_challenge_title(title) || path.starts_with("/cdn-cgi/") || url.contains("__cf_chl")
}

fn is_browser_error_page(url: &str) -> bool {
    url.starts_with("chrome-error://")
}

fn is_session_route(provider: Provider, path: &str) -> bool {
    let root = match provider {
        Provider::Duetomation => "/duet",
        Provider::Musemation => "/thread",
    };
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_error_page_of(provider: Provider, page: &ProbePage) -> bool {
    is_browser_error_page(&page.url) && page.title.to_lowercase().contains(provider.host())
}

pub(crate) fn session_state(provider: Provider, pages: &[ProbePage]) -> Result<()> {
    let mut login = false;
    let mut challenge = false;
    let mut provider_page = false;
    let mut broken = false;
    for page in pages.iter().filter(|p| p.kind == "page") {
        if is_error_page_of(provider, page) {
            broken = true;
            continue;
        }
        let Some((scheme, host, path)) = href_parts(&page.url) else {
            continue;
        };
        if scheme != "https" || host != provider.host() {
            continue;
        }
        provider_page = true;
        if is_challenge(&page.url, &path, &page.title) {
            challenge = true;
        } else if is_login_path(&path) {
            login = true;
        } else if is_session_route(provider, &path) {
            return Ok(());
        }
    }
    if challenge {
        Err(BrowserError::HumanCheckRequired)
    } else if login {
        Err(BrowserError::LoginRequired)
    } else if broken && !provider_page {
        Err(BrowserError::NavigationFailed)
    } else {
        Err(BrowserError::PageNotReady)
    }
}

pub(crate) fn may_open_tab(probe: &AttachProbe) -> bool {
    probe.browser.starts_with("HeadlessChrome") || probe.pages.iter().any(|p| p.kind == "page")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, title: &str) -> ProbePage {
        ProbePage {
            kind: "page".into(),
            url: url.into(),
            title: title.into(),
        }
    }

    fn code(pages: &[ProbePage]) -> String {
        session_state(Provider::Duetomation, pages)
            .unwrap_err()
            .code()
    }

    #[test]
    fn parse_endpoint_accepts_only_http_or_ws_with_port() {
        let parse = |s: &str| parse_endpoint(s).unwrap();
        assert_eq!(
            parse("http://127.0.0.1:19335"),
            Some(("127.0.0.1".into(), 19335))
        );
        assert_eq!(
            parse("http://localhost:9222/"),
            Some(("localhost".into(), 9222))
        );
        assert_eq!(parse("http://[::1]:9222"), Some(("::1".into(), 9222)));
        assert_eq!(
            parse("ws://127.0.0.1:9222/devtools/browser/x"),
            Some(("127.0.0.1".into(), 9222))
        );
        assert_eq!(parse("https://127.0.0.1:9222"), None);
        assert_eq!(parse("http://127.0.0.1"), None);
        assert_eq!(parse("http://127.0.0.1:0"), None);
        assert_eq!(parse("http://[::1]"), None);
    }

    #[test]
    fn parse_endpoint_refuses_userinfo_without_resolving_it() {
        for (scheme, userinfo, rest) in [
            ("http", "name:word", "127.0.0.1:9222"),
            ("http", "name", "127.0.0.1:9222/"),
            ("ws", ":word", "localhost:9222/devtools/browser/x"),
            ("http", "127.0.0.1:9222", "evil.example:80"),
        ] {
            let endpoint = format!("{scheme}://{userinfo}@{rest}");
            assert!(
                matches!(parse_endpoint(&endpoint), Err(BrowserError::UrlRefused)),
                "{endpoint}"
            );
        }
    }

    #[test]
    fn credentials_are_refused_on_every_scheme() {
        for (scheme, userinfo, rest) in [
            ("https", "name:word", "127.0.0.1:9222"),
            ("wss", "name:word", "127.0.0.1:9222/devtools/browser/x"),
            ("ftp", "name", "127.0.0.1:9222"),
            ("HTTP", "name:word", "127.0.0.1:9222"),
        ] {
            let endpoint = format!("{scheme}://{userinfo}@{rest}");
            assert!(
                matches!(parse_endpoint(&endpoint), Err(BrowserError::UrlRefused)),
                "{scheme}"
            );
        }
        let bare = ["name", "word"].join(":") + "@127.0.0.1:9222";
        assert!(matches!(
            parse_endpoint(&bare),
            Err(BrowserError::UrlRefused)
        ));
        assert_eq!(
            parse_endpoint("https://127.0.0.1:9222/path@x").unwrap(),
            None
        );
    }

    #[test]
    fn session_state_cases() {
        let duet = Provider::Duetomation;
        assert!(session_state(
            duet,
            &[page("https://claude.ai/duet/chan_abcdefgh", "bott")]
        )
        .is_ok());
        assert!(session_state(duet, &[page("https://claude.ai/duet", "")]).is_ok());
        assert!(session_state(
            duet,
            &[
                page("https://claude.ai/login", "Login"),
                page("https://claude.ai/duet", "Duet"),
            ]
        )
        .is_ok());
        assert_eq!(
            code(&[page("https://claude.ai/login?next=%2Fduet", "Login")]),
            "login_required"
        );
        assert_eq!(
            code(&[
                page("https://claude.ai/login", "Login"),
                page("https://claude.ai/duet", "Just a moment..."),
            ]),
            "browser_human_check_required"
        );
        for pages in [
            vec![],
            vec![page("about:blank", "")],
            vec![page("https://example.org/duet", "x")],
            vec![page("http://claude.ai/duet", "x")],
            vec![page("https://claude.ai/duetx", "x")],
            vec![ProbePage {
                kind: "worker".into(),
                url: "https://claude.ai/duet".into(),
                title: String::new(),
            }],
        ] {
            assert_eq!(code(&pages), "browser_page_not_ready");
        }
    }

    #[test]
    fn a_provider_page_outside_the_duet_route_is_not_a_session() {
        for url in [
            "https://claude.ai/chat/0e1f2a3b",
            "https://claude.ai/new",
            "https://claude.ai/settings/profile",
            "https://claude.ai/",
        ] {
            assert_eq!(
                code(&[page(url, "Claude")]),
                "browser_page_not_ready",
                "{url}"
            );
        }
        assert!(session_state(
            Provider::Musemation,
            &[page("https://muse.ai/thread/new", "")]
        )
        .is_ok());
        assert!(session_state(Provider::Musemation, &[page("https://muse.ai/duet", "")]).is_err());
    }

    #[test]
    fn challenges_are_found_without_the_english_title() {
        for url in [
            "https://claude.ai/duet?__cf_chl_rt_tk=abc",
            "https://claude.ai/duet?__cf_chl_f_tk=abc",
            "https://claude.ai/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
        ] {
            assert_eq!(
                code(&[page(url, "Um momento\u{2026}")]),
                "browser_human_check_required",
                "{url}"
            );
        }
        assert_eq!(
            code(&[page(
                "https://claude.ai/duet",
                "Attention Required! | Cloudflare"
            )]),
            "browser_human_check_required"
        );
    }

    #[test]
    fn a_browser_error_page_for_the_provider_is_a_failed_navigation() {
        assert_eq!(
            code(&[page("chrome-error://chromewebdata/", "claude.ai")]),
            "browser_navigation_failed"
        );
        assert_eq!(
            code(&[
                page("chrome-error://chromewebdata/", "claude.ai"),
                page("chrome-error://chromewebdata/", "example.org"),
            ]),
            "browser_navigation_failed"
        );
    }

    #[test]
    fn a_browser_error_page_that_is_not_the_providers_decides_nothing() {
        for pages in [
            vec![page("chrome-error://chromewebdata/", "")],
            vec![page("chrome-error://chromewebdata/", "example.org")],
            vec![
                page("chrome-error://chromewebdata/", "claude.ai"),
                page("https://claude.ai/chat/0e1f2a3b", "Claude"),
            ],
        ] {
            assert_eq!(code(&pages), "browser_page_not_ready");
        }
        assert_eq!(
            code(&[
                page("chrome-error://chromewebdata/", "claude.ai"),
                page("https://claude.ai/login", "Login"),
            ]),
            "login_required"
        );
        assert!(session_state(
            Provider::Duetomation,
            &[
                page("chrome-error://chromewebdata/", ""),
                page("https://claude.ai/duet", "Duet"),
            ]
        )
        .is_ok());
    }

    #[test]
    fn the_first_report_wins_until_the_state_changes() {
        let latch = Latch::default();
        assert!(latch.first());
        assert!(!latch.first());
        assert!(!latch.first());
        latch.reset();
        assert!(latch.first());
    }

    #[test]
    fn tab_needs_an_existing_window_unless_headless() {
        let headed = |pages| AttachProbe {
            browser: "Chrome/159.0.0.0".into(),
            pages,
        };
        assert!(may_open_tab(&headed(vec![page("about:blank", "")])));
        assert!(!may_open_tab(&headed(vec![])));
        assert!(!may_open_tab(&headed(vec![ProbePage {
            kind: "browser_ui".into(),
            ..Default::default()
        }])));
        assert!(may_open_tab(&AttachProbe {
            browser: "HeadlessChrome/159.0.0.0".into(),
            pages: vec![],
        }));
    }
}

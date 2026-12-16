//! Read-only probe of an attached browser over its DevTools HTTP endpoint.

use crate::driver::{href_parts, is_login_path, Provider};
use crate::error::{BrowserError, Result};
use serde::Deserialize;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_BODY: usize = 1 << 20;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ProbePage {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct VersionDoc {
    #[serde(rename = "Browser", default)]
    browser: String,
}

#[derive(Debug, Clone)]
pub struct AttachProbe {
    pub browser: String,
    pub pages: Vec<ProbePage>,
}
pub fn parse_endpoint(endpoint: &str) -> Option<(String, u16)> {
    let rest = endpoint.trim().strip_prefix("http://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = authority.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    Some((
        host.to_string(),
        port.parse::<u16>().ok().filter(|p| *p > 0)?,
    ))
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
pub async fn fetch(endpoint: &str, timeout: Duration) -> Option<Result<AttachProbe>> {
    let (host, port) = parse_endpoint(endpoint)?;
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
pub fn session_state(provider: Provider, pages: &[ProbePage]) -> Result<()> {
    let mut login = false;
    let mut challenge = false;
    for page in pages.iter().filter(|p| p.kind == "page") {
        let Some((scheme, host, path)) = href_parts(&page.url) else {
            continue;
        };
        if scheme != "https" || host != provider.host() {
            continue;
        }
        if is_challenge_title(&page.title) {
            challenge = true;
        } else if is_login_path(&path) {
            login = true;
        } else {
            return Ok(());
        }
    }
    if challenge {
        Err(BrowserError::HumanCheckRequired)
    } else if login {
        Err(BrowserError::LoginRequired)
    } else {
        Err(BrowserError::PageNotReady)
    }
}
pub fn may_open_tab(probe: &AttachProbe) -> bool {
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

    #[test]
    fn parse_endpoint_accepts_only_http_with_port() {
        assert_eq!(
            parse_endpoint("http://127.0.0.1:19335"),
            Some(("127.0.0.1".into(), 19335))
        );
        assert_eq!(
            parse_endpoint("http://localhost:9222/"),
            Some(("localhost".into(), 9222))
        );
        assert_eq!(
            parse_endpoint("http://[::1]:9222"),
            Some(("::1".into(), 9222))
        );
        assert_eq!(
            parse_endpoint("ws://127.0.0.1:9222/devtools/browser/x"),
            None
        );
        assert_eq!(parse_endpoint("http://127.0.0.1"), None);
        assert_eq!(parse_endpoint("http://127.0.0.1:0"), None);
    }

    #[test]
    fn session_state_cases() {
        let duet = Provider::Duetomation;
        assert!(session_state(
            duet,
            &[page("https://claude.ai/duet/chan_abcdefgh", "bott")]
        )
        .is_ok());
        assert!(session_state(
            duet,
            &[
                page("https://claude.ai/login", "Login"),
                page("https://claude.ai/duet", "Duet"),
            ]
        )
        .is_ok());
        assert_eq!(
            session_state(
                duet,
                &[page("https://claude.ai/login?next=%2Fduet", "Login")]
            )
            .unwrap_err()
            .code(),
            "login_required"
        );
        assert_eq!(
            session_state(
                duet,
                &[
                    page("https://claude.ai/login", "Login"),
                    page("https://claude.ai/duet", "Just a moment..."),
                ]
            )
            .unwrap_err()
            .code(),
            "browser_human_check_required"
        );
        for pages in [
            vec![],
            vec![page("about:blank", "")],
            vec![page("https://example.org/duet", "x")],
            vec![page("http://claude.ai/duet", "x")],
            vec![ProbePage {
                kind: "worker".into(),
                url: "https://claude.ai/duet".into(),
                title: String::new(),
            }],
        ] {
            assert_eq!(
                session_state(duet, &pages).unwrap_err().code(),
                "browser_page_not_ready"
            );
        }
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

//! Chrome cookie-export import.
//!
//! Implementation of `importChromeCookieExport` in
//! `cookies`: converts a Chrome-style
//! cookie export (JSON array) into Playwright storage state and stores it
//! via [`SessionStore`] (mode 0600). Only claude.ai cookies are kept; the
//! session file is never logged or echoed beyond counts.

use crate::session::{SessionStore, StorageState, StoredCookie};
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct ImportOutcome {
    pub ok: bool,
    pub file: String,
    #[serde(rename = "cookieCount")]
    pub cookie_count: usize,
    pub authenticated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn fail(store: &SessionStore, error: String) -> ImportOutcome {
    ImportOutcome {
        ok: false,
        file: store.file_path().display().to_string(),
        cookie_count: 0,
        authenticated: false,
        error: Some(error),
    }
}

fn same_site(s: Option<&str>) -> &'static str {
    match s.unwrap_or("lax").to_lowercase().as_str() {
        "strict" => "Strict",
        "no_restriction" | "none" => "None",
        _ => "Lax",
    }
}

fn str_field<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn num_field(v: &serde_json::Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

fn bool_field(v: &serde_json::Value, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

/// Parse a Chrome cookie export from raw bytes. Tolerant per-entry: entries
/// missing name/value or with a non-claude.ai domain are dropped (TS parity).
/// Returns `Err` only when the top level is not a JSON array.
pub fn parse_chrome_cookie_export(bytes: &[u8]) -> Result<Vec<StoredCookie>, String> {
    let parsed: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let arr = parsed
        .as_array()
        .ok_or_else(|| "export is not a JSON array".to_string())?;
    let mut cookies = Vec::new();
    for c in arr {
        let (Some(name), Some(value)) = (str_field(c, "name"), str_field(c, "value")) else {
            continue;
        };
        if name.is_empty() || value.is_empty() {
            continue;
        }
        let domain = str_field(c, "domain").unwrap_or("");
        if !domain.contains("claude.ai") {
            continue;
        }
        let expires = num_field(c, "expirationDate")
            .or_else(|| num_field(c, "expires"))
            .map(|n| n as i64)
            .unwrap_or(-1);
        cookies.push(StoredCookie {
            name: name.to_string(),
            value: value.to_string(),
            domain: Some(domain.to_string()),
            path: Some(str_field(c, "path").unwrap_or("/").to_string()),
            expires: Some(expires),
            http_only: Some(bool_field(c, "httpOnly").unwrap_or(false)),
            secure: Some(bool_field(c, "secure").unwrap_or(true)),
            same_site: Some(same_site(str_field(c, "sameSite")).to_string()),
        });
    }
    Ok(cookies)
}

/// Import a cookie-export file into the session store. Mirrors the TS
/// outcome shape: failures are reported in-band (`ok: false` + `error`),
/// never as `Err`.
pub fn import_chrome_cookie_export(file: &Path, store: &SessionStore) -> ImportOutcome {
    let body = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => return fail(store, format!("cannot read {}: {e}", file.display())),
    };
    let cookies = match parse_chrome_cookie_export(&body) {
        Ok(c) => c,
        Err(e) if e == "export is not a JSON array" => {
            return fail(store, e);
        }
        Err(e) => return fail(store, format!("cannot read {}: {e}", file.display())),
    };
    if cookies.is_empty() {
        return fail(store, "no claude.ai cookies found in export".to_string());
    }
    let state = StorageState {
        cookies: cookies.clone(),
        origins: Vec::new(),
        ..Default::default()
    };
    if let Err(e) = store.write(&state) {
        return fail(store, format!("cannot write session: {e}"));
    }
    ImportOutcome {
        ok: true,
        file: store.file_path().display().to_string(),
        cookie_count: cookies.len(),
        authenticated: store.session_key().is_some(),
        error: None,
    }
}

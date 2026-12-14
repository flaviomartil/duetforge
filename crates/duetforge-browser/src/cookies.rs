//! Implementation of `cookies`.
//!
//! Converts a Chrome-style cookie export (JSON array from extensions such
//! as "Get cookies.txt LOCALLY") into storage state stored at 0600.
//! Only cookies for the claude.ai origin are kept; values are never
//! logged or echoed back beyond counts — credentials stay local.

use crate::session::{Cookie, SessionStore, StorageState};
use serde::Deserialize;
use std::path::Path;

/// One cookie from a browser-extension export (JSON) file.
#[derive(Debug, Clone, Deserialize)]
pub struct ChromeCookie {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(rename = "expirationDate", default)]
    pub expiration_date: Option<f64>,
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(rename = "httpOnly", default)]
    pub http_only: Option<bool>,
    #[serde(default)]
    pub secure: Option<bool>,
    #[serde(rename = "sameSite", default)]
    pub same_site: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportCookiesResult {
    pub ok: bool,
    pub file: std::path::PathBuf,
    pub cookie_count: usize,
    pub authenticated: bool,
    pub error: Option<String>,
}

/// TS `sameSite` normaliser: strict -> Strict, no_restriction/none -> None,
/// anything else (incl. absent) -> Lax.
pub fn normalize_same_site(s: Option<&str>) -> &'static str {
    match s.unwrap_or("lax").to_lowercase().as_str() {
        "strict" => "Strict",
        "no_restriction" | "none" => "None",
        _ => "Lax",
    }
}

/// Pure conversion: export JSON text -> forge storage-state cookies.
/// Error strings match the TS original.
pub fn parse_chrome_cookie_export(raw: &str) -> Result<Vec<Cookie>, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let arr = parsed
        .as_array()
        .ok_or_else(|| "export is not a JSON array".to_string())?;
    let cookies: Vec<Cookie> = arr
        .iter()
        .filter_map(|v| serde_json::from_value::<ChromeCookie>(v.clone()).ok())
        .filter(|c| {
            c.name.as_deref().map(|n| !n.is_empty()).unwrap_or(false)
                && c.value.as_deref().map(|v| !v.is_empty()).unwrap_or(false)
                && c.domain
                    .as_deref()
                    .map(|d| d.contains("claude.ai"))
                    .unwrap_or(false)
        })
        .map(|c| Cookie {
            name: c.name.unwrap(),
            value: c.value.unwrap(),
            domain: c.domain,
            path: Some(c.path.unwrap_or_else(|| "/".to_string())),
            expires: Some(c.expiration_date.or(c.expires).unwrap_or(-1.0)),
            http_only: Some(c.http_only.unwrap_or(false)),
            secure: Some(c.secure.unwrap_or(true)),
            same_site: Some(normalize_same_site(c.same_site.as_deref()).to_string()),
        })
        .collect();
    if cookies.is_empty() {
        return Err("no claude.ai cookies found in export".to_string());
    }
    Ok(cookies)
}

/// Import a Chrome-style cookie export file into the session store.
/// Implementation of TS `importChromeCookieExport`.
pub fn import_chrome_cookie_export(file: &Path, store: &SessionStore) -> ImportCookiesResult {
    let fail = |error: String| ImportCookiesResult {
        ok: false,
        file: store.file_path().to_path_buf(),
        cookie_count: 0,
        authenticated: false,
        error: Some(error),
    };
    let raw = match std::fs::read_to_string(file) {
        Ok(r) => r,
        Err(e) => return fail(format!("cannot read {}: {e}", file.display())),
    };
    // Distinguish "not an array" (spec string) from other parse errors.
    let cookies = match parse_chrome_cookie_export(&raw) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let count = cookies.len();
    let state = StorageState {
        cookies,
        origins: Vec::new(),
        ..Default::default()
    };
    if let Err(e) = store.write(state) {
        return fail(format!("cannot write session file: {e}"));
    }
    ImportCookiesResult {
        ok: true,
        file: store.file_path().to_path_buf(),
        cookie_count: count,
        authenticated: store.session_key().is_some(),
        error: None,
    }
}

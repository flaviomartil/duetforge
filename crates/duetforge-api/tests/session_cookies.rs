//! Parity tests for SessionStore + Chrome cookie import.

use duetforge_api::cookies::{import_chrome_cookie_export, parse_chrome_cookie_export};
use duetforge_api::session::{SessionStore, StorageState, StoredCookie};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "duetforge-api-sess-{}-{tag}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cookie(name: &str, value: &str, domain: Option<&str>) -> StoredCookie {
    StoredCookie {
        name: name.into(),
        value: value.into(),
        domain: domain.map(|d| d.to_string()),
        ..Default::default()
    }
}

#[test]
fn session_key_from_claude_cookie_and_domain_rules() {
    let dir = tempdir("keycookie");
    let store = SessionStore::new(dir.join("session.json"));
    assert_eq!(store.session_key(), None);

    // Non-claude.ai domain cookie is ignored.
    store
        .write(&StorageState {
            cookies: vec![cookie("sessionKey", "wrong", Some("example.com"))],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(store.session_key(), None);

    // claude.ai cookie wins; subdomain containing claude.ai counts.
    store
        .write(&StorageState {
            cookies: vec![
                cookie("sessionKey", "wrong", Some("example.com")),
                cookie("other", "x", Some("claude.ai")),
                cookie("sessionKey", "right", Some(".claude.ai")),
            ],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(store.session_key().as_deref(), Some("right"));

    // Domain-less cookie also counts (TS: !c.domain).
    store
        .write(&StorageState {
            cookies: vec![cookie("sessionKey", "nodomain", None)],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(store.session_key().as_deref(), Some("nodomain"));
}

#[test]
fn session_key_raw_field_fallback_and_empty_cookie_skipped() {
    let dir = tempdir("rawkey");
    let store = SessionStore::new(dir.join("session.json"));
    store
        .write(&StorageState {
            cookies: vec![cookie("sessionKey", "", Some("claude.ai"))],
            session_key: Some("raw-value".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(store.session_key().as_deref(), Some("raw-value"));

    store
        .write(&StorageState {
            session_key: Some(String::new()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(store.session_key(), None);
}

#[test]
fn corrupt_and_missing_files_read_as_none() {
    let dir = tempdir("corrupt");
    let store = SessionStore::new(dir.join("session.json"));
    assert!(store.read().is_none());
    std::fs::write(store.file_path(), "not json{").unwrap();
    assert!(store.read().is_none());
    assert_eq!(store.session_key(), None);
    let info = store.info();
    assert!(!info.exists); // TS: read() null -> exists false
    assert!(!info.authenticated);
    std::fs::write(store.file_path(), "[1,2,3]").unwrap();
    assert!(store.read().is_none());
}

#[test]
fn org_id_roundtrip_preserves_cookies_and_info_shape() {
    let dir = tempdir("org");
    let store = SessionStore::new(dir.join("session.json"));
    store
        .write(&StorageState {
            cookies: vec![
                cookie("sessionKey", "k", Some("claude.ai")),
                cookie("a", "1", Some("example.com")),
                cookie("b", "2", Some("claude.ai")),
                cookie("c", "3", None),
            ],
            ..Default::default()
        })
        .unwrap();
    store.set_org_id("org-42").unwrap();
    assert_eq!(store.org_id().as_deref(), Some("org-42"));
    assert_eq!(store.session_key().as_deref(), Some("k"));

    let info = store.info();
    assert!(info.exists);
    assert!(info.authenticated);
    assert_eq!(info.org_id.as_deref(), Some("org-42"));
    assert!(info.saved_at.is_some());
    // Sorted, deduped, "(unknown)" for domain-less.
    assert_eq!(
        info.cookie_domains,
        vec![
            "(unknown)".to_string(),
            "claude.ai".to_string(),
            "example.com".to_string()
        ]
    );
    // Serialized keys use TS/provider casing.
    assert_eq!(
        serde_json::to_value(&info).unwrap()["cookieDomains"],
        serde_json::json!(["(unknown)", "claude.ai", "example.com"])
    );
    assert_eq!(
        serde_json::to_value(&info).unwrap()["orgId"],
        serde_json::json!("org-42")
    );
}

#[test]
fn write_creates_parents_stamps_saved_at_and_leaves_no_tmp() {
    let dir = tempdir("write");
    let store = SessionStore::new(dir.join("nested/deeper/session.json"));
    store
        .write(&StorageState {
            cookies: vec![cookie("sessionKey", "k", Some("claude.ai"))],
            ..Default::default()
        })
        .unwrap();
    assert!(store.file_path().exists());
    assert!(!dir.join("nested/deeper/session.json.tmp").exists());
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(store.file_path()).unwrap()).unwrap();
    let saved_at = raw["savedAt"].as_str().unwrap();
    assert!(saved_at.ends_with('Z'));
    assert!(saved_at.contains('T'));
    assert!(raw.get("orgId").is_none());
}

#[cfg(unix)]
#[test]
fn write_uses_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir("mode");
    let store = SessionStore::new(dir.join("session.json"));
    store.write(&StorageState::default()).unwrap();
    let mode = std::fs::metadata(store.file_path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn clear_removes_file_and_tolerates_repeat() {
    let dir = tempdir("clear");
    let store = SessionStore::new(dir.join("session.json"));
    store.write(&StorageState::default()).unwrap();
    store.clear();
    assert!(!store.file_path().exists());
    store.clear(); // no panic
}

#[test]
fn from_home_layout_inside_duetforge_home() {
    let dir = tempdir("home");
    let store = SessionStore::from_home(&dir);
    assert_eq!(store.file_path(), dir.join("session.json").as_path());
}

#[test]
fn cookie_import_happy_path_mapping_and_filtering() {
    let dir = tempdir("import");
    let export = dir.join("cookies.json");
    std::fs::write(
        &export,
        serde_json::json!([
            {
                "name": "sessionKey", "value": "sekret",
                "domain": ".claude.ai", "path": "/",
                "expirationDate": 1893456000.9,
                "httpOnly": true, "secure": false, "sameSite": "strict"
            },
            {
                "name": "tracker", "value": "t",
                "domain": "claude.ai", "sameSite": "no_restriction"
            },
            {
                "name": "odd", "value": "o",
                "domain": "www.claude.ai.evil.test"
            },
            {
                "name": "other", "value": "v",
                "domain": "example.com"
            },
            {
                "name": "novalue", "domain": "claude.ai"
            },
            {
                "name": "", "value": "v", "domain": "claude.ai"
            },
            "not-an-object"
        ])
        .to_string(),
    )
    .unwrap();
    let store = SessionStore::new(dir.join("session.json"));
    let out = import_chrome_cookie_export(&export, &store);
    assert!(out.ok, "error: {:?}", out.error);
    // Note: domain containing "claude.ai" is kept by the TS substring rule,
    // including the lookalike host above.
    assert_eq!(out.cookie_count, 3);
    assert!(out.authenticated);
    assert_eq!(store.session_key().as_deref(), Some("sekret"));

    let state = store.read().unwrap();
    let main = &state.cookies[0];
    assert_eq!(main.expires, Some(1893456000)); // fractional truncated
    assert_eq!(main.http_only, Some(true));
    assert_eq!(main.secure, Some(false));
    assert_eq!(main.same_site.as_deref(), Some("Strict"));
    let second = &state.cookies[1];
    assert_eq!(second.path.as_deref(), Some("/")); // default
    assert_eq!(second.expires, Some(-1)); // default
    assert_eq!(second.http_only, Some(false)); // default
    assert_eq!(second.secure, Some(true)); // default
    assert_eq!(second.same_site.as_deref(), Some("None"));
    assert_eq!(state.cookies[2].same_site.as_deref(), Some("Lax")); // default
    assert!(state.origins.is_empty());
}

#[test]
fn cookie_import_failures_are_in_band() {
    let dir = tempdir("importfail");
    let store = SessionStore::new(dir.join("session.json"));

    let missing = import_chrome_cookie_export(&dir.join("nope.json"), &store);
    assert!(!missing.ok);
    assert!(missing.error.unwrap().starts_with("cannot read "));
    assert_eq!(missing.cookie_count, 0);

    let not_array = dir.join("obj.json");
    std::fs::write(&not_array, "{}").unwrap();
    let out = import_chrome_cookie_export(&not_array, &store);
    assert!(!out.ok);
    assert_eq!(out.error.as_deref(), Some("export is not a JSON array"));

    let no_claude = dir.join("other.json");
    std::fs::write(
        &no_claude,
        serde_json::json!([{"name": "a", "value": "b", "domain": "example.com"}]).to_string(),
    )
    .unwrap();
    let out = import_chrome_cookie_export(&no_claude, &store);
    assert!(!out.ok);
    assert_eq!(
        out.error.as_deref(),
        Some("no claude.ai cookies found in export")
    );

    let garbage = dir.join("garbage.json");
    std::fs::write(&garbage, "%%%").unwrap();
    let out = import_chrome_cookie_export(&garbage, &store);
    assert!(!out.ok);
    assert!(out.error.unwrap().starts_with("cannot read "));
}

#[test]
fn parse_export_bytes_top_level_must_be_array() {
    assert!(parse_chrome_cookie_export(b"{}").is_err());
    assert!(parse_chrome_cookie_export(b"[]").unwrap().is_empty());
    // expires field alias used when expirationDate absent.
    let cookies = parse_chrome_cookie_export(
        br#"[{"name":"n","value":"v","domain":"claude.ai","expires":42,"sameSite":"weird"}]"#,
    )
    .unwrap();
    assert_eq!(cookies[0].expires, Some(42));
    assert_eq!(cookies[0].same_site.as_deref(), Some("Lax"));
}

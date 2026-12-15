//! Parity tests matching the spec suites:
//! - selectors values (byte-identical)
//! - session / cookies behaviour
//! - browser_bridge: provider_url, valid_account, private profile
//! - browser_driver.mjs Receipts

use duetforge_browser::bridge::{prepare_profile, provider_url, valid_account, DEFAULT_ACCOUNT};
use duetforge_browser::cookies::{
    import_chrome_cookie_export, normalize_same_site, parse_chrome_cookie_export,
};
use duetforge_browser::driver::Provider;
use duetforge_browser::error::BrowserError;
use duetforge_browser::receipts::{Phase, Receipts};
use duetforge_browser::selectors::{encode_uri_component, endpoints, routes, selectors};
use duetforge_browser::session::{session_file_for_home, Cookie, SessionStore, StorageState};
use std::path::{Path, PathBuf};

fn temp_home(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "duetforge-browser-test-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::canonicalize(&base).unwrap()
}

// ---- selectors ----

#[test]
fn selectors_match_spec_verbatim() {
    assert_eq!(
        selectors::APP_ROOT,
        r#"[data-duet-root], [data-testid="duet-root"], main [class*="duet"]"#
    );
    assert_eq!(
        selectors::COMPOSER,
        r#"[data-testid="messages-composer"] textarea, [data-testid="duet-composer"], textarea[placeholder*="message" i], textarea[placeholder*="duet" i], [contenteditable="true"][role="textbox"]"#
    );
    assert_eq!(
        selectors::LOGIN_WALL,
        r#"input[type="password"], [data-testid="login"], form[action*="login"]"#
    );
    assert_eq!(selectors::ALL.len(), 11);
    assert_eq!(selectors::ALL[0].0, "appRoot");
    assert_eq!(selectors::ALL[10].0, "loginWall");
}

#[test]
fn channel_routes_support_current_and_legacy_ids() {
    assert!(selectors::CHANNEL_ITEM.contains(r#"nav a[href^="/duet/chan_"]"#));
    assert!(selectors::MESSAGE_ITEM.contains("[data-row-bubble]"));
    assert!(selectors::SEND_BUTTON.contains(r#"button[aria-label="send" i]"#));
    assert!(!selectors::SEND_BUTTON.contains("aria-label*="));
    assert_eq!(routes::channel("chan_123"), "/duet/chan_123");
    assert_eq!(routes::channel("chan_a/b"), "/duet/chan_a%2Fb");
    assert_eq!(routes::channel("a/b"), "/duet/channel/a%2Fb");
}

#[test]
fn routes_and_endpoints_encode_like_js() {
    assert_eq!(routes::DUET, "/duet");
    assert_eq!(routes::channel("chan abc"), "/duet/channel/chan%20abc");
    assert_eq!(routes::search("a+b & c"), "/duet/search?q=a%2Bb%20%26%20c");
    assert_eq!(endpoints::channel("x/y"), "/api/duet/channels/x%2Fy");
    assert_eq!(
        endpoints::messages("id 1"),
        "/api/duet/channels/id%201/messages"
    );
    assert_eq!(endpoints::ME, "/api/account");
    // encodeURIComponent unreserved set
    assert_eq!(encode_uri_component("AZaz09-_.!~*'()"), "AZaz09-_.!~*'()");
    assert_eq!(encode_uri_component("한"), "%ED%95%9C");
}

// ---- session ----

fn cookie(name: &str, value: &str, domain: Option<&str>) -> Cookie {
    Cookie {
        name: name.into(),
        value: value.into(),
        domain: domain.map(|s| s.to_string()),
        path: Some("/".into()),
        expires: Some(-1.0),
        http_only: Some(true),
        secure: Some(true),
        same_site: Some("Lax".into()),
    }
}

#[test]
fn session_store_roundtrip_and_info() {
    let home = temp_home("session");
    let file: PathBuf = home.join("session.json");
    let store = SessionStore::new(file.clone());
    assert!(!store.info().exists);
    assert!(!store.info().authenticated);

    store
        .write(StorageState {
            cookies: vec![
                cookie("sessionKey", "sekret", Some("claude.ai")),
                cookie("other", "x", Some("example.com")),
                cookie("other2", "y", Some("claude.ai")),
            ],
            origins: Vec::new(),
            saved_at: None,
            org_id: Some("org-1".into()),
            session_key_raw: None,
        })
        .unwrap();

    let info = store.info();
    assert!(info.exists);
    assert!(info.authenticated);
    assert_eq!(info.org_id.as_deref(), Some("org-1"));
    assert_eq!(
        info.cookie_domains,
        vec!["claude.ai".to_string(), "example.com".to_string()]
    );
    assert!(info.saved_at.is_some());
    assert_eq!(store.session_key().as_deref(), Some("sekret"));
    assert_eq!(store.org_id().as_deref(), Some("org-1"));

    store.set_org_id("org-2").unwrap();
    assert_eq!(store.org_id().as_deref(), Some("org-2"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "session file must be 0600");
    }

    store.clear();
    assert!(!store.info().exists);
    assert!(!file.exists());
}

#[test]
fn session_key_domain_and_raw_fallback() {
    let home = temp_home("sessionkey");
    let store = SessionStore::new(session_file_for_home(&home));
    store
        .write(StorageState {
            cookies: vec![cookie("sessionKey", "evil", Some("evil.example"))],
            origins: Vec::new(),
            saved_at: None,
            org_id: None,
            session_key_raw: Some("rawkey".into()),
        })
        .unwrap();
    // claude.ai filter rejects the foreign cookie; raw field wins.
    assert_eq!(store.session_key().as_deref(), Some("rawkey"));
}

// ---- cookies ----

#[test]
fn cookie_import_filters_and_maps() {
    let home = temp_home("cookies");
    let store = SessionStore::new(home.join("session.json"));
    let export = r#"[
      {"name":"sessionKey","value":"abc","domain":".claude.ai","path":"/","expirationDate":1893456000,"httpOnly":true,"secure":true,"sameSite":"lax"},
      {"name":"other","value":"zzz","domain":"example.com"},
      {"name":"","value":"x","domain":"claude.ai"},
      {"name":"b","value":"y","domain":"claude.ai","sameSite":"no_restriction","expires":123}
    ]"#;
    let file = home.join("export.json");
    std::fs::write(&file, export).unwrap();
    let res = import_chrome_cookie_export(&file, &store);
    assert!(res.ok, "err: {:?}", res.error);
    assert_eq!(res.cookie_count, 2);
    assert!(res.authenticated);
    let state = store.read().unwrap();
    assert_eq!(state.cookies.len(), 2);
    assert_eq!(state.cookies[0].expires, Some(1893456000.0));
    assert_eq!(state.cookies[0].secure, Some(true));
    assert_eq!(state.cookies[0].same_site.as_deref(), Some("Lax"));
    assert_eq!(state.cookies[1].same_site.as_deref(), Some("None"));
    assert_eq!(state.cookies[1].expires, Some(123.0));
    assert_eq!(state.cookies[1].path.as_deref(), Some("/"));
}

#[test]
fn cookie_import_errors_match_spec_strings() {
    let home = temp_home("cookieerr");
    let store = SessionStore::new(home.join("session.json"));

    let missing = import_chrome_cookie_export(Path::new("/nonexistent/nope.json"), &store);
    assert!(!missing.ok);
    assert!(missing
        .error
        .unwrap()
        .starts_with("cannot read /nonexistent/nope.json"));

    let obj = home.join("obj.json");
    std::fs::write(&obj, r#"{"not":"array"}"#).unwrap();
    let r = import_chrome_cookie_export(&obj, &store);
    assert!(!r.ok);
    assert_eq!(r.error.as_deref(), Some("export is not a JSON array"));

    let foreign = home.join("foreign.json");
    std::fs::write(
        &foreign,
        r#"[{"name":"a","value":"b","domain":"example.com"}]"#,
    )
    .unwrap();
    let r = import_chrome_cookie_export(&foreign, &store);
    assert!(!r.ok);
    assert_eq!(
        r.error.as_deref(),
        Some("no claude.ai cookies found in export")
    );

    assert_eq!(normalize_same_site(Some("strict")), "Strict");
    assert_eq!(normalize_same_site(Some("NONE")), "None");
    assert_eq!(normalize_same_site(None), "Lax");
    assert!(parse_chrome_cookie_export("not json").is_err());
}

// ---- browser_bridge: provider_url / valid_account ----

#[test]
fn provider_url_pinned_and_canonical() {
    // browser_bridge test_provider_url_is_pinned_and_canonical
    assert_eq!(
        provider_url(
            Provider::Musemation,
            Some("https://MUSE.ai:443/thread/new/")
        )
        .unwrap(),
        "https://muse.ai/thread/new"
    );
    assert_eq!(
        provider_url(
            Provider::Duetomation,
            Some("https://claude.ai/duet/chan_12345678")
        )
        .unwrap(),
        "https://claude.ai/duet/chan_12345678"
    );
    assert_eq!(
        provider_url(Provider::Duetomation, None).unwrap(),
        "https://claude.ai/duet"
    );
    assert_eq!(
        provider_url(Provider::Musemation, None).unwrap(),
        "https://muse.ai/thread/new"
    );
    assert_eq!(
        provider_url(Provider::Duetomation, Some("https://claude.ai/duet/")).unwrap(),
        "https://claude.ai/duet"
    );

    for (provider, url) in [
        (Provider::Musemation, "http://muse.ai/thread/new"),
        (
            Provider::Musemation,
            "https://muse.ai.evil.invalid/thread/new",
        ),
        (Provider::Musemation, "https://owner@muse.ai/thread/new"),
        (Provider::Musemation, "https://muse.ai/thread/new?secret=x"),
        (Provider::Musemation, "https://muse.ai/thread/previous"),
        (Provider::Musemation, "https://claude.ai/duet"),
        (Provider::Duetomation, "https://claude.ai/duet/tasks"),
        (Provider::Duetomation, "https://claude.ai/duet/chan_short"),
        (Provider::Duetomation, "https://claude.ai:8443/duet"),
        (Provider::Duetomation, "https://claude.ai/duet#frag"),
        (Provider::Duetomation, "https://user:pass@claude.ai/duet"),
    ] {
        assert_eq!(
            provider_url(provider, Some(url)).unwrap_err().code(),
            "browser_url_refused",
            "url should be refused: {url}"
        );
    }
}

#[test]
fn valid_account_matches_ledger_regex() {
    assert!(valid_account("default"));
    assert!(valid_account(DEFAULT_ACCOUNT));
    assert!(valid_account("team-a_1"));
    assert!(valid_account(&"a".repeat(32)));
    assert!(!valid_account(&"a".repeat(33)));
    assert!(!valid_account("../default"));
    assert!(!valid_account(""));
    assert!(!valid_account("-lead"));
    assert!(!valid_account("UPPER"));
    assert!(!valid_account("has space"));
}

// ---- browser_bridge: private profile ----

#[test]
fn dedicated_profile_permissions_marker_and_lock() {
    let home = temp_home("profile");
    let layout1 = prepare_profile(&home, Provider::Duetomation, DEFAULT_ACCOUNT).unwrap();
    assert_eq!(layout1.profile, home.join("browser").join("duetomation"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&layout1.profile, &layout1.receipts] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "dir must be 0700: {}", dir.display());
        }
        let marker = layout1.profile.join("bridge-profile.json");
        let mode = std::fs::metadata(&marker).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&marker).unwrap()).unwrap();
        assert_eq!(parsed["provider"], "duetomation");
    }
    // Second concurrent prepare on the same profile is busy.
    match prepare_profile(&home, Provider::Duetomation, DEFAULT_ACCOUNT) {
        Err(BrowserError::ProfileBusy) => {}
        other => panic!("expected ProfileBusy, got {other:?}"),
    }
    drop(layout1);
    // After release, prepare succeeds again (marker recognised).
    let layout2 = prepare_profile(&home, Provider::Duetomation, DEFAULT_ACCOUNT).unwrap();
    drop(layout2);
}

#[test]
fn named_profiles_are_separate() {
    let home = temp_home("named");
    let a = prepare_profile(&home, Provider::Duetomation, DEFAULT_ACCOUNT).unwrap();
    let b = prepare_profile(&home, Provider::Duetomation, "team-a").unwrap();
    assert_ne!(a.profile, b.profile);
    assert_ne!(a.receipts, b.receipts);
    assert!(b.profile.ends_with("duetomation"));
    assert!(b.area.ends_with("account-team-a"));
}

#[test]
fn existing_unmarked_profile_is_not_adopted() {
    let home = temp_home("unmarked");
    let profile = home.join("browser").join("duetomation");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&profile)
            .unwrap();
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("existing-browser-data"), "fixture").unwrap();
    match prepare_profile(&home, Provider::Duetomation, DEFAULT_ACCOUNT) {
        Err(BrowserError::ProfileRefused) => {}
        other => panic!("expected ProfileRefused, got {other:?}"),
    }
}

#[test]
fn symlinked_home_is_refused() {
    let home = temp_home("symlink");
    let actual = home.join("actual");
    std::fs::create_dir_all(&actual).unwrap();
    let alias = home.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&actual, &alias).unwrap();
    match prepare_profile(&alias, Provider::Duetomation, DEFAULT_ACCOUNT) {
        Err(e) => assert_eq!(e.code(), "browser_directory_refused"),
        Ok(_) => panic!("symlinked home must be refused"),
    }
}

// ---- browser_driver.mjs Receipts ----

#[test]
fn receipts_phases_conflict_and_replay() {
    let home = temp_home("receipts");
    let receipts = Receipts::new(home.join("receipts"), "duetomation");
    assert!(receipts.get("job1", "prompt").unwrap().is_none());

    receipts
        .save("job1", "prompt", Phase::ClickStarted, None)
        .unwrap();
    let r = receipts.get("job1", "prompt").unwrap().unwrap();
    assert_eq!(r.phase, Phase::ClickStarted);

    // Same job, different prompt -> conflict, never a resend.
    match receipts.get("job1", "other prompt") {
        Err(BrowserError::ReceiptConflict) => {}
        other => panic!("expected ReceiptConflict, got {other:?}"),
    }

    receipts
        .save("job1", "prompt", Phase::Completed, Some("the answer"))
        .unwrap();
    let r = receipts.get("job1", "prompt").unwrap().unwrap();
    assert_eq!(r.phase, Phase::Completed);
    assert_eq!(r.output.as_deref(), Some("the answer"));

    // Receipt file name is sha256(job_id) — no prompt text on disk names.
    let names: Vec<String> = std::fs::read_dir(home.join("receipts"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(names
        .iter()
        .all(|n| !n.contains("job1") && n.ends_with(".json")));
    assert_eq!(names.len(), 1);
}

#[test]
fn receipts_completed_output_validation() {
    let home = temp_home("receiptsout");
    let receipts = Receipts::new(home.join("receipts"), "duetomation");
    receipts
        .save("job2", "p", Phase::Completed, Some(""))
        .unwrap();
    match receipts.get("job2", "p") {
        Err(BrowserError::StateRefused) => {}
        other => panic!("expected StateRefused for empty output, got {other:?}"),
    }
}

#[test]
fn receipts_identity_binding() {
    let home = temp_home("identity");
    let receipts = Receipts::new(home.join("receipts"), "duetomation");
    let v1 = serde_json::json!({"organization": "org-1", "owner": "owner-1"});
    let h1 = receipts.identity(&v1).unwrap();
    assert_eq!(h1.len(), 64);
    assert_eq!(receipts.identity(&v1).unwrap(), h1);
    let v2 = serde_json::json!({"organization": "org-2", "owner": "owner-1"});
    match receipts.identity(&v2) {
        Err(BrowserError::AccountChanged) => {}
        other => panic!("expected AccountChanged, got {other:?}"),
    }
}

#[test]
fn outcome_and_task_helpers() {
    use duetforge_browser::Outcome;
    assert_eq!(
        Outcome::from_spec("login_required"),
        Some(Outcome::LoginRequired)
    );
    assert_eq!(Outcome::from_spec("nope"), None);
    assert!(Outcome::Uncertain.suspends_assignment());
    assert!(Outcome::QuotaExhausted.suspends_assignment());
    assert!(!Outcome::Completed.suspends_assignment());

    use duetforge_browser::driver::{is_terminal_task_status, task_status_of};
    assert!(is_terminal_task_status("DONE"));
    assert!(is_terminal_task_status("cancelled"));
    assert!(!is_terminal_task_status("running"));
    assert_eq!(
        task_status_of(&serde_json::json!({"state": "Running"})),
        "running"
    );
    assert_eq!(task_status_of(&serde_json::json!({"x": 1})), "unknown");
    assert_eq!(task_status_of(&serde_json::Value::Null), "unknown");
}

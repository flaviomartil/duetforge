//! Parity tests for the connect/disconnect port (
//! `test_connect`, adapted to the Rust API).

use duetforge_connect::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempHome(PathBuf);
impl TempHome {
    fn new(tag: &str) -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "duetforge-connect-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempHome(dir)
    }
    fn home(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().mode() & 0o777
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn params(home: PathBuf, host: Option<&str>) -> ConnectParams {
    let mut p = ConnectParams::new(home);
    p.host = host.map(str::to_string);
    p.api_port = 23456;
    p.worker_port = 23457;
    p.fragment = FragmentOptions {
        omp_command: "duetforge".into(),
        omp_args: vec!["mcp".into()],
    };
    p
}

#[test]
fn valid_host_table() {
    for ok in [
        "example.com",
        "jobs.example.org",
        "a.b",
        "x--y.example.com",
        "a1.example-site.org",
    ] {
        assert!(valid_host(ok), "{ok}");
    }
    for bad in [
        "x..y",
        "http://example.org",
        "127.0.0.1",
        "example.123",
        "localhost",
        "-a.com",
        "a-.com",
        "a_b.com",
        "Jobs.Example.org",
        "example.com:8080",
        "example.com/path",
        "",
    ] {
        assert!(!valid_host(bad), "{bad}");
    }
    assert!(!valid_host(&format!("{}.com", "a".repeat(64)))); // label > 63
    assert!(!valid_host(&format!("{}.com", "a".repeat(250)))); // total > 253
    assert!(valid_host(&format!("{}.com", "a".repeat(63))));
}

#[test]
fn valid_connector_host_table() {
    assert!(valid_connector_host("connector.example.com"));
    assert!(valid_connector_host("ab"));
    assert!(!valid_connector_host("a"));
    assert!(!valid_connector_host("-ab.com"));
    assert!(!valid_connector_host("ab.com-"));
    assert!(!valid_connector_host("http://ab.com"));
    assert!(!valid_connector_host("AB.com"));
}

#[test]
fn canonical_and_strict_decode() {
    assert_eq!(
        canonical(&json!({"b": 1, "a": [true, null, "x"]})),
        "{\"a\":[true,null,\"x\"],\"b\":1}"
    );
    assert_eq!(canonical(&json!({"a": 1})), "{\"a\":1}");
    assert_ne!(
        canonical(&decode_strict(b"{\"a\":1}").unwrap()),
        canonical(&decode_strict(b"{\"a\":1.0}").unwrap())
    );
    assert_eq!(
        canonical_with_host(
            &json!({"servers":[{"url":"https://old.example.org","x":1}]}),
            Some("HOST")
        )
        .unwrap(),
        "{\"servers\":[{\"url\":\"https://HOST\",\"x\":1}]}"
    );
    // duplicate keys, constants, trailing data, lone surrogate all rejected
    for bad in [
        &br#"{"a":1,"a":2}"#[..],
        &br#"{"a":NaN}"#[..],
        &br#"{"a":Infinity}"#[..],
        &br#"{"a":1} extra"#[..],
        &br#"{"a":01}"#[..],
        &br#""\ud800""#[..],
        &b"\xff\xfe"[..],
    ] {
        assert!(decode_strict(bad).is_err(), "{bad:?}");
    }
    assert!(decode_strict(br#"{"a":"\ud83d\ude00"}"#).is_ok());
    assert!(EARLIER.iter().all(|h| h.len() == 64));
}

#[test]
fn connect_disconnect_symmetric_and_idempotent() {
    let tmp = TempHome::new("sym");
    let home = tmp.home("local state");
    let p = params(home.clone(), Some("jobs.Example.org"));

    let conn = connect(&p).expect("connect");
    assert_eq!(conn.host.as_deref(), Some("jobs.example.org"));
    assert_eq!(
        conn.remote_mcp_url.as_deref(),
        Some("https://jobs.example.org/mcp")
    );
    for f in [&conn.spec_path, &conn.omp_path, &conn.proxy_path] {
        assert!(f.exists(), "{f:?}");
        #[cfg(unix)]
        assert_eq!(mode_of(f), 0o600, "{f:?}");
    }
    let omp = read_json(&conn.omp_path);
    assert_eq!(
        omp["mcpServers"]["duetforge"]["env"],
        json!({"DUETFORGE_HOME": home.display().to_string(), "DUETFORGE_PORT": "23456"})
    );
    assert_eq!(omp["mcpServers"]["duetforge"]["command"], "duetforge");
    let spec = read_json(&conn.spec_path);
    assert_eq!(
        spec["servers"],
        json!([{"url": "https://jobs.example.org"}])
    );
    let proxy = read_json(&conn.proxy_path);
    assert_eq!(proxy["remote_mcp_url"], "https://jobs.example.org/mcp");
    assert_eq!(proxy["worker_port"], 23457);

    let before: Vec<Vec<u8>> = [&conn.spec_path, &conn.omp_path, &conn.proxy_path]
        .iter()
        .map(|f| std::fs::read(f).unwrap())
        .collect();
    let conn2 = connect(&p).expect("connect again");
    assert!(!conn2.changed_omp && !conn2.changed_spec);
    let after: Vec<Vec<u8>> = [&conn.spec_path, &conn.omp_path, &conn.proxy_path]
        .iter()
        .map(|f| std::fs::read(f).unwrap())
        .collect();
    assert_eq!(before, after);

    let report = disconnect(&home).expect("disconnect");
    assert_eq!(
        report,
        DisconnectReport {
            connector_removed: true,
            proxy_removed: true,
            omp_entry_removed: true,
            omp_file_removed: true,
        }
    );
    for f in [&conn.spec_path, &conn.omp_path, &conn.proxy_path] {
        assert!(!f.exists(), "{f:?}");
    }
    // idempotent teardown
    let report2 = disconnect(&home).expect("disconnect again");
    assert_eq!(report2, DisconnectReport::default());
    // and reconnecting works
    assert!(connect(&p).is_ok());
}

#[test]
fn preserve_host_until_explicit_change() {
    let tmp = TempHome::new("preserve");
    let home = tmp.home("state");
    connect(&params(home.clone(), Some("one.example.org"))).unwrap();
    let spec_path = home.join("connector.openapi.json");
    let before = std::fs::read(&spec_path).unwrap();

    let mut p2 = params(home.clone(), Some("one.example.org"));
    p2.host = None;
    p2.api_port = 24001;
    let conn = connect(&p2).unwrap();
    assert_eq!(conn.host, None);
    assert_eq!(conn.remote_mcp_url, None);
    assert_eq!(conn.preserved_host.as_deref(), Some("one.example.org"));
    assert_eq!(std::fs::read(&spec_path).unwrap(), before);
    let omp = read_json(&home.join("omp.json"));
    assert_eq!(
        omp["mcpServers"]["duetforge"]["env"]["DUETFORGE_PORT"],
        "24001"
    );

    let mut p3 = params(home.clone(), Some("two.example.org"));
    p3.api_port = 24002;
    connect(&p3).unwrap();
    assert_eq!(
        read_json(&spec_path)["servers"],
        json!([{"url": "https://two.example.org"}])
    );
}

#[test]
fn customizations_block_both_replacements() {
    let tmp = TempHome::new("custom");
    let home = tmp.home("state");
    connect(&params(home.clone(), Some("first.example.org"))).unwrap();
    let omp_path = home.join("omp.json");
    let spec_path = home.join("connector.openapi.json");

    // customize the spec; omp would also change (new port) — neither may move
    let mut spec = read_json(&spec_path);
    spec["info"]["description"] = json!("local-only");
    std::fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before = [
        std::fs::read(&omp_path).unwrap(),
        std::fs::read(&spec_path).unwrap(),
    ];
    let mut p = params(home.clone(), Some("second.example.org"));
    p.api_port = 24003;
    let err = connect(&p).unwrap_err();
    assert!(
        matches!(err, ConnectError::ChangedOrInvalid { .. }),
        "{err:?}"
    );
    assert_eq!(
        before,
        [
            std::fs::read(&omp_path).unwrap(),
            std::fs::read(&spec_path).unwrap()
        ]
    );

    // restore, then customize the omp env instead
    let fresh_home = tmp.home("state2");
    connect(&params(fresh_home.clone(), Some("first.example.org"))).unwrap();
    let omp2 = fresh_home.join("omp.json");
    let spec2 = fresh_home.join("connector.openapi.json");
    let mut ompv = read_json(&omp2);
    ompv["mcpServers"]["duetforge"]["env"]["OTHER"] = json!("local-only");
    let pretty = serde_json::to_string_pretty(&ompv).unwrap();
    std::fs::write(&omp2, &pretty).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&omp2, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before2 = [
        std::fs::read(&omp2).unwrap(),
        std::fs::read(&spec2).unwrap(),
    ];
    let err2 = connect(&params(fresh_home.clone(), Some("second.example.org"))).unwrap_err();
    assert!(err2.to_string().contains("omp.json"), "{err2}");
    assert_eq!(
        before2,
        [
            std::fs::read(&omp2).unwrap(),
            std::fs::read(&spec2).unwrap()
        ]
    );
}

#[test]
fn invalid_saved_spec_blocks_without_host() {
    let tmp = TempHome::new("badspec");
    let home = tmp.home("state");
    connect(&params(home.clone(), None)).unwrap();
    let spec_path = home.join("connector.openapi.json");
    std::fs::write(&spec_path, "{\"servers\":[]}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(connect(&params(home.clone(), None)).is_err());
    assert_eq!(
        std::fs::read_to_string(&spec_path).unwrap(),
        "{\"servers\":[]}"
    );
}

#[test]
fn invalid_arguments_create_nothing() {
    let tmp = TempHome::new("args");
    let home = tmp.home("state");
    for (host, api, worker) in [
        (Some("x..y"), 23456, 23457),
        (Some("http://example.org"), 23456, 23457),
        (Some("127.0.0.1"), 23456, 23457),
        (Some("example.org"), 23456, 23456),
        (None, 0, 23457),
    ] {
        let mut p = params(home.clone(), host);
        p.api_port = api;
        p.worker_port = worker;
        assert!(connect(&p).is_err(), "{host:?} {api} {worker}");
        assert!(!home.exists());
    }
    // profiled without a stored profile fails before creating the home
    let mut p = params(home.clone(), None);
    p.profiled = true;
    assert!(matches!(connect(&p), Err(ConnectError::Profile(_))));
    assert!(!home.exists());
}

#[test]
fn symlink_and_loose_permissions_refused() {
    let tmp = TempHome::new("symlink");
    let home = tmp.home("state");
    connect(&params(home.clone(), None)).unwrap();
    let target = tmp.home("external");
    std::fs::write(&target, "preserve").unwrap();
    let omp = home.join("omp.json");
    let original = std::fs::read(&omp).unwrap();
    std::fs::remove_file(&omp).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &omp).unwrap();
    #[cfg(unix)]
    {
        assert!(matches!(
            connect(&params(home.clone(), None)),
            Err(ConnectError::InvalidFile { .. })
        ));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "preserve");
        std::fs::remove_file(&omp).unwrap();
        std::fs::write(&omp, &original).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&omp, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            connect(&params(home.clone(), None)),
            Err(ConnectError::InvalidFile { .. })
        ));
        // disconnect must also refuse the loose file rather than unlink it blind
        assert!(disconnect(&home).is_err());
    }
}

#[test]
fn disconnect_preserves_other_omp_servers() {
    let tmp = TempHome::new("others");
    let home = tmp.home("state");
    connect(&params(home.clone(), Some("example.org"))).unwrap();
    let omp_path = home.join("omp.json");
    let mut ompv = read_json(&omp_path);
    ompv["mcpServers"]["mine"] = json!({"command": "mine"});
    std::fs::write(&omp_path, serde_json::to_string_pretty(&ompv).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&omp_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let report = disconnect(&home).unwrap();
    assert!(report.omp_entry_removed && !report.omp_file_removed);
    assert!(report.connector_removed && report.proxy_removed);
    let after = read_json(&omp_path);
    assert!(after["mcpServers"].get("duetforge").is_none());
    assert_eq!(after["mcpServers"]["mine"]["command"], "mine");
}

#[test]
fn seen_and_billing_parity() {
    assert_eq!(seen_value(None).unwrap(), "기록 없음");
    assert_eq!(
        seen_value(Some(&json!(1))).unwrap(),
        "1970-01-01T00:00:01+00:00"
    );
    assert_eq!(seen(Some(0)).unwrap(), "1970-01-01T00:00:00+00:00");
    for bad in [json!(true), json!(-1), json!("1"), json!(1.5)] {
        assert!(seen_value(Some(&bad)).is_err(), "{bad}");
    }
    assert!(billing("blocked").unwrap().contains("blocked"));
    assert!(billing("claude_plan_opt_in").unwrap().contains("Claude"));
    assert!(billing("other").is_err());
}

#[test]
fn check_report_validation() {
    let good = json!({
        "fallback": false,
        "transport": {"duetforge": "connector"},
        "connection": {"transport": "connector", "worker_seen_at": 1, "reply_seen_at": null},
        "duet_billing": "blocked",
    });
    let report = parse_check_report(&good).unwrap();
    assert_eq!(report.mode, "connector");
    assert_eq!(report.worker_seen_at, "1970-01-01T00:00:01+00:00");
    assert_eq!(report.reply_seen_at, "기록 없음");
    assert!(report.billing.contains("blocked"));

    let mut bad = good.clone();
    bad["fallback"] = json!(true);
    assert!(parse_check_report(&bad).is_err());
    let mut bad = good.clone();
    bad["transport"] = json!({"duetforge": "connector", "extra": "x"});
    assert!(parse_check_report(&bad).is_err());
    let mut bad = good.clone();
    bad["transport"]["duetforge"] = json!("browser");
    bad["connection"]["transport"] = json!("browser");
    assert!(parse_check_report(&bad).is_err());
    let mut bad = good.clone();
    bad["connection"]["transport"] = json!("other");
    assert!(parse_check_report(&bad).is_err());
    let mut bad = good.clone();
    bad["connection"]["worker_seen_at"] = json!(-5);
    assert!(parse_check_report(&bad).is_err());
    let mut bad = good.clone();
    bad["duet_billing"] = json!("mystery");
    assert!(parse_check_report(&bad).is_err());
}

#[test]
fn connector_spec_shape() {
    let spec = connector_spec(
        "connector.example.com",
        &default_connector_tools(false),
        false,
    )
    .unwrap();
    assert_eq!(spec["openapi"], "3.0.3");
    assert_eq!(
        spec["servers"],
        json!([{"url": "https://connector.example.com"}])
    );
    assert_eq!(
        spec["components"]["securitySchemes"]["worker_key"],
        json!({"type": "http", "scheme": "bearer"})
    );
    assert!(spec["paths"].get("/work/reserve").is_some());
    assert!(spec["paths"].get("/work/skill_read").is_none());
    let reserve = &spec["paths"]["/work/reserve"]["post"];
    assert_eq!(
        reserve["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
            ["available"]["type"],
        "boolean"
    );
    assert_eq!(
        reserve["responses"]["200"]["content"]["application/json"]["schema"]
            ["additionalProperties"],
        false
    );
    // empty required lists are dropped, as in config
    assert!(
        reserve["requestBody"]["content"]["application/json"]["schema"]
            .get("required")
            .is_none()
    );
    let receive = &spec["paths"]["/work/receive"]["post"];
    assert_eq!(
        receive["requestBody"]["content"]["application/json"]["schema"]["required"],
        json!(["id", "ticket"])
    );
    let skilled = connector_spec(
        "connector.example.com",
        &default_connector_tools(true),
        true,
    )
    .unwrap();
    assert!(skilled["paths"].get("/work/skill_read").is_some());
    assert!(connector_spec("http://x", &[], false).is_err());
}

#[test]
fn profiled_connect_includes_skill_read_and_keeps_profile_on_disconnect() {
    let tmp = TempHome::new("profiled");
    let home = tmp.home("state");
    let root = tmp.home("skills");
    let prog = root.join("programming");
    std::fs::create_dir_all(&prog).unwrap();
    std::fs::write(
        prog.join("SKILL.md"),
        "---\nname: programming\ndescription: Strict.\n---\n# programming\n",
    )
    .unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut data = serde_json::json!({
        "version": 3,
        "model": "known-model",
        "preset": "known",
        "superkit": {"path": "/nonexistent/kit", "commit": null},
        "roots": [{"path": root.display().to_string(), "as": root.display().to_string(),
                    "id": folder_identity_value(folder_identity(&root).unwrap())}],
        "skills": {"programming": {"dir": prog.display().to_string(),
                    "id": folder_identity_value(folder_identity(&prog).unwrap()),
                    "listed": true}},
        "decisions": [], "decisions_missing": [], "built_at": 1, "text": "profile",
    });
    let sha = profile_digest(&data);
    data["sha256"] = json!(sha);
    let profile_path = home.join("omp-profile.json");
    std::fs::write(&profile_path, serde_json::to_string(&data).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut p = params(home.clone(), Some("example.org"));
    p.profiled = true; // tools deliberately the non-profiled defaults
    let conn = connect(&p).unwrap();
    let spec = read_json(&conn.spec_path);
    assert!(spec["paths"].get("/work/skill_read").is_some());
    assert_eq!(spec["info"]["description"], json!(OMP_GUIDE));

    disconnect(&home).unwrap();
    assert!(
        profile_path.exists(),
        "stored profile is not a connect artifact"
    );
    assert!(!home.join("omp.json").exists());
}

#[test]
fn fragment_update_missing_file_is_change_without_previous() {
    let tmp = TempHome::new("frag");
    let path = tmp.home("nope.json");
    let mut data = json!({"a": 1});
    let (changed, previous) = fragment_update(&path, &mut data, false, &[]).unwrap();
    assert!(changed && previous.is_none());
    publish(&path, &data, None).unwrap();
    #[cfg(unix)]
    assert_eq!(mode_of(&path), 0o600);
    // second publish with stale previous must refuse
    let stale = b"stale".to_vec();
    assert!(publish(&path, &json!({"a": 2}), Some(&stale)).is_err());
    assert_eq!(read_json(&path), json!({"a": 1}));
}

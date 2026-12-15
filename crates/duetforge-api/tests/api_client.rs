//! Parity tests for ApiClient against a scripted fake HttpExecutor
//! (wiremock-free: trait + fake). Spec shapes from api / client.

use duetforge_api::client::{HttpExecutor, HttpRequest, HttpResponse, MAX_WIRE_BYTES};
use duetforge_api::session::{SessionStore, StorageState, StoredCookie};
use duetforge_api::{ApiClient, ApiConfig, ApiError, DuetTransport};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct FakeInner {
    responses: Mutex<VecDeque<Result<HttpResponse, String>>>,
    fallback: Mutex<Option<HttpResponse>>,
    requests: Mutex<Vec<HttpRequest>>,
}

#[derive(Clone, Default)]
struct FakeExecutor {
    inner: Arc<FakeInner>,
}

impl FakeExecutor {
    fn new(responses: Vec<Result<HttpResponse, String>>) -> Self {
        Self {
            inner: Arc::new(FakeInner {
                responses: Mutex::new(responses.into()),
                fallback: Mutex::new(None),
                requests: Mutex::new(Vec::new()),
            }),
        }
    }
    fn with_fallback(resp: HttpResponse) -> Self {
        let f = Self::new(vec![]);
        *f.inner.fallback.lock().unwrap() = Some(resp);
        f
    }
    fn requests(&self) -> Vec<HttpRequest> {
        self.inner.requests.lock().unwrap().clone()
    }
}

impl HttpExecutor for FakeExecutor {
    async fn execute(&self, req: HttpRequest) -> Result<HttpResponse, String> {
        self.inner.requests.lock().unwrap().push(req);
        if let Some(r) = self.inner.responses.lock().unwrap().pop_front() {
            return r;
        }
        if let Some(f) = self.inner.fallback.lock().unwrap().clone() {
            return Ok(f);
        }
        Err("unexpected request".to_string())
    }
}

static SEQ: AtomicU32 = AtomicU32::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "duetforge-api-test-{}-{tag}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ok_json(status: u16, body: Value) -> Result<HttpResponse, String> {
    Ok(HttpResponse {
        status,
        body: body.to_string().into_bytes(),
    })
}

fn ok_raw(status: u16, body: impl Into<Vec<u8>>) -> Result<HttpResponse, String> {
    Ok(HttpResponse {
        status,
        body: body.into(),
    })
}

fn session_with_key(dir: &std::path::Path) -> SessionStore {
    let store = SessionStore::new(dir.join("session.json"));
    store
        .write(&StorageState {
            cookies: vec![StoredCookie {
                name: "sessionKey".into(),
                value: "sekret-key".into(),
                domain: Some("claude.ai".into()),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
    store
}

fn client(
    tag: &str,
    responses: Vec<Result<HttpResponse, String>>,
) -> (ApiClient<FakeExecutor>, SessionStore, PathBuf) {
    let dir = tempdir(tag);
    let store = session_with_key(&dir);
    let cfg = ApiConfig::default().with_task_poll_ms(1);
    (
        ApiClient::new(cfg, store.clone(), FakeExecutor::new(responses)),
        store,
        dir,
    )
}

#[tokio::test]
async fn request_headers_url_and_ok_envelope() {
    let (c, _s, _d) = client("headers", vec![ok_json(200, json!({"n": 1}))]);
    let res = c.list_channels().await.unwrap();
    assert!(res.ok);
    assert_eq!(res.status, 200);
    assert_eq!(res.data, Some(json!({"n": 1})));
    assert_eq!(res.url, "https://claude.ai/api/duet/channels");
    let reqs = c.executor().requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.url, "https://claude.ai/api/duet/channels");
    assert_eq!(r.header("cookie"), Some("sessionKey=sekret-key"));
    assert_eq!(r.header("anthropic-client"), Some("claude-web"));
    assert_eq!(r.header("accept"), Some("application/json"));
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert!(r.header("user-agent").unwrap().contains("Chrome/140.0"));
    assert_eq!(r.header("origin"), Some("https://claude.ai"));
    assert_eq!(r.header("referer"), Some("https://claude.ai/duet"));
    assert!(r.body.is_none());
}

#[tokio::test]
async fn no_session_soft_fails_without_calling_executor() {
    let dir = tempdir("nosession");
    let store = SessionStore::new(dir.join("missing.json"));
    let c = ApiClient::new(ApiConfig::default(), store, FakeExecutor::new(vec![]));
    assert!(!c.is_authenticated());
    let res = c.list_channels().await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.status, 0);
    assert_eq!(
        res.error.as_deref(),
        Some("no session (run duet_login first)")
    );
    assert!(c.executor().requests().is_empty());
}

#[tokio::test]
async fn http_error_is_in_band_with_data_preserved() {
    let (c, _s, _d) = client("httperr", vec![ok_json(404, json!({"error": "nope"}))]);
    let res = c.list_channels().await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.status, 404);
    assert_eq!(
        res.error.as_deref(),
        Some("HTTP 404 from /api/duet/channels")
    );
    assert_eq!(res.data, Some(json!({"error": "nope"})));
}

#[tokio::test]
async fn non_json_and_empty_bodies_fall_back_to_text() {
    let (c, _s, _d) = client(
        "text",
        vec![ok_raw(200, b"hello".to_vec()), ok_raw(200, b"".to_vec())],
    );
    let r1 = c.list_channels().await.unwrap();
    assert_eq!(r1.data, Some(Value::String("hello".into())));
    let r2 = c.list_channels().await.unwrap();
    assert_eq!(r2.data, Some(Value::String(String::new())));
}

#[tokio::test]
async fn transport_error_soft_fails_status_zero() {
    let (c, _s, _d) = client("transport", vec![Err("connection refused".to_string())]);
    let res = c.list_channels().await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.status, 0);
    assert!(res.error.unwrap().contains("connection refused"));
}

#[tokio::test]
async fn response_wire_cap_boundary() {
    // Exactly at cap: valid JSON string body -> ok.
    let mut at_cap = Vec::with_capacity(MAX_WIRE_BYTES);
    at_cap.push(b'"');
    at_cap.extend(std::iter::repeat_n(b'a', MAX_WIRE_BYTES - 2));
    at_cap.push(b'"');
    assert_eq!(at_cap.len(), MAX_WIRE_BYTES);
    let mut over = at_cap.clone();
    over.push(b'a');
    let (c, _s, _d) = client("cap", vec![ok_raw(200, at_cap), ok_raw(200, over)]);
    let r1 = c.list_channels().await.unwrap();
    assert!(r1.ok, "at-cap body must pass: {:?}", r1.error);
    let r2 = c.list_channels().await.unwrap();
    assert!(!r2.ok);
    assert_eq!(r2.status, 0);
    assert!(r2.error.unwrap().contains("exceeds"));
}

#[tokio::test]
async fn organization_id_uuid_preferred_persisted_and_cached() {
    let (c, store, _d) = client(
        "org",
        vec![ok_json(200, json!([{"id": "wrong", "uuid": "org-uuid"}]))],
    );
    assert_eq!(c.organization_id().await.as_deref(), Some("org-uuid"));
    assert_eq!(store.org_id().as_deref(), Some("org-uuid"));
    // Second call: cached in session file, no further request.
    assert_eq!(c.organization_id().await.as_deref(), Some("org-uuid"));
    assert_eq!(c.executor().requests().len(), 1);
    assert_eq!(
        c.executor().requests()[0].url,
        "https://claude.ai/api/organizations"
    );
}

#[tokio::test]
async fn organization_id_falls_back_to_id_and_cached_file_short_circuits() {
    let (c, _s, _d) = client("orgid", vec![ok_json(200, json!([{"id": "only-id"}]))]);
    assert_eq!(c.organization_id().await.as_deref(), Some("only-id"));

    let dir = tempdir("orgcached");
    let store = session_with_key(&dir);
    store.set_org_id("preset-org").unwrap();
    let c2 = ApiClient::new(ApiConfig::default(), store, FakeExecutor::new(vec![]));
    assert_eq!(c2.organization_id().await.as_deref(), Some("preset-org"));
    assert!(c2.executor().requests().is_empty());
}

#[tokio::test]
async fn status_shape_matches_api_driver() {
    let dir = tempdir("status");
    let store = session_with_key(&dir);
    store.set_org_id("org-9").unwrap();
    let c = ApiClient::new(
        ApiConfig::default(),
        store,
        FakeExecutor::new(vec![ok_json(200, json!({"email": "a@b.c"}))]),
    );
    let res = c.status().await.unwrap();
    assert!(res.ok);
    assert_eq!(res.status, 200);
    let data = res.data.unwrap();
    assert_eq!(data["authenticated"], json!(true));
    assert_eq!(data["orgId"], json!("org-9"));
    assert_eq!(data["account"]["email"], json!("a@b.c"));
    assert_eq!(
        c.executor().requests()[0].url,
        "https://claude.ai/api/account"
    );
}

#[tokio::test]
async fn send_message_default_channel_body_and_explicit_channel() {
    let (c, _s, _d) = client(
        "send",
        vec![ok_json(200, json!({})), ok_json(200, json!({}))],
    );
    c.send_message(None, "hi there").await.unwrap();
    c.send_message(Some("chan_7"), "second").await.unwrap();
    let reqs = c.executor().requests();
    assert_eq!(
        reqs[0].url,
        "https://claude.ai/api/duet/channels/default/messages"
    );
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(
        reqs[0].body_json(),
        Some(json!({"message": "hi there", "prompt": "hi there"}))
    );
    assert_eq!(
        reqs[1].url,
        "https://claude.ai/api/duet/channels/chan_7/messages"
    );
    // Empty channel id behaves like None (TS truthiness).
    let (c2, _s2, _d2) = client("sendempty", vec![ok_json(200, json!({}))]);
    c2.send_message(Some(""), "x").await.unwrap();
    assert!(c2.executor().requests()[0]
        .url
        .ends_with("/channels/default/messages"));
}

#[tokio::test]
async fn send_message_prompt_validation_client_py_parity() {
    let (c, _s, _d) = client("promptval", vec![ok_json(200, json!({}))]);
    // Exactly 32768 bytes: accepted.
    let at_limit = "a".repeat(duetforge_api::MAX_PROMPT_BYTES);
    assert!(c.send_message(None, &at_limit).await.unwrap().ok);
    // 32769 bytes: InputTooLarge, no request issued.
    let over = "a".repeat(duetforge_api::MAX_PROMPT_BYTES + 1);
    let before = c.executor().requests().len();
    let err = c.send_message(None, &over).await.unwrap_err();
    assert!(matches!(
        err,
        ApiError::Forge(duetforge_core::ForgeError::InputTooLarge {
            limit: 32768,
            got: 32769
        })
    ));
    assert_eq!(c.executor().requests().len(), before);
    // Whitespace-only and NUL-containing: invalid, no request.
    for bad in ["   ", "has\0nul"] {
        let err = c.send_message(None, bad).await.unwrap_err();
        assert!(
            matches!(err, ApiError::Invalid(_)),
            "bad={bad:?} err={err:?}"
        );
        assert_eq!(err.http_status(), 400);
    }
    assert_eq!(c.executor().requests().len(), before);
}

#[tokio::test]
async fn create_channel_omits_undefined_objective() {
    let (c, _s, _d) = client(
        "createchan",
        vec![
            ok_json(201, json!({"id": "c1"})),
            ok_json(201, json!({"id": "c2"})),
        ],
    );
    let r1 = c.create_channel("general", None).await.unwrap();
    assert!(r1.ok);
    assert_eq!(r1.status, 201);
    c.create_channel("work", Some("ship it")).await.unwrap();
    let reqs = c.executor().requests();
    assert_eq!(reqs[0].body_json(), Some(json!({"name": "general"})));
    assert_eq!(
        reqs[1].body_json(),
        Some(json!({"name": "work", "objective": "ship it"}))
    );
}

#[tokio::test]
async fn read_thread_paths_preserve_ts_quirk() {
    let (c, _s, _d) = client(
        "readthread",
        vec![ok_json(200, json!([])), ok_json(200, json!([]))],
    );
    c.read_thread(Some("c 1"), 5).await.unwrap();
    c.read_thread(None, 20).await.unwrap();
    let reqs = c.executor().requests();
    assert_eq!(
        reqs[0].url,
        "https://claude.ai/api/duet/channels/c%201/messages?limit=5"
    );
    assert_eq!(reqs[1].url, "https://claude.ai/api/duet/channels?limit=20");
}

#[tokio::test]
async fn tasks_search_brief_connectors_preferences_paths() {
    let (c, _s, _d) = client(
        "paths",
        vec![
            ok_json(200, json!([])),
            ok_json(200, json!([])),
            ok_json(200, json!([])),
            ok_json(200, json!({})),
            ok_json(200, json!({})),
            ok_json(200, json!([])),
            ok_json(200, json!({})),
        ],
    );
    c.list_tasks(Some("in progress")).await.unwrap();
    c.list_tasks(None).await.unwrap();
    c.get_task("t/1").await.unwrap();
    c.search_history("hello world", 3).await.unwrap();
    c.get_brief(Some("2026-01-02")).await.unwrap();
    c.list_connectors().await.unwrap();
    c.list_approvals().await.unwrap();
    let all_reqs = c.executor().requests();
    let urls: Vec<&str> = all_reqs.iter().map(|r| r.url.as_str()).collect();
    assert!(
        urls[0].ends_with("/api/duet/tasks?status=in%20progress"),
        "{urls:?}"
    );
    assert!(urls[1].ends_with("/api/duet/tasks"), "{urls:?}");
    assert!(urls[2].ends_with("/api/duet/tasks/t%2F1"), "{urls:?}");
    assert!(
        urls[3].ends_with("/api/duet/search?q=hello%20world&limit=3"),
        "{urls:?}"
    );
    assert!(
        urls[4].ends_with("/api/duet/brief?date=2026-01-02"),
        "{urls:?}"
    );
    assert!(urls[5].ends_with("/api/duet/connectors"), "{urls:?}");
    assert!(urls[6].ends_with("/api/duet/approvals"), "{urls:?}");
}

#[tokio::test]
async fn respond_approval_and_preferences_bodies() {
    let (c, _s, _d) = client(
        "approval",
        vec![
            ok_json(200, json!({})),
            ok_json(200, json!({})),
            ok_json(200, json!({})),
        ],
    );
    c.respond_to_approval("a1", true, None).await.unwrap();
    c.respond_to_approval("a2", false, Some("not now"))
        .await
        .unwrap();
    c.set_preferences(&json!({"theme": "dark"})).await.unwrap();
    let reqs = c.executor().requests();
    assert_eq!(
        reqs[0].body_json(),
        Some(json!({"decision": "approve", "action": "approved"}))
    );
    assert_eq!(
        reqs[1].body_json(),
        Some(json!({"decision": "reject", "action": "rejected", "note": "not now"}))
    );
    assert_eq!(reqs[2].method, "PATCH");
    assert!(reqs[2].url.ends_with("/api/duet/preferences"));
    assert_eq!(reqs[2].body_json(), Some(json!({"theme": "dark"})));
    // Non-object preferences rejected pre-flight.
    let err = c.set_preferences(&json!([1, 2])).await.unwrap_err();
    assert!(matches!(err, ApiError::Invalid(_)));
    assert_eq!(c.executor().requests().len(), 3);
}

#[tokio::test]
async fn wait_for_task_terminal_then_timeout_zero_and_http_abort() {
    let (c, _s, _d) = client(
        "waitterm",
        vec![
            ok_json(200, json!({"id": "t1", "state": "running"})),
            ok_json(200, json!({"id": "t1", "state": "done"})),
        ],
    );
    let res = c.wait_for_task("t1", 5).await.unwrap();
    assert!(res.ok);
    let data = res.data.unwrap();
    assert_eq!(data["finished"], json!(true));
    assert_eq!(data["status"], json!("done"));
    assert_eq!(data["id"], json!("t1"));
    assert_eq!(c.executor().requests().len(), 2);

    // timeout_secs = 0: TS loop body never runs.
    let (c2, _s2, _d2) = client("waitzero", vec![]);
    let res = c2.wait_for_task("t9", 0).await.unwrap();
    assert!(!res.ok);
    assert!(res.error.unwrap().contains("timed out after 0s"));
    assert!(c2.executor().requests().is_empty());

    // Failed fetch aborts with that result (api-mode wrap).
    let (c3, _s3, _d3) = client("waitabort", vec![ok_json(503, json!({"e": 1}))]);
    let res = c3.wait_for_task("t3", 5).await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.status, 503);
    assert_eq!(c3.executor().requests().len(), 1);
}

#[tokio::test]
async fn wait_for_task_running_until_deadline() {
    let dir = tempdir("waitrun");
    let store = session_with_key(&dir);
    let exec =
        FakeExecutor::with_fallback(ok_json(200, json!({"id": "t", "status": "running"})).unwrap());
    let c = ApiClient::new(ApiConfig::default().with_task_poll_ms(5), store, exec);
    let res = c.wait_for_task("t", 1).await.unwrap();
    assert!(!res.ok);
    let data = res.data.unwrap();
    assert_eq!(data["finished"], json!(false));
    assert_eq!(data["status"], json!("running"));
    assert!(res.error.unwrap().contains("timed out after 1s"));
    assert!(c.executor().requests().len() > 3);
}

#[tokio::test]
async fn probe_and_link_status() {
    let dir = tempdir("link");
    let store = session_with_key(&dir);
    let c = ApiClient::new(
        ApiConfig::default(),
        store,
        FakeExecutor::new(vec![ok_json(200, json!({"id": "me"}))]),
    );
    c.link_tracker().observe(
        "default",
        "report",
        &json!({"state": "completed", "replay": false}),
    );
    let link = c.link_status().await.unwrap();
    assert_eq!(link.transport, "api");
    assert!(link.authenticated);
    assert_eq!(link.http_status, 200);
    assert!(link.worker_seen_at.is_some());
    assert_eq!(link.reply_seen_at, link.worker_seen_at);
    let probe = c.probe("/api/duet/channels").await;
    // No scripted response left: transport soft-fail surfaces as status 0.
    let probe = probe.unwrap();
    assert_eq!(probe.status, 0);
    assert!(!probe.ok);
}

#[tokio::test]
async fn config_from_core_strips_api_duet_suffix() {
    let mut cfg = duetforge_core::Config::load();
    cfg.duet_api_base = "https://claude.ai/api/duet".into();
    let api_cfg = ApiConfig::from_core_config(&cfg);
    assert_eq!(api_cfg.base_url, "https://claude.ai");
    cfg.duet_api_base = "https://example.test/".into();
    assert_eq!(
        ApiConfig::from_core_config(&cfg).base_url,
        "https://example.test"
    );
    cfg.duet_api_base = "/api/duet".into();
    assert_eq!(
        ApiConfig::from_core_config(&cfg).base_url,
        "https://claude.ai"
    );
}

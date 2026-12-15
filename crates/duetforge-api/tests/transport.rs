//! Parity tests for the DuetTransport trait surface: wait_for_task loop
//! (driver), BrowserTransport pending behaviour, AnyTransport dispatch,
//! and LinkStatusTracker (duetomation server ConnectionStatus).

use duetforge_api::client::{ApiClient, ApiConfig, ReqwestExecutor};
use duetforge_api::session::{SessionStore, StorageState, StoredCookie};
use duetforge_api::transport::LinkStatusTracker;
use duetforge_api::{AnyTransport, ApiError, ApiResult, BrowserTransport, DuetTransport};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "duetforge-api-transport-{}-{tag}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn store_with_key(dir: &std::path::Path) -> SessionStore {
    let store = SessionStore::new(dir.join("session.json"));
    store
        .write(&StorageState {
            cookies: vec![StoredCookie {
                name: "sessionKey".into(),
                value: "k".into(),
                domain: Some("claude.ai".into()),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
    store
}

/// Scripted fake transport: `get_task` pops queued results (last one
/// repeats), every other op returns a benign ok envelope.
struct FakeTransport {
    script: Mutex<VecDeque<ApiResult<Value>>>,
    last: Mutex<Option<ApiResult<Value>>>,
    calls: Arc<Mutex<usize>>,
    poll_ms: u64,
    authenticated: bool,
}

impl FakeTransport {
    fn new(script: Vec<ApiResult<Value>>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            last: Mutex::new(None),
            calls: Arc::new(Mutex::new(0)),
            poll_ms: 1,
            authenticated: true,
        }
    }
    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

fn ok_result(data: Value) -> ApiResult<Value> {
    ApiResult {
        ok: true,
        status: 200,
        url: "fake:///task".to_string(),
        error: None,
        data: Some(data),
    }
}

fn benign() -> Result<ApiResult<Value>, ApiError> {
    Ok(ok_result(json!({})))
}

impl DuetTransport for FakeTransport {
    fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    fn task_poll_ms(&self) -> u64 {
        self.poll_ms
    }

    async fn status(&self) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn link_status(&self) -> Result<duetforge_api::LinkStatus, ApiError> {
        Ok(duetforge_api::LinkStatus {
            transport: "fake".to_string(),
            authenticated: self.authenticated,
            http_status: 200,
            url: String::new(),
            worker_seen_at: None,
            reply_seen_at: None,
        })
    }

    async fn probe(&self, path: &str) -> Result<duetforge_api::ProbeResult, ApiError> {
        Ok(duetforge_api::ProbeResult {
            path: path.to_string(),
            status: 200,
            ok: true,
        })
    }

    async fn list_channels(&self) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn create_channel(
        &self,
        _n: &str,
        _o: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn send_message(&self, _c: Option<&str>, _m: &str) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn read_thread(&self, _c: Option<&str>, _l: u32) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn search_history(&self, _q: &str, _l: u32) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn list_tasks(&self, _s: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn get_task(&self, _id: &str) -> Result<ApiResult<Value>, ApiError> {
        *self.calls.lock().unwrap() += 1;
        if let Some(r) = self.script.lock().unwrap().pop_front() {
            *self.last.lock().unwrap() = Some(r.clone());
            return Ok(r);
        }
        Ok(self
            .last
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| ok_result(json!({"status": "running"}))))
    }

    async fn list_approvals(&self) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn respond_to_approval(
        &self,
        _id: &str,
        _a: bool,
        _n: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn get_brief(&self, _d: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn list_connectors(&self) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }

    async fn set_preferences(&self, _p: &Value) -> Result<ApiResult<Value>, ApiError> {
        benign()
    }
}

#[tokio::test]
async fn wait_for_task_all_terminal_statuses() {
    for terminal in [
        "done",
        "completed",
        "complete",
        "failed",
        "error",
        "cancelled",
        "canceled",
    ] {
        let fake = FakeTransport::new(vec![
            ok_result(json!({"status": "running"})),
            ok_result(json!({"state": terminal.to_uppercase()})),
        ]);
        let res = fake.wait_for_task("t1", 5).await.unwrap();
        assert!(res.ok, "{terminal}");
        assert_eq!(res.data.unwrap()["status"], json!(terminal), "{terminal}");
        assert_eq!(fake.calls(), 2, "{terminal}");
    }
}

#[tokio::test]
async fn wait_for_task_non_terminal_keeps_polling() {
    let fake = FakeTransport::new(vec![
        ok_result(json!({"status": "pending"})),
        ok_result(json!({"state": "queued"})),
        ok_result(json!({"status": "unknown"})),
        ok_result(json!({"status": "done"})),
    ]);
    let res = fake.wait_for_task("t", 5).await.unwrap();
    assert!(res.ok);
    assert_eq!(fake.calls(), 4);
}

#[tokio::test]
async fn wait_for_task_timeout_zero_never_fetches() {
    let fake = FakeTransport::new(vec![ok_result(json!({"status": "done"}))]);
    let res = fake.wait_for_task("t", 0).await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.data.unwrap()["status"], json!("unknown"));
    assert!(res.error.unwrap().contains("timed out after 0s"));
    assert_eq!(fake.calls(), 0);
}

#[tokio::test]
async fn wait_for_task_timeout_running_payload_shape() {
    let mut fake = FakeTransport::new(vec![]);
    fake.poll_ms = 5;
    let res = fake.wait_for_task("task-9", 1).await.unwrap();
    assert!(!res.ok);
    let data = res.data.unwrap();
    assert_eq!(data["id"], json!("task-9"));
    assert_eq!(data["status"], json!("running"));
    assert_eq!(data["finished"], json!(false));
    assert!(fake.calls() > 3);
}

#[tokio::test]
async fn wait_for_task_aborts_on_first_http_failure() {
    let fake = FakeTransport::new(vec![ApiResult::fail(
        503,
        "fake:///task",
        "HTTP 503 from /api/duet/tasks/t",
        Some(json!({"e": 1})),
    )]);
    let res = fake.wait_for_task("t", 5).await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.status, 503);
    assert_eq!(fake.calls(), 1);
}

#[tokio::test]
async fn browser_transport_is_pending_everywhere() {
    let dir = tempdir("browser");
    let store = store_with_key(&dir);
    let b = BrowserTransport::new(store);
    assert!(b.is_authenticated());

    let res = b.list_channels().await.unwrap();
    assert!(!res.ok);
    assert_eq!(res.status, 0);
    assert!(res.error.unwrap().contains("browser transport pending"));

    let res = b.send_message(Some("c1"), "hi").await.unwrap();
    assert!(res.url.ends_with("/channels/c1/messages"), "{}", res.url);

    let res = b.get_task("t 1").await.unwrap();
    assert!(res.url.ends_with("/api/duet/tasks/t%201"), "{}", res.url);

    let link = b.link_status().await.unwrap();
    assert_eq!(link.transport, "browser");
    assert!(link.authenticated);
    assert_eq!(link.http_status, 0);

    // wait_for_task aborts immediately on the pending get_task failure.
    let res = b.wait_for_task("t", 5).await.unwrap();
    assert!(!res.ok);
    assert!(res.error.unwrap().contains("pending"));

    let status = b.status().await.unwrap();
    assert_eq!(status.data.unwrap()["pending"], json!(true));
}

#[tokio::test]
async fn browser_transport_unauthenticated_without_session_key() {
    let dir = tempdir("browser2");
    let b = BrowserTransport::new(SessionStore::new(dir.join("session.json")));
    assert!(!b.is_authenticated());
    assert!(!b.link_status().await.unwrap().authenticated);
}

#[tokio::test]
async fn any_transport_dispatches_by_variant() {
    // Browser variant holding the fake: wait_for_task goes through trait.
    let fake = FakeTransport::new(vec![ok_result(json!({"status": "completed"}))]);
    let t: AnyTransport<ReqwestExecutor, FakeTransport> = AnyTransport::Browser(fake);
    assert_eq!(t.mode(), "browser");
    assert!(t.is_authenticated());
    assert!(t.browser().is_some());
    assert!(t.api().is_none());
    let res = t.wait_for_task("x", 5).await.unwrap();
    assert!(res.ok);
    assert_eq!(res.data.unwrap()["status"], json!("completed"));

    // API variant: construction only (no network calls here).
    let dir = tempdir("anyapi");
    let store = store_with_key(&dir);
    let client = ApiClient::new(
        ApiConfig::default(),
        store,
        ReqwestExecutor::new(std::time::Duration::from_secs(5)).unwrap(),
    );
    let t2: AnyTransport<ReqwestExecutor, FakeTransport> = AnyTransport::Api(client);
    assert_eq!(t2.mode(), "api");
    assert!(t2.is_authenticated());
    assert!(t2.api().is_some());
    assert_eq!(t2.task_poll_ms(), 2000);
}

#[test]
fn link_tracker_matches_connection_status_semantics() {
    let now = Arc::new(Mutex::new(1_800_000_000i64));
    let clock_now = now.clone();
    let tracker = LinkStatusTracker::with_clock(move || *clock_now.lock().unwrap());

    let snap = tracker.snapshot("connector", None);
    assert_eq!(snap.worker_seen_at, None);
    assert_eq!(snap.reply_seen_at, None);

    // Authenticated contact stamps worker_seen only.
    tracker.observe("default", "reserve", &json!({}));
    let snap = tracker.snapshot("connector", None);
    assert_eq!(snap.worker_seen_at, Some(1_800_000_000));
    assert_eq!(snap.reply_seen_at, None);

    // Failed outcome report: worker stamped, reply not.
    *now.lock().unwrap() += 5;
    tracker.observe("default", "report", &json!({"state": "failed"}));
    let snap = tracker.snapshot("connector", None);
    assert_eq!(snap.worker_seen_at, Some(1_800_000_005));
    assert_eq!(snap.reply_seen_at, None);

    // Completed non-replay report stamps reply.
    *now.lock().unwrap() += 1;
    tracker.observe(
        "default",
        "report",
        &json!({"state": "completed", "replay": false}),
    );
    let snap = tracker.snapshot("connector", None);
    assert_eq!(snap.reply_seen_at, Some(1_800_000_006));

    // Replay of the same completion does not move reply_seen_at.
    *now.lock().unwrap() += 7;
    tracker.observe(
        "default",
        "report",
        &json!({"state": "completed", "replay": true}),
    );
    let snap = tracker.snapshot("connector", None);
    assert_eq!(snap.worker_seen_at, Some(1_800_000_013));
    assert_eq!(snap.reply_seen_at, Some(1_800_000_006));
}

#[test]
fn link_tracker_eligible_filter() {
    let now = Arc::new(Mutex::new(10i64));
    let clock_now = now.clone();
    let tracker = LinkStatusTracker::with_clock(move || *clock_now.lock().unwrap());
    tracker.observe("a", "reserve", &json!({}));
    *now.lock().unwrap() = 20;
    tracker.observe("b", "reserve", &json!({}));

    let eligible: HashSet<String> = ["a".to_string()].into_iter().collect();
    assert_eq!(
        tracker
            .snapshot("connector", Some(&eligible))
            .worker_seen_at,
        Some(10)
    );
    assert_eq!(tracker.snapshot("connector", None).worker_seen_at, Some(20));
    let empty: HashSet<String> = HashSet::new();
    assert_eq!(
        tracker.snapshot("connector", Some(&empty)).worker_seen_at,
        None
    );
}

//! Mock driver: canned `PageSession` + `BrowserDriver` for offline tests.
//!
//! The mock implements the *real* turn engine (`run_ask`/`run_status`)
//! over scripted page state, so receipt/replay/uncertain semantics are
//! exercised exactly as in the CDP driver. Failure injection covers the
//! ask fence (click_started), login/quota facts, draft-present, and
//! transient read failures for queue retry tests.

use crate::driver::*;
use crate::error::{BrowserError, Result};
use crate::receipts::Receipts;
use crate::session::{Cookie, SessionStore, StorageState};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct MockState {
    pub calls: Vec<String>,
    pub facts: PageFacts,
    pub duet_items_base: Vec<DuetItem>,
    /// Assistant text appended after a successful click.
    pub duet_answer: String,
    pub muse_answer: String,
    pub compose_ok: bool,
    pub send_click_ok: bool,
    pub start_watch_ok: bool,
    pub duet_working: Option<bool>,
    pub fail_next_screenshot: bool,
    pub fail_next_dump: bool,
    pub login_wall: bool,
    pub login_ok: bool,
    pub page_url: String,
    pub screenshot_data: Vec<u8>,
    pub channels: Vec<ChannelInfo>,
    pub messages: Vec<MessageInfo>,
    pub tasks: Vec<TaskInfo>,
    pub approvals: Vec<ApprovalInfo>,
    pub connectors: Vec<ConnectorInfo>,
    pub brief: String,
    pub dump: PageDump,
    pub cookies: Vec<Cookie>,
    pub ask_delay_ms: u64,
    pub start_failures: Vec<String>,
    // scripted session progress
    pub compose_prompt: Option<String>,
    pub sent: bool,
    /// Turns completed/clicked so far (unique mock message ids per turn).
    pub turn: u32,
    pub thread_path: String,
}

impl Default for MockState {
    fn default() -> Self {
        MockState {
            calls: Vec::new(),
            facts: PageFacts {
                href: "https://claude.ai/duet/chan_12345678".to_string(),
                ready: true,
                composer: true,
                ..Default::default()
            },
            duet_items_base: vec![DuetItem {
                id: "m1".into(),
                at: "2026-01-01T00:00:00Z".into(),
                role: "owner".into(),
                text: "earlier question".into(),
            }],
            duet_answer: "mock answer".into(),
            muse_answer: "mock muse answer".into(),
            compose_ok: true,
            send_click_ok: true,
            start_watch_ok: true,
            duet_working: Some(false),
            fail_next_screenshot: false,
            fail_next_dump: false,
            login_wall: false,
            login_ok: true,
            page_url: "https://claude.ai/duet/chan_12345678".to_string(),
            screenshot_data: vec![0x89, b'P', b'N', b'G'],
            channels: vec![ChannelInfo {
                id: "chan_12345678".into(),
                name: "general".into(),
                href: Some("/duet/channel/chan_12345678".into()),
            }],
            messages: vec![MessageInfo {
                index: 0,
                role: "user".into(),
                text: "hi".into(),
            }],
            tasks: vec![TaskInfo {
                id: "t1".into(),
                title: "demo task".into(),
                status: "done".into(),
                href: None,
                updated: None,
                detail: None,
            }],
            approvals: Vec::new(),
            connectors: vec![ConnectorInfo {
                name: "mail".into(),
                status: "connected".into(),
            }],
            brief: "morning brief fixture".into(),
            dump: PageDump {
                url: "https://claude.ai/duet/chan_12345678".into(),
                title: "Duet".into(),
                ..Default::default()
            },
            cookies: vec![Cookie {
                name: "sessionKey".into(),
                value: "mock-session-key".into(),
                domain: Some("claude.ai".into()),
                path: Some("/".into()),
                expires: Some(-1.0),
                http_only: Some(true),
                secure: Some(true),
                same_site: Some("Lax".into()),
            }],
            ask_delay_ms: 0,
            start_failures: Vec::new(),
            compose_prompt: None,
            sent: false,
            turn: 0,
            thread_path: "/thread/abc123".into(),
        }
    }
}

pub struct MockDriver {
    cfg: DriverConfig,
    receipts: Receipts,
    state: Mutex<MockState>,
    busy: AtomicBool,
    closed: AtomicBool,
    last_code: Mutex<String>,
    active_asks: Mutex<usize>,
    max_active_asks: Mutex<usize>,
}

impl MockDriver {
    pub fn new(cfg: DriverConfig) -> Self {
        let receipts = Receipts::new(cfg.receipts_dir.clone(), cfg.provider.canonical());
        MockDriver {
            cfg,
            receipts,
            state: Mutex::new(MockState::default()),
            busy: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            last_code: Mutex::new("browser_starting".to_string()),
            active_asks: Mutex::new(0),
            max_active_asks: Mutex::new(0),
        }
    }

    /// Healthy duet driver bound to `chan_12345678`, stable window 0.
    pub fn healthy_duet(cfg: DriverConfig) -> Self {
        let mut cfg = cfg;
        cfg.provider = Provider::Duetomation;
        cfg.channel = Some("chan_12345678".to_string());
        cfg.stable_ms = 0;
        MockDriver::new(cfg)
    }

    pub fn with_state(cfg: DriverConfig, state: MockState) -> Self {
        let d = MockDriver::new(cfg);
        *d.state.lock().unwrap() = state;
        d
    }

    pub fn mutate(&self, f: impl FnOnce(&mut MockState)) {
        let mut s = self.state.lock().unwrap();
        f(&mut s);
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn call_count(&self, name: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| *c == name)
            .count()
    }

    pub fn max_concurrent_asks(&self) -> usize {
        *self.max_active_asks.lock().unwrap()
    }

    pub fn cfg(&self) -> &DriverConfig {
        &self.cfg
    }

    fn record(&self, call: &str) {
        self.state.lock().unwrap().calls.push(call.to_string());
    }

    fn set_code(&self, code: &str) {
        *self.last_code.lock().unwrap() = code.to_string();
    }
}

#[async_trait::async_trait]
impl PageSession for MockDriver {
    fn provider(&self) -> Provider {
        self.cfg.provider
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn facts_raw(&self) -> Result<PageFacts> {
        self.record("facts");
        let s = self.state.lock().unwrap();
        let mut facts = s.facts.clone();
        if facts.href.is_empty() {
            facts.href = s.page_url.clone();
        }
        Ok(facts)
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        self.record("navigate");
        let mut s = self.state.lock().unwrap();
        if url.contains("/thread/new") {
            s.sent = false;
        }
        s.page_url = url.to_string();
        s.facts.href = url.to_string();
        Ok(())
    }

    async fn eval_fn(&self, kind: EvalKind, arg: Value) -> Result<Value> {
        match kind {
            EvalKind::Compose => {
                self.record("compose");
                let mut s = self.state.lock().unwrap();
                s.sent = false;
                s.compose_prompt = arg
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .map(|p| p.to_string());
                if s.compose_ok {
                    Ok(json!({"ok": true}))
                } else {
                    Ok(json!({"ok": false, "code": "browser_composer_missing"}))
                }
            }
            EvalKind::SendReady => {
                let click = arg.get("click").and_then(|v| v.as_bool()).unwrap_or(false);
                let prompt = arg
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mut s = self.state.lock().unwrap();
                if click {
                    s.calls.push("send_click".to_string());
                    if s.send_click_ok {
                        s.sent = true;
                        s.turn += 1;
                        Ok(Value::Bool(true))
                    } else {
                        Ok(Value::Bool(false))
                    }
                } else {
                    s.calls.push("send_ready".to_string());
                    Ok(Value::Bool(
                        s.compose_prompt.as_deref() == Some(prompt.as_str()),
                    ))
                }
            }
            EvalKind::StartDuetWatch => {
                self.record("start_duet_watch");
                Ok(json!({"ok": self.state.lock().unwrap().start_watch_ok}))
            }
            EvalKind::StartMuseWatch => {
                self.record("start_muse_watch");
                Ok(json!({"ok": self.state.lock().unwrap().start_watch_ok}))
            }
            EvalKind::ReadDuetWatch => {
                self.record("read_duet_watch");
                let s = self.state.lock().unwrap();
                if s.sent {
                    Ok(json!({"active": false, "connected": true, "closed": false,
                              "error": null, "sawGeneration": true, "ended": true, "armed": true}))
                } else {
                    Ok(json!({"active": true, "connected": true, "closed": false,
                              "error": null, "sawGeneration": false, "ended": false, "armed": true}))
                }
            }
            EvalKind::StopWatch => {
                self.record("stop_watch");
                Ok(Value::Null)
            }
            EvalKind::DuetSnapshot => {
                self.record("duet_snapshot");
                let s = self.state.lock().unwrap();
                let read_activity = arg
                    .get("readActivity")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mut items = s.duet_items_base.clone();
                if s.sent {
                    let prompt = s.compose_prompt.clone().unwrap_or_default();
                    items.push(DuetItem {
                        id: format!("m{}-owner", s.turn),
                        at: "2026-01-01T00:01:00Z".into(),
                        role: "owner".into(),
                        text: prompt,
                    });
                    items.push(DuetItem {
                        id: format!("m{}-assistant", s.turn),
                        at: "2026-01-01T00:02:00Z".into(),
                        role: "assistant".into(),
                        text: s.duet_answer.clone(),
                    });
                }
                let working = if read_activity { s.duet_working } else { None };
                Ok(json!({
                    "code": "ok",
                    "items": items,
                    "working": working,
                    "identity": {"organization": "org-mock", "owner": "owner-mock"},
                    "channel": arg.get("channel").cloned().unwrap_or(Value::Null),
                }))
            }
            EvalKind::MuseSnapshot => {
                self.record("muse_snapshot");
                let s = self.state.lock().unwrap();
                let sent = s.sent;
                let href = if sent {
                    format!("https://muse.ai{}", s.thread_path)
                } else {
                    "https://muse.ai/thread/new".to_string()
                };
                let (user_count, last_user, agent_count, text) = if sent {
                    (
                        1,
                        s.compose_prompt.clone().unwrap_or_default(),
                        1,
                        s.muse_answer.clone(),
                    )
                } else {
                    (0, String::new(), 0, String::new())
                };
                let watch = if sent {
                    json!({"sawGeneration": true, "ended": true, "armed": true})
                } else {
                    json!({"sawGeneration": false, "ended": false, "armed": true})
                };
                Ok(json!({
                    "href": href,
                    "userCount": user_count,
                    "lastUser": last_user,
                    "agentCount": agent_count,
                    "text": text,
                    "generating": false,
                    "approval": false,
                    "inputEmpty": true,
                    "watch": watch,
                }))
            }
        }
    }
}

#[async_trait::async_trait]
impl BrowserDriver for MockDriver {
    fn provider(&self) -> Provider {
        self.cfg.provider
    }
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
    fn last_code(&self) -> String {
        self.last_code.lock().unwrap().clone()
    }

    async fn start(&self) -> Result<()> {
        self.record("start");
        if self.closed.load(Ordering::SeqCst) {
            return Err(BrowserError::Closed);
        }
        {
            let mut s = self.state.lock().unwrap();
            if !s.start_failures.is_empty() {
                return Err(BrowserError::from_code(&s.start_failures.remove(0)));
            }
        }
        self.set_code("ready");
        Ok(())
    }

    async fn status(&self) -> Status {
        self.record("status");
        let s = run_status(
            self,
            &self.receipts,
            &self.cfg,
            self.closed.load(Ordering::SeqCst),
            self.is_busy(),
            false,
        )
        .await;
        self.set_code(&s.code);
        s
    }

    async fn ask(
        &self,
        job_id: &str,
        prompt: &str,
        timeout_secs: f64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> AskReply {
        if self.busy.swap(true, Ordering::SeqCst) {
            return AskReply::failed("browser_busy");
        }
        {
            let mut active = self.active_asks.lock().unwrap();
            *active += 1;
            let mut max = self.max_active_asks.lock().unwrap();
            *max = (*max).max(*active);
        }
        let delay = self.state.lock().unwrap().ask_delay_ms;
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let reply = run_ask(
            self,
            &self.receipts,
            &self.cfg,
            job_id,
            prompt,
            timeout_secs,
            cancelled,
        )
        .await;
        {
            let mut active = self.active_asks.lock().unwrap();
            *active = active.saturating_sub(1);
        }
        self.busy.store(false, Ordering::SeqCst);
        if let Some(code) = &reply.code {
            self.set_code(code);
        }
        reply
    }

    async fn facts(&self) -> Result<PageFacts> {
        self.facts_raw().await
    }

    async fn goto(&self, url: &str) -> Result<()> {
        self.navigate(url).await
    }

    async fn evaluate(&self, _expression: &str) -> Result<Value> {
        self.record("evaluate");
        Ok(Value::Null)
    }

    async fn screenshot(&self, _full_page: bool) -> Result<Vec<u8>> {
        self.record("screenshot");
        let mut s = self.state.lock().unwrap();
        if s.fail_next_screenshot {
            s.fail_next_screenshot = false;
            return Err(BrowserError::Disconnected);
        }
        Ok(s.screenshot_data.clone())
    }

    async fn dump_page(&self, url: Option<&str>) -> Result<PageDump> {
        self.record("dump_page");
        let mut s = self.state.lock().unwrap();
        if s.fail_next_dump {
            s.fail_next_dump = false;
            return Err(BrowserError::Disconnected);
        }
        let mut dump = s.dump.clone();
        if let Some(u) = url {
            dump.url = u.to_string();
        }
        Ok(dump)
    }

    async fn probe_selectors(&self) -> Result<BTreeMap<String, i64>> {
        self.record("probe_selectors");
        Ok(crate::selectors::selectors::ALL
            .iter()
            .map(|(name, _)| (name.to_string(), 1))
            .collect())
    }

    async fn list_channels(&self) -> Result<Vec<ChannelInfo>> {
        self.record("list_channels");
        Ok(self.state.lock().unwrap().channels.clone())
    }

    async fn send_message(&self, _message: &str, _channel_id: Option<&str>) -> Result<SendResult> {
        self.record("send_message");
        Ok(SendResult {
            sent: true,
            messages: 2,
        })
    }

    async fn read_thread(
        &self,
        _channel_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MessageInfo>> {
        self.record("read_thread");
        let msgs = self.state.lock().unwrap().messages.clone();
        let start = msgs.len().saturating_sub(limit);
        Ok(msgs[start..].to_vec())
    }

    async fn search_history(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.record("search_history");
        Ok(vec![SearchResult {
            text: format!("hit: {query}"),
            href: Some("/duet".into()),
        }]
        .into_iter()
        .take(limit)
        .collect())
    }

    async fn list_tasks(&self, status: Option<&str>) -> Result<Vec<TaskInfo>> {
        self.record("list_tasks");
        let tasks = self.state.lock().unwrap().tasks.clone();
        Ok(match status {
            Some(want) => tasks
                .into_iter()
                .filter(|t| t.status.eq_ignore_ascii_case(want))
                .collect(),
            None => tasks,
        })
    }

    async fn get_task(&self, id: &str) -> Result<TaskInfo> {
        self.record("get_task");
        let tasks = self.state.lock().unwrap().tasks.clone();
        Ok(tasks.into_iter().find(|t| t.id == id).unwrap_or(TaskInfo {
            id: id.into(),
            title: String::new(),
            status: "unknown".into(),
            href: None,
            updated: None,
            detail: None,
        }))
    }

    async fn list_approvals(&self) -> Result<Vec<ApprovalInfo>> {
        self.record("list_approvals");
        Ok(self.state.lock().unwrap().approvals.clone())
    }

    async fn respond_to_approval(
        &self,
        _id: &str,
        _approve: bool,
        _note: Option<&str>,
    ) -> Result<(bool, Option<String>)> {
        self.record("respond_to_approval");
        Ok((true, None))
    }

    async fn get_brief(&self, _date: Option<&str>) -> Result<String> {
        self.record("get_brief");
        Ok(self.state.lock().unwrap().brief.clone())
    }

    async fn list_connectors(&self) -> Result<Vec<ConnectorInfo>> {
        self.record("list_connectors");
        Ok(self.state.lock().unwrap().connectors.clone())
    }

    async fn is_authenticated(&self) -> Result<AuthProbe> {
        self.record("is_authenticated");
        let s = self.state.lock().unwrap();
        Ok(AuthProbe {
            authenticated: !s.login_wall,
            url: s.page_url.clone(),
        })
    }

    async fn login(&self, _wait: Duration) -> Result<LoginResult> {
        self.record("login");
        let s = self.state.lock().unwrap();
        let ok = s.login_ok && !s.login_wall;
        let url = s.page_url.clone();
        let cookies = s.cookies.clone();
        drop(s);
        let saved = if ok {
            if let Some(file) = &self.cfg.session_file {
                let store = SessionStore::new(file.clone());
                store
                    .write(StorageState {
                        cookies,
                        origins: Vec::new(),
                        ..Default::default()
                    })
                    .is_ok()
            } else {
                false
            }
        } else {
            false
        };
        Ok(LoginResult { ok, url, saved })
    }

    async fn export_cookies(&self) -> Result<Vec<Cookie>> {
        self.record("export_cookies");
        Ok(self.state.lock().unwrap().cookies.clone())
    }

    async fn import_cookies(&self, cookies: &[Cookie]) -> Result<usize> {
        self.record("import_cookies");
        let mut s = self.state.lock().unwrap();
        s.cookies = cookies.to_vec();
        Ok(cookies.len())
    }

    async fn close(&self) -> Result<()> {
        self.record("close");
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

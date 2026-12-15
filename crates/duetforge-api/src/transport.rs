//! Transport abstraction over the Duet surface.
//!
//! `DuetTransport` is the Rust implementation of the `DuetDriver` facade +
//! `ApiDriver` operation set (`
//! {driver,api}`). Two implementations ship here:
//!
//! - [`crate::client::ApiClient`] — reqwest against the internal HTTP API.
//! - [`BrowserTransport`] — pending placeholder delegating to the future
//!   `duetforge-browser` CDP driver; every operation soft-fails with a
//!   `pending integration` error until that crate lands. Wrap a real
//!   browser impl in [`AnyTransport::Browser`].
//!
//! Error model: HTTP-level failure (non-2xx, transport error, no session)
//! is reported in-band as `ApiResult { ok: false, status, error }` — TS
//! parity. `Err(ApiError)` is reserved for pre-flight validation (oversize
//! or empty message, malformed preferences) and session IO.
//!
//! Implemented with native `async fn` in trait (no async-trait dep); the
//! trait is therefore not dyn-compatible — use concrete types or
//! [`AnyTransport`] for dispatch.

use crate::{ApiError, ApiResult};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Calibration probe outcome (`ApiDriver::probe`).
#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub path: String,
    pub status: u16,
    pub ok: bool,
}

/// Live-link snapshot: API probe result merged with the in-memory
/// connection observations (`ConnectionStatus` in duetomation `server`,
/// ported as [`LinkStatusTracker`]).
#[derive(Debug, Clone, Serialize)]
pub struct LinkStatus {
    /// `"api"` or `"browser"`.
    pub transport: String,
    pub authenticated: bool,
    pub http_status: u16,
    pub url: String,
    pub worker_seen_at: Option<i64>,
    pub reply_seen_at: Option<i64>,
}

/// Run-only observations of authenticated contact. Implementation of
/// `ConnectionStatus` (duetomation `server`): no credentials, job
/// content or identity claims are recorded. `observe` always stamps the
/// worker account; only a non-replay completed `report` stamps the reply.
#[derive(Clone)]
pub struct LinkStatusTracker {
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    state: Arc<Mutex<LinkState>>,
}

#[derive(Default)]
struct LinkState {
    workers: HashMap<String, i64>,
    reply: Option<i64>,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Default for LinkStatusTracker {
    fn default() -> Self {
        Self::with_clock(unix_now)
    }
}

impl LinkStatusTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_clock<F: Fn() -> i64 + Send + Sync + 'static>(clock: F) -> Self {
        Self {
            clock: Arc::new(clock),
            state: Arc::new(Mutex::new(LinkState::default())),
        }
    }

    /// `result.state == "completed" && result.replay == false` on a
    /// `"report"` action also records a reply sighting (server parity).
    pub fn observe(&self, account: &str, action: &str, result: &Value) {
        let now = (self.clock)();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.workers.insert(account.to_string(), now);
        let completed = result.get("state").and_then(|v| v.as_str()) == Some("completed");
        let replay_false = result.get("replay").and_then(|v| v.as_bool()) == Some(false);
        if action == "report" && completed && replay_false {
            st.reply = Some(now);
        }
    }

    /// Latest worker sighting (optionally restricted to `eligible`
    /// accounts) plus the reply sighting.
    pub fn snapshot(&self, transport: &str, eligible: Option<&HashSet<String>>) -> LinkSnapshot {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let last = st
            .workers
            .iter()
            .filter(|(a, _)| eligible.is_none_or(|e| e.contains(*a)))
            .map(|(_, at)| *at)
            .max();
        LinkSnapshot {
            transport: transport.to_string(),
            worker_seen_at: last,
            reply_seen_at: st.reply,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkSnapshot {
    pub transport: String,
    pub worker_seen_at: Option<i64>,
    pub reply_seen_at: Option<i64>,
}

/// The Duet operation set both transports must provide.
#[allow(async_fn_in_trait)]
pub trait DuetTransport {
    /// Session cookie present (cheap check, no network).
    fn is_authenticated(&self) -> bool;

    /// Task poll interval for `wait_for_task` (TS default 2000 ms).
    fn task_poll_ms(&self) -> u64 {
        2000
    }

    /// Account + organisation status (`ApiDriver::status` shape):
    /// `data: { authenticated, orgId, account }`.
    async fn status(&self) -> Result<ApiResult<Value>, ApiError>;

    /// Live probe merged with [`LinkStatusTracker`] observations.
    async fn link_status(&self) -> Result<LinkStatus, ApiError>;

    async fn probe(&self, path: &str) -> Result<ProbeResult, ApiError>;

    async fn list_channels(&self) -> Result<ApiResult<Value>, ApiError>;

    async fn create_channel(
        &self,
        name: &str,
        objective: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError>;

    /// `channel_id: None` posts to the `"default"` channel (TS quirk).
    async fn send_message(
        &self,
        channel_id: Option<&str>,
        message: &str,
    ) -> Result<ApiResult<Value>, ApiError>;

    async fn read_thread(
        &self,
        channel_id: Option<&str>,
        limit: u32,
    ) -> Result<ApiResult<Value>, ApiError>;

    async fn search_history(&self, query: &str, limit: u32) -> Result<ApiResult<Value>, ApiError>;

    async fn list_tasks(&self, status: Option<&str>) -> Result<ApiResult<Value>, ApiError>;

    async fn get_task(&self, id: &str) -> Result<ApiResult<Value>, ApiError>;

    /// Poll `get_task` until a terminal status or the deadline.
    /// Implementation of `DuetDriver::waitForTask`: a failed fetch aborts with that
    /// result; timeout soft-fails with `finished: false` in-band.
    async fn wait_for_task(
        &self,
        id: &str,
        timeout_secs: u64,
    ) -> Result<ApiResult<Value>, ApiError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let mut last_status = "unknown".to_string();
        let mut payload: Value = Value::Null;
        while tokio::time::Instant::now() < deadline {
            let res = self.get_task(id).await?;
            if !res.ok {
                return Ok(res);
            }
            payload = res.data.clone().unwrap_or(Value::Null);
            last_status = crate::task_status_of(&payload);
            if crate::is_terminal_task_status(&last_status) {
                return Ok(ApiResult {
                    ok: true,
                    status: res.status,
                    url: res.url.clone(),
                    error: None,
                    data: Some(json!({
                        "id": id,
                        "status": last_status,
                        "finished": true,
                        "task": payload,
                    })),
                });
            }
            tokio::time::sleep(Duration::from_millis(self.task_poll_ms())).await;
        }
        Ok(ApiResult {
            ok: false,
            status: 0,
            url: String::new(),
            error: Some(format!(
                "timed out after {timeout_secs}s waiting for task {id}"
            )),
            data: Some(json!({
                "id": id,
                "status": last_status,
                "finished": false,
                "task": payload,
            })),
        })
    }

    async fn list_approvals(&self) -> Result<ApiResult<Value>, ApiError>;

    async fn respond_to_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError>;

    async fn get_brief(&self, date: Option<&str>) -> Result<ApiResult<Value>, ApiError>;

    async fn list_connectors(&self) -> Result<ApiResult<Value>, ApiError>;

    async fn set_preferences(&self, prefs: &Value) -> Result<ApiResult<Value>, ApiError>;
}

fn pending_result(url: &str) -> Result<ApiResult<Value>, ApiError> {
    Ok(ApiResult::fail(
        0,
        url,
        BrowserTransport::PENDING_ERROR,
        None,
    ))
}

/// Placeholder browser transport. The real CDP implementation lives in
/// `duetforge-browser` (stub at port time); until it lands, every operation
/// soft-fails in-band. `is_authenticated` reflects the session file, like
/// the TS driver's pre-live-check.
pub struct BrowserTransport {
    session: crate::session::SessionStore,
    link: LinkStatusTracker,
}

impl BrowserTransport {
    pub const PENDING_ERROR: &'static str =
        "browser transport pending: duetforge-browser CDP driver not yet wired into duetforge-api";

    pub fn new(session: crate::session::SessionStore) -> Self {
        Self {
            session,
            link: LinkStatusTracker::new(),
        }
    }

    pub fn session(&self) -> &crate::session::SessionStore {
        &self.session
    }

    pub fn link_tracker(&self) -> &LinkStatusTracker {
        &self.link
    }
}

impl DuetTransport for BrowserTransport {
    fn is_authenticated(&self) -> bool {
        self.session.session_key().is_some()
    }

    async fn status(&self) -> Result<ApiResult<Value>, ApiError> {
        Ok(ApiResult {
            ok: false,
            status: 0,
            url: crate::endpoints::me().to_string(),
            error: Some(Self::PENDING_ERROR.to_string()),
            data: Some(json!({
                "authenticated": self.session.session_key().is_some(),
                "orgId": self.session.org_id(),
                "account": Value::Null,
                "pending": true,
            })),
        })
    }

    async fn link_status(&self) -> Result<LinkStatus, ApiError> {
        let snap = self.link.snapshot("browser", None);
        Ok(LinkStatus {
            transport: snap.transport,
            authenticated: self.session.session_key().is_some(),
            http_status: 0,
            url: String::new(),
            worker_seen_at: snap.worker_seen_at,
            reply_seen_at: snap.reply_seen_at,
        })
    }

    async fn probe(&self, path: &str) -> Result<ProbeResult, ApiError> {
        Ok(ProbeResult {
            path: path.to_string(),
            status: 0,
            ok: false,
        })
    }

    async fn list_channels(&self) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::channels())
    }

    async fn create_channel(
        &self,
        _name: &str,
        _objective: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::channels())
    }

    async fn send_message(
        &self,
        channel_id: Option<&str>,
        _message: &str,
    ) -> Result<ApiResult<Value>, ApiError> {
        let channel = channel_id.filter(|s| !s.is_empty()).unwrap_or("default");
        pending_result(&crate::endpoints::messages(channel))
    }

    async fn read_thread(
        &self,
        channel_id: Option<&str>,
        _limit: u32,
    ) -> Result<ApiResult<Value>, ApiError> {
        let path = match channel_id.filter(|s| !s.is_empty()) {
            Some(id) => crate::endpoints::messages(id),
            None => crate::endpoints::channels().to_string(),
        };
        pending_result(&path)
    }

    async fn search_history(&self, query: &str, _limit: u32) -> Result<ApiResult<Value>, ApiError> {
        pending_result(&crate::endpoints::search(query))
    }

    async fn list_tasks(&self, _status: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::tasks())
    }

    async fn get_task(&self, id: &str) -> Result<ApiResult<Value>, ApiError> {
        pending_result(&crate::endpoints::task(id))
    }

    async fn list_approvals(&self) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::approvals())
    }

    async fn respond_to_approval(
        &self,
        id: &str,
        _approve: bool,
        _note: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        pending_result(&crate::endpoints::approval(id))
    }

    async fn get_brief(&self, _date: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::brief())
    }

    async fn list_connectors(&self) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::connectors())
    }

    async fn set_preferences(&self, _prefs: &Value) -> Result<ApiResult<Value>, ApiError> {
        pending_result(crate::endpoints::preferences())
    }
}

/// Dyn-free dispatch over API / browser transports. `B` is any
/// [`DuetTransport`] (today [`BrowserTransport`]; later the
/// `duetforge-browser` CDP impl).
pub enum AnyTransport<E: crate::client::HttpExecutor, B: DuetTransport> {
    Api(crate::client::ApiClient<E>),
    Browser(B),
}

impl<E: crate::client::HttpExecutor, B: DuetTransport> AnyTransport<E, B> {
    pub fn mode(&self) -> &'static str {
        match self {
            Self::Api(_) => "api",
            Self::Browser(_) => "browser",
        }
    }

    pub fn api(&self) -> Option<&crate::client::ApiClient<E>> {
        match self {
            Self::Api(c) => Some(c),
            Self::Browser(_) => None,
        }
    }

    pub fn browser(&self) -> Option<&B> {
        match self {
            Self::Api(_) => None,
            Self::Browser(b) => Some(b),
        }
    }
}

/// Default concrete pairing: reqwest API client + pending browser.
pub type DefaultTransport = AnyTransport<crate::client::ReqwestExecutor, BrowserTransport>;

impl<E: crate::client::HttpExecutor, B: DuetTransport> DuetTransport for AnyTransport<E, B> {
    fn is_authenticated(&self) -> bool {
        match self {
            Self::Api(c) => c.is_authenticated(),
            Self::Browser(b) => b.is_authenticated(),
        }
    }

    fn task_poll_ms(&self) -> u64 {
        match self {
            Self::Api(c) => c.task_poll_ms(),
            Self::Browser(b) => b.task_poll_ms(),
        }
    }

    async fn status(&self) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.status().await,
            Self::Browser(b) => b.status().await,
        }
    }

    async fn link_status(&self) -> Result<LinkStatus, ApiError> {
        match self {
            Self::Api(c) => c.link_status().await,
            Self::Browser(b) => b.link_status().await,
        }
    }

    async fn probe(&self, path: &str) -> Result<ProbeResult, ApiError> {
        match self {
            Self::Api(c) => c.probe(path).await,
            Self::Browser(b) => b.probe(path).await,
        }
    }

    async fn list_channels(&self) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.list_channels().await,
            Self::Browser(b) => b.list_channels().await,
        }
    }

    async fn create_channel(
        &self,
        name: &str,
        objective: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.create_channel(name, objective).await,
            Self::Browser(b) => b.create_channel(name, objective).await,
        }
    }

    async fn send_message(
        &self,
        channel_id: Option<&str>,
        message: &str,
    ) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.send_message(channel_id, message).await,
            Self::Browser(b) => b.send_message(channel_id, message).await,
        }
    }

    async fn read_thread(
        &self,
        channel_id: Option<&str>,
        limit: u32,
    ) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.read_thread(channel_id, limit).await,
            Self::Browser(b) => b.read_thread(channel_id, limit).await,
        }
    }

    async fn search_history(&self, query: &str, limit: u32) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.search_history(query, limit).await,
            Self::Browser(b) => b.search_history(query, limit).await,
        }
    }

    async fn list_tasks(&self, status: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.list_tasks(status).await,
            Self::Browser(b) => b.list_tasks(status).await,
        }
    }

    async fn get_task(&self, id: &str) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.get_task(id).await,
            Self::Browser(b) => b.get_task(id).await,
        }
    }

    async fn list_approvals(&self) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.list_approvals().await,
            Self::Browser(b) => b.list_approvals().await,
        }
    }

    async fn respond_to_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.respond_to_approval(id, approve, note).await,
            Self::Browser(b) => b.respond_to_approval(id, approve, note).await,
        }
    }

    async fn get_brief(&self, date: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.get_brief(date).await,
            Self::Browser(b) => b.get_brief(date).await,
        }
    }

    async fn list_connectors(&self) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.list_connectors().await,
            Self::Browser(b) => b.list_connectors().await,
        }
    }

    async fn set_preferences(&self, prefs: &Value) -> Result<ApiResult<Value>, ApiError> {
        match self {
            Self::Api(c) => c.set_preferences(prefs).await,
            Self::Browser(b) => b.set_preferences(prefs).await,
        }
    }
}

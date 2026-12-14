//! HTTP client for the Duet internal API (reqwest + rustls).
//!
//! Implementation of `ApiDriver` in `api`:
//! same headers, same tolerant response normalisation (JSON if parseable,
//! raw text otherwise), same soft-fail `ApiResult` outcomes. Adopted from
//! duetomation `client`: prompt validation (nonempty, no NUL,
//! ≤ 32 KiB UTF-8) and the 512 KiB wire cap on responses.
//!
//! The low-level execution sits behind [`HttpExecutor`] so tests can fake
//! reqwest without wiremock (trait + fake).

use crate::endpoints;
use crate::session::SessionStore;
use crate::transport::{DuetTransport, LinkStatus, LinkStatusTracker, ProbeResult};
use crate::{ApiError, ApiResult};
use serde_json::{json, Map, Value};
use std::time::Duration;

/// duetomation `client` `MAX_WIRE`: refuse bodies larger than this.
pub const MAX_WIRE_BYTES: usize = 512 * 1024;
/// duetomation `client` `MAX_PROMPT` == core `INPUT_MAX_BYTES`.
pub const MAX_PROMPT_BYTES: usize = duetforge_core::limits::INPUT_MAX_BYTES;
pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";
pub const NO_SESSION_ERROR: &str = "no session (run duet_login first)";

#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Origin of the Duet web app, no trailing slash (TS `baseUrl`).
    pub base_url: String,
    /// Duet SPA path (`/duet`); used for the `referer` header.
    pub duet_path: String,
    /// `task_poll_ms` from TS config (default 2000).
    pub task_poll_ms: u64,
    /// Per-request timeout (TS fetch had none; reqwest default is unbounded,
    /// so an explicit bound is set here).
    pub request_timeout: Duration,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://claude.ai".to_string(),
            duet_path: "/duet".to_string(),
            task_poll_ms: 2000,
            request_timeout: Duration::from_secs(30),
        }
    }
}

impl ApiConfig {
    /// Derive from core `Config`. Core's `duet_api_base` defaults to
    /// `https://claude.ai/api/duet`; strip that suffix (and trailing
    /// slashes) to recover the TS origin this client joins endpoints onto.
    /// Flagged for the orchestrator: core default should ideally be the
    /// bare origin.
    pub fn from_core_config(cfg: &duetforge_core::Config) -> Self {
        let mut base = cfg.duet_api_base.trim().trim_end_matches('/').to_string();
        if let Some(stripped) = base.strip_suffix("/api/duet") {
            base = stripped.trim_end_matches('/').to_string();
        }
        if base.is_empty() {
            base = "https://claude.ai".to_string();
        }
        Self {
            base_url: base,
            ..Self::default()
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_task_poll_ms(mut self, ms: u64) -> Self {
        self.task_poll_ms = ms;
        self
    }
}

/// One low-level HTTP call (what tests fake).
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_json(&self) -> Option<Value> {
        self.body
            .as_ref()
            .and_then(|b| serde_json::from_slice(b).ok())
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Low-level executor seam: real impl is reqwest, tests use a scripted fake.
#[allow(async_fn_in_trait)]
pub trait HttpExecutor {
    async fn execute(&self, req: HttpRequest) -> Result<HttpResponse, String>;
}

/// reqwest (rustls) executor. Redirects follow (TS `redirect: "follow"`),
/// cookies are sent manually per-request (no cookie store).
#[derive(Clone)]
pub struct ReqwestExecutor {
    client: reqwest::Client,
}

impl ReqwestExecutor {
    pub fn new(timeout: Duration) -> Result<Self, ApiError> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| {
                ApiError::Forge(duetforge_core::ForgeError::Other(format!(
                    "reqwest build failed: {e}"
                )))
            })?;
        Ok(Self { client })
    }

    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl HttpExecutor for ReqwestExecutor {
    async fn execute(&self, req: HttpRequest) -> Result<HttpResponse, String> {
        let mut builder = self.client.request(
            reqwest::Method::from_bytes(req.method.as_bytes())
                .map_err(|e| format!("invalid method {}: {e}", req.method))?,
            &req.url,
        );
        for (k, v) in &req.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if let Some(body) = &req.body {
            builder = builder.body(body.clone());
        }
        let res = builder
            .send()
            .await
            .map_err(|e| format!("transport error: {e}"))?;
        let status = res.status().as_u16();
        let body = res
            .bytes()
            .await
            .map_err(|e| format!("transport error reading body: {e}"))?
            .to_vec();
        Ok(HttpResponse { status, body })
    }
}

/// Duet internal-API client. Generic over the executor for tests.
pub struct ApiClient<E: HttpExecutor> {
    cfg: ApiConfig,
    session: SessionStore,
    executor: E,
    link: LinkStatusTracker,
}

impl<E: HttpExecutor> ApiClient<E> {
    pub fn new(cfg: ApiConfig, session: SessionStore, executor: E) -> Self {
        Self {
            cfg,
            session,
            executor,
            link: LinkStatusTracker::new(),
        }
    }

    pub fn from_core_config(
        cfg: &duetforge_core::Config,
    ) -> Result<ApiClient<ReqwestExecutor>, ApiError> {
        let api_cfg = ApiConfig::from_core_config(cfg);
        let session = SessionStore::from_core_config(cfg);
        Ok(ApiClient::new(
            api_cfg.clone(),
            session,
            ReqwestExecutor::new(api_cfg.request_timeout)?,
        ))
    }

    pub fn config(&self) -> &ApiConfig {
        &self.cfg
    }

    pub fn session(&self) -> &SessionStore {
        &self.session
    }

    pub fn executor(&self) -> &E {
        &self.executor
    }

    pub fn link_tracker(&self) -> &LinkStatusTracker {
        &self.link
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.cfg.base_url, path)
    }

    /// Core request primitive (TS `ApiDriver::request`). Never errors on
    /// HTTP failure — returns `ApiResult { ok: false,.. }`.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> ApiResult<Value> {
        let url = self.url(path);
        let Some(key) = self.session.session_key() else {
            return ApiResult::fail(0, &url, NO_SESSION_ERROR, None);
        };
        let headers = vec![
            ("cookie".to_string(), format!("sessionKey={key}")),
            ("anthropic-client".to_string(), "claude-web".to_string()),
            ("accept".to_string(), "application/json".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("user-agent".to_string(), USER_AGENT.to_string()),
            ("origin".to_string(), self.cfg.base_url.clone()),
            (
                "referer".to_string(),
                format!("{}{}", self.cfg.base_url, self.cfg.duet_path),
            ),
        ];
        let body_bytes = body.and_then(|b| serde_json::to_vec(b).ok());
        let req = HttpRequest {
            method: method.to_string(),
            url: url.clone(),
            headers,
            body: body_bytes,
        };
        let resp = match self.executor.execute(req).await {
            Ok(r) => r,
            Err(e) => return ApiResult::fail(0, &url, &e, None),
        };
        if resp.body.len() > MAX_WIRE_BYTES {
            return ApiResult::fail(
                0,
                &url,
                &format!("response exceeds {MAX_WIRE_BYTES} bytes from {path}"),
                None,
            );
        }
        // TS: JSON.parse(text), falling back to raw text on failure.
        let data: Value = serde_json::from_slice(&resp.body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&resp.body).into_owned()));
        let ok = (200..300).contains(&resp.status);
        if !ok {
            tracing::warn!(
                "api request failed: {method} {path} -> HTTP {}",
                resp.status
            );
            ApiResult::fail(
                resp.status,
                &url,
                &format!("HTTP {} from {path}", resp.status),
                Some(data),
            )
        } else {
            ApiResult {
                ok: true,
                status: resp.status,
                url,
                error: None,
                data: Some(data),
            }
        }
    }

    /// Resolve (and cache in the session file) the organisation id.
    pub async fn organization_id(&self) -> Option<String> {
        if let Some(cached) = self.session.org_id() {
            return Some(cached);
        }
        let res = self.request("GET", endpoints::organizations(), None).await;
        let first = res
            .data
            .as_ref()
            .and_then(|d| d.as_array())
            .and_then(|a| a.first());
        let id = first
            .and_then(|o| o.get("uuid").or_else(|| o.get("id")))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if let Some(id) = &id {
            // TS persists via setOrgId and ignores persistence detail here;
            // on IO failure the id is still returned for this process.
            if let Err(e) = self.session.set_org_id(id) {
                tracing::warn!("session orgId persist failed: {e}");
            }
        }
        id
    }
}

fn channel_or_default(channel_id: Option<&str>) -> &str {
    channel_id.filter(|s| !s.is_empty()).unwrap_or("default")
}

impl<E: HttpExecutor> DuetTransport for ApiClient<E> {
    fn is_authenticated(&self) -> bool {
        self.session.session_key().is_some()
    }

    fn task_poll_ms(&self) -> u64 {
        self.cfg.task_poll_ms
    }

    async fn status(&self) -> Result<ApiResult<Value>, ApiError> {
        let me = self.request("GET", endpoints::me(), None).await;
        let org = self.organization_id().await;
        Ok(ApiResult {
            ok: me.ok,
            status: me.status,
            url: me.url.clone(),
            // TS drops the error field on this shape.
            error: None,
            data: Some(json!({
                "authenticated": me.ok,
                "orgId": org,
                "account": me.data.unwrap_or(Value::Null),
            })),
        })
    }

    async fn link_status(&self) -> Result<LinkStatus, ApiError> {
        let probe = self.probe(endpoints::me()).await?;
        let snap = self.link.snapshot("api", None);
        Ok(LinkStatus {
            transport: snap.transport,
            authenticated: probe.ok,
            http_status: probe.status,
            url: self.url(endpoints::me()),
            worker_seen_at: snap.worker_seen_at,
            reply_seen_at: snap.reply_seen_at,
        })
    }

    async fn probe(&self, path: &str) -> Result<ProbeResult, ApiError> {
        let res = self.request("GET", path, None).await;
        Ok(ProbeResult {
            path: path.to_string(),
            status: res.status,
            ok: res.ok,
        })
    }

    async fn list_channels(&self) -> Result<ApiResult<Value>, ApiError> {
        Ok(self.request("GET", endpoints::channels(), None).await)
    }

    async fn create_channel(
        &self,
        name: &str,
        objective: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        let mut obj = Map::new();
        obj.insert("name".to_string(), json!(name));
        // TS drops `objective: undefined` from the JSON body.
        if let Some(objective) = objective {
            obj.insert("objective".to_string(), json!(objective));
        }
        Ok(self
            .request("POST", endpoints::channels(), Some(&Value::Object(obj)))
            .await)
    }

    async fn send_message(
        &self,
        channel_id: Option<&str>,
        message: &str,
    ) -> Result<ApiResult<Value>, ApiError> {
        // client prompt contract: nonempty (after trim), no NUL, ≤32 KiB.
        let byte_len = message.len();
        if byte_len > MAX_PROMPT_BYTES {
            return Err(duetforge_core::ForgeError::InputTooLarge {
                limit: MAX_PROMPT_BYTES,
                got: byte_len,
            }
            .into());
        }
        if message.trim().is_empty() || message.contains('\0') {
            return Err(ApiError::Invalid(
                "message must be nonempty without NUL".to_string(),
            ));
        }
        let path = endpoints::messages(channel_or_default(channel_id));
        let body = json!({ "message": message, "prompt": message });
        Ok(self.request("POST", &path, Some(&body)).await)
    }

    async fn read_thread(
        &self,
        channel_id: Option<&str>,
        limit: u32,
    ) -> Result<ApiResult<Value>, ApiError> {
        // TS quirk preserved: no channel -> channels endpoint with limit.
        let path = match channel_id.filter(|s| !s.is_empty()) {
            Some(id) => format!("{}?limit={limit}", endpoints::messages(id)),
            None => format!("{}?limit={limit}", endpoints::channels()),
        };
        Ok(self.request("GET", &path, None).await)
    }

    async fn search_history(&self, query: &str, limit: u32) -> Result<ApiResult<Value>, ApiError> {
        let path = format!("{}&limit={limit}", endpoints::search(query));
        Ok(self.request("GET", &path, None).await)
    }

    async fn list_tasks(&self, status: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        let path = match status {
            Some(s) if !s.is_empty() => {
                format!(
                    "{}?status={}",
                    endpoints::tasks(),
                    endpoints::encode_uri_component(s)
                )
            }
            _ => endpoints::tasks().to_string(),
        };
        Ok(self.request("GET", &path, None).await)
    }

    async fn get_task(&self, id: &str) -> Result<ApiResult<Value>, ApiError> {
        Ok(self.request("GET", &endpoints::task(id), None).await)
    }

    // wait_for_task: trait default (polls get_task) — TS parity.

    async fn list_approvals(&self) -> Result<ApiResult<Value>, ApiError> {
        Ok(self.request("GET", endpoints::approvals(), None).await)
    }

    async fn respond_to_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<ApiResult<Value>, ApiError> {
        let mut obj = Map::new();
        obj.insert(
            "decision".to_string(),
            json!(if approve { "approve" } else { "reject" }),
        );
        obj.insert(
            "action".to_string(),
            json!(if approve { "approved" } else { "rejected" }),
        );
        if let Some(note) = note {
            obj.insert("note".to_string(), json!(note));
        }
        Ok(self
            .request("POST", &endpoints::approval(id), Some(&Value::Object(obj)))
            .await)
    }

    async fn get_brief(&self, date: Option<&str>) -> Result<ApiResult<Value>, ApiError> {
        let path = match date {
            Some(d) if !d.is_empty() => {
                format!(
                    "{}?date={}",
                    endpoints::brief(),
                    endpoints::encode_uri_component(d)
                )
            }
            _ => endpoints::brief().to_string(),
        };
        Ok(self.request("GET", &path, None).await)
    }

    async fn list_connectors(&self) -> Result<ApiResult<Value>, ApiError> {
        Ok(self.request("GET", endpoints::connectors(), None).await)
    }

    async fn set_preferences(&self, prefs: &Value) -> Result<ApiResult<Value>, ApiError> {
        if !prefs.is_object() {
            return Err(ApiError::Invalid(
                "preferences must be a JSON object".to_string(),
            ));
        }
        Ok(self
            .request("PATCH", endpoints::preferences(), Some(prefs))
            .await)
    }
}

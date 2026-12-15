//! Driver trait + shared turn engine.
//!
//! Implementation of `BrowserDriver` in `browser_driver.mjs`
//! (the `ask`/`status`/`facts`/`duet` state machine) and the operation
//! surface of `browser`
//! (channels/messages/tasks/approvals/brief/connectors/diagnostics).
//!
//! The turn engine (`run_ask` / `run_status`) is generic over the
//! [`PageSession`] trait: the real CDP driver implements it over
//! Chromium, the mock driver over canned state. That is what makes the
//! receipt/replay/uncertain semantics unit-testable without a browser.

use crate::error::{BrowserError, Outcome, Result};
use crate::receipts::{Phase, Receipts, MAX_OUTPUT_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

// ---------------------------------------------------------------- provider

/// Browser provider. Canonical names match `browser_bridge` PROVIDERS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    Duetomation,
    Musemation,
}

impl Provider {
    pub fn canonical(self) -> &'static str {
        match self {
            Provider::Duetomation => "duetomation",
            Provider::Musemation => "musemation",
        }
    }

    /// Accept `duet|duetomation|muse|musemation` (bridge PROVIDERS map).
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "duet" | "duetomation" => Ok(Provider::Duetomation),
            "muse" | "musemation" => Ok(Provider::Musemation),
            _ => Err(BrowserError::UnknownProvider),
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Provider::Duetomation => "claude.ai",
            Provider::Musemation => "muse.ai",
        }
    }

    pub fn default_url(self) -> &'static str {
        match self {
            Provider::Duetomation => "https://claude.ai/duet",
            Provider::Musemation => "https://muse.ai/thread/new",
        }
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.canonical())
    }
}

// ---------------------------------------------------------------- config

/// Driver configuration. `chromium_args` comes from
/// `duetforge_core::Config::chromium_args` (e.g. `--headless=new`,
/// `--no-sandbox`); headless/sandbox flags are lifted into builder
/// settings, the rest are passed through to Chromium verbatim.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    pub window_bounds: Option<(i32, i32, u32, u32)>,
    pub provider: Provider,
    /// Chromium executable (None = chromiumoxide auto-detection).
    pub chromium: Option<PathBuf>,
    /// CDP endpoint of an already running browser (`DUETFORGE_BROWSER_ATTACH`);
    /// when set, nothing is launched and the session file is not injected.
    pub attach: Option<String>,
    pub profile_dir: PathBuf,
    pub receipts_dir: PathBuf,
    /// Canonical start URL (already validated by `provider_url`).
    pub url: String,
    /// Bound private channel id (`chan_...`) for duetomation, if any.
    pub channel: Option<String>,
    pub headless: bool,
    pub chromium_args: Vec<String>,
    pub base_url: String,
    pub duet_path: String,
    /// Selector/navigation timeout (TS default 30s).
    pub timeout: Duration,
    /// Session file written after interactive login / read for cookies.
    pub session_file: Option<PathBuf>,
    /// Answer-stability window before accepting a completed turn
    /// (mjs: 1500ms). Tests may lower it; production default 1500.
    pub stable_ms: u64,
}

pub fn attach_from_env() -> Option<String> {
    std::env::var("DUETFORGE_BROWSER_ATTACH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

impl DriverConfig {
    pub fn new(provider: Provider, profile_dir: PathBuf, receipts_dir: PathBuf) -> Self {
        DriverConfig {
            window_bounds: None,
            provider,
            chromium: None,
            attach: attach_from_env(),
            profile_dir,
            receipts_dir,
            url: provider.default_url().to_string(),
            channel: None,
            headless: true,
            chromium_args: Vec::new(),
            base_url: "https://claude.ai".to_string(),
            duet_path: "/duet".to_string(),
            timeout: Duration::from_secs(30),
            session_file: None,
            stable_ms: 1500,
        }
    }

    /// Apply `duetforge_core::Config::chromium_args`: pull out
    /// `--headless*` / `--no-sandbox` into typed settings.
    pub fn apply_core_args(&mut self, args: &[String]) {
        for a in args {
            if a.starts_with("--headless") {
                // "--headless=new" / "--headless" mean headless; the
                // explicit headed form is the absence of the flag.
                self.headless = true;
            }
        }
        self.chromium_args = args.to_vec();
    }
}

// ---------------------------------------------------------------- types

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PageFacts {
    pub href: String,
    #[serde(default)]
    pub login: bool,
    #[serde(default)]
    pub challenge: bool,
    #[serde(default)]
    pub composer: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub quota: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuetItem {
    pub id: String,
    pub at: String,
    pub role: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DuetSnapshot {
    pub code: String,
    #[serde(default)]
    pub items: Vec<DuetItem>,
    #[serde(default)]
    pub working: Option<bool>,
    #[serde(default)]
    pub identity: Option<Value>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(skip)]
    pub identity_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MuseWatch {
    #[serde(default, rename = "sawGeneration")]
    pub saw_generation: bool,
    #[serde(default)]
    pub ended: bool,
    #[serde(default)]
    pub armed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MuseSnapshot {
    pub href: String,
    #[serde(default, rename = "userCount")]
    pub user_count: u32,
    #[serde(default, rename = "lastUser")]
    pub last_user: String,
    #[serde(default, rename = "agentCount")]
    pub agent_count: u32,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub generating: bool,
    #[serde(default)]
    pub approval: bool,
    #[serde(default, rename = "inputEmpty")]
    pub input_empty: bool,
    #[serde(default)]
    pub watch: Option<MuseWatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DuetWatch {
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, rename = "sawGeneration")]
    pub saw_generation: bool,
    #[serde(default)]
    pub ended: bool,
    #[serde(default)]
    pub armed: bool,
}

/// Reply of one `ask` turn (driver layer; the bridge layer re-validates).
#[derive(Debug, Clone)]
pub struct AskReply {
    pub outcome: Outcome,
    pub output: Option<String>,
    pub code: Option<String>,
    pub replay: bool,
}

impl AskReply {
    pub fn failed(code: &str) -> Self {
        AskReply {
            outcome: Outcome::Failed,
            output: None,
            code: Some(code.to_string()),
            replay: false,
        }
    }
    pub fn uncertain(code: &str) -> Self {
        AskReply {
            outcome: Outcome::Uncertain,
            output: None,
            code: Some(code.to_string()),
            replay: false,
        }
    }
}

/// Driver status payload (mjs `details()`), sanitised for queue state.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub ready: bool,
    pub code: String,
    pub provider: String,
    pub transport: String,
    pub context: String,
    pub account_identity_verified: bool,
    pub restart_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_identity_sha256: Option<String>,
}

impl Status {
    pub fn details(provider: Provider, code: &str, ready: bool, restart_required: bool) -> Self {
        Status {
            ready,
            code: code.to_string(),
            provider: provider.canonical().to_string(),
            transport: "browser".to_string(),
            context: match provider {
                Provider::Duetomation => "persistent_private_channel".to_string(),
                Provider::Musemation => "fresh_thread_per_job".to_string(),
            },
            account_identity_verified: false,
            restart_required,
            channel: None,
            account_identity_sha256: None,
        }
    }
}

// ---- browser operation DTOs ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageInfo {
    pub index: usize,
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalInfo {
    pub id: String,
    pub text: String,
    #[serde(rename = "canApprove")]
    pub can_approve: bool,
    #[serde(rename = "canReject")]
    pub can_reject: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorInfo {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendResult {
    pub sent: bool,
    pub messages: usize,
}

#[derive(Debug, Clone)]
pub struct LoginResult {
    pub ok: bool,
    pub url: String,
    pub saved: bool,
}

#[derive(Debug, Clone)]
pub struct AuthProbe {
    pub authenticated: bool,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomNode {
    pub tag: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PageDump {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub headings: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<DomNode>,
    #[serde(default)]
    pub buttons: Vec<DomNode>,
    #[serde(default)]
    pub links: Vec<DomNode>,
    #[serde(default)]
    pub keyed: Vec<DomNode>,
}

/// Normalised tool outcome (driver `ToolOutcome`). The MCP crate
/// (`duetforge-mcp`) consumes this shape; defined here because the TS
/// facade owns it next to the drivers.
#[derive(Debug, Clone, Serialize)]
pub struct ToolOutcome<T: Serialize = Value> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Base64 PNG, only set by the screenshot operation.
    #[serde(rename = "inlineBase64", skip_serializing_if = "Option::is_none")]
    pub inline_base64: Option<String>,
}

/// Terminal task statuses (driver `TERMINAL_TASK_STATUSES`).
pub const TERMINAL_TASK_STATUSES: [&str; 7] = [
    "done",
    "completed",
    "complete",
    "failed",
    "error",
    "cancelled",
    "canceled",
];

pub fn is_terminal_task_status(status: &str) -> bool {
    TERMINAL_TASK_STATUSES.contains(&status.to_lowercase().as_str())
}

/// `taskStatusOf` from driver: status/state string lowercased, else "unknown".
pub fn task_status_of(payload: &Value) -> String {
    if let Some(obj) = payload.as_object() {
        for key in ["status", "state"] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                return s.to_lowercase();
            }
        }
    }
    "unknown".to_string()
}

// ---------------------------------------------------------------- URL helper

/// Minimal URL splitter for already-validated https URLs:
/// returns (scheme, host, path). Path excludes query/fragment.
pub(crate) fn href_parts(href: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = href.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let after = &rest[authority_end..];
    let path = after.split(['?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("")
        .to_string();
    Some((scheme.to_lowercase(), host.to_lowercase(), path.to_string()))
}

fn is_login_path(path: &str) -> bool {
    // JS: /^\/(?:login|logout|signin|auth)(?:\/|$)/ — on the raw pathname.
    for prefix in ["/login", "/logout", "/signin", "/auth"] {
        if path == prefix || path.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    false
}

/// Bound channel id from a validated provider URL, if any.
pub fn href_channel(url: &str) -> Option<String> {
    let (_, _, path) = href_parts(url)?;
    extract_channel(&path)
}

pub(crate) fn extract_channel(path: &str) -> Option<String> {
    // /^\/duet\/(chan_[A-Za-z0-9]{8,64})\/?$/
    let trimmed = path.trim_end_matches('/');
    let rest = trimmed.strip_prefix("/duet/")?;
    let valid = rest.len() >= 13
        && rest.len() <= 69
        && rest.starts_with("chan_")
        && rest[5..].chars().all(|c| c.is_ascii_alphanumeric());
    if valid {
        Some(rest.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------- page session

/// In-page operations the turn engine needs. Implemented by the CDP
/// driver (real Chromium) and by the mock driver (offline tests).
#[async_trait::async_trait]
pub trait PageSession: Send + Sync {
    fn provider(&self) -> Provider;
    fn is_closed(&self) -> bool {
        false
    }
    /// Raw `pageFacts` evaluation (no validation).
    async fn facts_raw(&self) -> Result<PageFacts>;
    /// Evaluate one fixed page function. `Resolve` semantics mirror the
    /// mjs `Page.evaluate`: exception in page -> `PageChanged`.
    async fn eval_fn(&self, kind: EvalKind, arg: Value) -> Result<Value>;
    async fn navigate(&self, url: &str) -> Result<()>;

    /// `facts()` from the mjs driver: raw facts + host/login/challenge/
    /// quota validation, throwing the spec codes.
    async fn facts(&self) -> Result<PageFacts> {
        let facts = self.facts_raw().await?;
        validate_facts(self.provider(), &facts)?;
        Ok(facts)
    }

    /// `duet()` from the mjs driver (channel snapshot + identity bind).
    async fn duet_snapshot(
        &self,
        receipts: &Receipts,
        read_activity: bool,
        channel: &str,
    ) -> Result<DuetSnapshot> {
        if channel.is_empty() {
            return Err(BrowserError::ChannelRequired);
        }
        let facts = self.facts().await?;
        let (_, _, path) = href_parts(&facts.href).ok_or(BrowserError::LoginRequired)?;
        if path.trim_end_matches('/') != format!("/duet/{channel}") {
            return Err(BrowserError::ChannelChanged);
        }
        let value = self
            .eval_fn(
                EvalKind::DuetSnapshot,
                json!({"channel": channel, "readActivity": read_activity}),
            )
            .await?;
        parse_duet_snapshot(&value, receipts)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalKind {
    Compose,
    SendReady,
    StartDuetWatch,
    StartMuseWatch,
    ReadDuetWatch,
    StopWatch,
    DuetSnapshot,
    MuseSnapshot,
}

/// mjs `facts()` validation half.
pub fn validate_facts(provider: Provider, facts: &PageFacts) -> Result<()> {
    let (scheme, host, path) = href_parts(&facts.href).ok_or(BrowserError::LoginRequired)?;
    if scheme != "https" || host != provider.host() {
        return Err(BrowserError::LoginRequired);
    }
    if facts.challenge {
        return Err(BrowserError::HumanCheckRequired);
    }
    if facts.login || is_login_path(&path) {
        return Err(BrowserError::LoginRequired);
    }
    if facts.quota {
        return Err(BrowserError::QuotaExhausted);
    }
    Ok(())
}

pub fn parse_duet_snapshot(value: &Value, receipts: &Receipts) -> Result<DuetSnapshot> {
    let mut snap: DuetSnapshot =
        serde_json::from_value(value.clone()).map_err(|_| BrowserError::PageChanged)?;
    if snap.code != "ok" {
        let code = if snap.code.is_empty() {
            "browser_page_changed".to_string()
        } else {
            snap.code.clone()
        };
        return Err(BrowserError::from_code(&code));
    }
    if let Some(identity) = &snap.identity {
        snap.identity_hash = Some(receipts.identity(identity)?);
    }
    Ok(snap)
}

fn parse_ts(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn ts_gte(a: &str, b: &str) -> bool {
    match (parse_ts(a), parse_ts(b)) {
        (Some(x), Some(y)) => x >= y,
        _ => a >= b,
    }
}

// ---------------------------------------------------------------- ask engine

pub(crate) fn valid_job_id(id: &str) -> bool {
    // /^[A-Za-z0-9._:-]{1,96}$/
    !id.is_empty()
        && id.len() <= 96
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// The mjs `BrowserDriver.ask` orchestration, generic over the page
/// session. Cancellation is polled via `cancelled`; crossing the send
/// fence (`click_started` receipt) makes any later failure `Uncertain`.
pub async fn run_ask<S: PageSession>(
    session: &S,
    receipts: &Receipts,
    cfg: &DriverConfig,
    job_id: &str,
    prompt: &str,
    timeout_secs: f64,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> AskReply {
    if !valid_job_id(job_id)
        || prompt.trim().is_empty()
        || prompt.contains('\0')
        || prompt.len() > crate::MAX_ENVELOPE
        || !timeout_secs.is_finite()
        || !(1.0..=86400.0).contains(&timeout_secs)
    {
        return AskReply::failed("invalid_browser_request");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_secs);
    let remaining = |session: &S| -> Result<()> {
        if session.is_closed() || cancelled() || std::time::Instant::now() >= deadline {
            Err(BrowserError::TurnTimeout)
        } else {
            Ok(())
        }
    };

    let mut attempted = false;
    let mut watch_token: Option<String> = None;
    let result: std::result::Result<AskReply, BrowserError> = async {
        if let Some(saved) = receipts.get(job_id, prompt)? {
            let (outcome, output) = match saved.phase {
                Phase::Completed => (Outcome::Completed, saved.output.clone()),
                _ => (Outcome::Uncertain, None),
            };
            return Ok(AskReply { outcome, output, code: None, replay: true });
        }
        remaining(session)?;
        if cfg.provider == Provider::Musemation {
            session.navigate("https://muse.ai/thread/new").await?;
        }
        let facts = loop {
            remaining(session)?;
            let f = session.facts().await?;
            if f.ready {
                break f;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };
        if facts.draft {
            return Err(BrowserError::DraftPresent);
        }
        let mut base_items: Vec<DuetItem> = Vec::new();
        let mut base_identity: Option<Value> = None;
        let mut base_muse: Option<MuseSnapshot> = None;
        if cfg.provider == Provider::Duetomation {
            let channel = cfg.channel.as_deref().unwrap_or("");
            let base = session.duet_snapshot(receipts, true, channel).await?;
            if base.working != Some(false) {
                return Err(BrowserError::ProviderBusy);
            }
            base_identity = base.identity.clone();
            base_items = base.items;
        } else {
            let v = session.eval_fn(EvalKind::MuseSnapshot, Value::Null).await?;
            let snap: MuseSnapshot =
                serde_json::from_value(v).map_err(|_| BrowserError::PageChanged)?;
            let (_, _, path) = href_parts(&snap.href).ok_or(BrowserError::PageChanged)?;
            if path.trim_end_matches('/') != "/thread/new"
                || snap.user_count > 0
                || snap.agent_count > 0
                || snap.generating
                || snap.approval
            {
                return Err(BrowserError::FreshThreadUnverified);
            }
            base_muse = Some(snap);
        }
        let token = uuid::Uuid::new_v4().to_string();
        watch_token = Some(token.clone());
        let watched_arg = match cfg.provider {
            Provider::Duetomation => {
                // mjs reuses `base.identity` from the snapshot above.
                json!({"token": token, "channel": cfg.channel.clone().unwrap_or_default(),
                       "identity": base_identity.clone().unwrap_or(Value::Null)})
            }
            Provider::Musemation => json!({"token": token}),
        };
        let watched = session
            .eval_fn(
                match cfg.provider {
                    Provider::Duetomation => EvalKind::StartDuetWatch,
                    Provider::Musemation => EvalKind::StartMuseWatch,
                },
                watched_arg,
            )
            .await?;
        if watched.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(BrowserError::ActivityUnavailable);
        }
        let filled = session
            .eval_fn(
                EvalKind::Compose,
                json!({"provider": cfg.provider.canonical(), "prompt": prompt}),
            )
            .await?;
        if filled.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let code = filled.get("code").and_then(|v| v.as_str()).unwrap_or("browser_composer_changed");
            return Err(BrowserError::from_code(code));
        }
        loop {
            remaining(session)?;
            session.facts().await?;
            let ready = session
                .eval_fn(
                    EvalKind::SendReady,
                    json!({"provider": cfg.provider.canonical(), "prompt": prompt, "click": false}),
                )
                .await?;
            if ready.as_bool() == Some(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if cfg.provider == Provider::Duetomation {
            let base = session
                .duet_snapshot(receipts, true, cfg.channel.as_deref().unwrap_or(""))
                .await?;
            if base.working != Some(false) {
                return Err(BrowserError::ProviderBusy);
            }
            base_items = base.items;
        }
        remaining(session)?;
        receipts.save(job_id, prompt, Phase::ClickStarted, None)?;
        attempted = true;
        let clicked = session
            .eval_fn(
                EvalKind::SendReady,
                json!({"provider": cfg.provider.canonical(), "prompt": prompt, "click": true, "token": token}),
            )
            .await?;
        if clicked.as_bool() != Some(true) {
            return Err(BrowserError::SendUnconfirmed);
        }
        let output = match cfg.provider {
            Provider::Duetomation => {
                wait_duet(session, receipts, cfg, job_id, prompt, &base_items, &token, &deadline, cancelled).await?
            }
            Provider::Musemation => {
                wait_muse(session, cfg, prompt, base_muse.as_ref().unwrap(), &token, &deadline, cancelled).await?
            }
        };
        if output.trim().is_empty() || output.contains('\0') || output.len() > MAX_OUTPUT_BYTES {
            return Err(BrowserError::OutputInvalid);
        }
        receipts.save(job_id, prompt, Phase::Completed, Some(&output))?;
        Ok(AskReply { outcome: Outcome::Completed, output: Some(output), code: None, replay: false })
    }
    .await;

    if let Some(token) = &watch_token {
        let _ = session.eval_fn(EvalKind::StopWatch, json!(token)).await;
    }
    match result {
        Ok(reply) => reply,
        Err(e) => {
            let outcome = if attempted {
                Outcome::Uncertain
            } else {
                match e {
                    BrowserError::LoginRequired => Outcome::LoginRequired,
                    BrowserError::QuotaExhausted => Outcome::QuotaExhausted,
                    _ => Outcome::Failed,
                }
            };
            AskReply {
                outcome,
                output: None,
                code: Some(e.code()),
                replay: false,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_duet<S: PageSession>(
    session: &S,
    receipts: &Receipts,
    cfg: &DriverConfig,
    job_id: &str,
    prompt: &str,
    base_items: &[DuetItem],
    token: &str,
    deadline: &std::time::Instant,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Result<String> {
    let prior: Vec<String> = base_items.iter().map(|i| i.id.clone()).collect();
    let mut acknowledged: Option<DuetItem> = None;
    let mut last = String::new();
    let mut stable_at = std::time::Instant::now();
    loop {
        if session.is_closed() || cancelled() || std::time::Instant::now() >= *deadline {
            return Err(BrowserError::TurnTimeout);
        }
        let state = session
            .duet_snapshot(receipts, false, cfg.channel.as_deref().unwrap_or(""))
            .await?;
        let watch_v = session
            .eval_fn(EvalKind::ReadDuetWatch, json!(token))
            .await?;
        if watch_v.is_null() {
            return Err(BrowserError::ActivityDisconnected);
        }
        let watch: DuetWatch =
            serde_json::from_value(watch_v).map_err(|_| BrowserError::ActivityDisconnected)?;
        if !watch.armed || !watch.connected || watch.closed || watch.error.is_some() {
            return Err(BrowserError::ActivityDisconnected);
        }
        let fresh: Vec<&DuetItem> = state
            .items
            .iter()
            .filter(|i| !prior.contains(&i.id))
            .collect();
        let owner: Vec<&&DuetItem> = fresh.iter().filter(|i| i.role == "owner").collect();
        if owner.len() > 1 || (owner.len() == 1 && owner[0].text.trim() != prompt.trim()) {
            return Err(BrowserError::ConcurrentUserMessage);
        }
        if acknowledged.is_none() && owner.len() == 1 {
            acknowledged = Some((*owner[0]).clone());
            receipts.save(job_id, prompt, Phase::Acknowledged, None)?;
        }
        if let Some(ack) = &acknowledged {
            if !state.items.iter().any(|i| i.id == ack.id) {
                return Err(BrowserError::TimelineWindowExceeded);
            }
        }
        if fresh.iter().any(|i| i.role == "other") {
            return Err(BrowserError::ChannelChanged);
        }
        let text = match &acknowledged {
            Some(ack) => fresh
                .iter()
                .filter(|i| i.role == "assistant" && ts_gte(&i.at, &ack.at))
                .map(|i| i.text.clone())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
            None => String::new(),
        };
        if text != last || watch.active != Some(false) {
            last = text.clone();
            stable_at = std::time::Instant::now();
        }
        if acknowledged.is_some()
            && watch.saw_generation
            && watch.ended
            && !text.is_empty()
            && watch.active == Some(false)
            && stable_at.elapsed() >= Duration::from_millis(cfg.stable_ms)
        {
            return Ok(text);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_muse<S: PageSession>(
    session: &S,
    cfg: &DriverConfig,
    prompt: &str,
    base: &MuseSnapshot,
    token: &str,
    deadline: &std::time::Instant,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> Result<String> {
    let mut acknowledged = false;
    let mut thread: Option<String> = None;
    let mut last = String::new();
    let mut stable_at = std::time::Instant::now();
    loop {
        if session.is_closed() || cancelled() || std::time::Instant::now() >= *deadline {
            return Err(BrowserError::TurnTimeout);
        }
        session.facts().await?;
        let v = session
            .eval_fn(EvalKind::MuseSnapshot, json!(token))
            .await?;
        let state: MuseSnapshot =
            serde_json::from_value(v).map_err(|_| BrowserError::PageChanged)?;
        let (scheme, host, path) = href_parts(&state.href).ok_or(BrowserError::ThreadChanged)?;
        if scheme != "https" || host != "muse.ai" || !is_muse_thread_path(&path) {
            return Err(BrowserError::ThreadChanged);
        }
        if state.approval {
            return Err(BrowserError::ApprovalRequired);
        }
        let watch = state
            .watch
            .as_ref()
            .ok_or(BrowserError::ActivityDisconnected)?;
        if !watch.armed {
            return Err(BrowserError::ActivityDisconnected);
        }
        if state.user_count > base.user_count + 1 {
            return Err(BrowserError::ConcurrentUserMessage);
        }
        let path_trim = path.trim_end_matches('/').to_string();
        if !acknowledged
            && state.user_count == base.user_count + 1
            && state.last_user == prompt.trim()
            && state.input_empty
            && path_trim != "/thread/new"
        {
            acknowledged = true;
            thread = Some(path_trim.clone());
        }
        if acknowledged
            && (state.user_count != base.user_count + 1 || state.last_user != prompt.trim())
        {
            return Err(BrowserError::UserMessageChanged);
        }
        if let Some(t) = &thread {
            if *t != path_trim {
                return Err(BrowserError::ThreadChanged);
            }
        }
        if state.text != last || state.generating {
            last = state.text.clone();
            stable_at = std::time::Instant::now();
        }
        if acknowledged
            && watch.saw_generation
            && watch.ended
            && state.agent_count > base.agent_count
            && !state.text.is_empty()
            && !state.generating
            && stable_at.elapsed() >= Duration::from_millis(cfg.stable_ms)
        {
            return Ok(state.text.clone());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn is_muse_thread_path(path: &str) -> bool {
    // /^\/thread\/[A-Za-z0-9_-]+\/?$/
    let t = path.trim_end_matches('/');
    match t.strip_prefix("/thread/") {
        Some(id) => {
            !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }
        None => false,
    }
}

// ---------------------------------------------------------------- status engine

/// The mjs `BrowserDriver.status` orchestration, generic over the session.
pub async fn run_status<S: PageSession>(
    session: &S,
    receipts: &Receipts,
    cfg: &DriverConfig,
    closed: bool,
    busy: bool,
    dead: bool,
) -> Status {
    let mk = |code: &str, ready: bool| Status::details(cfg.provider, code, ready, closed || dead);
    if closed {
        return mk("browser_closed", false);
    }
    if busy {
        return mk("browser_busy", false);
    }
    let attempt: Result<Status> = async {
        let facts = session.facts().await?;
        let (_, _, path) = href_parts(&facts.href).ok_or(BrowserError::LoginRequired)?;
        if cfg.provider == Provider::Duetomation
            && cfg.channel.is_none()
            && !path.starts_with("/duet/chan_")
        {
            return Ok(mk("browser_channel_required", false));
        }
        if !facts.ready {
            return Ok(mk("browser_page_not_ready", false));
        }
        if facts.draft {
            return Ok(mk("browser_draft_present", false));
        }
        match cfg.provider {
            Provider::Duetomation => {
                if cfg.channel.is_none() {
                    let Some(selected) = extract_channel(&path) else {
                        return Ok(mk("browser_channel_required", false));
                    };
                    let checked = session.duet_snapshot(receipts, false, &selected).await?;
                    let mut s = mk("browser_channel_selected", false);
                    s.account_identity_verified = true;
                    s.channel = checked.channel.or(Some(selected));
                    return Ok(s);
                }
                let channel = cfg.channel.clone().unwrap_or_default();
                let state = session.duet_snapshot(receipts, true, &channel).await?;
                let ready = state.working == Some(false);
                let mut s = mk(
                    if ready {
                        "ready"
                    } else {
                        "browser_provider_busy"
                    },
                    ready,
                );
                s.account_identity_verified = true;
                s.account_identity_sha256 = state.identity_hash;
                s.channel = Some(channel);
                Ok(s)
            }
            Provider::Musemation => {
                let v = session.eval_fn(EvalKind::MuseSnapshot, Value::Null).await?;
                let snap: MuseSnapshot =
                    serde_json::from_value(v).map_err(|_| BrowserError::PageChanged)?;
                let busy_now = snap.generating || snap.approval;
                Ok(mk(
                    if busy_now {
                        "browser_provider_busy"
                    } else {
                        "ready"
                    },
                    !busy_now,
                ))
            }
        }
    }
    .await;
    match attempt {
        Ok(s) => s,
        Err(e) => mk(&e.code(), false),
    }
}

// ---------------------------------------------------------------- driver trait

/// Full driver surface: turn engine plus the browser operations.
/// Implementations: `CdpDriver` (chromiumoxide) and `MockDriver` (tests).
#[async_trait::async_trait]
pub trait BrowserDriver: Send + Sync {
    fn provider(&self) -> Provider;
    fn is_closed(&self) -> bool;
    fn is_busy(&self) -> bool;
    fn last_code(&self) -> String;

    async fn start(&self) -> Result<()>;
    async fn status(&self) -> Status;
    async fn ask(
        &self,
        job_id: &str,
        prompt: &str,
        timeout_secs: f64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> AskReply;

    async fn facts(&self) -> Result<PageFacts>;
    async fn goto(&self, url: &str) -> Result<()>;
    /// Raw evaluate of a fixed expression string (diagnostics/tests).
    async fn evaluate(&self, expression: &str) -> Result<Value>;
    async fn screenshot(&self, full_page: bool) -> Result<Vec<u8>>;
    async fn dump_page(&self, url: Option<&str>) -> Result<PageDump>;
    async fn probe_selectors(&self) -> Result<BTreeMap<String, i64>>;

    async fn list_channels(&self) -> Result<Vec<ChannelInfo>>;
    async fn send_message(&self, message: &str, channel_id: Option<&str>) -> Result<SendResult>;
    async fn read_thread(&self, channel_id: Option<&str>, limit: usize)
        -> Result<Vec<MessageInfo>>;
    async fn search_history(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>>;
    async fn list_tasks(&self, status: Option<&str>) -> Result<Vec<TaskInfo>>;
    async fn get_task(&self, id: &str) -> Result<TaskInfo>;
    async fn list_approvals(&self) -> Result<Vec<ApprovalInfo>>;
    async fn respond_to_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<(bool, Option<String>)>;
    async fn get_brief(&self, date: Option<&str>) -> Result<String>;
    async fn list_connectors(&self) -> Result<Vec<ConnectorInfo>>;

    async fn is_authenticated(&self) -> Result<AuthProbe>;
    async fn login(&self, wait: Duration) -> Result<LoginResult>;
    async fn export_cookies(&self) -> Result<Vec<crate::session::Cookie>>;
    async fn import_cookies(&self, cookies: &[crate::session::Cookie]) -> Result<usize>;

    /// Idempotent close.
    async fn close(&self) -> Result<()>;
}

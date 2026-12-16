//! Chromium driver over CDP via `chromiumoxide` 0.7.
//!
//! Transport choice (vs raw `tokio-tungstenite` CDP): chromiumoxide is
//! the workspace-pinned CDP stack — it manages process launch, the
//! debugging websocket, flattened sessions and typed domain commands.
//! The spec driver (`browser_driver.mjs`) speaks raw CDP over
//! `--remote-debugging-pipe` fds 3/4, which Rust/tokio cannot own
//! ergonomically; chromiumoxide's websocket transport is wire-compatible
//! (same CDP domains: Target/Page/Runtime/Network) and keeps launch
//! args/profile handling in one typed place. The fixed in-page function
//! set (`page_js`) is carried over unchanged.
//!
//! Lifecycle mirrors browser `BrowserDriver`: persistent profile dir
//! (cookies/localStorage survive restarts), cookie injection from the
//! session file at start, `storageState` export after interactive login.

use crate::driver::*;
use crate::error::{BrowserError, Result};
use crate::page_js;
use crate::probe;
use crate::receipts::Receipts;
use crate::selectors::routes;
use crate::selectors::selectors as sel;
use crate::session::{Cookie, SessionStore, StorageState};
use chromiumoxide::cdp::browser_protocol::emulation::SetFocusEmulationEnabledParams;
use chromiumoxide::cdp::browser_protocol::network::{CookieParam, CookieSameSite, TimeSinceEpoch};
use chromiumoxide::cdp::browser_protocol::page::{CaptureScreenshotParams, GetLayoutMetricsParams};
use chromiumoxide::cdp::browser_protocol::target::GetTargetsParams;
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const NAV_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

struct CdpInner {
    browser: Option<Browser>,
    page: Option<Page>,
    handler_task: Option<tokio::task::JoinHandle<()>>,
    last_code: String,
    dead: bool,
}

pub struct CdpDriver {
    cfg: DriverConfig,
    receipts: Receipts,
    inner: Mutex<CdpInner>,
    startup: tokio::sync::Mutex<()>,
    busy: AtomicBool,
    closed: AtomicBool,
    window_warned: probe::Latch,
}

impl CdpDriver {
    pub fn new(cfg: DriverConfig) -> Self {
        let receipts = Receipts::new(cfg.receipts_dir.clone(), cfg.provider.canonical());
        CdpDriver {
            cfg,
            receipts,
            startup: tokio::sync::Mutex::new(()),
            inner: Mutex::new(CdpInner {
                browser: None,
                page: None,
                handler_task: None,
                last_code: "browser_starting".to_string(),
                dead: false,
            }),
            busy: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            window_warned: probe::Latch::default(),
        }
    }

    fn note_no_window(&self) {
        if self.window_warned.first() {
            tracing::warn!("attached browser has no window; not creating one");
        } else {
            tracing::debug!("attached browser still has no window");
        }
    }

    /// Launch Chromium, returning the browser handle, the connection
    /// handler task input, and (headed macOS only) the bundle id of the
    /// frontmost app at launch time, so `start()` can hand focus back.
    async fn launch(&self) -> Result<(Browser, chromiumoxide::Handler, Option<String>)> {
        // Remember who had focus before a headed macOS launch: a GUI
        // Chromium activates itself at startup, and `start()` restores
        // this app once the page is up. Best-effort by design — a failed
        // query just means no restore happens.
        #[cfg(target_os = "macos")]
        let frontmost = if self.cfg.headless {
            None
        } else {
            crate::focus::frontmost_bundle_id().await
        };
        #[cfg(not(target_os = "macos"))]
        let frontmost = None;
        let mut builder = BrowserConfig::builder()
            .user_data_dir(self.cfg.profile_dir.clone())
            .window_size(1440, 900)
            .launch_timeout(Duration::from_secs(35))
            .request_timeout(self.cfg.timeout);
        if let Some((x, y, width, height)) = self.cfg.window_bounds {
            builder = builder
                .window_size(width, height)
                .arg(format!("--window-position={x},{y}"));
        }
        if self.cfg.headless {
            builder = builder.new_headless_mode();
        } else {
            builder = builder.with_head();
        }
        // Lift sandbox/headless flags out of chromium_args (core Config
        // ships "--headless=new" + "--no-sandbox"); pass the rest through.
        let mut extra_args: Vec<String> = Vec::new();
        for arg in &self.cfg.chromium_args {
            if arg == "--no-sandbox" {
                builder = builder.no_sandbox();
            } else if arg.starts_with("--headless") {
                // already mapped above
            } else {
                extra_args.push(arg.clone());
            }
        }
        // Fixed launch args from browser_driver.mjs CdpPipe.launch.
        for arg in [
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-dev-shm-usage",
            "--disable-background-networking",
        ] {
            builder = builder.arg(arg);
        }
        builder = builder.args(extra_args);
        if let Some(chromium) = &self.cfg.chromium {
            builder = builder.chrome_executable(chromium.clone());
        }
        let config = builder.build().map_err(|_| BrowserError::ChromiumMissing)?;
        let (browser, handler) = Browser::launch(config).await.map_err(|e| {
            tracing::warn!(error = %e, "chromium launch failed");
            BrowserError::DriverUnavailable
        })?;
        Ok((browser, handler, frontmost))
    }

    fn set_code(&self, code: &str) {
        self.inner.lock().unwrap().last_code = code.to_string();
    }

    async fn attached_status(&self, closed: bool, dead: bool) -> Option<Status> {
        if closed || self.is_busy() || self.inner.lock().unwrap().page.is_some() {
            return None;
        }
        let endpoint = self.cfg.attach.as_deref()?;
        let provider = self.cfg.provider;
        let mk = |code: &str, ready: bool| {
            Status::details(provider, code, ready, dead).with_probe_source()
        };
        let found = match probe::fetch(endpoint, PROBE_TIMEOUT).await? {
            Ok(found) => found,
            Err(e) => return Some(mk(&e.code(), false)),
        };
        if !probe::may_open_tab(&found) {
            return Some(mk(&BrowserError::WindowRequired.code(), false));
        }
        if let Err(e) = probe::session_state(provider, &found.pages) {
            return Some(mk(&e.code(), false));
        }
        let unbound = provider != Provider::Duetomation || self.cfg.channel.is_none();
        Some(if unbound {
            mk("ready", true)
        } else {
            mk("browser_starting", false)
        })
    }

    fn page_handle(&self) -> Result<Page> {
        self.inner
            .lock()
            .unwrap()
            .page
            .clone()
            .ok_or(BrowserError::Disconnected)
    }

    /// First page target the handler already knows about. The handler
    /// auto-attaches (`Target.attachToTarget`, no activation side
    /// effect) every discovered page target, but that handshake is
    /// async right after connect/launch, so poll briefly before giving
    /// up and letting the caller create one.
    async fn existing_page(browser: &Browser) -> Option<Page> {
        for _ in 0..40 {
            if let Ok(mut pages) = browser.pages().await {
                if let Some(page) = pages.drain(..).next() {
                    return Some(page);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    async fn require_window(browser: &Browser) -> Result<()> {
        let targets =
            tokio::time::timeout(PROBE_TIMEOUT, browser.execute(GetTargetsParams::default()))
                .await
                .map_err(|_| BrowserError::ProtocolTimeout)?
                .map_err(|e| cdp_err(&e.to_string()))?;
        if targets
            .result
            .target_infos
            .iter()
            .any(|t| t.r#type == "page")
        {
            return Ok(());
        }
        let headless = browser
            .version()
            .await
            .map(|v| v.product.starts_with("HeadlessChrome"))
            .unwrap_or(false);
        if headless {
            Ok(())
        } else {
            Err(BrowserError::WindowRequired)
        }
    }

    async fn eval_value(&self, expression: String) -> Result<Value> {
        let page = self.page_handle()?;
        let params = EvaluateParams::builder()
            .expression(expression)
            .await_promise(true)
            .return_by_value(true)
            .user_gesture(false)
            .build()
            .map_err(BrowserError::Cdp)?;
        let result = page
            .evaluate(params)
            .await
            .map_err(|e| cdp_err(&e.to_string()))?;
        result
            .into_value::<Value>()
            .map_err(|_| BrowserError::PageChanged)
    }

    async fn eval_fn_src(&self, src: &str, arg: Value) -> Result<Value> {
        let expr = format!("({src})({arg})");
        self.eval_value(expr).await
    }

    async fn goto_url(&self, url: &str) -> Result<()> {
        let page = self.page_handle()?;
        page.goto(url)
            .await
            .map_err(|_| BrowserError::NavigationFailed)?;
        // Settle: poll readyState like the mjs Page.navigate loop.
        let deadline = std::time::Instant::now() + NAV_TIMEOUT;
        loop {
            let ready = self
                .eval_fn_src(page_js::READY_STATE_COMPLETE, Value::Null)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if ready {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(BrowserError::NavigationTimeout);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn goto_route(&self, route: &str) -> Result<String> {
        self.start().await?;
        let target = format!(
            "{}{}",
            self.cfg.base_url.trim_end_matches('/'),
            if route.starts_with('/') {
                route.to_string()
            } else {
                format!("/{route}")
            }
        );
        let current = self.page_url().await.unwrap_or_default();
        if current != target {
            self.goto_url(&target).await?;
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        Ok(target)
    }

    async fn page_url(&self) -> Option<String> {
        let page = self.page_handle().ok()?;
        page.url().await.ok().flatten()
    }

    async fn wait_visible(&self, selector: &str) -> Result<()> {
        let deadline = std::time::Instant::now() + self.cfg.timeout;
        loop {
            let visible = self
                .eval_value(page_js::any_visible_expr(selector))
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if visible {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(BrowserError::PageChanged);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn eval_map<T: serde::de::DeserializeOwned>(
        &self,
        src: &str,
        selector: &str,
    ) -> Result<T> {
        let v = self.eval_fn_src(src, json!(selector)).await?;
        serde_json::from_value(v).map_err(|_| BrowserError::PageChanged)
    }

    /// True only when the live browser profile holds a non-empty
    /// `sessionKey` cookie (CDP sees HttpOnly cookies;
    /// `document.cookie` never does).
    async fn has_live_session_key(&self) -> bool {
        match self.export_cookies().await {
            Ok(cookies) => cookies
                .iter()
                .any(|c| c.name == "sessionKey" && !c.value.trim().is_empty()),
            Err(_) => false,
        }
    }

    async fn save_session(&self) -> bool {
        let Some(file) = &self.cfg.session_file else {
            return false;
        };
        match self.export_cookies().await {
            Ok(cookies) => {
                // Never persist (or overwrite a valid stored session
                // with) a keyless export: that is what previously
                // saved a Cloudflare-only session.json and reported
                // it as authenticated.
                let has_key = cookies
                    .iter()
                    .any(|c| c.name == "sessionKey" && !c.value.trim().is_empty());
                if !has_key {
                    return false;
                }
                let store = SessionStore::new(file.clone());
                store
                    .write(StorageState {
                        cookies,
                        origins: Vec::new(),
                        ..Default::default()
                    })
                    .is_ok()
            }
            Err(_) => false,
        }
    }
}

fn attach_failure_kind(e: &chromiumoxide::error::CdpError) -> &'static str {
    use chromiumoxide::error::CdpError;
    match e {
        CdpError::Ws(_) | CdpError::Io(_) => "connection",
        CdpError::Timeout => "timeout",
        CdpError::Serde(_) | CdpError::DecodeError(_) => "invalid_response",
        _ => "other",
    }
}

fn cdp_err(msg: &str) -> BrowserError {
    let low = msg.to_lowercase();
    if low.contains("closed") || low.contains("channel") || low.contains("disconnect") {
        BrowserError::Disconnected
    } else {
        BrowserError::Cdp(msg.to_string())
    }
}

#[async_trait::async_trait]
impl PageSession for CdpDriver {
    fn provider(&self) -> Provider {
        self.cfg.provider
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.inner.lock().unwrap().dead
    }

    async fn facts_raw(&self) -> Result<PageFacts> {
        let v = self
            .eval_fn_src(page_js::PAGE_FACTS, json!(self.cfg.provider.canonical()))
            .await?;
        serde_json::from_value(v).map_err(|_| BrowserError::PageChanged)
    }

    async fn eval_fn(&self, kind: EvalKind, arg: Value) -> Result<Value> {
        let src = match kind {
            EvalKind::Compose => page_js::COMPOSE,
            EvalKind::SendReady => page_js::SEND_READY,
            EvalKind::StartDuetWatch => page_js::START_DUET_WATCH,
            EvalKind::StartMuseWatch => page_js::START_MUSE_WATCH,
            EvalKind::ReadDuetWatch => page_js::READ_DUET_WATCH,
            EvalKind::StopWatch => page_js::STOP_WATCH,
            EvalKind::DuetSnapshot => page_js::DUET_SNAPSHOT,
            EvalKind::MuseSnapshot => page_js::MUSE_SNAPSHOT,
        };
        self.eval_fn_src(src, arg).await
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        self.goto_url(url).await
    }
}

#[async_trait::async_trait]
impl BrowserDriver for CdpDriver {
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
        self.inner.lock().unwrap().last_code.clone()
    }

    async fn start(&self) -> Result<()> {
        let _startup = self.startup.lock().await;
        if self.inner.lock().unwrap().page.is_some() {
            return Ok(());
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(BrowserError::Closed);
        }
        let (browser, mut handler, frontmost) = match &self.cfg.attach {
            Some(url) => {
                match probe::fetch(url, PROBE_TIMEOUT).await {
                    Some(Err(e)) => {
                        tracing::warn!(code = %e.code(), "attached browser probe failed; not opening a tab");
                        return Err(e);
                    }
                    Some(Ok(listing)) if !probe::may_open_tab(&listing) => {
                        self.note_no_window();
                        return Err(BrowserError::WindowRequired);
                    }
                    _ => {}
                }
                let (b, h) = Browser::connect(url.as_str()).await.map_err(|e| {
                    tracing::warn!(kind = attach_failure_kind(&e), "browser attach failed");
                    BrowserError::DriverUnavailable
                })?;
                // Attached to a browser we do not own: creating nothing,
                // so there is no launch focus to restore either.
                (b, h, None)
            }
            None => self.launch().await?,
        };
        let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
        if self.cfg.attach.is_some() {
            if let Err(e) = Self::require_window(&browser).await {
                handler_task.abort();
                if matches!(e, BrowserError::WindowRequired) {
                    self.note_no_window();
                }
                return Err(e);
            }
        }
        if let (Some(file), None) = (&self.cfg.session_file, &self.cfg.attach) {
            if let Some(state) = SessionStore::new(file.clone()).read() {
                if !state.cookies.is_empty() {
                    browser
                        .set_cookies(state.cookies.iter().map(cookie_to_param).collect())
                        .await
                        .map_err(|e| cdp_err(&e.to_string()))?;
                }
            }
        }
        let page = if self.cfg.attach.is_some() {
            // Attached to a user's browser: never hijack an existing tab
            // (start() navigates the page it picks, which would yank the
            // user's tab away) — open a dedicated background tab instead.
            browser
                .new_page(crate::focus::new_target_params("about:blank"))
                .await
                .map_err(|e| cdp_err(&e.to_string()))?
        } else {
            // Reuse the tab Chromium already opened at startup instead of
            // Target.createTarget-ing a new one on every (re)start: each
            // extra target activates the window on macOS and piles up
            // tabs in the persistent profile.
            match Self::existing_page(&browser).await {
                Some(page) => page,
                None => browser
                    .new_page(crate::focus::new_target_params("about:blank"))
                    .await
                    .map_err(|e| cdp_err(&e.to_string()))?,
            }
        };

        {
            let mut inner = self.inner.lock().unwrap();
            inner.browser = Some(browser);
            inner.page = Some(page.clone());
            inner.handler_task = Some(handler_task);
        }

        // Fake page focus inside the renderer (:focus styles,
        // document.hasFocus, the DOM focus() calls in page_js) while the
        // OS window stays in the background — unlike Target.activateTarget
        // this never touches window activation.
        if let Err(e) = page
            .execute(SetFocusEmulationEnabledParams::new(true))
            .await
        {
            tracing::debug!(error = %e, "focus emulation unavailable; continuing without it");
        }

        self.goto_url(&self.cfg.url.clone()).await?;
        // A headed macOS launch stole focus to raise Chromium; hand it
        // back to the pre-launch front app — but only if the front app
        // actually changed, and never for headless/attach. See focus.rs
        // for why interactive login() does not re-activate the window.
        crate::focus::restore_frontmost(self.cfg.headless, frontmost).await;
        self.window_warned.reset();
        self.set_code("browser_page_not_ready");
        Ok(())
    }

    async fn status(&self) -> Status {
        let (closed, dead) = {
            let inner = self.inner.lock().unwrap();
            (self.closed.load(Ordering::SeqCst), inner.dead)
        };
        if let Some(s) = self.attached_status(closed, dead).await {
            self.set_code(&s.code);
            return s;
        }
        let s = run_status(
            self,
            &self.receipts,
            &self.cfg,
            closed,
            self.is_busy(),
            dead,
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
        self.goto_url(url).await
    }

    async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.eval_value(expression.to_string()).await
    }

    async fn screenshot(&self, full_page: bool) -> Result<Vec<u8>> {
        use chromiumoxide::cdp::browser_protocol::emulation::{
            ClearDeviceMetricsOverrideParams, SetDeviceMetricsOverrideParams,
        };
        let page = self.page_handle()?;
        // Never use chromiumoxide's `Page::screenshot` here: it prepends
        // `Target.activateTarget`, which makes the Chromium window key on
        // macOS and steals focus on every screenshot (the MCP tool calls
        // this path). Send `Page.captureScreenshot` directly on the
        // session instead; focus emulation (set in start()) keeps the
        // renderer producing a focused-page capture while backgrounded.
        let mut cdp_params = CaptureScreenshotParams::default();
        if full_page {
            let metrics = page
                .execute(GetLayoutMetricsParams::default())
                .await
                .map_err(|e| cdp_err(&e.to_string()))?
                .result;
            let (width, height) = (
                metrics.css_content_size.width,
                metrics.css_content_size.height,
            );
            cdp_params.clip = Some(
                crate::focus::full_page_clip(width, height)
                    .ok_or_else(|| BrowserError::Cdp("implausible layout metrics".to_string()))?,
            );
            page.execute(SetDeviceMetricsOverrideParams::new(
                width as i64,
                height as i64,
                1.,
                false,
            ))
            .await
            .map_err(|e| cdp_err(&e.to_string()))?;
        }
        let res = page
            .execute(cdp_params)
            .await
            .map_err(|e| cdp_err(&e.to_string()))?;
        if full_page {
            let _ = page.execute(ClearDeviceMetricsOverrideParams {}).await;
        }
        let data: &str = res.result.data.as_ref();
        crate::focus::base64_decode(data)
            .ok_or_else(|| BrowserError::Cdp("screenshot base64 decode failed".to_string()))
    }

    async fn dump_page(&self, url: Option<&str>) -> Result<PageDump> {
        if let Some(u) = url {
            self.goto_route(u).await?;
        }
        let v = self.eval_fn_src(page_js::DUMP_PAGE, Value::Null).await?;
        serde_json::from_value(v).map_err(|_| BrowserError::PageChanged)
    }

    async fn probe_selectors(&self) -> Result<BTreeMap<String, i64>> {
        let mut out = BTreeMap::new();
        for (name, selector) in sel::ALL {
            let n = self
                .eval_value(page_js::count_expr(selector))
                .await
                .ok()
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            out.insert(name.to_string(), n);
        }
        Ok(out)
    }

    async fn list_channels(&self) -> Result<Vec<ChannelInfo>> {
        self.goto_route(routes::DUET).await?;
        self.wait_visible(sel::CHANNEL_ITEM).await?;
        self.eval_map(page_js::MAP_CHANNELS, sel::CHANNEL_ITEM)
            .await
    }

    async fn send_message(&self, message: &str, channel_id: Option<&str>) -> Result<SendResult> {
        let route = match channel_id {
            Some(id) => routes::channel(id),
            None => routes::DUET.to_string(),
        };
        let target = self.goto_route(&route).await?;
        self.wait_visible(sel::COMPOSER).await?;
        if channel_id.is_some() {
            let url = self.page_url().await.ok_or(BrowserError::ChannelChanged)?;
            if url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .trim_end_matches('/')
                != target
            {
                return Err(BrowserError::ChannelChanged);
            }
        }
        let before = self
            .eval_value(page_js::count_expr(sel::MESSAGE_ITEM))
            .await
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let filled = self
            .eval_fn_src(
                page_js::SEND_IN_PAGE,
                json!({"composerSel": sel::COMPOSER, "messageSel": sel::MESSAGE_ITEM, "message": message}),
            )
            .await?;
        if filled.get("draft").and_then(|v| v.as_bool()) == Some(true) {
            return Err(BrowserError::DraftPresent);
        }
        if filled.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Ok(SendResult {
                sent: false,
                messages: before,
            });
        }
        // Enter fallback (send button click lives in SEND_IN_PAGE's
        // caller-side probe below when a clickable button exists).
        let clicked = self
            .eval_value(format!(
                "(() => {{ const button = [...document.querySelectorAll({})].find(el => !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length) && !el.disabled); if (!button) return false; button.click(); return true; }})()",
                serde_json::to_string(sel::SEND_BUTTON).unwrap_or_default()
            ))
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !clicked {
            let _ = self
                .eval_value(
                    "document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true})) === undefined"
                        .to_string(),
                )
                .await;
        }
        let deadline =
            std::time::Instant::now() + std::cmp::min(self.cfg.timeout, Duration::from_secs(15));
        let mut after = before;
        while std::time::Instant::now() < deadline {
            after = self
                .eval_value(page_js::count_expr(sel::MESSAGE_ITEM))
                .await
                .ok()
                .and_then(|v| v.as_u64())
                .unwrap_or(before as u64) as usize;
            if after > before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(SendResult {
            sent: after > before,
            messages: after,
        })
    }

    async fn read_thread(
        &self,
        channel_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MessageInfo>> {
        let route = match channel_id {
            Some(id) => routes::channel(id),
            None => routes::DUET.to_string(),
        };
        self.goto_route(&route).await?;
        let _ = self.wait_visible(sel::MESSAGE_ITEM).await;
        let items: Vec<MessageInfo> = self
            .eval_map(page_js::MAP_MESSAGES, sel::MESSAGE_ITEM)
            .await?;
        let nonempty: Vec<MessageInfo> = items.into_iter().filter(|m| !m.text.is_empty()).collect();
        let start = nonempty.len().saturating_sub(limit);
        Ok(nonempty[start..].to_vec())
    }

    async fn search_history(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.goto_route(&routes::search(query)).await?;
        let _ = self.wait_visible(sel::SEARCH_RESULT).await;
        let results: Vec<SearchResult> = self
            .eval_map(page_js::MAP_SEARCH, sel::SEARCH_RESULT)
            .await
            .unwrap_or_default();
        let filtered: Vec<SearchResult> = results
            .into_iter()
            .filter(|r| !r.text.is_empty())
            .take(limit)
            .collect();
        Ok(filtered)
    }

    async fn list_tasks(&self, status: Option<&str>) -> Result<Vec<TaskInfo>> {
        self.goto_route(routes::TASKS).await?;
        let _ = self.wait_visible(sel::TASK_ITEM).await;
        let tasks: Vec<TaskInfo> = self.eval_map(page_js::MAP_TASKS, sel::TASK_ITEM).await?;
        Ok(match status {
            Some(want) => tasks
                .into_iter()
                .filter(|t| t.status.eq_ignore_ascii_case(want))
                .collect(),
            None => tasks,
        })
    }

    async fn get_task(&self, id: &str) -> Result<TaskInfo> {
        let tasks = self.list_tasks(None).await?;
        let found = tasks.iter().find(|t| t.id == id).cloned();
        let route = match &found {
            Some(t) if t.href.is_some() => t.href.clone().unwrap(),
            _ => format!(
                "{}/{}",
                routes::TASKS,
                crate::selectors::encode_uri_component(id)
            ),
        };
        self.goto_route(&route).await?;
        let detail = self
            .eval_fn_src(
                page_js::INNER_TEXT,
                json!({"selector": "main", "limit": 4000}),
            )
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .filter(|s| !s.is_empty());
        Ok(match found {
            Some(mut t) => {
                t.detail = detail;
                t
            }
            None => TaskInfo {
                id: id.to_string(),
                title: String::new(),
                status: "unknown".to_string(),
                href: None,
                updated: None,
                detail,
            },
        })
    }

    async fn list_approvals(&self) -> Result<Vec<ApprovalInfo>> {
        if self.goto_route(routes::APPROVALS).await.is_err() {
            self.goto_route(routes::DUET).await?;
        }
        self.eval_map(page_js::MAP_APPROVALS, sel::APPROVAL_CARD)
            .await
    }

    async fn respond_to_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<(bool, Option<String>)> {
        if self.goto_route(routes::APPROVALS).await.is_err() {
            self.goto_route(routes::DUET).await?;
        }
        let v = self
            .eval_fn_src(
                page_js::RESPOND_APPROVAL,
                json!({"selector": sel::APPROVAL_CARD, "id": id, "approve": approve, "note": note}),
            )
            .await?;
        let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
        let reason = v
            .get("reason")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        if ok {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
        Ok((ok, reason))
    }

    async fn get_brief(&self, date: Option<&str>) -> Result<String> {
        let route = match date {
            Some(d) => format!(
                "{}?date={}",
                routes::BRIEF,
                crate::selectors::encode_uri_component(d)
            ),
            None => routes::BRIEF.to_string(),
        };
        self.goto_route(&route).await?;
        let v = self
            .eval_fn_src(
                page_js::INNER_TEXT,
                json!({"selector": sel::BRIEF_CONTAINER, "limit": 8000}),
            )
            .await?;
        Ok(v.as_str().unwrap_or("").to_string())
    }

    async fn list_connectors(&self) -> Result<Vec<ConnectorInfo>> {
        if self.goto_route(routes::CONNECTORS).await.is_err() {
            self.goto_route(routes::SETTINGS).await?;
        }
        let _ = self.wait_visible(sel::CONNECTOR_ITEM).await;
        self.eval_map(page_js::MAP_CONNECTORS, sel::CONNECTOR_ITEM)
            .await
    }

    async fn is_authenticated(&self) -> Result<AuthProbe> {
        if self.inner.lock().unwrap().page.is_none() {
            self.start().await?;
        }
        let url = self.page_url().await.unwrap_or_default();
        if url.is_empty() {
            self.goto_route(routes::DUET).await?;
        }
        let on_login = self
            .eval_value(page_js::any_visible_expr(sel::LOGIN_WALL))
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let facts = self.facts_raw().await?;
        let authenticated = !on_login
            && !facts.challenge
            && !facts.login
            && facts.composer
            && self.has_live_session_key().await;
        Ok(AuthProbe {
            authenticated,
            url: facts.href,
        })
    }

    async fn login(&self, wait: Duration) -> Result<LoginResult> {
        // Interactive headed login: the operator types their own password;
        // this process never sees it (browser login()).
        //
        // Focus: start() already handed focus back to the pre-launch app
        // on macOS. Do NOT re-activate the Chromium window here — that
        // would re-steal focus on every login. Headed login expects the
        // operator to click the browser window once (it sits on the
        // virtual monitor under `--display virtual`); see focus.rs.
        if self.inner.lock().unwrap().page.is_none() {
            self.start().await?;
        }
        self.goto_route(routes::DUET).await?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            let on_login = self
                .eval_value(page_js::any_visible_expr(sel::LOGIN_WALL))
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let url = self.page_url().await.unwrap_or_default();
            // Success requires a real sessionKey cookie, not just leaving the
            // login wall / reaching the duet path (a Cloudflare-only profile
            // can satisfy both without ever authenticating).
            let probe = self.is_authenticated().await.ok();
            let has_key = probe.as_ref().map(|p| p.authenticated).unwrap_or(false);
            if !on_login && url.contains(&self.cfg.duet_path) && has_key {
                let saved = self.save_session().await;
                // Never report success for a session we did not
                // persist: callers must not see ok:true (and print
                // authenticated:true) when saved is false.
                return Ok(LoginResult {
                    ok: saved,
                    url,
                    saved,
                });
            }
            if std::time::Instant::now() >= deadline {
                if self.facts_raw().await.is_ok_and(|facts| facts.challenge) {
                    return Err(BrowserError::HumanCheckRequired);
                }
                return Ok(LoginResult {
                    ok: false,
                    url,
                    saved: false,
                });
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }

    async fn export_cookies(&self) -> Result<Vec<Cookie>> {
        let page = self.page_handle()?;
        let cookies = page
            .get_cookies()
            .await
            .map_err(|e| cdp_err(&e.to_string()))?;
        let mut out = Vec::with_capacity(cookies.len());
        for c in cookies {
            let v = serde_json::to_value(&c).unwrap_or(Value::Null);
            let cookie = Cookie {
                name: v
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                value: v
                    .get("value")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                domain: v
                    .get("domain")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string()),
                path: v
                    .get("path")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string()),
                expires: v.get("expires").and_then(|x| x.as_f64()),
                http_only: v.get("httpOnly").and_then(|x| x.as_bool()),
                secure: v.get("secure").and_then(|x| x.as_bool()),
                same_site: v
                    .get("sameSite")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string()),
            };
            // Keep only claude.ai cookies: a fresh profile otherwise saves
            // Cloudflare-only cookies (__cf_bm, ...) as if it were a session.
            let domain_ok = match cookie.domain.as_deref() {
                Some(d) if !d.is_empty() => {
                    let d = d.trim_start_matches('.');
                    d == "claude.ai" || d.ends_with(".claude.ai")
                }
                _ => false,
            };
            if domain_ok {
                out.push(cookie);
            }
        }
        Ok(out)
    }

    async fn import_cookies(&self, cookies: &[Cookie]) -> Result<usize> {
        let page = self.page_handle()?;
        let params: Vec<CookieParam> = cookies.iter().map(cookie_to_param).collect();
        let count = params.len();
        page.set_cookies(params)
            .await
            .map_err(|e| cdp_err(&e.to_string()))?;
        Ok(count)
    }

    async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        let (browser, task) = {
            let mut inner = self.inner.lock().unwrap();
            (inner.browser.take(), inner.handler_task.take())
        };
        let page = { self.inner.lock().unwrap().page.take() };
        if let Some(page) = page {
            let _ = page.close().await;
        }
        if let Some(mut b) = browser {
            if self.cfg.attach.is_none() {
                let _ = b.close().await;
            }
        }
        if let Some(t) = task {
            t.abort();
        }
        Ok(())
    }
}

fn cookie_to_param(c: &Cookie) -> CookieParam {
    let mut p = CookieParam::new(c.name.clone(), c.value.clone());
    p.domain = c.domain.clone();
    p.path = c.path.clone();
    p.secure = c.secure;
    p.http_only = c.http_only;
    p.same_site = c
        .same_site
        .as_deref()
        .map(|s| match s.to_lowercase().as_str() {
            "strict" => CookieSameSite::Strict,
            "none" => CookieSameSite::None,
            _ => CookieSameSite::Lax,
        });
    if let Some(exp) = c.expires {
        if exp >= 0.0 {
            p.expires = Some(TimeSinceEpoch::new(exp));
        }
    }
    p
}

//! Implementation of `browser_bridge`.
//!
//! One provider, one dedicated browser profile, one active turn.
//! `status()` starts the owned browser if needed but never sends a
//! request. `ask()` returns a ledger outcome with either a completed
//! plain-text response or none; anything lost after the request reaches
//! the driver is conservatively `Uncertain`.
//!
//! Divergence (Rust port): the bridge supervised a Node child
//! over JSON-lines stdin/stdout (`browser_driver.mjs`). In Rust the
//! driver lives in-process behind the [`BrowserDriver`] trait, so the
//! subprocess framing, pid-keyed pending map and process-group cleanup
//! collapse into trait calls + receipt files. The observable contract —
//! envelope bounds, outcome mapping, profile locking, restart rules —
//! is unchanged. Prompts travel as Rust strings, never argv.

use crate::driver::{
    extract_channel, valid_job_id, AuthProbe, BrowserDriver, ChannelInfo, ConnectorInfo,
    DriverConfig, LoginResult, PageDump, PageFacts, Provider, SearchResult, SendResult, Status,
    TaskInfo,
};
use crate::error::{BrowserError, Outcome, Result};
use crate::receipts::MAX_OUTPUT_BYTES;
use crate::session::Cookie;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Max bridge frame bytes (`MAX_FRAME`).
pub const MAX_FRAME: usize = 1024 * 1024;
/// Max prompt envelope bytes (`MAX_ENVELOPE`, 48 KiB UTF-8).
pub const MAX_ENVELOPE: usize = 48 * 1024;
/// `ledger` default account.
pub const DEFAULT_ACCOUNT: &str = "default";

/// `ledger` `ACCOUNT_NAME = "[a-z0-9][a-z0-9_-]{0,31}"` fullmatch.
pub fn valid_account(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Implementation of `provider_url`: https, pinned host, port 443/None, no
/// userinfo/query/fragment, path pinned per provider. Returns the
/// canonical URL.
pub fn provider_url(provider: Provider, url: Option<&str>) -> Result<String> {
    let expected = provider.host();
    let raw = url.unwrap_or_else(|| provider.default_url());
    let valid_url = |raw: &str| -> Option<String> {
        let (scheme, rest) = raw.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        if rest.contains('?') || rest.contains('#') {
            return None;
        }
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let path_part = &rest[authority_end..];
        if authority.contains('@') || authority.starts_with('[') {
            return None;
        }
        let (host, port_ok) = match authority.rsplit_once(':') {
            Some((h, p)) if p.is_empty() || p.bytes().all(|b| b.is_ascii_digit()) => {
                let ok = p.is_empty() || p.parse::<u32>().ok() == Some(443);
                (h, ok)
            }
            _ => (authority, true),
        };
        if !port_ok || !host.eq_ignore_ascii_case(expected) {
            return None;
        }
        let path = path_part.trim_end_matches('/');
        let path_ok = match provider {
            Provider::Duetomation => path == "/duet" || extract_channel(path).is_some(),
            Provider::Musemation => path.is_empty() || path == "/thread/new",
        };
        if !path_ok {
            return None;
        }
        Some(format!(
            "https://{expected}{}",
            if path.is_empty() { "/" } else { path }
        ))
    };
    valid_url(raw).ok_or(BrowserError::UrlRefused)
}

/// Implementation of `private_directory`: create 0700 if missing, then require a
/// real directory owned by us with no group/other access whose canonical
/// path is itself (symlinked homes are refused).
pub fn private_directory(path: &Path) -> Result<()> {
    if !path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|_| BrowserError::DirectoryUnavailable)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(path).map_err(|_| BrowserError::DirectoryUnavailable)?;
        }
    }
    let md = std::fs::symlink_metadata(path).map_err(|_| BrowserError::DirectoryUnavailable)?;
    let ft = md.file_type();
    if ft.is_symlink() || !ft.is_dir() {
        return Err(BrowserError::DirectoryRefused(path.to_path_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if md.mode() & 0o077 != 0 {
            return Err(BrowserError::DirectoryRefused(path.to_path_buf()));
        }
        if let Some(uid) = crate::current_uid() {
            if md.uid() != uid {
                return Err(BrowserError::DirectoryRefused(path.to_path_buf()));
            }
        }
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| BrowserError::DirectoryUnavailable)?;
    if canonical != path {
        return Err(BrowserError::DirectoryRefused(path.to_path_buf()));
    }
    Ok(())
}

/// Prepared on-disk profile: directories, receipts dir and the held
/// exclusive flock (released when this struct is dropped).
#[derive(Debug)]
pub struct ProfileLayout {
    pub profile: PathBuf,
    pub receipts: PathBuf,
    pub area: PathBuf,
    /// Held for the exclusive flock; released on drop. Never read.
    #[allow(dead_code)]
    lock_file: File,
}

/// Implementation of `BrowserBridge._prepare` filesystem contract.
pub fn prepare_profile(home: &Path, provider: Provider, account: &str) -> Result<ProfileLayout> {
    private_directory(home)?;
    let browser_dir = home.join("browser");
    private_directory(&browser_dir)?;
    let area = if account == DEFAULT_ACCOUNT {
        browser_dir.clone()
    } else {
        let named = browser_dir.join(format!("account-{account}"));
        private_directory(&named)?;
        named
    };
    let profile = area.join(provider.canonical());
    private_directory(&profile)?;
    let receipts = area.join(format!("{}-receipts", provider.canonical()));
    private_directory(&receipts)?;

    // Exclusive non-blocking flock on {provider}.lock (mode 0600).
    let lock_path = area.join(format!("{}.lock", provider.canonical()));
    let mut lock_opts = std::fs::OpenOptions::new();
    lock_opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_opts.mode(0o600);
    }
    let lock_file = lock_opts
        .open(&lock_path)
        .map_err(|_| BrowserError::ProfileRefused)?;
    {
        let md = lock_file
            .metadata()
            .map_err(|_| BrowserError::ProfileRefused)?;
        if !md.is_file() {
            return Err(BrowserError::ProfileRefused);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.mode() & 0o077 != 0 || md.nlink() != 1 {
                return Err(BrowserError::ProfileRefused);
            }
        }
    }
    {
        use fs2::FileExt;
        match lock_file.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(BrowserError::ProfileBusy);
            }
            Err(_) => return Err(BrowserError::DirectoryUnavailable),
        }
    }

    // Marker: never adopt an existing unmarked personal profile.
    let marker = profile.join("bridge-profile.json");
    let expected = serde_json::json!({
        "format": 1,
        "provider": provider.canonical(),
        "purpose": "dedicated-2api-browser",
    });
    if !marker.exists() {
        let mut entries = std::fs::read_dir(&profile).map_err(|_| BrowserError::ProfileRefused)?;
        if entries.next().is_some() {
            return Err(BrowserError::ProfileRefused);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&marker)
            .map_err(|_| BrowserError::ProfileRefused)?;
        use std::io::Write;
        f.write_all(expected.to_string().as_bytes())
            .map_err(|_| BrowserError::ProfileRefused)?;
        f.sync_all().map_err(|_| BrowserError::ProfileRefused)?;
    } else {
        let md = std::fs::symlink_metadata(&marker).map_err(|_| BrowserError::ProfileRefused)?;
        if md.file_type().is_symlink() || !md.is_file() || md.len() > 256 {
            return Err(BrowserError::ProfileRefused);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.mode() & 0o077 != 0 || md.nlink() != 1 {
                return Err(BrowserError::ProfileRefused);
            }
        }
        let raw = std::fs::read_to_string(&marker).map_err(|_| BrowserError::ProfileRefused)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| BrowserError::ProfileRefused)?;
        if parsed != expected {
            return Err(BrowserError::ProfileRefused);
        }
    }
    Ok(ProfileLayout {
        profile,
        receipts,
        area,
        lock_file,
    })
}

// ---------------------------------------------------------------- bridge

pub type DriverFactory =
    Arc<dyn Fn(DriverConfig) -> Arc<dyn BrowserDriver> + Send + Sync + 'static>;

/// Default factory: real chromiumoxide CDP driver.
pub fn cdp_factory() -> DriverFactory {
    Arc::new(|cfg| Arc::new(crate::cdp_driver::CdpDriver::new(cfg)) as Arc<dyn BrowserDriver>)
}

/// Wrap a shared driver instance as a factory (tests / alternative stacks).
pub fn factory_from<D: BrowserDriver + 'static>(d: Arc<D>) -> DriverFactory {
    Arc::new(move |_cfg| d.clone() as Arc<dyn BrowserDriver>)
}

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub provider: Provider,
    pub home: PathBuf,
    /// Chromium executable path (must exist + be executable, as in _py_).
    pub chromium: PathBuf,
    pub url: Option<String>,
    pub headless: bool,
    pub account: String,
    pub chromium_args: Vec<String>,
    pub session_file: Option<PathBuf>,
    pub timeout: Duration,
}

impl BridgeConfig {
    pub fn new(provider: Provider, home: PathBuf, chromium: PathBuf) -> Self {
        BridgeConfig {
            provider,
            home,
            chromium,
            url: None,
            headless: false,
            account: DEFAULT_ACCOUNT.to_string(),
            chromium_args: Vec::new(),
            session_file: None,
            timeout: Duration::from_secs(30),
        }
    }
}

/// Bridge reply for `ask` (outcome + output + spec code).
#[derive(Debug, Clone)]
pub struct BridgeAsk {
    pub outcome: Outcome,
    pub output: Option<String>,
    pub code: Option<String>,
}

struct BridgeInner {
    layout: Option<ProfileLayout>,
    driver: Option<Arc<dyn BrowserDriver>>,
    closed: bool,
}

pub struct BrowserBridge {
    provider: Provider,
    home: PathBuf,
    chromium: PathBuf,
    url: String,
    channel: Option<String>,
    headless: bool,
    account: String,
    chromium_args: Vec<String>,
    session_file: Option<PathBuf>,
    timeout: Duration,
    factory: DriverFactory,
    inner: std::sync::Mutex<BridgeInner>,
    turn: tokio::sync::Mutex<()>,
    launch: tokio::sync::Mutex<()>,
}

impl BrowserBridge {
    pub fn new(config: BridgeConfig, factory: DriverFactory) -> Result<Self> {
        if !valid_account(&config.account) {
            return Err(BrowserError::InvalidAccount);
        }
        let url = provider_url(config.provider, config.url.as_deref())?;
        let chromium_ok = chromium_executable(&config.chromium);
        if !chromium_ok {
            return Err(BrowserError::ChromiumMissing);
        }
        let channel = crate::driver::href_channel(&url);
        Ok(BrowserBridge {
            provider: config.provider,
            home: config.home,
            chromium: config.chromium,
            url,
            channel,
            headless: config.headless,
            account: config.account,
            chromium_args: config.chromium_args,
            session_file: config.session_file,
            timeout: config.timeout,
            factory,
            inner: std::sync::Mutex::new(BridgeInner {
                layout: None,
                driver: None,
                closed: false,
            }),
            turn: tokio::sync::Mutex::new(()),
            launch: tokio::sync::Mutex::new(()),
        })
    }

    pub fn with_cdp(config: BridgeConfig) -> Result<Self> {
        Self::new(config, cdp_factory())
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn channel(&self) -> Option<&str> {
        self.channel.as_deref()
    }

    pub fn profile_path(&self) -> PathBuf {
        let area = if self.account == DEFAULT_ACCOUNT {
            self.home.join("browser")
        } else {
            self.home
                .join("browser")
                .join(format!("account-{}", self.account))
        };
        area.join(self.provider.canonical())
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap().closed
    }

    /// Prepare the private profile (idempotent while held). Synchronous
    /// filesystem work, mirroring `_prepare`.
    pub fn prepare(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if inner.layout.is_some() {
            return Ok(());
        }
        if inner.closed {
            return Err(BrowserError::Closed);
        }
        inner.layout = Some(prepare_profile(&self.home, self.provider, &self.account)?);
        Ok(())
    }

    fn driver_config(&self, layout: &ProfileLayout) -> DriverConfig {
        let mut cfg = DriverConfig {
            window_bounds: None,
            provider: self.provider,
            chromium: Some(self.chromium.clone()),
            attach: crate::driver::attach_from_env(),
            profile_dir: layout.profile.clone(),
            receipts_dir: layout.receipts.clone(),
            url: self.url.clone(),
            channel: self.channel.clone(),
            headless: self.headless,
            chromium_args: self.chromium_args.clone(),
            base_url: format!("https://{}", self.provider.host()),
            duet_path: "/duet".to_string(),
            timeout: self.timeout,
            session_file: self.session_file.clone(),
            stable_ms: 1500,
        };
        cfg.apply_core_args(&self.chromium_args.clone());
        cfg
    }

    /// Caller must hold the launch lock.
    async fn ensure_started_locked(&self) -> Result<Arc<dyn BrowserDriver>> {
        {
            let inner = self.inner.lock().unwrap();
            if inner.closed {
                return Err(BrowserError::Closed);
            }
            if let Some(d) = &inner.driver {
                if d.is_closed() {
                    // Reconnect is explicit: close + construct/restart.
                    return Err(BrowserError::Disconnected);
                }
                return Ok(d.clone());
            }
        }
        self.prepare()?;
        let (driver_cfg, layout_profile) = {
            let inner = self.inner.lock().unwrap();
            let layout = inner.layout.as_ref().expect("prepared above");
            (self.driver_config(layout), layout.profile.clone())
        };
        let _ = layout_profile;
        let driver = (self.factory)(driver_cfg);
        match driver.start().await {
            Ok(()) => {
                let mut inner = self.inner.lock().unwrap();
                inner.driver = Some(driver.clone());
                Ok(driver)
            }
            Err(e) => {
                // _py_ _start_locked failure closes the bridge.
                let mut inner = self.inner.lock().unwrap();
                if !matches!(e, BrowserError::WindowRequired) {
                    inner.closed = true;
                    inner.layout = None;
                }
                inner.driver = None;
                Err(e)
            }
        }
    }

    async fn ensure_started(&self) -> Result<Arc<dyn BrowserDriver>> {
        let _guard = self.launch.lock().await;
        self.ensure_started_locked().await
    }

    fn restart_required(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.closed || inner.driver.is_some()
    }

    /// Health probe. Starts the owned browser if needed; never sends.
    pub async fn status(&self) -> Status {
        match self.ensure_started().await {
            Ok(driver) => driver.status().await,
            Err(e) => Status::details(self.provider, &e.code(), false, self.restart_required()),
        }
    }

    /// `_py_: start = status`.
    pub async fn start(&self) -> Status {
        self.status().await
    }

    /// One turn. Pre-dispatch failures (invalid, cancelled, busy, start
    /// failure) are `Failed`; anything after dispatch that the driver
    /// cannot prove completed is `Uncertain`.
    pub async fn ask(
        &self,
        job_id: &str,
        prompt: &str,
        timeout_secs: f64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> BridgeAsk {
        let invalid = !valid_job_id(job_id)
            || prompt.trim().is_empty()
            || prompt.contains('\0')
            || prompt.len() > MAX_ENVELOPE
            || !timeout_secs.is_finite()
            || !(1.0..=86400.0).contains(&timeout_secs);
        if invalid {
            return BridgeAsk {
                outcome: Outcome::Failed,
                output: None,
                code: Some("invalid_browser_request".to_string()),
            };
        }
        if cancelled() {
            return BridgeAsk {
                outcome: Outcome::Failed,
                output: None,
                code: Some("browser_request_interrupted".to_string()),
            };
        }
        let _turn = match self.turn.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return BridgeAsk {
                    outcome: Outcome::Failed,
                    output: None,
                    code: Some("browser_busy".to_string()),
                };
            }
        };
        let driver = match self.ensure_started().await {
            Ok(d) => d,
            Err(e) => {
                return BridgeAsk {
                    outcome: Outcome::Failed,
                    output: None,
                    code: Some(e.code()),
                };
            }
        };
        let reply = driver.ask(job_id, prompt, timeout_secs, cancelled).await;
        let mut outcome = reply.outcome;
        let mut output = reply.output;
        let code = reply.code;
        if outcome != Outcome::Completed {
            output = None;
        } else {
            let valid = output
                .as_deref()
                .map(|o| !o.trim().is_empty() && !o.contains('\0') && o.len() <= MAX_OUTPUT_BYTES)
                == Some(true);
            if !valid {
                outcome = Outcome::Uncertain;
                output = None;
            }
        }
        if cancelled() && outcome == Outcome::Completed {
            outcome = Outcome::Uncertain;
            output = None;
        }
        BridgeAsk {
            outcome,
            output,
            code,
        }
    }

    /// Explicit owner recovery: closes the driver, preserves receipts,
    /// starts fresh. Never resubmits a job. Busy -> `browser_busy` status.
    pub async fn restart(&self) -> Status {
        let _turn = match self.turn.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return Status::details(self.provider, "browser_busy", false, false);
            }
        };
        let _launch = self.launch.lock().await;
        {
            let driver = {
                let mut inner = self.inner.lock().unwrap();
                inner.closed = false;
                inner.driver.take()
            };
            if let Some(d) = driver {
                let _ = d.close().await;
            }
        }
        match self.ensure_started_locked().await {
            Ok(driver) => driver.status().await,
            Err(e) => Status::details(self.provider, &e.code(), false, true),
        }
    }

    /// Passthroughs (diagnostics / list ops) — ensure started, delegate.
    async fn driver(&self) -> Result<Arc<dyn BrowserDriver>> {
        self.ensure_started().await
    }

    pub async fn facts(&self) -> Result<PageFacts> {
        self.driver().await?.facts().await
    }
    pub async fn screenshot(&self, full_page: bool) -> Result<Vec<u8>> {
        self.driver().await?.screenshot(full_page).await
    }
    pub async fn dump_page(&self, url: Option<&str>) -> Result<PageDump> {
        self.driver().await?.dump_page(url).await
    }
    pub async fn probe_selectors(&self) -> Result<BTreeMap<String, i64>> {
        self.driver().await?.probe_selectors().await
    }
    pub async fn list_channels(&self) -> Result<Vec<ChannelInfo>> {
        self.driver().await?.list_channels().await
    }
    pub async fn send_message(
        &self,
        message: &str,
        channel_id: Option<&str>,
    ) -> Result<SendResult> {
        self.driver().await?.send_message(message, channel_id).await
    }
    pub async fn read_thread(
        &self,
        channel_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::driver::MessageInfo>> {
        self.driver().await?.read_thread(channel_id, limit).await
    }
    pub async fn search_history(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.driver().await?.search_history(query, limit).await
    }
    pub async fn list_tasks(&self, status: Option<&str>) -> Result<Vec<TaskInfo>> {
        self.driver().await?.list_tasks(status).await
    }
    pub async fn get_task(&self, id: &str) -> Result<TaskInfo> {
        self.driver().await?.get_task(id).await
    }
    pub async fn list_approvals(&self) -> Result<Vec<crate::driver::ApprovalInfo>> {
        self.driver().await?.list_approvals().await
    }
    pub async fn respond_to_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<(bool, Option<String>)> {
        self.driver()
            .await?
            .respond_to_approval(id, approve, note)
            .await
    }
    pub async fn get_brief(&self, date: Option<&str>) -> Result<String> {
        self.driver().await?.get_brief(date).await
    }
    pub async fn list_connectors(&self) -> Result<Vec<ConnectorInfo>> {
        self.driver().await?.list_connectors().await
    }
    pub async fn is_authenticated(&self) -> Result<AuthProbe> {
        self.driver().await?.is_authenticated().await
    }
    pub async fn login(&self, wait: Duration) -> Result<LoginResult> {
        self.driver().await?.login(wait).await
    }
    pub async fn export_cookies(&self) -> Result<Vec<Cookie>> {
        self.driver().await?.export_cookies().await
    }
    pub async fn import_cookies(&self, cookies: &[Cookie]) -> Result<usize> {
        self.driver().await?.import_cookies(cookies).await
    }
    pub async fn evaluate(&self, expression: &str) -> Result<serde_json::Value> {
        self.driver().await?.evaluate(expression).await
    }

    /// Idempotent close: driver closed, profile lock released, receipts
    /// preserved on disk.
    pub async fn close(&self) {
        let driver = {
            let mut inner = self.inner.lock().unwrap();
            if inner.closed && inner.driver.is_none() && inner.layout.is_none() {
                return;
            }
            inner.closed = true;
            let d = inner.driver.take();
            inner.layout = None;
            d
        };
        if let Some(d) = driver {
            let _ = d.close().await;
        }
    }
}

fn chromium_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(md) if md.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                md.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        _ => false,
    }
}

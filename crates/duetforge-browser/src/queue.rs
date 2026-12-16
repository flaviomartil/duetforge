//! Implementation of `browser_queue` — one non-retrying
//! browser worker per profile over a serial in-memory queue.
//!
//! The the runner pulls jobs from the durable ledger (`offer`/
//! `accept`/`finish`) and fences on route/profile binding. In this
//! crate the ledger lives in `duetforge-ledger` (sibling crate), so the
//! queue exposes the same semantics behind two seams:
//!
//! * [`OutcomeSink`] replaces `db.finish` — the integrator's ledger
//!   adapter records durable outcomes (acceptance before provider call
//!   remains the ledger's job; see CROSS-CRATE NEEDS).
//! * [`BrowserQueue::submit_ask`] takes an already-composed prompt +
//!   timeout; the 1..=600s deadline clamp matches `once()`'s wait clamp.
//!
//! Semantics carried over verbatim: profile binding check per turn,
//! restart-only-when-required health handling, cancelled/completed ->
//! uncertain, unknown outcome -> uncertain, non-completed output=null,
//! driver exception after dispatch -> uncertain and **never retried**.
//! Read-only probes (screenshot/dump/selectors) are the only retried
//! operations (one retry after 250ms) because they cannot double-send.

use crate::bridge::BrowserBridge;
use crate::driver::{PageDump, Provider, Status};
use crate::error::{BrowserError, Outcome, Result};
use crate::receipts::sha256_hex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};

/// Default queue bound: `duetforge_core::limits::MAX_OPEN_JOBS` (100).
pub const DEFAULT_QUEUE_CAPACITY: usize = 100;

/// Health/status snapshot kept by the runner (`_set` whitelist +
/// `checked_at`, `reply_seen_at` on read).
#[derive(Debug, Clone, Serialize)]
pub struct RunnerState {
    pub ready: bool,
    pub code: String,
    pub provider: String,
    pub transport: String,
    pub context: String,
    pub account_identity_verified: bool,
    pub restart_required: bool,
    pub checked_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_seen_at: Option<i64>,
}

impl RunnerState {
    /// `_set` whitelist: only documented metadata survives — no page
    /// content, prompt, token or raw diagnostics.
    pub fn sanitize(status: &Status) -> Self {
        RunnerState {
            ready: status.ready,
            code: status.code.clone(),
            provider: status.provider.clone(),
            transport: "browser".to_string(),
            context: status.context.clone(),
            account_identity_verified: status.account_identity_verified,
            restart_required: status.restart_required,
            checked_at: chrono::Utc::now().timestamp(),
            reply_seen_at: None,
        }
    }

    pub fn starting(provider: Provider) -> Self {
        RunnerState {
            ready: false,
            code: "browser_starting".to_string(),
            provider: provider.canonical().to_string(),
            transport: "browser".to_string(),
            context: String::new(),
            account_identity_verified: false,
            restart_required: false,
            checked_at: chrono::Utc::now().timestamp(),
            reply_seen_at: None,
        }
    }
}

/// Route identity: sha256 of compact JSON
/// `[provider, resolved_profile, dev, ino, url]` (browser_queue.binding).
pub fn binding(provider: Provider, profile_path: &Path, url: Option<&str>) -> String {
    let resolved =
        std::fs::canonicalize(profile_path).unwrap_or_else(|_| profile_path.to_path_buf());
    let (dev, ino) = metadata_id(profile_path);
    let value = serde_json::json!([
        provider.canonical(),
        resolved.to_string_lossy().to_string(),
        dev,
        ino,
        url.unwrap_or(""),
    ]);
    sha256_hex(serde_json::to_string(&value).unwrap_or_default().as_bytes())
}

fn metadata_id(path: &Path) -> (u64, u64) {
    match std::fs::metadata(path) {
        Ok(md) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                (md.dev(), md.ino())
            }
            #[cfg(not(unix))]
            {
                (0, 0)
            }
        }
        Err(_) => (0, 0),
    }
}

/// Durable outcome recorder (ledger adapter in the integrator crate).
#[async_trait::async_trait]
pub trait OutcomeSink: Send + Sync {
    async fn finish(&self, job_id: &str, outcome: Outcome, output: Option<&str>);
}

/// Sink that discards (tests / library users without a ledger yet).
#[derive(Debug, Default)]
pub struct NoopSink;

#[async_trait::async_trait]
impl OutcomeSink for NoopSink {
    async fn finish(&self, _job_id: &str, _outcome: Outcome, _output: Option<&str>) {}
}

/// One queued operation. `Ask` is never retried; the probe variants are.
pub enum Op {
    Ask {
        job_id: String,
        prompt: String,
        timeout_secs: f64,
        cancel: Arc<AtomicBool>,
        reply: oneshot::Sender<crate::bridge::BridgeAsk>,
    },
    Screenshot {
        full_page: bool,
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    DumpPage {
        url: Option<String>,
        reply: oneshot::Sender<Result<PageDump>>,
    },
    ProbeSelectors {
        reply: oneshot::Sender<Result<BTreeMap<String, i64>>>,
    },
}

/// Handle returned by `submit_ask`: cancel flag + reply receiver.
pub struct AskHandle {
    pub cancel: Arc<AtomicBool>,
    pub reply: oneshot::Receiver<crate::bridge::BridgeAsk>,
}

/// The `once()` core: binding check, health/restart, one op.
pub struct BrowserRunner {
    bridge: Arc<BrowserBridge>,
    sink: Arc<dyn OutcomeSink>,
    provider: Provider,
    profile_path: std::path::PathBuf,
    /// Bound at construction when the profile already exists (
    /// flow); otherwise lazily on the first `once()` after the bridge
    /// health check prepares the profile. `None` = not yet bound.
    profile_identity: Mutex<Option<String>>,
    receiver: Mutex<mpsc::Receiver<Op>>,
    state: Mutex<RunnerState>,
    reply_seen_at: Mutex<Option<i64>>,
    stop: AtomicBool,
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl BrowserRunner {
    pub fn new(
        bridge: Arc<BrowserBridge>,
        sink: Arc<dyn OutcomeSink>,
        receiver: mpsc::Receiver<Op>,
    ) -> Self {
        let provider = bridge.provider();
        let profile_path = bridge.profile_path();
        let profile_identity = if profile_path.exists() {
            Some(binding(provider, &profile_path, None))
        } else {
            None
        };
        let state = RunnerState::starting(provider);
        BrowserRunner {
            bridge,
            sink,
            provider,
            profile_path,
            profile_identity: Mutex::new(profile_identity),
            receiver: Mutex::new(receiver),
            state: Mutex::new(state),
            reply_seen_at: Mutex::new(None),
            stop: AtomicBool::new(false),
            active_cancel: Mutex::new(None),
        }
    }

    pub async fn status(&self) -> RunnerState {
        let mut s = self.state.lock().await.clone();
        s.reply_seen_at = *self.reply_seen_at.lock().await;
        s.transport = "browser".to_string();
        s
    }

    async fn set_state(&self, state: RunnerState) {
        *self.state.lock().await = state;
    }

    /// Health check: probe the bridge, sanitise, remember. Never sends.
    pub async fn health(&self) -> RunnerState {
        let status = self.bridge.status().await;
        let state = RunnerState::sanitize(&status);
        self.set_state(state.clone()).await;
        let mut out = state;
        out.reply_seen_at = *self.reply_seen_at.lock().await;
        out
    }

    fn binding_now(&self) -> String {
        binding(self.provider, &self.profile_path, None)
    }

    /// One loop iteration, mirroring `BrowserRunner.once`.
    /// Returns `Ok(true)` when an op was executed.
    pub async fn once(&self) -> Result<bool> {
        {
            let bound = self.profile_identity.lock().await.clone();
            if let Some(identity) = bound {
                if self.binding_now() != identity {
                    let mut s = RunnerState::starting(self.provider);
                    s.code = "browser_profile_changed".to_string();
                    self.set_state(s).await;
                    return Ok(false);
                }
            }
        }
        let mut status = self.bridge.status().await;
        // First health check prepares the profile: bind its identity now
        // (the binds in __init__ because its profiles pre-exist).
        {
            let mut identity = self.profile_identity.lock().await;
            if identity.is_none() {
                *identity = Some(self.binding_now());
            }
        }
        if status.restart_required && !self.stop.load(Ordering::SeqCst) {
            // Owner recovery only when the route is not paused — the
            // ledger owns pause state (sibling crate); here restart is
            // attempted whenever the bridge says it is required.
            status = self.bridge.restart().await;
        }
        self.set_state(RunnerState::sanitize(&status)).await;
        if !status.ready || self.stop.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let op = {
            let mut rx = self.receiver.lock().await;
            rx.try_recv()
        };
        let op = match op {
            Ok(op) => op,
            Err(mpsc::error::TryRecvError::Empty) => return Ok(false),
            Err(mpsc::error::TryRecvError::Disconnected) => return Ok(false),
        };
        let unbound = self.provider == Provider::Duetomation && self.bridge.channel().is_none();
        let op = match op {
            Op::Ask { job_id, reply, .. } if unbound => {
                self.sink.finish(&job_id, Outcome::Failed, None).await;
                let _ = reply.send(crate::bridge::BridgeAsk {
                    outcome: Outcome::Failed,
                    output: None,
                    code: Some(BrowserError::ChannelRequired.code()),
                });
                return Ok(true);
            }
            op => op,
        };
        match op {
            Op::Ask {
                job_id,
                prompt,
                timeout_secs,
                cancel,
                reply,
            } => {
                self.execute_ask(job_id, prompt, timeout_secs, cancel, reply)
                    .await;
                Ok(true)
            }
            Op::Screenshot { full_page, reply } => {
                let r = self
                    .with_read_retry(|| self.bridge.screenshot(full_page))
                    .await;
                let _ = reply.send(r);
                Ok(true)
            }
            Op::DumpPage { url, reply } => {
                let url_ref = url.as_deref();
                let bridge = self.bridge.clone();
                let r = self
                    .with_read_retry(move || {
                        let b = bridge.clone();
                        async move { b.dump_page(url_ref).await }
                    })
                    .await;
                let _ = reply.send(r);
                Ok(true)
            }
            Op::ProbeSelectors { reply } => {
                let r = self.with_read_retry(|| self.bridge.probe_selectors()).await;
                let _ = reply.send(r);
                Ok(true)
            }
        }
    }

    async fn with_read_retry<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        match f().await {
            Ok(v) => Ok(v),
            Err(e) => {
                // One retry for idempotent read probes only.
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let _ = e;
                f().await
            }
        }
    }

    async fn execute_ask(
        &self,
        job_id: String,
        prompt: String,
        timeout_secs: f64,
        cancel: Arc<AtomicBool>,
        reply: oneshot::Sender<crate::bridge::BridgeAsk>,
    ) {
        *self.active_cancel.lock().await = Some(cancel.clone());
        // Mark provider busy (never claims readiness while a turn runs).
        {
            let mut s = self.state.lock().await;
            s.ready = false;
            s.code = "provider_busy".to_string();
            s.checked_at = chrono::Utc::now().timestamp();
        }

        let outcome_reply: crate::bridge::BridgeAsk =
            if self.stop.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                // Cancelled before dispatch at this layer: the turn may not
                // have crossed the send fence in the ledger model, so the
                // queue records Uncertain (once() may_run check). The bridge
                // layer itself reports pre-cancelled asks as Failed.
                crate::bridge::BridgeAsk {
                    outcome: Outcome::Uncertain,
                    output: None,
                    code: Some("browser_request_interrupted".to_string()),
                }
            } else {
                // wait clamp from once(): max(1, min(600, deadline - now)).
                let wait = timeout_secs.clamp(1.0, 600.0);
                let cancelled = {
                    let flag = cancel.clone();
                    move || flag.load(Ordering::SeqCst)
                };
                let r = self.bridge.ask(&job_id, &prompt, wait, &cancelled).await;
                let mut outcome = r.outcome;
                let mut output = r.output.clone();
                if !matches!(
                    outcome,
                    Outcome::Completed
                        | Outcome::Failed
                        | Outcome::Uncertain
                        | Outcome::QuotaExhausted
                        | Outcome::LoginRequired
                ) {
                    outcome = Outcome::Uncertain;
                    output = None;
                }
                if cancel.load(Ordering::SeqCst) && outcome == Outcome::Completed {
                    outcome = Outcome::Uncertain;
                    output = None;
                }
                if outcome != Outcome::Completed {
                    output = None;
                }
                crate::bridge::BridgeAsk {
                    outcome,
                    output,
                    code: r.code,
                }
            };
        let (outcome, output_ref) = (outcome_reply.outcome, outcome_reply.output.as_deref());
        self.sink.finish(&job_id, outcome, output_ref).await;
        if outcome == Outcome::Completed {
            *self.reply_seen_at.lock().await = Some(chrono::Utc::now().timestamp());
        }
        let _ = reply.send(outcome_reply);
        *self.active_cancel.lock().await = None;
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn request_stop(&self) {
        self.stop();
    }

    pub async fn cancel_active(&self) {
        if let Some(flag) = self.active_cancel.lock().await.clone() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Serial queue front-end: bounded mpsc + one worker task running
/// `once()` with the spec loop delays (worked 250ms, idle 2s, error 2s
/// for coded failures / 5s generic in the loop).
pub struct BrowserQueue {
    runner: Arc<BrowserRunner>,
    sender: mpsc::Sender<Op>,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    bridge: Arc<BrowserBridge>,
}

impl BrowserQueue {
    pub fn new(bridge: Arc<BrowserBridge>, sink: Arc<dyn OutcomeSink>, capacity: usize) -> Self {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        BrowserQueue {
            runner: Arc::new(BrowserRunner::new(bridge.clone(), sink, receiver)),
            sender,
            worker: Mutex::new(None),
            bridge,
        }
    }

    pub fn runner(&self) -> Arc<BrowserRunner> {
        self.runner.clone()
    }

    /// Spawn the serial worker loop. Idempotent.
    pub async fn start(&self) {
        let mut worker = self.worker.lock().await;
        if worker.is_some() {
            return;
        }
        let runner = self.runner.clone();
        *worker = Some(tokio::spawn(async move {
            while !runner.is_stopped() {
                match runner.once().await {
                    Ok(true) => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
                    Ok(false) => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
                    Err(e) => {
                        let mut s = RunnerState::starting(runner.provider);
                        s.code = e.code();
                        runner.set_state(s).await;
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            }
        }));
    }

    pub async fn status(&self) -> RunnerState {
        self.runner.status().await
    }

    /// Immediate health probe (sanitised runner state).
    pub async fn health_check(&self) -> RunnerState {
        self.runner.health().await
    }

    /// Submit an ask. Bounded queue: full -> `QueueFull` immediately.
    pub async fn submit_ask(
        &self,
        job_id: &str,
        prompt: &str,
        timeout_secs: f64,
    ) -> Result<AskHandle> {
        let (reply, receiver) = oneshot::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let op = Op::Ask {
            job_id: job_id.to_string(),
            prompt: prompt.to_string(),
            timeout_secs,
            cancel: cancel.clone(),
            reply,
        };
        self.sender.try_send(op).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => BrowserError::QueueFull,
            mpsc::error::TrySendError::Closed(_) => BrowserError::QueueClosed,
        })?;
        Ok(AskHandle {
            cancel,
            reply: receiver,
        })
    }

    pub async fn submit_screenshot(
        &self,
        full_page: bool,
    ) -> Result<oneshot::Receiver<Result<Vec<u8>>>> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .try_send(Op::Screenshot { full_page, reply })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => BrowserError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => BrowserError::QueueClosed,
            })?;
        Ok(receiver)
    }

    pub async fn submit_dump(
        &self,
        url: Option<&str>,
    ) -> Result<oneshot::Receiver<Result<PageDump>>> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .try_send(Op::DumpPage {
                url: url.map(|s| s.to_string()),
                reply,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => BrowserError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => BrowserError::QueueClosed,
            })?;
        Ok(receiver)
    }

    pub async fn submit_probe(&self) -> Result<oneshot::Receiver<Result<BTreeMap<String, i64>>>> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .try_send(Op::ProbeSelectors { reply })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => BrowserError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => BrowserError::QueueClosed,
            })?;
        Ok(receiver)
    }

    /// Cancel the in-flight ask (if any) and stop the worker.
    pub async fn cancel_active(&self) {
        self.runner.cancel_active().await;
    }

    pub async fn close(&self) {
        self.runner.request_stop();
        self.runner.cancel_active().await;
        let handle = { self.worker.lock().await.take() };
        if let Some(h) = handle {
            let _ = h.await;
        }
        self.bridge.close().await;
    }
}

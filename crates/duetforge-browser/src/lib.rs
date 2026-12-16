//! duetforge-browser — Chromium CDP driver + browser bridge + serial queue.
//!
//! Spec: `{browser,driver,selectors,session,cookies}`
//! + `{browser_bridge,browser_queue,browser_driver}`.
//!
//! ## Transport
//!
//! Chromium is driven via **chromiumoxide 0.7** (workspace-pinned CDP
//! stack), not raw `tokio-tungstenite` CDP. Justification: the workspace
//! already pins and vendors chromiumoxide; it owns process launch, the
//! debugging websocket, flattened Target sessions and typed
//! Page/Runtime/Network commands. The spec's raw-CDP transport uses
//! `--remote-debugging-pipe` file descriptors 3/4, which have no
//! ergonomic tokio owner; the websocket transport is the same CDP
//! protocol. The fixed in-page function set from `browser_driver.mjs`
//! is carried over byte-for-byte in behaviour (`page_js`).
//!
//! ## Layers
//!
//! * [`selectors`] — calibration constants (TS `selectors` verbatim).
//! * [`session`] / [`cookies`] — local credential file (0600, atomic),
//!   Chrome cookie-export import. Secrets never leave the machine.
//! * [`receipts`] — per-job turn receipts (`click_started` ->
//!   `acknowledged` -> `completed`) so a crash never double-sends.
//! * [`driver`] — `BrowserDriver` trait + shared turn/status engine
//!   generic over [`PageSession`]; [`mock::MockDriver`] exercises the
//!   same engine offline.
//! * [`cdp_driver::CdpDriver`] — chromiumoxide implementation.
//! * [`bridge::BrowserBridge`] — the bridge contract: pinned URLs,
//!   private profile + flock, one active turn, conservative outcomes.
//! * [`queue::BrowserQueue`] — serial, non-retrying ask worker with
//!   health checks (read probes retry once; asks never do).

pub mod bridge;
pub mod cdp_driver;
pub mod cookies;
pub mod driver;
pub mod error;
pub mod focus;
pub mod mock;
pub mod page_js;
pub mod probe;
pub mod queue;
pub mod receipts;
pub mod selectors;
pub mod session;

pub use bridge::{
    factory_from, prepare_profile, provider_url, valid_account, BridgeAsk, BridgeConfig,
    BrowserBridge, ProfileLayout, DEFAULT_ACCOUNT, MAX_ENVELOPE, MAX_FRAME,
};
pub use driver::{
    AskReply, BrowserDriver, DriverConfig, PageDump, PageFacts, PageSession, Provider, Status,
    ToolOutcome, TERMINAL_TASK_STATUSES,
};
pub use error::{BrowserError, Outcome, Result};
pub use queue::{binding, BrowserQueue, BrowserRunner, NoopSink, Op, OutcomeSink, RunnerState};

/// Lowercase hex encoding (receipts/session hashes).
pub fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Current unix uid via `/proc/self/status` (Linux); `None` elsewhere or
/// when unreadable — callers treat `None` as "skip the uid check".
pub fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

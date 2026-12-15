//! duetforge-mcp — MCP server (rmcp, stdio transport).
//!
//! Behavioral implementation of `*`:
//! - 20 Duet tools (`duet_status` … `duet_calibrate`) in three groups
//!   (session, workspace, diagnostics), plus 4 new forge tools
//!   (`forge_submit_job`, `forge_chat`, `forge_job_status`, `forge_list_jobs`).
//! - 3 prompts (`duet-brief-summary`, `duet-approval-sweep`, `duet-task-status`).
//! - 2 resources (`claude-duet://selectors`, `claude-duet://status`).
//! - `render`/`safe` outcome normalisation, stderr JSON logging.
//!
//! Transport is injected: this crate defines [`DuetTransport`] (the
//! `DuetDriver` facade surface) and [`ForgeBackend`] (ledger/chat engine);
//! the api/browser driver impls and the job backend come from
//! `duetforge-api`, `duetforge-browser`, `duetforge-server` /
//! `duetforge-chat`, wired in by `duetforge-cli` / the integrator via
//! [`serve_stdio`]. Tool handlers never throw across the JSON-RPC
//! boundary for transport failures — errors render as `isError` results,
//! matching the TS `safe()` wrapper.

pub mod catalog;
pub mod logging;
pub mod params;
pub mod selectors;
pub mod server;
pub mod transport;

pub use server::{render, serve_stdio, DuetForgeMcpServer, ServeOptions};
pub use transport::{
    check_answer_limit, check_input_limit, is_terminal_task_status, task_status_of, ApiResult,
    DuetTransport, ForgeBackend, ForgeChatOutcome, ForgeJobView, ForgeSubmitOutcome, ToolOutcome,
    TERMINAL_TASK_STATUSES,
};

//! MCP server: `rmcp` `ServerHandler` over the injected
//! [`DuetTransport`] / [`ForgeBackend`], plus the stdio entry point.
//!
//! Ports `index` (stdio serve, auto cookie import, signal shutdown),
//! `render` (`render` + `safe`), `prompts` and `resources`.
//! Tool handlers never throw across the JSON-RPC boundary for transport
//! failures: every transport/forge error is rendered as an `isError`
//! text result, exactly like the TS `safe()` wrapper. Malformed
//! arguments (serde shape failures + zod-constraint violations in
//! [`crate::params`]) and unknown tools/prompts/resources stay protocol
//! errors, as they were when the TS SDK ran zod before the handler.

use crate::catalog;
use crate::logging;
use crate::params;
use crate::selectors;
use crate::transport::{
    check_answer_limit, check_input_limit, DuetTransport, ForgeBackend, ToolOutcome,
};
use duetforge_core::ForgeError;
use rmcp::model::{
    CallToolRequestParam, CallToolResult, Content, GetPromptRequestParam, GetPromptResult,
    Implementation, ListPromptsResult, ListResourcesResult, ListToolsResult, PaginatedRequestParam,
    PromptMessage, PromptMessageRole, ReadResourceRequestParam, ReadResourceResult,
    ResourceContents, ServerCapabilities, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use std::sync::Arc;

// ---------------------------------------------------------------- render

/// Implementation of `render::render`: normalises a [`ToolOutcome`] into an MCP
/// `CallToolResult`. The text payload is the pretty-printed
/// `{ok, error?, status?, url?, data?}` object; `isError` is present
/// only on failure; a captured screenshot is appended as image content.
pub fn render(out: ToolOutcome) -> CallToolResult {
    let ok = out.ok;
    let mut content = Vec::new();
    let text = serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_string());
    content.push(Content::text(text));
    if let Some(base64) = &out.inline_base64 {
        content.push(Content::image(base64.clone(), "image/png"));
    }
    CallToolResult {
        content,
        is_error: if ok { None } else { Some(true) },
    }
}

fn render_forge_error(e: &ForgeError) -> CallToolResult {
    render(ToolOutcome::from_forge_error(e))
}

fn invalid_params(msg: impl Into<String>) -> McpError {
    McpError::invalid_params(msg.into(), None)
}

// ---------------------------------------------------------------- server

/// The MCP server. Generic over the injected transports so the CLI can
/// plug the api/browser drivers and the ledger/chat backend directly.
pub struct DuetForgeMcpServer<T: DuetTransport, F: ForgeBackend> {
    transport: Arc<T>,
    forge: Option<Arc<F>>,
}

impl<T: DuetTransport, F: ForgeBackend> DuetForgeMcpServer<T, F> {
    pub fn new(transport: T, forge: Option<F>) -> Self {
        DuetForgeMcpServer {
            transport: Arc::new(transport),
            forge: forge.map(Arc::new),
        }
    }

    pub fn from_arcs(transport: Arc<T>, forge: Option<Arc<F>>) -> Self {
        DuetForgeMcpServer { transport, forge }
    }

    /// Parse + zod-validate tool arguments. Shape failures and constraint
    /// violations are protocol errors (invalid params), like the TS SDK.
    fn parse<P: DeserializeOwned + Validated>(
        arguments: &Option<Map<String, Value>>,
    ) -> Result<P, McpError> {
        let value = match arguments {
            Some(map) => Value::Object(map.clone()),
            None => json!({}),
        };
        let parsed: P = serde_json::from_value(value)
            .map_err(|e| invalid_params(format!("invalid arguments: {e}")))?;
        parsed
            .validate()
            .map_err(|e| invalid_params(format!("invalid arguments: {e}")))?;
        Ok(parsed)
    }

    fn forge_backend(&self) -> Result<&F, McpError> {
        self.forge
            .as_deref()
            .ok_or_else(|| invalid_params("forge backend not configured on this server"))
    }

    /// Dispatch one tool call by name. Exposed for tests and embedders;
    /// `call_tool` below is a thin protocol adapter over it.
    pub async fn dispatch_tool(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let t = &self.transport;
        match name {
            "duet_status" => {
                let _: params::StatusParams = Self::parse(&arguments)?;
                Ok(match t.status().await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_login" => {
                let a: params::LoginParams = Self::parse(&arguments)?;
                Ok(match t.login(a.wait_ms()).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_import_cookies" => {
                let a: params::ImportCookiesParams = Self::parse(&arguments)?;
                Ok(match t.import_cookies(&a.path).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_logout" => {
                let _: params::LogoutParams = Self::parse(&arguments)?;
                Ok(match t.logout().await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_list_channels" => {
                let _: params::ListChannelsParams = Self::parse(&arguments)?;
                Ok(match t.list_channels().await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_create_channel" => {
                let a: params::CreateChannelParams = Self::parse(&arguments)?;
                Ok(
                    match t.create_channel(&a.name, a.objective.as_deref()).await {
                        Ok(out) => render(out),
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "duet_send_message" => {
                let a: params::SendMessageParams = Self::parse(&arguments)?;
                Ok(
                    match t.send_message(&a.message, a.channel_id.as_deref()).await {
                        Ok(out) => render(out),
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "duet_read_thread" => {
                let a: params::ReadThreadParams = Self::parse(&arguments)?;
                Ok(
                    match t
                        .read_thread(a.channel_id.as_deref(), a.effective_limit())
                        .await
                    {
                        Ok(out) => render(out),
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "duet_search_history" => {
                let a: params::SearchHistoryParams = Self::parse(&arguments)?;
                Ok(
                    match t.search_history(&a.query, a.effective_limit()).await {
                        Ok(out) => render(out),
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "duet_list_tasks" => {
                let a: params::ListTasksParams = Self::parse(&arguments)?;
                Ok(match t.list_tasks(a.status.as_deref()).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_get_task" => {
                let a: params::GetTaskParams = Self::parse(&arguments)?;
                Ok(match t.get_task(&a.id).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_wait_for_task" => {
                let a: params::WaitForTaskParams = Self::parse(&arguments)?;
                Ok(
                    match t.wait_for_task(&a.id, a.effective_timeout_sec()).await {
                        Ok(out) => render(out),
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "duet_list_approvals" => {
                let _: params::ListApprovalsParams = Self::parse(&arguments)?;
                Ok(match t.list_approvals().await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_respond_to_approval" => {
                let a: params::RespondToApprovalParams = Self::parse(&arguments)?;
                Ok(
                    match t
                        .respond_to_approval(&a.id, a.approve, a.note.as_deref())
                        .await
                    {
                        Ok(out) => render(out),
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "duet_get_brief" => {
                let a: params::GetBriefParams = Self::parse(&arguments)?;
                Ok(match t.get_brief(a.date.as_deref()).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_list_connectors" => {
                let _: params::ListConnectorsParams = Self::parse(&arguments)?;
                Ok(match t.list_connectors().await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_set_preferences" => {
                let a: params::SetPreferencesParams = Self::parse(&arguments)?;
                Ok(match t.set_preferences(&a.prefs).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_screenshot" => {
                let a: params::ScreenshotParams = Self::parse(&arguments)?;
                Ok(match t.screenshot(a.path.as_deref(), a.inline).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_dump_page" => {
                let a: params::DumpPageParams = Self::parse(&arguments)?;
                Ok(match t.dump_page(a.url.as_deref()).await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            "duet_calibrate" => {
                let _: params::CalibrateParams = Self::parse(&arguments)?;
                Ok(match t.calibrate().await {
                    Ok(out) => render(out),
                    Err(e) => render_forge_error(&e),
                })
            }
            // ---- forge tools
            "forge_submit_job" => {
                let a: params::ForgeSubmitJobParams = Self::parse(&arguments)?;
                if let Err(e) = check_input_limit(&a.input) {
                    return Ok(render_forge_error(&e));
                }
                let backend = self.forge_backend()?;
                Ok(
                    match backend
                        .submit_job(&a.input, a.account.as_deref(), a.idempotency_key.as_deref())
                        .await
                    {
                        Ok(out) => {
                            if let Some(answer) = &out.job.answer {
                                if let Err(e) = check_answer_limit(answer) {
                                    return Ok(render_forge_error(&e));
                                }
                            }
                            render(ToolOutcome {
                                ok: true,
                                error: None,
                                status: None,
                                url: None,
                                data: Some(json!({
                                    "job": serde_json::to_value(&out.job).unwrap_or(Value::Null),
                                    "deduplicated": out.deduplicated,
                                })),
                                inline_base64: None,
                            })
                        }
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "forge_chat" => {
                let a: params::ForgeChatParams = Self::parse(&arguments)?;
                if let Err(e) = check_input_limit(&a.message) {
                    return Ok(render_forge_error(&e));
                }
                let backend = self.forge_backend()?;
                Ok(
                    match backend
                        .chat(
                            &a.message,
                            a.conversation_id.as_deref(),
                            a.idempotency_key.as_deref(),
                            a.effective_timeout_sec(),
                        )
                        .await
                    {
                        Ok(out) => {
                            if let Err(e) = check_answer_limit(&out.answer) {
                                return Ok(render_forge_error(&e));
                            }
                            render(ToolOutcome::ok(
                                serde_json::to_value(&out).unwrap_or(Value::Null),
                            ))
                        }
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            "forge_job_status" => {
                let a: params::ForgeJobStatusParams = Self::parse(&arguments)?;
                let backend = self.forge_backend()?;
                Ok(match backend.job_status(&a.job_id).await {
                    Ok(job) => render(ToolOutcome::ok(
                        serde_json::to_value(&job).unwrap_or(Value::Null),
                    )),
                    Err(e) => render_forge_error(&e),
                })
            }
            "forge_list_jobs" => {
                let a: params::ForgeListJobsParams = Self::parse(&arguments)?;
                let backend = self.forge_backend()?;
                Ok(
                    match backend
                        .list_jobs(a.state.as_deref(), a.effective_limit())
                        .await
                    {
                        Ok(jobs) => {
                            let count = jobs.len();
                            render(ToolOutcome::ok(json!({
                                "jobs": serde_json::to_value(&jobs).unwrap_or(Value::Null),
                                "count": count,
                            })))
                        }
                        Err(e) => render_forge_error(&e),
                    },
                )
            }
            other => Err(invalid_params(format!("unknown tool: {other}"))),
        }
    }

    /// Prompt bodies — implementation of `prompts` handlers (exact texts).
    pub fn build_prompt(
        name: &str,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<GetPromptResult, McpError> {
        let arg_str = |key: &str| -> Option<String> {
            arguments
                .and_then(|m| m.get(key))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };
        let text = match name {
            "duet-brief-summary" => {
                let date = arg_str("date")
                    .map(|d| d.trim().to_string())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| "today".to_string());
                format!(
                    "Use duet_get_brief (date={date}) to fetch the Duet brief, then summarize it: \
                     top 3 priorities, anything blocked, and tasks needing approval. \
                     If the tool errors, run duet_status and duet_calibrate first and report what is broken."
                )
            }
            "duet-approval-sweep" => {
                "Run duet_list_approvals. For every pending approval: quote it, judge whether it is \
                 safe and aligned with the stated objective, and recommend approve or reject with a \
                 one-line reason. Do NOT respond to any approval yourself — only report recommendations."
                    .to_string()
            }
            "duet-task-status" => {
                let task_id = arg_str("task_id").filter(|s| !s.is_empty()).ok_or_else(|| {
                    invalid_params("duet-task-status: argument 'task_id' is required")
                })?;
                let timeout_sec = arg_str("timeout_sec").unwrap_or_else(|| "120".to_string());
                format!(
                    "Use duet_wait_for_task with id={task_id} and timeoutSec={timeout_sec}. \
                     When it finishes, summarize the result with duet_get_task, and if it failed, \
                     run duet_screenshot (inline) to capture the error state."
                )
            }
            other => return Err(invalid_params(format!("unknown prompt: {other}"))),
        };
        Ok(GetPromptResult {
            description: None,
            messages: vec![PromptMessage::new_text(PromptMessageRole::User, text)],
        })
    }

    /// Resource bodies — implementation of `resources` handlers.
    pub async fn read_resource_by_uri(&self, uri: &str) -> Result<ReadResourceResult, McpError> {
        let contents = match uri {
            catalog::SELECTORS_URI => {
                let memory_view = serde_json::to_string_pretty(&selectors::calibration_view())
                    .unwrap_or_else(|_| "{}".to_string());
                let text = format!(
                    "(selectors unavailable)\n\n--- in-memory view ---\n{memory_view}"
                );
                vec![ResourceContents::TextResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some("text/plain".to_string()),
                    text,
                }]
            }
            catalog::STATUS_URI => {
                let text = match self.transport.status().await {
                    Ok(out) => match &out.data {
                        Some(data) => {
                            serde_json::to_string_pretty(data).unwrap_or_else(|_| "{}".to_string())
                        }
                        None => serde_json::to_string_pretty(&json!({
                            "ok": out.ok,
                            "error": out.error,
                        }))
                        .unwrap_or_else(|_| "{}".to_string()),
                    },
                    Err(e) => serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "error": e.to_string(),
                    }))
                    .unwrap_or_else(|_| "{}".to_string()),
                };
                vec![ResourceContents::TextResourceContents {
                    uri: uri.to_string(),
                    mime_type: Some("application/json".to_string()),
                    text,
                }]
            }
            other => {
                return Err(invalid_params(format!("unknown resource: {other}")));
            }
        };
        Ok(ReadResourceResult { contents })
    }
}

/// Every params struct exposes its zod replay as an inherent
/// `validate()` in [`crate::params`]; [`Self::parse`] bounds itself to
/// types implementing this trait, and each impl below delegates to the
/// inherent method (inherent methods win method resolution, so
/// `self.validate()` inside the impl is the params.rs replay).
pub trait Validated {
    fn validate(&self) -> Result<(), String>;
}

macro_rules! validated_via_inherent {
    ($($t:ty),* $(,)?) => {
        $(
            impl Validated for $t {
                fn validate(&self) -> Result<(), String> {
                    self.validate()
                }
            }
        )*
    };
}
validated_via_inherent!(
    params::StatusParams,
    params::LoginParams,
    params::ImportCookiesParams,
    params::LogoutParams,
    params::ListChannelsParams,
    params::CreateChannelParams,
    params::SendMessageParams,
    params::ReadThreadParams,
    params::SearchHistoryParams,
    params::ListTasksParams,
    params::GetTaskParams,
    params::WaitForTaskParams,
    params::ListApprovalsParams,
    params::RespondToApprovalParams,
    params::GetBriefParams,
    params::ListConnectorsParams,
    params::SetPreferencesParams,
    params::ScreenshotParams,
    params::DumpPageParams,
    params::CalibrateParams,
    params::ForgeSubmitJobParams,
    params::ForgeChatParams,
    params::ForgeJobStatusParams,
    params::ForgeListJobsParams,
);

// ---------------------------------------------------------------- ServerHandler

impl<T: DuetTransport, F: ForgeBackend> ServerHandler for DuetForgeMcpServer<T, F> {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .enable_logging()
                .build(),
            server_info: Implementation {
                name: "duetforge-mcp".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            ..ServerInfo::default()
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(catalog::tool_definitions()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch_tool(&request.name, request.arguments).await
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        Ok(ListPromptsResult::with_all_items(
            catalog::prompt_definitions(),
        ))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParam,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResult, McpError> {
        Self::build_prompt(&request.name, request.arguments.as_ref())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(
            catalog::resource_definitions(),
        ))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParam,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, McpError> {
        self.read_resource_by_uri(&request.uri).await
    }
}

// ---------------------------------------------------------------- serve_stdio

/// Options for [`serve_stdio`], mirroring the TS `index` wiring.
#[derive(Debug, Clone, Default)]
pub struct ServeOptions {
    /// Cookie export imported at startup when no session exists yet
    /// (TS `cfg.cookieExport`, env `DUET_COOKIE_EXPORT`).
    pub cookie_export: Option<String>,
}

/// True when the transport's status outcome reports an existing session
/// (`data.session.exists`), used by the auto-import parity path.
async fn session_exists<T: DuetTransport>(transport: &T) -> bool {
    match transport.status().await {
        Ok(out) => out
            .data
            .as_ref()
            .and_then(|d| d.get("session"))
            .and_then(|s| s.get("exists"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Serve over stdio until EOF or SIGINT/SIGTERM, then dispose the driver.
/// Implementation of the TS `main()`: auto-imports a configured cookie export when
/// there is no session yet (never logs cookie values), logs startup to
/// stderr, and shuts down on signals.
pub async fn serve_stdio<T: DuetTransport, F: ForgeBackend>(
    transport: T,
    forge: Option<F>,
    options: ServeOptions,
) -> anyhow::Result<()> {
    let transport = Arc::new(transport);

    if let Some(path) = &options.cookie_export {
        if !session_exists(transport.as_ref()).await {
            match transport.import_cookies(path).await {
                Ok(out) => {
                    logging::info(
                        "auto cookie import",
                        logging::extra(vec![
                            ("ok", json!(out.ok)),
                            (
                                "error",
                                out.error.clone().map(Value::String).unwrap_or(Value::Null),
                            ),
                        ]),
                    );
                }
                Err(e) => {
                    logging::info(
                        "auto cookie import",
                        logging::extra(vec![("ok", json!(false)), ("error", json!(e.to_string()))]),
                    );
                }
            }
        }
    }

    let server = DuetForgeMcpServer::from_arcs(transport.clone(), forge.map(Arc::new));

    logging::info(
        "server starting",
        logging::extra(vec![
            (
                "mode",
                json!(match transport.mode() {
                    duetforge_core::Mode::Browser => "browser",
                    duetforge_core::Mode::Api => "api",
                }),
            ),
            ("tools", json!(catalog::tool_definitions().len())),
        ]),
    );

    let service = server.serve(rmcp::transport::io::stdio()).await?;
    let token = service.cancellation_token();

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = service.waiting() => {
                result?;
            }
            _ = tokio::signal::ctrl_c() => {
                logging::info("shutting down", logging::extra(vec![("signal", json!("SIGINT"))]));
                token.cancel();
            }
            _ = sigterm.recv() => {
                logging::info("shutting down", logging::extra(vec![("signal", json!("SIGTERM"))]));
                token.cancel();
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            result = service.waiting() => {
                result?;
            }
            _ = tokio::signal::ctrl_c() => {
                logging::info("shutting down", logging::extra(vec![("signal", json!("SIGINT"))]));
                token.cancel();
            }
        }
    }

    if let Err(e) = transport.dispose().await {
        logging::warn(
            "driver dispose failed",
            logging::extra(vec![("error", json!(e.to_string()))]),
        );
    }
    Ok(())
}

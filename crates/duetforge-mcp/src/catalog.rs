//! Static MCP catalog: tool definitions (names, descriptions, JSON
//! schemas), prompt definitions, and resource definitions.
//!
//! Ports the registrations in `tools-session`, `tools-workspace`,
//! `tools-diagnostics`, `prompts` and `resources`. JSON schemas
//! mirror the zod constraints 1:1 (`minLength`, `maxLength`, `minimum`,
//! `maximum`, `default`, `format`); the matching runtime checks live in
//! [`crate::params`]. Titles from the TS registrations ride in
//! `ToolAnnotations.title`; read-only tools set `readOnlyHint`.

use rmcp::model::{
    Annotated, Prompt, PromptArgument, RawResource, Resource, Tool, ToolAnnotations,
};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::sync::Arc;

// ---------------------------------------------------------------- schema helpers

fn object_schema(props: Map<String, Value>, required: &[&str]) -> Arc<Map<String, Value>> {
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    if !required.is_empty() {
        schema.insert(
            "required".to_string(),
            json!(required
                .iter()
                .map(|r| Value::String(r.to_string()))
                .collect::<Vec<_>>()),
        );
    }
    schema.insert("additionalProperties".to_string(), json!(false));
    Arc::new(schema)
}

fn str_prop(desc: &str, min: Option<i64>, max: Option<i64>) -> Value {
    let mut p = Map::new();
    p.insert("type".to_string(), json!("string"));
    p.insert("description".to_string(), json!(desc));
    if let Some(min) = min {
        p.insert("minLength".to_string(), json!(min));
    }
    if let Some(max) = max {
        p.insert("maxLength".to_string(), json!(max));
    }
    Value::Object(p)
}

fn int_prop(desc: &str, min: i64, max: i64, default: i64) -> Value {
    json!({
        "type": "integer",
        "description": desc,
        "minimum": min,
        "maximum": max,
        "default": default,
    })
}

fn bool_prop(desc: &str, default: Option<bool>) -> Value {
    let mut p = Map::new();
    p.insert("type".to_string(), json!("boolean"));
    p.insert("description".to_string(), json!(desc));
    if let Some(d) = default {
        p.insert("default".to_string(), json!(d));
    }
    Value::Object(p)
}

fn tool(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    schema: Arc<Map<String, Value>>,
    read_only: bool,
) -> Tool {
    Tool {
        name: Cow::Borrowed(name),
        description: Some(Cow::Borrowed(description)),
        input_schema: schema,
        annotations: Some(ToolAnnotations {
            title: Some(title.to_string()),
            read_only_hint: Some(read_only),
            destructive_hint: None,
            idempotent_hint: None,
            open_world_hint: Some(true),
        }),
    }
}

fn props(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

// ---------------------------------------------------------------- tools

/// All 24 tools: the 20 ported Duet tools in registration order
/// (session, workspace, diagnostics), then the 4 forge tools.
pub fn tool_definitions() -> Vec<Tool> {
    vec![
        // ---- session (tools-session)
        tool(
            "duet_status",
            "Duet status",
            "Show MCP server mode (browser/api), configuration, login state, and the last URL visited. First tool to call when diagnosing.",
            object_schema(props(vec![]), &[]),
            true,
        ),
        tool(
            "duet_login",
            "Interactive login",
            "Open a HEADED Chromium at claude.ai/duet and wait up to waitSec seconds for the operator to sign in interactively (credentials are typed by the human, never by the MCP). Saves the resulting session to the local session file. Browser mode only.",
            object_schema(
                props(vec![("waitSec", int_prop("Seconds to wait for sign-in", 10, 600, 240))]),
                &[],
            ),
            false,
        ),
        tool(
            "duet_import_cookies",
            "Import cookie export",
            "Import a Chrome-style cookie export JSON (array of cookies, e.g. from a cookie-editor extension) into the local session file (mode 0600). Only claude.ai cookies are kept; values are never echoed back. Use this for headless/API mode instead of interactive login.",
            object_schema(
                props(vec![("path", str_prop("Absolute path to the cookie export JSON file", Some(1), None))]),
                &["path"],
            ),
            false,
        ),
        tool(
            "duet_logout",
            "Clear session",
            "Close the browser and delete the local session file.",
            object_schema(props(vec![]), &[]),
            false,
        ),
        tool(
            "duet_list_channels",
            "List Duet channels",
            "List the conversation channels visible in the Duet sidebar.",
            object_schema(props(vec![]), &[]),
            true,
        ),
        tool(
            "duet_create_channel",
            "Create channel",
            "Create a new Duet channel with a name and optional objective. API mode only — in browser mode create the channel in the web UI and address it by id.",
            object_schema(
                props(vec![
                    ("name", str_prop("Channel name", Some(1), Some(120))),
                    ("objective", str_prop("What the channel should achieve", None, Some(2000))),
                ]),
                &["name"],
            ),
            false,
        ),
        tool(
            "duet_send_message",
            "Send message",
            "Type a message into the Duet composer and send it. Provide channelId to target a specific channel; omit to use the current thread.",
            object_schema(
                props(vec![
                    ("message", str_prop("Message text to send", Some(1), None)),
                    ("channelId", str_prop("Target channel id", Some(1), None)),
                ]),
                &["message"],
            ),
            false,
        ),
        tool(
            "duet_read_thread",
            "Read thread",
            "Read the latest messages of a Duet thread (role + text per message).",
            object_schema(
                props(vec![
                    ("channelId", str_prop("Channel id; current thread if omitted", Some(1), None)),
                    ("limit", int_prop("Max messages returned", 1, 200, 20)),
                ]),
                &[],
            ),
            true,
        ),
        tool(
            "duet_search_history",
            "Search history",
            "Search past Duet conversations and return matching snippets with links.",
            object_schema(
                props(vec![
                    ("query", str_prop("Search query", Some(1), None)),
                    ("limit", int_prop("Max results", 1, 50, 20)),
                ]),
                &["query"],
            ),
            true,
        ),
        // ---- workspace (tools-workspace)
        tool(
            "duet_list_tasks",
            "List tasks",
            "List Duet tasks, optionally filtered by status (pending/running/done/failed...).",
            object_schema(
                props(vec![("status", str_prop("Status filter", Some(1), None))]),
                &[],
            ),
            true,
        ),
        tool(
            "duet_get_task",
            "Get task",
            "Fetch one task by id, including its current status and detail text.",
            object_schema(
                props(vec![("id", str_prop("Task id", Some(1), None))]),
                &["id"],
            ),
            true,
        ),
        tool(
            "duet_wait_for_task",
            "Wait for task",
            "Poll a task until it reaches a terminal status (done/failed/cancelled) or timeoutSec elapses. Returns the last known status either way.",
            object_schema(
                props(vec![
                    ("id", str_prop("Task id", Some(1), None)),
                    ("timeoutSec", int_prop("Max seconds to wait", 5, 900, 120)),
                ]),
                &["id"],
            ),
            true,
        ),
        tool(
            "duet_list_approvals",
            "List approvals",
            "List pending approval cards (Duet asks before external actions such as sending email). Each entry says whether approve/reject buttons are present.",
            object_schema(props(vec![]), &[]),
            true,
        ),
        tool(
            "duet_respond_to_approval",
            "Respond to approval",
            "Approve or reject a pending approval card by id, optionally with a note.",
            object_schema(
                props(vec![
                    ("id", str_prop("Approval id", Some(1), None)),
                    ("approve", bool_prop("true=approve, false=reject", None)),
                    ("note", str_prop("Note shown with the decision", None, Some(500))),
                ]),
                &["id", "approve"],
            ),
            false,
        ),
        tool(
            "duet_get_brief",
            "Get brief",
            "Fetch the Duet morning brief (today's summary) for a date, defaulting to today.",
            object_schema(
                props(vec![(
                    "date",
                    json!({
                        "type": "string",
                        "description": "YYYY-MM-DD; default today",
                        "pattern": "^\\d{4}-\\d{2}-\\d{2}$",
                    }),
                )]),
                &[],
            ),
            true,
        ),
        tool(
            "duet_list_connectors",
            "List connectors",
            "List connected apps/connectors with their status.",
            object_schema(props(vec![]), &[]),
            true,
        ),
        tool(
            "duet_set_preferences",
            "Set preferences",
            "Set Duet preferences by key/value (booleans for toggles, strings for fields/selects). Keys that cannot be matched in the UI are reported back for calibration.",
            object_schema(
                props(vec![(
                    "prefs",
                    json!({
                        "type": "object",
                        "description": "e.g. {\"enable_email_drafts\": true, \"brief_time\": \"08:00\"}",
                        "additionalProperties": true,
                    }),
                )]),
                &["prefs"],
            ),
            false,
        ),
        // ---- diagnostics (tools-diagnostics)
        tool(
            "duet_screenshot",
            "Screenshot",
            "Full-page screenshot of the current Duet page. With inline=true the PNG is also attached as image content for the model to look at.",
            object_schema(
                props(vec![
                    ("path", str_prop("Save target; omit for a temp file", Some(1), None)),
                    ("inline", bool_prop("Also attach the PNG as image content", Some(false))),
                ]),
                &[],
            ),
            true,
        ),
        tool(
            "duet_dump_page",
            "Dump page",
            "Structured DOM dump of the current page: headings, inputs, buttons, links and elements carrying data-* attributes. Use it to discover real hooks when selectors stop matching.",
            object_schema(
                props(vec![(
                    "url",
                    json!({
                        "type": "string",
                        "description": "Navigate here first; default is current page",
                        "format": "uri",
                    }),
                )]),
                &[],
            ),
            true,
        ),
        tool(
            "duet_calibrate",
            "Calibrate",
            "Probe every calibrated selector (browser mode) or API endpoint (api mode) and report match counts / HTTP statuses. Zeros and 404s mark what to update in the selector constants.",
            object_schema(props(vec![]), &[]),
            true,
        ),
        // ---- forge tools (new)
        tool(
            "forge_submit_job",
            "Submit forge job",
            "Submit a text job to the DuetForge ledger and return its id and state. Input is limited to 32 KiB of UTF-8. Reusing an idempotencyKey with the same input returns the existing job; the same key with different input is a conflict (409).",
            object_schema(
                props(vec![
                    ("input", str_prop("Job input text (max 32 KiB UTF-8)", Some(1), None)),
                    ("account", str_prop("Pin the job to a worker account; omit for the first available", Some(1), None)),
                    ("idempotencyKey", str_prop("Caller idempotency key; precedes the generated content key", Some(1), None)),
                ]),
                &["input"],
            ),
            false,
        ),
        tool(
            "forge_chat",
            "Forge chat",
            "Chat turn through the DuetForge chat engine: joins an in-flight turn for the conversation and replays a completed answer inside the 10-minute cache window. Message limited to 32 KiB, answer to 64 KiB.",
            object_schema(
                props(vec![
                    ("message", str_prop("Chat message text (max 32 KiB UTF-8)", Some(1), None)),
                    ("conversationId", str_prop("Conversation id; omit for a fresh conversation", Some(1), None)),
                    ("idempotencyKey", str_prop("Caller idempotency key for safe retries", Some(1), None)),
                    (
                        "timeoutSec",
                        json!({"type": "integer", "description": "Max seconds to wait for the answer", "minimum": 5, "maximum": 900}),
                    ),
                ]),
                &["message"],
            ),
            false,
        ),
        tool(
            "forge_job_status",
            "Forge job status",
            "Fetch one forge job by id: state, account, answer/error and timestamps.",
            object_schema(
                props(vec![("jobId", str_prop("Forge job id", Some(1), None))]),
                &["jobId"],
            ),
            true,
        ),
        tool(
            "forge_list_jobs",
            "List forge jobs",
            "List forge jobs, optionally filtered by state (pending/reserved/running/done/failed/cancelled/uncertain/quota_exhausted/login_required).",
            object_schema(
                props(vec![
                    ("state", str_prop("Job state filter", Some(1), None)),
                    ("limit", int_prop("Max jobs returned", 1, 100, 50)),
                ]),
                &[],
            ),
            true,
        ),
    ]
}

/// Tool names in registration order (used by tests and the startup log).
pub fn tool_names() -> Vec<&'static str> {
    vec![
        "duet_status",
        "duet_login",
        "duet_import_cookies",
        "duet_logout",
        "duet_list_channels",
        "duet_create_channel",
        "duet_send_message",
        "duet_read_thread",
        "duet_search_history",
        "duet_list_tasks",
        "duet_get_task",
        "duet_wait_for_task",
        "duet_list_approvals",
        "duet_respond_to_approval",
        "duet_get_brief",
        "duet_list_connectors",
        "duet_set_preferences",
        "duet_screenshot",
        "duet_dump_page",
        "duet_calibrate",
        "forge_submit_job",
        "forge_chat",
        "forge_job_status",
        "forge_list_jobs",
    ]
}

// ---------------------------------------------------------------- prompts

fn prompt_arg(name: &str, desc: &str, required: bool) -> PromptArgument {
    PromptArgument {
        name: name.to_string(),
        description: Some(desc.to_string()),
        required: Some(required),
    }
}

/// The 3 prompts from `prompts`.
pub fn prompt_definitions() -> Vec<Prompt> {
    vec![
        Prompt {
            name: "duet-brief-summary".to_string(),
            description: Some(
                "Fetch today's (or a given date's) Duet brief and turn it into a short summary."
                    .to_string(),
            ),
            arguments: Some(vec![prompt_arg("date", "YYYY-MM-DD; default today", false)]),
        },
        Prompt {
            name: "duet-approval-sweep".to_string(),
            description: Some(
                "Check pending approvals and report them with a recommended decision each."
                    .to_string(),
            ),
            arguments: None,
        },
        Prompt {
            name: "duet-task-status".to_string(),
            description: Some("Poll a task and summarize its outcome.".to_string()),
            arguments: Some(vec![
                prompt_arg("task_id", "Task id to poll", true),
                prompt_arg("timeout_sec", "Seconds to wait (default 120)", false),
            ]),
        },
    ]
}

// ---------------------------------------------------------------- resources

pub const SELECTORS_URI: &str = "claude-duet://selectors";
pub const STATUS_URI: &str = "claude-duet://status";

/// The 2 resources from `resources`.
pub fn resource_definitions() -> Vec<Resource> {
    vec![
        Annotated::new(
            RawResource {
                uri: SELECTORS_URI.to_string(),
                name: "selectors".to_string(),
                description: Some(
                    "Live CSS selectors, routes and API endpoints used by the drivers (edit the selector constants to update)."
                        .to_string(),
                ),
                mime_type: Some("text/plain".to_string()),
                size: None,
            },
            None,
        ),
        Annotated::new(
            RawResource {
                uri: STATUS_URI.to_string(),
                name: "status".to_string(),
                description: Some(
                    "Current mode, config and login state (no secrets).".to_string(),
                ),
                mime_type: Some("application/json".to_string()),
                size: None,
            },
            None,
        ),
    ]
}

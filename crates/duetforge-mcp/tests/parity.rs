//! Parity tests against claude-duet-mcp-src:
//! tool catalog + JSON schemas (zod), params validation, render/safe
//! semantics, wait_for_task polling, prompts/resources, forge limits.

use duetforge_core::{ForgeError, Job, JobState, Mode};
use duetforge_mcp::catalog;
use duetforge_mcp::logging;
use duetforge_mcp::params::*;
use duetforge_mcp::render;
use duetforge_mcp::server::DuetForgeMcpServer;
use duetforge_mcp::transport::{
    is_terminal_task_status, task_status_of, ApiResult, DuetTransport, ForgeBackend,
    ForgeChatOutcome, ForgeJobView, ForgeSubmitOutcome, ToolOutcome,
};
use serde_json::{json, Map, Value};
use std::future::Future;
use std::sync::Mutex;

// ---------------------------------------------------------------- fakes

struct FakeTransport {
    mode: Mode,
    get_task_script: Mutex<Vec<Value>>,
    get_task_override: Mutex<Option<ToolOutcome>>,
    fail_status: bool,
    screenshot_b64: Option<String>,
}

impl FakeTransport {
    fn browser() -> Self {
        FakeTransport {
            mode: Mode::Browser,
            get_task_script: Mutex::new(vec![]),
            get_task_override: Mutex::new(None),
            fail_status: false,
            screenshot_b64: None,
        }
    }
}

macro_rules! ok_method {
    ($name:ident($($arg:ident: $t:ty),* $(,)?) => $body:expr) => {
        fn $name<'a>(&'a self, $($arg: $t),*) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a {
            let _ = ($($arg),*);
            async move { Ok(ToolOutcome::ok($body)) }
        }
    };
}

impl DuetTransport for FakeTransport {
    fn mode(&self) -> Mode {
        self.mode
    }
    fn task_poll_ms(&self) -> u64 {
        1
    }
    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn status<'a>(&'a self) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a {
        async move {
            if self.fail_status {
                return Err(ForgeError::NotFound("session".to_string()));
            }
            Ok(ToolOutcome::ok(json!({
                "mode": "browser",
                "session": {"exists": true, "authenticated": true},
            })))
        }
    }
    ok_method!(login(wait_ms: Option<u64>) => json!({"loggedIn": true, "waitMs": wait_ms}));
    ok_method!(import_cookies(path: &'a str) => json!({"sessionFile": path, "cookieCount": 3, "authenticated": true}));
    ok_method!(logout() => json!({"clearedSessionFile": "x"}));
    ok_method!(list_channels() => json!({"channels": [], "count": 0}));
    ok_method!(create_channel(name: &'a str, objective: Option<&'a str>) => json!({"name": name, "objective": objective}));
    ok_method!(send_message(message: &'a str, channel_id: Option<&'a str>) => json!({"sent": true, "message": message, "channelId": channel_id}));
    ok_method!(read_thread(channel_id: Option<&'a str>, limit: u64) => json!({"channelId": channel_id, "limit": limit, "count": 0}));
    ok_method!(search_history(query: &'a str, limit: u64) => json!({"query": query, "limit": limit, "count": 0}));
    ok_method!(list_tasks(status: Option<&'a str>) => json!({"status": status, "tasks": [], "count": 0}));
    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn get_task<'a>(
        &'a self,
        id: &'a str,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a {
        async move {
            if let Some(out) = self.get_task_override.lock().unwrap().clone() {
                let _ = id;
                return Ok(out);
            }
            let mut script = self.get_task_script.lock().unwrap();
            let next = if script.len() > 1 {
                script.remove(0)
            } else if let Some(last) = script.first() {
                last.clone()
            } else {
                json!({"id": id, "status": "done"})
            };
            Ok(ToolOutcome::ok(next))
        }
    }
    ok_method!(list_approvals() => json!({"approvals": [], "pending": 0}));
    ok_method!(respond_to_approval(id: &'a str, approve: bool, note: Option<&'a str>) => json!({"id": id, "approve": approve, "note": note}));
    ok_method!(get_brief(date: Option<&'a str>) => json!({"date": date, "brief": "hi"}));
    ok_method!(list_connectors() => json!({"connectors": [], "count": 0}));
    ok_method!(set_preferences(prefs: &'a Map<String, Value>) => json!({"applied": prefs.keys().count()}));
    fn screenshot<'a>(
        &'a self,
        path: Option<&'a str>,
        inline: bool,
    ) -> impl Future<Output = Result<ToolOutcome, ForgeError>> + Send + 'a {
        let b64 = self.screenshot_b64.clone();
        async move {
            let mut out = ToolOutcome::ok(
                json!({"path": path.unwrap_or("/tmp/shot.png"), "fullPage": true, "inline": inline && b64.is_some()}),
            );
            if inline {
                out.inline_base64 = b64;
            }
            Ok(out)
        }
    }
    ok_method!(dump_page(url: Option<&'a str>) => json!({"url": url, "headings": []}));
    ok_method!(calibrate() => json!({"mode": "browser", "selectorMatches": {}}));
}

struct FakeForge {
    chat_answer: Mutex<String>,
}

impl FakeForge {
    fn job_view() -> ForgeJobView {
        ForgeJobView::from(&Job {
            id: "job-1".to_string(),
            content_hash: "abc".to_string(),
            idempotency_key: Some("k1".to_string()),
            account: "default".to_string(),
            state: JobState::Done,
            input: "hello".to_string(),
            answer: Some("world".to_string()),
            error: None,
            created_at: 100,
            updated_at: 101,
            reserve_expiry: None,
        })
    }
}

impl ForgeBackend for FakeForge {
    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn submit_job<'a>(
        &'a self,
        input: &'a str,
        account: Option<&'a str>,
        idempotency_key: Option<&'a str>,
    ) -> impl Future<Output = Result<ForgeSubmitOutcome, ForgeError>> + Send + 'a {
        async move {
            let _ = (input, account, idempotency_key);
            Ok(ForgeSubmitOutcome {
                job: Self::job_view(),
                deduplicated: true,
            })
        }
    }
    fn chat<'a>(
        &'a self,
        message: &'a str,
        conversation_id: Option<&'a str>,
        idempotency_key: Option<&'a str>,
        timeout_sec: Option<u64>,
    ) -> impl Future<Output = Result<ForgeChatOutcome, ForgeError>> + Send + 'a {
        let answer = self.chat_answer.lock().unwrap().clone();
        async move {
            let _ = (message, idempotency_key, timeout_sec);
            Ok(ForgeChatOutcome {
                job_id: "job-1".to_string(),
                conversation_id: conversation_id.map(|s| s.to_string()),
                state: "done".to_string(),
                answer,
            })
        }
    }
    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn job_status<'a>(
        &'a self,
        job_id: &'a str,
    ) -> impl Future<Output = Result<ForgeJobView, ForgeError>> + Send + 'a {
        async move {
            if job_id == "job-1" {
                Ok(Self::job_view())
            } else {
                Err(ForgeError::NotFound(job_id.to_string()))
            }
        }
    }
    // manual_async_fn: trait method requires `impl Future<Output = ...> + Send + 'a`;
    // converting to `async fn` would change the `ForgeBackend` trait signature.
    #[allow(clippy::manual_async_fn)]
    fn list_jobs<'a>(
        &'a self,
        state: Option<&'a str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<ForgeJobView>, ForgeError>> + Send + 'a {
        async move {
            let _ = (state, limit);
            Ok(vec![Self::job_view()])
        }
    }
}

fn server() -> DuetForgeMcpServer<FakeTransport, FakeForge> {
    DuetForgeMcpServer::new(
        FakeTransport::browser(),
        Some(FakeForge {
            chat_answer: Mutex::new("chat answer".to_string()),
        }),
    )
}

fn text_of(result: &rmcp::model::CallToolResult) -> String {
    let v = serde_json::to_value(&result.content[0]).unwrap();
    v.get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string()
}

fn args(v: Value) -> Option<Map<String, Value>> {
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

// ---------------------------------------------------------------- catalog / schemas

#[test]
fn catalog_has_20_duet_tools_plus_4_forge() {
    let tools = catalog::tool_definitions();
    assert_eq!(tools.len(), 24);
    let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    let mut uniq = names.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), 24, "tool names must be unique");
    assert_eq!(names[..20].join(","), catalog::tool_names()[..20].join(","));
    assert_eq!(
        &names[20..],
        [
            "forge_submit_job",
            "forge_chat",
            "forge_job_status",
            "forge_list_jobs"
        ]
    );
}

#[test]
fn catalog_schemas_mirror_zod_constraints() {
    let tools = catalog::tool_definitions();
    let find = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    let prop = |tool: &str, field: &str| find(tool).input_schema["properties"][field].clone();

    // duet_login: waitSec int 10..=600 default 240, not required
    let wait = prop("duet_login", "waitSec");
    assert_eq!(wait["minimum"], 10);
    assert_eq!(wait["maximum"], 600);
    assert_eq!(wait["default"], 240);
    assert!(find("duet_login").input_schema.get("required").is_none());

    // duet_create_channel: name 1..=120 required; objective max 2000
    assert_eq!(prop("duet_create_channel", "name")["maxLength"], 120);
    assert_eq!(prop("duet_create_channel", "name")["minLength"], 1);
    assert_eq!(prop("duet_create_channel", "objective")["maxLength"], 2000);
    assert_eq!(
        find("duet_create_channel").input_schema["required"],
        json!(["name"])
    );

    // duet_read_thread: limit 1..=200 default 20; duet_search_history: 1..=50
    assert_eq!(prop("duet_read_thread", "limit")["maximum"], 200);
    assert_eq!(prop("duet_read_thread", "limit")["default"], 20);
    assert_eq!(prop("duet_search_history", "limit")["maximum"], 50);

    // duet_wait_for_task: timeoutSec 5..=900 default 120, id required
    assert_eq!(prop("duet_wait_for_task", "timeoutSec")["minimum"], 5);
    assert_eq!(prop("duet_wait_for_task", "timeoutSec")["maximum"], 900);
    assert_eq!(prop("duet_wait_for_task", "timeoutSec")["default"], 120);
    assert_eq!(
        find("duet_wait_for_task").input_schema["required"],
        json!(["id"])
    );

    // duet_respond_to_approval: id+approve required, note max 500
    assert_eq!(
        find("duet_respond_to_approval").input_schema["required"],
        json!(["id", "approve"])
    );
    assert_eq!(prop("duet_respond_to_approval", "note")["maxLength"], 500);

    // duet_get_brief: date pattern
    assert_eq!(
        prop("duet_get_brief", "date")["pattern"],
        "^\\d{4}-\\d{2}-\\d{2}$"
    );

    // duet_dump_page: url format uri
    assert_eq!(prop("duet_dump_page", "url")["format"], "uri");

    // forge tools required fields
    assert_eq!(
        find("forge_submit_job").input_schema["required"],
        json!(["input"])
    );
    assert_eq!(
        find("forge_chat").input_schema["required"],
        json!(["message"])
    );
    assert_eq!(
        find("forge_job_status").input_schema["required"],
        json!(["jobId"])
    );
    assert_eq!(prop("forge_list_jobs", "limit")["maximum"], 100);
    assert_eq!(prop("forge_list_jobs", "limit")["default"], 50);
}

#[test]
fn prompts_and_resources_catalog() {
    let prompts = catalog::prompt_definitions();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[0].name, "duet-brief-summary");
    assert_eq!(prompts[1].name, "duet-approval-sweep");
    assert_eq!(prompts[2].name, "duet-task-status");
    let task_args = prompts[2].arguments.as_ref().unwrap();
    assert!(task_args
        .iter()
        .any(|a| a.name == "task_id" && a.required == Some(true)));

    let resources = catalog::resource_definitions();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0].uri, "claude-duet://selectors");
    assert_eq!(resources[1].uri, "claude-duet://status");
}

// ---------------------------------------------------------------- params validation

#[test]
fn params_defaults_match_zod() {
    let login: LoginParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(login.wait_sec, 240);
    assert_eq!(login.wait_ms(), Some(240_000));
    assert!(login.validate().is_ok());

    let read: ReadThreadParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(read.limit, 20);
    let search: SearchHistoryParams = serde_json::from_value(json!({"query": "q"})).unwrap();
    assert_eq!(search.limit, 20);
    let wait: WaitForTaskParams = serde_json::from_value(json!({"id": "t1"})).unwrap();
    assert_eq!(wait.timeout_sec, 120);
    let jobs: ForgeListJobsParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(jobs.limit, 50);
    let shot: ScreenshotParams = serde_json::from_value(json!({})).unwrap();
    assert!(!shot.inline);
}

#[test]
fn params_reject_zod_violations() {
    // login range 10..=600
    assert!(serde_json::from_value::<LoginParams>(json!({"waitSec": 9}))
        .unwrap()
        .validate()
        .is_err());
    assert!(
        serde_json::from_value::<LoginParams>(json!({"waitSec": 601}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<LoginParams>(json!({"waitSec": 10}))
            .unwrap()
            .validate()
            .is_ok()
    );
    // non-integer fails serde shape (z.number().int())
    assert!(serde_json::from_value::<LoginParams>(json!({"waitSec": 1.5})).is_err());

    // create channel name 1..=120, objective max 2000
    assert!(
        serde_json::from_value::<CreateChannelParams>(json!({"name": ""}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<CreateChannelParams>(json!({"name": "x".repeat(121)}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(serde_json::from_value::<CreateChannelParams>(
        json!({"name": "ok", "objective": "y".repeat(2001)})
    )
    .unwrap()
    .validate()
    .is_err());

    // limits: read_thread 1..=200, search 1..=50, wait 5..=900
    assert!(
        serde_json::from_value::<ReadThreadParams>(json!({"limit": 201}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<SearchHistoryParams>(json!({"query": "q", "limit": 51}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<WaitForTaskParams>(json!({"id": "t", "timeoutSec": 4}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<WaitForTaskParams>(json!({"id": "t", "timeoutSec": 901}))
            .unwrap()
            .validate()
            .is_err()
    );

    // empty required strings
    assert!(
        serde_json::from_value::<SendMessageParams>(json!({"message": ""}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(serde_json::from_value::<GetTaskParams>(json!({"id": ""}))
        .unwrap()
        .validate()
        .is_err());
    assert!(
        serde_json::from_value::<ImportCookiesParams>(json!({"path": ""}))
            .unwrap()
            .validate()
            .is_err()
    );

    // respond note max 500
    assert!(serde_json::from_value::<RespondToApprovalParams>(
        json!({"id": "a", "approve": true, "note": "n".repeat(501)})
    )
    .unwrap()
    .validate()
    .is_err());

    // brief date regex shape only
    assert!(
        serde_json::from_value::<GetBriefParams>(json!({"date": "2026-12-13"}))
            .unwrap()
            .validate()
            .is_ok()
    );
    assert!(
        serde_json::from_value::<GetBriefParams>(json!({"date": "2026-1-13"}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<GetBriefParams>(json!({"date": "today"}))
            .unwrap()
            .validate()
            .is_err()
    );

    // dump_page url
    assert!(
        serde_json::from_value::<DumpPageParams>(json!({"url": "https://claude.ai/duet"}))
            .unwrap()
            .validate()
            .is_ok()
    );
    assert!(
        serde_json::from_value::<DumpPageParams>(json!({"url": "notaurl"}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<DumpPageParams>(json!({"url": "ftp://x.test"}))
            .unwrap()
            .validate()
            .is_err()
    );

    // prefs empty key (z.record(z.string().min(1),...))
    assert!(
        serde_json::from_value::<SetPreferencesParams>(json!({"prefs": {"": true}}))
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        serde_json::from_value::<SetPreferencesParams>(json!({"prefs": {"k": 1}}))
            .unwrap()
            .validate()
            .is_ok()
    );

    // forge chat timeout range
    assert!(
        serde_json::from_value::<ForgeChatParams>(json!({"message": "m", "timeoutSec": 3}))
            .unwrap()
            .validate()
            .is_err()
    );
}

// ---------------------------------------------------------------- render parity

#[test]
fn render_matches_ts_payload_shape() {
    // ok: {ok:true,data} pretty, no isError, no error key
    let res = render(ToolOutcome::ok(json!({"a": 1})));
    assert_eq!(res.is_error, None);
    let text = text_of(&res);
    assert!(text.contains("\"ok\": true"), "payload: {text}");
    assert!(text.contains("\"data\""));
    assert!(!text.contains("\"error\""));

    // error: isError true, error key present
    let res = render(ToolOutcome::err("boom"));
    assert_eq!(res.is_error, Some(true));
    let text = text_of(&res);
    assert!(text.contains("\"ok\": false"));
    assert!(text.contains("\"error\": \"boom\""));

    // field order: ok, error, status, url, data
    let out = ToolOutcome {
        ok: false,
        error: Some("e".to_string()),
        status: Some(404),
        url: Some("https://x".to_string()),
        data: Some(json!({"k": 1})),
        inline_base64: None,
    };
    let text = text_of(&render(out));
    let pos = |needle: &str| text.find(needle).unwrap();
    assert!(pos("\"ok\"") < pos("\"error\""));
    assert!(pos("\"error\"") < pos("\"status\""));
    assert!(pos("\"status\"") < pos("\"url\""));
    assert!(pos("\"url\"") < pos("\"data\""));

    // screenshot inline: image block appended, never in JSON payload
    let mut shot = ToolOutcome::ok(json!({"path": "/tmp/s.png"}));
    shot.inline_base64 = Some("QUJD".to_string());
    let res = render(shot);
    assert_eq!(res.content.len(), 2);
    let img = serde_json::to_value(&res.content[1]).unwrap();
    assert_eq!(img["type"], "image");
    assert_eq!(img["mimeType"], "image/png");
    assert!(!text_of(&res).contains("QUJD"));
}

#[test]
fn wrap_api_echo_shape() {
    let res = ApiResult {
        ok: true,
        status: Some(200),
        url: Some("https://claude.ai/api/duet/tasks".to_string()),
        error: None,
        data: Some(json!({"id": "t1"})),
    };
    let wrapped = ToolOutcome::wrap_api(res.clone(), None);
    assert_eq!(wrapped.data, Some(json!({"id": "t1"})));
    assert_eq!(wrapped.status, Some(200));

    let wrapped = ToolOutcome::wrap_api(res, Some(json!({"name": "n"})));
    assert_eq!(
        wrapped.data,
        Some(json!({"request": {"name": "n"}, "response": {"id": "t1"}}))
    );
}

#[test]
fn task_status_helpers() {
    assert_eq!(task_status_of(&json!({"status": "RUNNING"})), "running");
    assert_eq!(task_status_of(&json!({"state": "Done"})), "done");
    assert_eq!(task_status_of(&json!({"status": 3})), "unknown");
    assert_eq!(task_status_of(&json!(null)), "unknown");
    for s in [
        "done",
        "completed",
        "complete",
        "failed",
        "error",
        "cancelled",
        "canceled",
    ] {
        assert!(is_terminal_task_status(s), "{s} must be terminal");
    }
    assert!(!is_terminal_task_status("running"));
    assert!(!is_terminal_task_status("pending"));
}

#[test]
fn logging_levels() {
    assert_eq!(logging::parse_level("debug"), logging::Level::Debug);
    assert_eq!(logging::parse_level("warn"), logging::Level::Warn);
    assert_eq!(logging::parse_level("error"), logging::Level::Error);
    assert_eq!(logging::parse_level("info"), logging::Level::Info);
    assert_eq!(logging::parse_level("bogus"), logging::Level::Info);
    assert_eq!(logging::parse_level(""), logging::Level::Info);
}

// ---------------------------------------------------------------- dispatch

#[tokio::test]
async fn dispatch_status_ok_and_error() {
    let srv = server();
    let res = srv.dispatch_tool("duet_status", None).await.unwrap();
    assert_eq!(res.is_error, None);
    assert!(text_of(&res).contains("\"authenticated\": true"));

    let srv = DuetForgeMcpServer::new(
        FakeTransport {
            fail_status: true,
            ..FakeTransport::browser()
        },
        None::<FakeForge>,
    );
    let res = srv.dispatch_tool("duet_status", None).await.unwrap();
    assert_eq!(res.is_error, Some(true));
    let text = text_of(&res);
    assert!(text.contains("not found"), "payload: {text}");
    assert!(
        text.contains("\"status\": 404"),
        "ForgeError::NotFound maps to 404: {text}"
    );
}

#[tokio::test]
async fn dispatch_unknown_tool_and_bad_args_are_protocol_errors() {
    let srv = server();
    assert!(srv.dispatch_tool("nope_tool", None).await.is_err());
    // missing required path
    assert!(srv
        .dispatch_tool("duet_import_cookies", args(json!({})))
        .await
        .is_err());
    // zod range violation: waitSec 9
    assert!(srv
        .dispatch_tool("duet_login", args(json!({"waitSec": 9})))
        .await
        .is_err());
    // wrong type for approve
    assert!(srv
        .dispatch_tool(
            "duet_respond_to_approval",
            args(json!({"id": "a1", "approve": "yes"}))
        )
        .await
        .is_err());
}

#[tokio::test]
async fn dispatch_applies_defaults() {
    let srv = server();
    // duet_login default 240s -> 240_000ms reaches the transport
    let res = srv
        .dispatch_tool("duet_login", args(json!({})))
        .await
        .unwrap();
    assert!(
        text_of(&res).contains("240000"),
        "payload: {}",
        text_of(&res)
    );
    // duet_read_thread default limit 20
    let res = srv
        .dispatch_tool("duet_read_thread", args(json!({})))
        .await
        .unwrap();
    assert!(text_of(&res).contains("\"limit\": 20"));
}

#[tokio::test]
async fn dispatch_screenshot_inline_image() {
    let srv = DuetForgeMcpServer::new(
        FakeTransport {
            screenshot_b64: Some("QUJD".to_string()),
            ..FakeTransport::browser()
        },
        None::<FakeForge>,
    );
    let res = srv
        .dispatch_tool("duet_screenshot", args(json!({"inline": true})))
        .await
        .unwrap();
    assert_eq!(res.content.len(), 2);
    let res2 = srv
        .dispatch_tool("duet_screenshot", args(json!({"inline": false})))
        .await
        .unwrap();
    assert_eq!(res2.content.len(), 1);
}

#[tokio::test]
async fn wait_for_task_polls_until_terminal() {
    let transport = FakeTransport {
        get_task_script: Mutex::new(vec![
            json!({"id": "t1", "status": "running"}),
            json!({"id": "t1", "status": "running"}),
            json!({"id": "t1", "status": "done", "result": "ok"}),
        ]),
        ..FakeTransport::browser()
    };
    let out = transport.wait_for_task("t1", 30).await.unwrap();
    assert!(out.ok);
    let data = out.data.unwrap();
    assert_eq!(data["status"], "done");
    assert_eq!(data["finished"], true);
}

#[tokio::test]
async fn wait_for_task_timeout_shape_and_api_early_return() {
    let transport = FakeTransport {
        get_task_script: Mutex::new(vec![json!({"id": "t1", "status": "running"})]),
        ..FakeTransport::browser()
    };
    let out = transport.wait_for_task("t1", 0).await.unwrap();
    assert!(!out.ok);
    assert!(out.error.unwrap().contains("timed out after 0s"));
    let out = transport.wait_for_task("t1", 0).await.unwrap();
    assert_eq!(out.data.unwrap()["finished"], false);

    // api mode: failed probe returns immediately (TS wrap branch)
    let mut api = FakeTransport::browser();
    api.mode = Mode::Api;
    *api.get_task_override.lock().unwrap() = Some(ToolOutcome {
        ok: false,
        error: Some("HTTP 404".to_string()),
        status: Some(404),
        url: None,
        data: None,
        inline_base64: None,
    });
    let out = api.wait_for_task("t1", 30).await.unwrap();
    assert!(!out.ok);
    assert_eq!(out.error.unwrap(), "HTTP 404");
}

// ---------------------------------------------------------------- forge tools

#[tokio::test]
async fn forge_submit_and_status_and_list() {
    let srv = server();
    let res = srv
        .dispatch_tool("forge_submit_job", args(json!({"input": "hello"})))
        .await
        .unwrap();
    assert_eq!(res.is_error, None);
    let text = text_of(&res);
    assert!(text.contains("\"deduplicated\": true"), "payload: {text}");
    assert!(text.contains("\"id\": \"job-1\""));
    assert!(text.contains("\"state\": \"done\""));

    let res = srv
        .dispatch_tool("forge_job_status", args(json!({"jobId": "job-1"})))
        .await
        .unwrap();
    assert!(text_of(&res).contains("\"answer\": \"world\""));

    // missing job -> ForgeError::NotFound rendered (404), not protocol error
    let res = srv
        .dispatch_tool("forge_job_status", args(json!({"jobId": "nope"})))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    assert!(text_of(&res).contains("\"status\": 404"));

    let res = srv
        .dispatch_tool("forge_list_jobs", args(json!({})))
        .await
        .unwrap();
    let text = text_of(&res);
    assert!(text.contains("\"count\": 1"), "payload: {text}");
}

#[tokio::test]
async fn forge_chat_ok_and_limits() {
    let srv = server();
    let res = srv
        .dispatch_tool(
            "forge_chat",
            args(json!({"message": "hi", "conversationId": "c1"})),
        )
        .await
        .unwrap();
    assert_eq!(res.is_error, None);
    let text = text_of(&res);
    assert!(
        text.contains("\"answer\": \"chat answer\""),
        "payload: {text}"
    );
    assert!(text.contains("\"conversation_id\": \"c1\""));

    // input over 32 KiB -> rendered ForgeError::InputTooLarge (400)
    let big = "x".repeat(32 * 1024 + 1);
    let res = srv
        .dispatch_tool("forge_submit_job", args(json!({"input": big})))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let text = text_of(&res);
    assert!(text.contains("exceeds 32768 bytes"), "payload: {text}");
    assert!(text.contains("\"status\": 400"));

    // exactly 32 KiB passes the tool-layer limit
    let exact = "x".repeat(32 * 1024);
    let res = srv
        .dispatch_tool("forge_submit_job", args(json!({"input": exact})))
        .await
        .unwrap();
    assert_eq!(res.is_error, None);

    // answer over 64 KiB from backend -> AnswerTooLarge rendered
    let srv_big = DuetForgeMcpServer::new(
        FakeTransport::browser(),
        Some(FakeForge {
            chat_answer: Mutex::new("y".repeat(64 * 1024 + 1)),
        }),
    );
    let res = srv_big
        .dispatch_tool("forge_chat", args(json!({"message": "hi"})))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    assert!(text_of(&res).contains("exceeds 65536 bytes"));
}

#[tokio::test]
async fn forge_tools_without_backend_are_protocol_errors() {
    let srv = DuetForgeMcpServer::new(FakeTransport::browser(), None::<FakeForge>);
    assert!(srv
        .dispatch_tool("forge_submit_job", args(json!({"input": "hi"})))
        .await
        .is_err());
}

// ---------------------------------------------------------------- prompts / resources

#[test]
fn prompt_bodies_match_ts() {
    // brief summary: default today
    let out =
        DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt("duet-brief-summary", None)
            .unwrap();
    let text = match &out.messages[0].content {
        rmcp::model::PromptMessageContent::Text { text } => text.clone(),
        _ => panic!("expected text content"),
    };
    assert!(text.contains("duet_get_brief (date=today)"), "{text}");
    assert!(text.contains("top 3 priorities"));

    // brief with explicit date
    let mut m = Map::new();
    m.insert("date".to_string(), json!("2026-01-02"));
    let out = DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt(
        "duet-brief-summary",
        Some(&m),
    )
    .unwrap();
    let text = match &out.messages[0].content {
        rmcp::model::PromptMessageContent::Text { text } => text.clone(),
        _ => panic!("expected text content"),
    };
    assert!(text.contains("date=2026-01-02"));

    // approval sweep: recommend only, never respond
    let out =
        DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt("duet-approval-sweep", None)
            .unwrap();
    let text = match &out.messages[0].content {
        rmcp::model::PromptMessageContent::Text { text } => text.clone(),
        _ => panic!("expected text content"),
    };
    assert!(text.contains("Do NOT respond to any approval yourself"));

    // task status: required id, default timeout 120
    assert!(
        DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt("duet-task-status", None)
            .is_err()
    );
    let mut m = Map::new();
    m.insert("task_id".to_string(), json!("t9"));
    let out =
        DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt("duet-task-status", Some(&m))
            .unwrap();
    let text = match &out.messages[0].content {
        rmcp::model::PromptMessageContent::Text { text } => text.clone(),
        _ => panic!("expected text content"),
    };
    assert!(text.contains("id=t9 and timeoutSec=120"), "{text}");

    let mut m = Map::new();
    m.insert("task_id".to_string(), json!("t9"));
    m.insert("timeout_sec".to_string(), json!("30"));
    let out =
        DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt("duet-task-status", Some(&m))
            .unwrap();
    let text = match &out.messages[0].content {
        rmcp::model::PromptMessageContent::Text { text } => text.clone(),
        _ => panic!("expected text content"),
    };
    assert!(text.contains("timeoutSec=30"));

    assert!(DuetForgeMcpServer::<FakeTransport, FakeForge>::build_prompt("nope", None).is_err());
}

#[tokio::test]
async fn resource_bodies() {
    let srv = server();
    let out = srv
        .read_resource_by_uri("claude-duet://selectors")
        .await
        .unwrap();
    let text = match &out.contents[0] {
        rmcp::model::ResourceContents::TextResourceContents { text, .. } => text.clone(),
        _ => panic!("expected text resource"),
    };
    assert!(text.contains("--- in-memory view ---"));
    assert!(text.contains("appRoot"));
    assert!(
        text.contains("/api/account"),
        "endpoints/me in view: {text}"
    );
    assert!(text.contains("[data-duet-root]"));

    let out = srv
        .read_resource_by_uri("claude-duet://status")
        .await
        .unwrap();
    let text = match &out.contents[0] {
        rmcp::model::ResourceContents::TextResourceContents { text, .. } => text.clone(),
        _ => panic!("expected text resource"),
    };
    assert!(text.contains("\"authenticated\": true"), "{text}");

    assert!(srv
        .read_resource_by_uri("claude-duet://nope")
        .await
        .is_err());
}

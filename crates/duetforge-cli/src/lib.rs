//! duetforge-cli — binaries `duetforge` (forge-native) and `duetforge-cli`
//! (`client` compatible).
//!
//! Spec: `client` (owner client + compat MCP),
//! `server` serve flags, `chat`
//! wire shape for `chat`, and claude-duet-mcp `cookies` for
//! `import-cookies`. Exit codes mirror client `main`: success runs print
//! one compact JSON document to stdout (exit 0); `ClientError` prints
//! `{"error": {...}}` to stderr (exit 1); invalid arguments print
//! `invalid_arguments` (exit 2). Clap parse errors also exit 2.

pub mod args;
mod browser_detect;
pub mod client;
pub mod integration;
pub mod mcp_compat;
mod screen;
mod setup;
pub mod validate;
pub mod wiring;

pub use args::{CompatCli, CompatCommand, ForgeCli, ForgeCommand};
pub use client::{account_control, encode, invoke, status, ClientError, InvokeError, OwnerConfig};

use serde_json::{json, Value};

use args::{CompatSubmitArgs, GetArgs, RunsArgs, StatusArgs, SubmitArgs};
use client::{account_control_with, account_get_with, invoke_with, status_with, OwnerTransport};

fn emit_ok(value: &Value) -> i32 {
    println!("{}", encode(value));
    0
}

fn emit_err(err: &InvokeError) -> i32 {
    eprintln!("{}", encode(&err.data()));
    err.exit_code()
}

fn run_with_transport<F>(f: F) -> Result<Value, InvokeError>
where
    F: FnOnce(&mut OwnerTransport) -> Result<Value, InvokeError>,
{
    let cfg = client::owner_config()?;
    let mut t = OwnerTransport::from_config(&cfg);
    f(&mut t)
}

fn submit_value(
    model: &str,
    prompt: &str,
    key: &str,
    account: Option<&str>,
    workspace: &str,
    role: &str,
    ttl_seconds: i64,
) -> Value {
    // Built for invoke_with's closed-schema validation; workspace "none" and
    // absent account are omitted exactly like client invoke().
    let mut args = json!({
        "model": model,
        "prompt": prompt,
        "key": key,
        "role": role,
        "ttl_seconds": ttl_seconds,
    });
    if workspace != "none" {
        args["workspace"] = json!(workspace);
    }
    if let Some(a) = account {
        args["account"] = json!(a);
    }
    args
}

// ------------------------------------------------------------- forge binary

/// Dispatch for the `duetforge` binary. Async because `serve`/`mcp`/`login`
/// delegate to sibling crates' async entry points.
pub async fn dispatch_forge(cli: ForgeCli) -> i32 {
    match cli.command {
        ForgeCommand::Setup(a) => match setup::save(a) {
            Ok(v) => emit_ok(&v),
            Err(e) => emit_err(&e),
        },
        ForgeCommand::Mcp(a) => match wiring::run_mcp_server(a).await {
            Ok(()) => 0,
            Err(e) => emit_err(&e),
        },
        ForgeCommand::Serve(a) => match wiring::run_serve(a).await {
            Ok(()) => 0,
            Err(e) => emit_err(&e),
        },
        ForgeCommand::Connect(a) => match wiring::run_connect(a).await {
            Ok(()) => 0,
            Err(e) => emit_err(&e),
        },
        ForgeCommand::Login(a) => match wiring::run_login(a).await {
            Ok(()) => 0,
            Err(e) => emit_err(&e),
        },
        ForgeCommand::ImportCookies(a) => match wiring::run_import_cookies(&a) {
            Ok(v) => emit_ok(&v),
            Err(e) => emit_err(&e),
        },
        ForgeCommand::Chat(a) => match wiring::run_chat(&a) {
            Ok(()) => 0,
            Err(e) => emit_err(&e),
        },
        ForgeCommand::Submit(a) => dispatch_submit(&a),
        ForgeCommand::Get(a) => dispatch_get(&a),
        ForgeCommand::Status(a) => dispatch_forge_status(&a),
        ForgeCommand::Cancel { id } => {
            let args = json!({"id": id});
            finish(invoke("duetomation_cancel", &args))
        }
        ForgeCommand::Runs(a) => dispatch_runs(&a),
        ForgeCommand::Accounts => finish(invoke("duetomation_accounts", &json!({}))),
        ForgeCommand::AccountPause(a) => finish(account_control_with_real(&a.account, "pause")),
        ForgeCommand::AccountResume(a) => finish(account_control_with_real(&a.account, "resume")),
        ForgeCommand::Quota => finish(invoke("duetomation_quota", &json!({}))),
    }
}

fn account_control_with_real(account: &str, action: &str) -> Result<Value, InvokeError> {
    run_with_transport(|t| account_control_with(account, action, t))
}

fn finish(result: Result<Value, InvokeError>) -> i32 {
    match result {
        Ok(v) => emit_ok(&v),
        Err(e) => emit_err(&e),
    }
}

fn dispatch_submit(a: &SubmitArgs) -> i32 {
    let prompt = match wiring::read_submit_prompt(&a.prompt) {
        Ok(p) => p,
        Err(e) => return emit_err(&e),
    };
    let args = submit_value(
        a.model.as_str(),
        &prompt,
        &a.key,
        a.account.as_deref(),
        a.workspace.as_str(),
        a.role.as_str(),
        a.ttl_seconds,
    );
    finish(invoke("duetomation_submit", &args))
}

fn dispatch_get(a: &GetArgs) -> i32 {
    let mut args = json!({"id": a.id});
    if let Some(w) = a.wait {
        args["wait"] = json!(w);
    }
    finish(invoke("duetomation_get", &args))
}

fn dispatch_runs(a: &RunsArgs) -> i32 {
    let mut args = json!({"id": a.id});
    if let Some(after) = a.after {
        args["after"] = json!(after);
    }
    finish(invoke("duetomation_runs", &args))
}

fn dispatch_forge_status(a: &StatusArgs) -> i32 {
    if a.accounts {
        return finish(invoke("duetomation_accounts", &json!({})));
    }
    if let Some(account) = &a.account {
        return finish(run_with_transport(|t| account_get_with(account, t)));
    }
    if let Some(id) = &a.id {
        return finish(invoke("duetomation_get", &json!({"id": id})));
    }
    finish(run_with_transport(status_with))
}

// ------------------------------------------------------------ compat binary

/// Dispatch for `duetforge-cli` (exact client command set and exit codes).
pub fn dispatch_compat(cli: CompatCli) -> i32 {
    match cli.command {
        CompatCommand::Mcp => {
            mcp_compat::serve_stdio_real(&mut std::io::stdin(), &mut std::io::stdout());
            0
        }
        CompatCommand::Submit(a) => dispatch_compat_submit(&a),
        CompatCommand::Get(a) => dispatch_get(&a),
        CompatCommand::Cancel { id } => finish(invoke("duetomation_cancel", &json!({"id": id}))),
        CompatCommand::Runs(a) => dispatch_runs(&a),
        CompatCommand::Accounts => finish(invoke("duetomation_accounts", &json!({}))),
        CompatCommand::AccountPause(a) => finish(account_control_with_real(&a.account, "pause")),
        CompatCommand::AccountResume(a) => finish(account_control_with_real(&a.account, "resume")),
        CompatCommand::Quota => finish(invoke("duetomation_quota", &json!({}))),
        CompatCommand::Status => finish(status()),
    }
}

fn dispatch_compat_submit(a: &CompatSubmitArgs) -> i32 {
    let prompt = match wiring::read_submit_prompt(&a.prompt) {
        Ok(p) => p,
        Err(e) => return emit_err(&e),
    };
    let args = submit_value(
        a.model.as_str(),
        &prompt,
        &a.key,
        a.account.as_deref(),
        a.workspace.as_str(),
        a.role.as_str(),
        a.ttl_seconds,
    );
    finish(invoke("duetomation_submit", &args))
}

// Keep invoke_with reachable for embedding/tests that drive the transport seam.
#[allow(unused)]
fn _seam(t: &mut OwnerTransport, name: &str, args: &Value) -> Result<Value, InvokeError> {
    invoke_with(name, args, t)
}

//! Binary smoke tests: exit codes and stdout/stderr contracts of
//! `duetforge` and `duetforge-cli` as external processes, including a
//! loopback server for `status`/`quota` end-to-end.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{json, Value};

const TOKEN: &str = "offline-fake-owner-credential-for-testing-1234";

fn forge_bin() -> &'static str {
    env!("CARGO_BIN_EXE_duetforge")
}
fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_duetforge-cli")
}

fn temp_home(tag: &str) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "df-bin-smoke-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join(format!("df-bin-smoke-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

fn run(
    bin: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    stdin_data: Option<&[u8]>,
) -> (i32, String, String) {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env_remove("DUETFORGE_OWNER_KEY")
        .env_remove("DUETOMATION_OWNER_KEY")
        .env_remove("DUETFORGE_PORT")
        .env_remove("DUETOMATION_PORT")
        .env_remove("DUETFORGE_HOME")
        .env_remove("DUETOMATION_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    if let Some(data) = stdin_data {
        child.stdin.as_mut().unwrap().write_all(data).unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn help_exits_zero_and_lists_commands() {
    let (code, stdout, _) = run(forge_bin(), &["--help"], &[], None);
    assert_eq!(code, 0);
    for name in [
        "mcp",
        "serve",
        "chat",
        "submit",
        "status",
        "login",
        "import-cookies",
    ] {
        assert!(
            stdout.contains(name),
            "forge help missing {name}:\n{stdout}"
        );
    }
    let (code, stdout, _) = run(cli_bin(), &["--help"], &[], None);
    assert_eq!(code, 0);
    for name in [
        "submit", "get", "cancel", "runs", "accounts", "quota", "status", "mcp",
    ] {
        assert!(
            stdout.contains(name),
            "compat help missing {name}:\n{stdout}"
        );
    }
    let (code, stdout, _) = run(forge_bin(), &["serve", "--help"], &[], None);
    assert_eq!(code, 0);
    assert!(stdout.contains("--chat-wait"), "{stdout}");
    assert!(stdout.contains("--worker-port"), "{stdout}");
}

#[test]
fn missing_key_is_exit_2() {
    let (code, _stdout, stderr) = run(cli_bin(), &["submit", "duetomation", "x"], &[], None);
    assert_eq!(code, 2, "stderr={stderr}");
    let (code, _stdout, _stderr) = run(forge_bin(), &["submit", "duetforge", "x"], &[], None);
    assert_eq!(code, 2);
}

#[test]
fn no_owner_key_is_exit_1_config_without_leak() {
    let home = temp_home("nokey");
    let home_s = home.to_str().unwrap();
    let (code, stdout, stderr) = run(cli_bin(), &["quota"], &[("DUETFORGE_HOME", home_s)], None);
    assert_eq!(code, 1, "stderr={stderr}");
    assert!(stdout.is_empty());
    let err: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(err["error"]["code"], "config");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn serve_validation_failure_is_exit_2() {
    let (code, _stdout, stderr) = run(forge_bin(), &["serve", "--port", "8088"], &[], None);
    assert_eq!(code, 2, "stderr={stderr}");
    let err: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(err["error"]["code"], "invalid_arguments");
    let (code, _, _) = run(forge_bin(), &["serve", "--chat-wait", "601"], &[], None);
    assert_eq!(code, 2);
}

#[test]
fn mcp_accepts_headless_and_rejects_it_with_compat() {
    let (code, stdout, stderr) = run(forge_bin(), &["mcp", "--headless", "--help"], &[], None);
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("--headless"), "stdout={stdout}");

    let (code, stdout, stderr) = run(forge_bin(), &["mcp", "--headless", "--compat"], &[], None);
    assert_eq!(code, 2, "stderr={stderr}");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("--headless") && stderr.contains("--compat"),
        "stderr={stderr}"
    );
}

#[test]
fn compat_mcp_stdio_initialize_ping_then_eof() {
    let frames = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{}}\n",
    );
    let (code, stdout, _) = run(cli_bin(), &["mcp"], &[], Some(frames.as_bytes()));
    assert_eq!(code, 0);
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(lines[1], json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
    let tools = lines[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    assert!(tools.iter().any(|t| t["name"] == "duetomation_submit"));
}

/// One-shot loopback HTTP responder for binary end-to-end tests.
fn serve_once_http(status_line: &str, body: &str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = body.to_string();
    let status_line = status_line.to_string();
    thread::spawn(move || {
        let (mut stream, _) = match listener.accept() {
            Ok(x) => x,
            Err(_) => return,
        };
        // Drain request head + body (best effort, short read).
        let mut buf = vec![0u8; 8192];
        let _ = stream.read(&mut buf);
        let resp = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    });
    port
}

#[test]
fn status_end_to_end_against_loopback() {
    let caps =
        json!({"object": "duetforge.capabilities", "version": "0.1.0", "limits": {}}).to_string();
    let port = serve_once_http("200 OK", &caps);
    let port_s = port.to_string();
    let (code, stdout, stderr) = run(
        cli_bin(),
        &["status"],
        &[("DUETFORGE_PORT", &port_s), ("DUETFORGE_OWNER_KEY", TOKEN)],
        None,
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let value: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["object"], "duetforge.capabilities");
}

#[test]
fn status_rejects_foreign_server_document() {
    let port = serve_once_http(
        "200 OK",
        &json!({"object": "other.capabilities", "version": "1"}).to_string(),
    );
    let port_s = port.to_string();
    let (code, stdout, stderr) = run(
        forge_bin(),
        &["status"],
        &[("DUETFORGE_PORT", &port_s), ("DUETFORGE_OWNER_KEY", TOKEN)],
        None,
    );
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let err: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(err["error"]["code"], "bad_response");
    assert!(!stderr.contains(TOKEN));
}

#[test]
fn quota_server_error_surfaces_code() {
    let port = serve_once_http(
        "401 Unauthorized",
        &json!({"error": {"code": "unauthorized", "message": "Denied"}}).to_string(),
    );
    let port_s = port.to_string();
    let (code, _stdout, stderr) = run(
        cli_bin(),
        &["quota"],
        &[("DUETFORGE_PORT", &port_s), ("DUETFORGE_OWNER_KEY", TOKEN)],
        None,
    );
    assert_eq!(code, 1);
    let err: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(err["error"]["code"], "unauthorized");
}

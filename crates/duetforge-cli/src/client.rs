//! Owner client matching `client`:
//! `owner_config`, `request`, `invoke`, `account_control`, `status`.
//!
//! Parity notes vs the original:
//! - One direct loopback connection to `127.0.0.1:<port>`; no proxy is ever
//!   consulted (raw `TcpStream`, manual HTTP/1.1). A lost response never
//!   triggers a resubmit — the transport error says so.
//! - Response cap `MAX_WIRE` = 512 KiB; 3xx is `bad_response`; duplicate JSON
//!   keys and non-standard constants are rejected before `serde_json` sees
//!   the body; a response that echoes the owner token is `bad_response` and
//!   the token is never disclosed in errors.
//! - Env precedence: `DUETFORGE_*` > legacy `DUETOMATION_*` > file/defaults.
//!   Default port is 8787 (forge stack, `duetforge_core::Config`), not the
//!   8087 — set `DUETOMATION_PORT`/`DUETFORGE_PORT` to talk to a
//!   legacy the server.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::validate::{
    parse_port, strict_json_check, valid_account, valid_job_id, valid_owner_token,
};

/// client `MAX_WIRE`.
pub const MAX_WIRE: usize = 512 * 1024;
/// client `MAX_PROMPT` (== `duetforge_core::limits::INPUT_MAX_BYTES`).
pub const MAX_PROMPT: usize = duetforge_core::limits::INPUT_MAX_BYTES;
/// client `MODELS`, forge-renamed. Legacy `duetomation` is accepted as an
/// alias by validation (see `valid_model`) so old scripts keep working.
pub const MODELS: [&str; 2] = ["duetforge", "duetomation"];
/// client `ROLES`.
pub const ROLES: [&str; 3] = ["worker", "reviewer", "researcher"];
/// client `VERSIONS` (MCP protocol versions, newest first).
pub const MCP_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Capabilities `object` value for this product, plus the legacy one.
pub const CAPABILITIES_OBJECT: &str = "duetforge.capabilities";
pub const CAPABILITIES_OBJECT_LEGACY: &str = "duetomation.capabilities";

const TRANSPORT_MESSAGE: &str = "Local request outcome uncertain. Check the job or \
reuse the original submission key and arguments.";
const BAD_RESPONSE_MESSAGE: &str = "Invalid local response. Check job status before resubmitting.";

pub fn valid_model(s: &str) -> bool {
    MODELS.contains(&s)
}

// ---------------------------------------------------------------- errors

/// Implementation of client `ClientError`: `{"error": {"code", "message"}}` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientError {
    pub code: String,
    pub message: String,
}

impl ClientError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_string(),
            message: message.to_string(),
        }
    }
    pub fn config(message: &str) -> Self {
        Self::new("config", message)
    }
    pub fn transport() -> Self {
        Self::new("transport", TRANSPORT_MESSAGE)
    }
    pub fn bad_response() -> Self {
        Self::new("bad_response", BAD_RESPONSE_MESSAGE)
    }
    /// client `exc.data`.
    pub fn data(&self) -> Value {
        json!({"error": {"code": self.code, "message": self.message}})
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ClientError {}

/// Distinguishes client's two failure channels: `ValueError` (invalid
/// arguments, exit 2 / JSON-RPC -32602) vs `ClientError` (exit 1 / isError).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvokeError {
    Invalid(String),
    Client(ClientError),
}

impl InvokeError {
    pub fn invalid(message: impl Into<String>) -> Self {
        InvokeError::Invalid(message.into())
    }
    /// Exit code mirroring client `main`: ValueError -> 2, ClientError -> 1.
    pub fn exit_code(&self) -> i32 {
        match self {
            InvokeError::Invalid(_) => 2,
            InvokeError::Client(_) => 1,
        }
    }
    /// The `{"error": {...}}` document printed to stderr.
    pub fn data(&self) -> Value {
        match self {
            InvokeError::Invalid(m) => {
                json!({"error": {"code": "invalid_arguments", "message": m}})
            }
            InvokeError::Client(e) => e.data(),
        }
    }
}

impl From<ClientError> for InvokeError {
    fn from(e: ClientError) -> Self {
        InvokeError::Client(e)
    }
}

// ---------------------------------------------------------------- config

/// Resolved owner-client configuration (client `owner_config` return).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerConfig {
    pub port: u16,
    pub token: String,
    pub home: PathBuf,
}

/// Read the real environment and resolve. `DUETFORGE_*` wins over the legacy
/// `DUETOMATION_*` names; owner key: env > `<home>/owner_key` > `<home>/owner.key`.
pub fn owner_config() -> Result<OwnerConfig, ClientError> {
    let port_env = std::env::var("DUETFORGE_PORT")
        .ok()
        .or_else(|| std::env::var("DUETOMATION_PORT").ok());
    let home_env = std::env::var("DUETFORGE_HOME")
        .ok()
        .or_else(|| std::env::var("DUETOMATION_HOME").ok());
    let key_env = std::env::var("DUETFORGE_OWNER_KEY")
        .ok()
        .or_else(|| std::env::var("DUETOMATION_OWNER_KEY").ok());
    owner_config_from(port_env.as_deref(), home_env.as_deref(), key_env.as_deref())
}

/// Testable core of `owner_config` with explicit inputs (no env races).
pub fn owner_config_from(
    port_env: Option<&str>,
    home_env: Option<&str>,
    key_env: Option<&str>,
) -> Result<OwnerConfig, ClientError> {
    let port_str = port_env.unwrap_or("8787");
    let port = parse_port(port_str)
        .ok_or_else(|| ClientError::config("DUETFORGE_PORT must be an integer from 1 to 65535."))?;

    let home = expand_home(home_env);

    let token = match key_env {
        Some(t) => t.to_string(),
        None => read_key_file(&home)?,
    };
    if !valid_owner_token(&token) {
        return Err(ClientError::config("Missing or invalid owner key."));
    }
    Ok(OwnerConfig { port, token, home })
}

fn expand_home(home_env: Option<&str>) -> PathBuf {
    if let Some(h) = home_env {
        if let Some(rest) = h.strip_prefix("~/") {
            return home_dir().join(rest);
        }
        if h == "~" {
            return home_dir();
        }
        return PathBuf::from(h);
    }
    // Default ~/.duetforge (duetforge_core::Config). Legacy ~/.duetomation is
    // NOT probed: DUETOMATION_HOME is the documented legacy override.
    home_dir().join(".duetforge")
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/root"))
}

/// Implementation of the file fallback: home must be a private owner directory;
/// the key file a private, single-link regular file of at most 256 bytes,
/// read without following symlinks. Any violation fails closed.
fn read_key_file(home: &std::path::Path) -> Result<String, ClientError> {
    let fail = || {
        ClientError::config("Cannot read owner.key. Check DUETFORGE_HOME or DUETFORGE_OWNER_KEY.")
    };
    use std::os::unix::fs::MetadataExt;
    let dir_meta = std::fs::symlink_metadata(home).map_err(|_| fail())?;
    if !dir_meta.file_type().is_dir() || dir_meta.uid() != euid() || dir_meta.mode() & 0o077 != 0 {
        return Err(ClientError::config(
            "DUETFORGE_HOME must be a private owner directory.",
        ));
    }
    // Forge name (duetforge_core::Config::owner_key_path) first, legacy second.
    let mut chosen: Option<PathBuf> = None;
    for name in ["owner_key", "owner.key"] {
        let p = home.join(name);
        if std::fs::symlink_metadata(&p).is_ok() {
            chosen = Some(p);
            break;
        }
    }
    let path = chosen.ok_or_else(fail)?;
    let meta = std::fs::symlink_metadata(&path).map_err(|_| fail())?;
    if !meta.file_type().is_file()
        || meta.uid() != euid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 256
    {
        return Err(ClientError::config(
            "owner key must be a private regular file.",
        ));
    }
    let bytes = std::fs::read(&path).map_err(|_| fail())?;
    let text = String::from_utf8(bytes).map_err(|_| fail())?;
    Ok(text.trim().to_string())
}

/// Effective uid via the /proc/self owner (std exposes no geteuid).
#[cfg(unix)]
fn euid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    let pid = std::process::id();
    std::fs::metadata(format!("/proc/{pid}"))
        .map(|m| m.uid())
        .unwrap_or(0)
}

#[cfg(not(unix))]
fn euid() -> u32 {
    0
}

// ---------------------------------------------------------------- transport

/// One HTTP request to the loopback control plane (client `request` args).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub body: Option<Vec<u8>>,
    pub idempotency_key: Option<String>,
    /// Socket timeout in seconds (client: `wait + 5`).
    pub timeout_secs: u64,
}

/// A parsed HTTP response. `body` is the de-chunked payload; when a streaming
/// sink consumed the body it stays empty and `streamed` is true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub streamed: bool,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Transport seam so `invoke` validation/response handling is testable
/// without sockets (the suite mocks `HTTPConnection` the same way).
pub trait Transport {
    fn execute(&mut self, req: &HttpRequest) -> Result<RawResponse, ClientError>;
}

/// Real loopback transport bound to a resolved owner config.
#[derive(Debug, Clone)]
pub struct OwnerTransport {
    pub port: u16,
    pub token: String,
}

impl OwnerTransport {
    pub fn from_config(cfg: &OwnerConfig) -> Self {
        Self {
            port: cfg.port,
            token: cfg.token.clone(),
        }
    }

    pub fn execute_streaming(
        &self,
        req: &HttpRequest,
        sink: Sink<'_>,
    ) -> Result<RawResponse, ClientError> {
        tcp_execute(self.port, &self.token, req, sink)
    }
}

impl Transport for OwnerTransport {
    fn execute(&mut self, req: &HttpRequest) -> Result<RawResponse, ClientError> {
        self.execute_streaming(req, None)
    }
}

/// Serialize one request exactly as client's `http.client` call does:
/// pinned `Host: 127.0.0.1:<port>`, bearer auth, optional idempotency key.
pub fn build_request_bytes(req: &HttpRequest, port: u16, token: &str) -> Vec<u8> {
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n",
        req.method, req.path
    );
    if let Some(key) = &req.idempotency_key {
        head.push_str(&format!("Idempotency-Key: {key}\r\n"));
    }
    if let Some(body) = &req.body {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    if let Some(body) = &req.body {
        out.extend_from_slice(body);
    }
    out
}

type Sink<'a> = Option<&'a mut dyn FnMut(&[u8])>;
fn tcp_execute(
    port: u16,
    token: &str,
    req: &HttpRequest,
    sink: Sink<'_>,
) -> Result<RawResponse, ClientError> {
    let timeout = Duration::from_secs(req.timeout_secs.max(1));
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).map_err(|_| ClientError::transport())?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    stream
        .write_all(&build_request_bytes(req, port, token))
        .map_err(|_| ClientError::transport())?;
    read_response(&mut stream, sink)
}

/// Minimal HTTP/1.1 response reader: status line, headers (<= 64 KiB), then
/// chunked / content-length / read-to-EOF body framing. Buffered mode caps
/// the body at `MAX_WIRE + 1` so `validate_response` can reject oversize.
fn read_response(
    stream: &mut TcpStream,
    mut sink: Sink<'_>,
) -> Result<RawResponse, ClientError> {
    let mut reader = std::io::BufReader::new(stream);
    let mut status_line = String::new();
    read_line_capped(&mut reader, &mut status_line, 64 * 1024)
        .map_err(|_| ClientError::transport())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(ClientError::transport)?;

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let n = read_line_capped(&mut reader, &mut line, 64 * 1024)
            .map_err(|_| ClientError::transport())?;
        total += n;
        if total > 64 * 1024 {
            return Err(ClientError::transport());
        }
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let streamed = sink.is_some();
    let mut body: Vec<u8> = Vec::new();
    let mut emit = |bytes: &[u8], body: &mut Vec<u8>| {
        if let Some(s) = sink.as_deref_mut() {
            s(bytes);
        } else if body.len() <= MAX_WIRE {
            let take = (MAX_WIRE + 1 - body.len()).min(bytes.len());
            body.extend_from_slice(&bytes[..take]);
        }
    };

    if chunked {
        loop {
            let mut size_line = String::new();
            read_line_capped(&mut reader, &mut size_line, 64 * 1024)
                .map_err(|_| ClientError::transport())?;
            let size_str = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_str, 16).map_err(|_| ClientError::transport())?;
            if size == 0 {
                // Consume optional trailers up to the blank line.
                loop {
                    let mut trailer = String::new();
                    let n = read_line_capped(&mut reader, &mut trailer, 64 * 1024)
                        .map_err(|_| ClientError::transport())?;
                    if n == 0 || trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                }
                break;
            }
            let mut chunk = vec![0u8; size];
            reader
                .read_exact(&mut chunk)
                .map_err(|_| ClientError::transport())?;
            emit(&chunk, &mut body);
            // Trailing CRLF after each chunk.
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|_| ClientError::transport())?;
        }
    } else if let Some(len) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
    {
        let mut remaining = len;
        let mut buf = [0u8; 16 * 1024];
        while remaining > 0 {
            let want = remaining.min(buf.len());
            let n = reader
                .read(&mut buf[..want])
                .map_err(|_| ClientError::transport())?;
            if n == 0 {
                break;
            }
            remaining -= n;
            emit(&buf[..n], &mut body);
        }
    } else {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|_| ClientError::transport())?;
            if n == 0 {
                break;
            }
            emit(&buf[..n], &mut body);
        }
    }

    Ok(RawResponse {
        status,
        headers,
        body,
        streamed,
    })
}

fn read_line_capped<R: std::io::BufRead>(
    reader: &mut R,
    out: &mut String,
    cap: usize,
) -> std::io::Result<usize> {
    let mut buf = Vec::new();
    let n = reader.read_until(b'\n', &mut buf)?;
    if buf.len() > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "header line too large",
        ));
    }
    *out = String::from_utf8_lossy(&buf).into_owned();
    Ok(n)
}

// ---------------------------------------------------------------- validation

/// client `encode`: compact JSON, non-ASCII kept raw, no NaN.
pub fn encode(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

/// client `decode` + the whole response gate in `request()`, factored out
/// for socket-free tests. `path` is the request path (query allowed).
pub fn validate_response(
    status: u16,
    raw: &[u8],
    path: &str,
    token: &str,
) -> Result<Value, ClientError> {
    let bad = ClientError::bad_response;
    if raw.len() > MAX_WIRE || (300..400).contains(&status) {
        return Err(bad());
    }
    strict_json_check(raw).map_err(|_| bad())?;
    let result: Value = serde_json::from_slice(raw).map_err(|_| bad())?;
    if !result.is_object() {
        return Err(bad());
    }
    // Never let a response echo the credential back, even inside an error body.
    if !token.is_empty() && encode(&result).contains(token) {
        return Err(bad());
    }
    if (status == 200 || status == 201) && result.get("error").is_none() {
        validate_success_shape(&result, path)?;
        return Ok(result);
    }
    match result.get("error") {
        Some(e)
            if e.get("code").is_some_and(|v| v.is_string())
                && e.get("message").is_some_and(|v| v.is_string()) =>
        {
            Err(ClientError::new(
                e["code"].as_str().unwrap_or_default(),
                e["message"].as_str().unwrap_or_default(),
            ))
        }
        _ => Err(bad()),
    }
}

fn account_row(v: &Value) -> bool {
    let Some(account) = v.get("account").and_then(|a| a.as_str()) else {
        return false;
    };
    if !valid_account(account) {
        return false;
    }
    let Some(paused) = v.get("paused") else {
        return false;
    };
    if !(paused.is_null() || paused.is_string()) {
        return false;
    }
    match v.get("dispatches_5h") {
        // as_i64() is Some only for true integers (never floats/bools).
        Some(n) => n.as_i64().is_some_and(|i| i >= 0),
        None => false,
    }
}

fn validate_success_shape(result: &Value, path: &str) -> Result<(), ClientError> {
    let bad = ClientError::bad_response;
    let bare = path.split('?').next().unwrap_or(path);
    if path == "/v1/accounts" {
        let ok = result.get("object").and_then(|v| v.as_str()) == Some("list")
            && result
                .get("data")
                .and_then(|d| d.as_array())
                .is_some_and(|rows| rows.iter().all(account_row));
        if !ok {
            return Err(bad());
        }
    } else if let Some(rest) = path.strip_prefix("/v1/accounts/") {
        let account = rest.split('/').next().unwrap_or("");
        if !account_row(result) || result.get("account").and_then(|v| v.as_str()) != Some(account) {
            return Err(bad());
        }
    } else if bare.ends_with("/runs") {
        let ok = result.get("object").and_then(|v| v.as_str()) == Some("list")
            && result.get("data").is_some_and(|d| d.is_array());
        if !ok {
            return Err(bad());
        }
    } else if path != "/v1/quota" && path != "/v1/capabilities" {
        let Some(jid) = result.get("id").and_then(|v| v.as_str()) else {
            return Err(bad());
        };
        if !valid_job_id(jid) || !result.get("state").is_some_and(|v| v.is_string()) {
            return Err(bad());
        }
        if path != "/v1/jobs" && !path.starts_with(&format!("/v1/jobs/{jid}")) {
            return Err(bad());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- invoke

fn strict_i64(v: &Value) -> Option<i64> {
    // `type(value) is int`: bools and floats (even 2.0) are rejected;
    // serde distinguishes all three.
    if v.is_i64() || v.is_u64() {
        v.as_i64()
    } else {
        None
    }
}

fn obj_keys(args: &Value) -> Result<&Map<String, Value>, InvokeError> {
    args.as_object()
        .ok_or_else(|| InvokeError::invalid("Expected a known tool with an argument object."))
}

fn check_keys(
    args: &Map<String, Value>,
    allowed: &[&str],
    required: &[&str],
) -> Result<(), InvokeError> {
    for k in args.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(InvokeError::invalid(
                "Missing or unexpected tool arguments.",
            ));
        }
    }
    for r in required {
        if !args.contains_key(*r) {
            return Err(InvokeError::invalid(
                "Missing or unexpected tool arguments.",
            ));
        }
    }
    Ok(())
}

fn str_field<'a>(args: &'a Map<String, Value>, field: &str) -> Result<&'a str, InvokeError> {
    args.get(field)
        .and_then(|v| v.as_str())
        .ok_or_else(|| InvokeError::invalid(format!("Invalid {field}.")))
}

fn do_request<T: Transport>(
    t: &mut T,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    key: Option<&str>,
    wait: i64,
) -> Result<Value, InvokeError> {
    let req = HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        body: body.map(|b| encode(&b).into_bytes()),
        idempotency_key: key.map(str::to_string),
        timeout_secs: (wait + 5) as u64,
    };
    let resp = t.execute(&req).map_err(InvokeError::Client)?;
    Ok(validate_response(resp.status, &resp.body, path, token)?)
}

/// Token used for the leak check inside `invoke_with`: transports that hold
/// the real token expose it via `leak_token`; fakes in tests override it.
pub trait LeakToken {
    fn leak_token(&self) -> &str;
}
impl LeakToken for OwnerTransport {
    fn leak_token(&self) -> &str {
        &self.token
    }
}

/// Implementation of client `invoke` with an injectable transport. Validation runs
/// entirely before any request is formed (closed schemas, same as).
pub fn invoke_with<T: Transport + LeakToken>(
    name: &str,
    args: &Value,
    t: &mut T,
) -> Result<Value, InvokeError> {
    let token = t.leak_token().to_string();
    let map = obj_keys(args)?;
    match name {
        "duetomation_submit" | "duetforge_submit" => {
            check_keys(
                map,
                &[
                    "model",
                    "prompt",
                    "key",
                    "account",
                    "workspace",
                    "role",
                    "ttl_seconds",
                ],
                &["model", "prompt", "key"],
            )?;
            let model = str_field(map, "model")?;
            if !valid_model(model) {
                return Err(InvokeError::invalid("Invalid model."));
            }
            let prompt = str_field(map, "prompt")?;
            if !crate::validate::valid_prompt(prompt, MAX_PROMPT) {
                return Err(InvokeError::invalid(
                    "Expected nonempty prompt without NUL, at most 32768 UTF-8 bytes.",
                ));
            }
            let key = str_field(map, "key")?;
            if !crate::validate::valid_key(key) {
                return Err(InvokeError::invalid("Invalid key."));
            }
            let role = match map.get("role") {
                Some(v) => {
                    let r = v
                        .as_str()
                        .filter(|s| ROLES.contains(s))
                        .ok_or_else(|| InvokeError::invalid("Invalid role."))?;
                    r.to_string()
                }
                None => "worker".to_string(),
            };
            if let Some(a) = map.get("account") {
                match a.as_str() {
                    Some(s) if valid_account(s) => {}
                    _ => return Err(InvokeError::invalid("Invalid account.")),
                }
            }
            let workspace = match map.get("workspace") {
                Some(v) => {
                    let w = v
                        .as_str()
                        .filter(|s| ["none", "read", "write", "exec"].contains(s))
                        .ok_or_else(|| InvokeError::invalid("Invalid workspace."))?;
                    w.to_string()
                }
                None => "none".to_string(),
            };
            let ttl: i64 = match map.get("ttl_seconds") {
                Some(v) => strict_i64(v)
                    .filter(|i| (5..=86400).contains(i))
                    .ok_or_else(|| InvokeError::invalid("Invalid ttl_seconds."))?,
                None => 3600,
            };
            let mut body = json!({
                "model": model,
                "role": role,
                "prompt": prompt,
                "ttl_seconds": ttl,
            });
            if workspace != "none" {
                body["workspace"] = json!(workspace);
            }
            if let Some(a) = map.get("account") {
                body["account"] = a.clone();
            }
            let result = do_request(
                t,
                &token,
                "POST",
                "/v1/jobs",
                Some(body.clone()),
                Some(key),
                0,
            )?;
            if let Some(account) = body.get("account") {
                if result.get("account") != Some(account) {
                    return Err(ClientError::bad_response().into());
                }
            }
            Ok(result)
        }
        "duetomation_get" | "duetforge_get" => {
            check_keys(map, &["id", "wait"], &["id"])?;
            let id = str_field(map, "id")?;
            if !valid_job_id(id) {
                return Err(InvokeError::invalid("Invalid id."));
            }
            let wait: i64 = match map.get("wait") {
                Some(v) => strict_i64(v)
                    .filter(|i| (1..=25).contains(i))
                    .ok_or_else(|| InvokeError::invalid("Invalid wait."))?,
                None => 0,
            };
            let path = if wait > 0 {
                format!("/v1/jobs/{id}?wait={wait}")
            } else {
                format!("/v1/jobs/{id}")
            };
            do_request(t, &token, "GET", &path, None, None, wait)
        }
        "duetomation_cancel" | "duetforge_cancel" => {
            check_keys(map, &["id"], &["id"])?;
            let id = str_field(map, "id")?;
            if !valid_job_id(id) {
                return Err(InvokeError::invalid("Invalid id."));
            }
            do_request(
                t,
                &token,
                "POST",
                &format!("/v1/jobs/{id}/cancel"),
                Some(json!({})),
                None,
                0,
            )
        }
        "duetomation_runs" | "duetforge_runs" => {
            check_keys(map, &["id", "after"], &["id"])?;
            let id = str_field(map, "id")?;
            if !valid_job_id(id) {
                return Err(InvokeError::invalid("Invalid id."));
            }
            let after: i64 = match map.get("after") {
                Some(v) => strict_i64(v)
                    .filter(|i| (0..=999_999_999_999_999_999).contains(i))
                    .ok_or_else(|| InvokeError::invalid("Invalid after."))?,
                None => 0,
            };
            let path = if after > 0 {
                format!("/v1/jobs/{id}/runs?after={after}")
            } else {
                format!("/v1/jobs/{id}/runs")
            };
            do_request(t, &token, "GET", &path, None, None, 0)
        }
        "duetomation_accounts" | "duetforge_accounts" => {
            check_keys(map, &[], &[])?;
            do_request(t, &token, "GET", "/v1/accounts", None, None, 0)
        }
        "duetomation_quota" | "duetforge_quota" => {
            check_keys(map, &[], &[])?;
            do_request(t, &token, "GET", "/v1/quota", None, None, 0)
        }
        _ => Err(InvokeError::invalid(
            "Expected a known tool with an argument object.",
        )),
    }
}

/// `invoke` against the real loopback transport (client `invoke`).
pub fn invoke(name: &str, args: &Value) -> Result<Value, InvokeError> {
    let cfg = owner_config()?;
    let mut t = OwnerTransport::from_config(&cfg);
    invoke_with(name, args, &mut t)
}

/// Implementation of client `account_control`.
pub fn account_control_with<T: Transport + LeakToken>(
    account: &str,
    action: &str,
    t: &mut T,
) -> Result<Value, InvokeError> {
    if !valid_account(account) || !["pause", "resume"].contains(&action) {
        return Err(InvokeError::invalid("Invalid worker account or action."));
    }
    let token = t.leak_token().to_string();
    do_request(
        t,
        &token,
        "POST",
        &format!("/v1/accounts/{account}/{action}"),
        Some(json!({})),
        None,
        0,
    )
}

pub fn account_control(account: &str, action: &str) -> Result<Value, InvokeError> {
    let cfg = owner_config()?;
    let mut t = OwnerTransport::from_config(&cfg);
    account_control_with(account, action, &mut t)
}

/// One account row (client shape checks reuse `account_row` internally).
pub fn account_get_with<T: Transport + LeakToken>(
    account: &str,
    t: &mut T,
) -> Result<Value, InvokeError> {
    if !valid_account(account) {
        return Err(InvokeError::invalid("Invalid worker account."));
    }
    let token = t.leak_token().to_string();
    do_request(
        t,
        &token,
        "GET",
        &format!("/v1/accounts/{account}"),
        None,
        None,
        0,
    )
}

/// Implementation of client `status`: only this product's capabilities document is
/// accepted on the port.
pub fn status_with<T: Transport + LeakToken>(t: &mut T) -> Result<Value, InvokeError> {
    let token = t.leak_token().to_string();
    let result = do_request(t, &token, "GET", "/v1/capabilities", None, None, 0)?;
    let object = result.get("object").and_then(|v| v.as_str()).unwrap_or("");
    let version_ok = result.get("version").is_some_and(|v| v.is_string());
    if !(object == CAPABILITIES_OBJECT || object == CAPABILITIES_OBJECT_LEGACY) || !version_ok {
        return Err(ClientError::bad_response().into());
    }
    Ok(result)
}

pub fn status() -> Result<Value, InvokeError> {
    let cfg = owner_config()?;
    let mut t = OwnerTransport::from_config(&cfg);
    status_with(&mut t)
}

/// Read a prompt supplied as `-` from stdin, capped at `MAX_PROMPT + 1`
/// bytes exactly like client (`read(MAX_PROMPT + 1)`), UTF-8 strict.
pub fn read_prompt_stdin() -> Result<String, InvokeError> {
    read_prompt_limited(&mut std::io::stdin().lock())
}

pub fn read_prompt_limited<R: Read>(reader: &mut R) -> Result<String, InvokeError> {
    let mut buf = vec![0u8; MAX_PROMPT + 1];
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => {
                return Err(InvokeError::invalid(
                    "Expected nonempty prompt without NUL, at most 32768 UTF-8 bytes.",
                ))
            }
        }
    }
    buf.truncate(filled);
    String::from_utf8(buf).map_err(|_| {
        InvokeError::invalid("Expected nonempty prompt without NUL, at most 32768 UTF-8 bytes.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const TOKEN: &str = "offline-fake-owner-credential-for-testing-1234";
    pub const JOB: &str = "af438842-cddf-4baf-b1d0-56e3b514d8c0";

    /// Canned transport: records requests, replays one fixed response.
    pub struct Fake {
        pub token: String,
        pub status: u16,
        pub body: Vec<u8>,
        pub calls: Vec<HttpRequest>,
        pub fail_transport: bool,
    }
    impl Fake {
        pub fn new(status: u16, body: Value) -> Self {
            Self {
                token: TOKEN.to_string(),
                status,
                body: encode(&body).into_bytes(),
                calls: Vec::new(),
                fail_transport: false,
            }
        }
    }
    impl LeakToken for Fake {
        fn leak_token(&self) -> &str {
            &self.token
        }
    }
    impl Transport for Fake {
        fn execute(&mut self, req: &HttpRequest) -> Result<RawResponse, ClientError> {
            self.calls.push(req.clone());
            if self.fail_transport {
                return Err(ClientError::transport());
            }
            Ok(RawResponse {
                status: self.status,
                headers: vec![],
                body: self.body.clone(),
                streamed: false,
            })
        }
    }

    fn submit_args() -> Value {
        json!({"model": "duetomation", "prompt": "검토\n요청", "key": "task:1"})
    }

    #[test]
    fn submit_builds_python_wire_body() {
        let mut fake = Fake::new(201, json!({"id": JOB, "state": "queued"}));
        let args = json!({"model":"duetomation","prompt":"검토\n요청","key":"task:1","role":"reviewer","ttl_seconds":15});
        let out = invoke_with("duetomation_submit", &args, &mut fake).unwrap();
        assert_eq!(out["id"], JOB);
        assert_eq!(fake.calls.len(), 1);
        let req = &fake.calls[0];
        assert_eq!(
            (req.method.as_str(), req.path.as_str()),
            ("POST", "/v1/jobs")
        );
        assert_eq!(req.idempotency_key.as_deref(), Some("task:1"));
        assert_eq!(
            serde_json::from_slice::<Value>(req.body.as_ref().unwrap()).unwrap(),
            json!({"model":"duetomation","role":"reviewer","prompt":"검토\n요청","ttl_seconds":15})
        );
    }

    #[test]
    fn submit_workspace_and_account_pass_through() {
        let mut fake = Fake::new(
            201,
            json!({"id": JOB, "state": "queued", "account": "team-a"}),
        );
        let mut args = submit_args();
        args["workspace"] = json!("write");
        args["account"] = json!("team-a");
        invoke_with("duetomation_submit", &args, &mut fake).unwrap();
        let body: Value = serde_json::from_slice(fake.calls[0].body.as_ref().unwrap()).unwrap();
        assert_eq!(body["workspace"], "write");
        assert_eq!(body["account"], "team-a");
        assert_eq!(body["role"], "worker");
        assert_eq!(body["ttl_seconds"], 3600);
    }

    #[test]
    fn submit_account_pin_mismatch_is_bad_response() {
        let mut fake = Fake::new(201, json!({"id": JOB, "state": "queued"}));
        let mut args = submit_args();
        args["account"] = json!("team-a");
        let err = invoke_with("duetomation_submit", &args, &mut fake).unwrap_err();
        assert_eq!(err, InvokeError::Client(ClientError::bad_response()));
        assert_eq!(fake.calls.len(), 1);
    }

    #[test]
    fn invalid_arguments_never_request() {
        let cases: Vec<Value> = vec![
            json!({"model":"other","prompt":"x","key":"k"}),
            json!({"model":"duetomation","prompt":"x","key":"k","role":"admin"}),
            json!({"model":"duetomation","prompt":"   ","key":"k"}),
            json!({"model":"duetomation","prompt":"a\u{0}b","key":"k"}),
            json!({"model":"duetomation","prompt":"가".repeat(10923),"key":"k"}),
            json!({"model":"duetomation","prompt":["hi"],"key":"k"}),
            json!({"model":"duetomation","prompt":"x","key":"k","ttl_seconds":true}),
            json!({"model":"duetomation","prompt":"x","key":"k","ttl_seconds":4}),
            json!({"model":"duetomation","prompt":"x","key":"k","ttl_seconds":86401}),
            json!({"model":"duetomation","prompt":"x","key":"k","ttl_seconds":2.0}),
            json!({"model":"duetomation","prompt":"x","key":"k","url":"http://x"}),
            json!({"model":"duetomation","prompt":"x","key":""}),
            json!({"model":"duetomation","prompt":"x","key":"x".repeat(97)}),
            json!({"model":"duetomation","prompt":"x","key":"a\r\nX-Injected: true"}),
            json!({"model":"duetomation","prompt":"x","key":"한"}),
            json!({"model":"duetomation","prompt":"x","key":"k","account":"x/y"}),
            json!({"model":"duetomation","prompt":"x","key":"k","workspace":"all"}),
        ];
        for args in cases {
            let mut fake = Fake::new(201, json!({"id": JOB, "state": "queued"}));
            let err = invoke_with("duetomation_submit", &args, &mut fake).unwrap_err();
            assert!(
                matches!(err, InvokeError::Invalid(_)),
                "args={args} err={err:?}"
            );
            assert!(fake.calls.is_empty(), "args={args}");
        }
        for bad_id in [
            "../quota",
            &JOB.to_uppercase(),
            &format!("{JOB}/cancel"),
            &format!("{JOB}?wait=2"),
            &format!("{JOB}\n"),
        ] {
            let mut fake = Fake::new(200, json!({"id": JOB, "state": "queued"}));
            let err =
                invoke_with("duetomation_cancel", &json!({"id": bad_id}), &mut fake).unwrap_err();
            assert!(matches!(err, InvokeError::Invalid(_)), "id={bad_id:?}");
            assert!(fake.calls.is_empty());
        }
        for wait in [
            json!(true),
            json!(0),
            json!(26),
            json!(2.0),
            json!("2"),
            Value::Null,
        ] {
            let mut fake = Fake::new(200, json!({"id": JOB, "state": "queued"}));
            let err = invoke_with(
                "duetomation_get",
                &json!({"id": JOB, "wait": wait}),
                &mut fake,
            )
            .unwrap_err();
            assert!(matches!(err, InvokeError::Invalid(_)));
            assert!(fake.calls.is_empty());
        }
    }

    #[test]
    fn fixed_paths_and_timeouts() {
        let mut fake = Fake::new(200, json!({"id": JOB, "state": "queued"}));
        invoke_with("duetomation_get", &json!({"id": JOB}), &mut fake).unwrap();
        assert_eq!(fake.calls[0].path, format!("/v1/jobs/{JOB}"));
        assert_eq!(fake.calls[0].timeout_secs, 5);
        assert!(fake.calls[0].body.is_none());
        assert!(fake.calls[0].idempotency_key.is_none());

        invoke_with(
            "duetomation_get",
            &json!({"id": JOB, "wait": 25}),
            &mut fake,
        )
        .unwrap();
        assert_eq!(fake.calls[1].path, format!("/v1/jobs/{JOB}?wait=25"));
        assert_eq!(fake.calls[1].timeout_secs, 30);

        invoke_with("duetomation_cancel", &json!({"id": JOB}), &mut fake).unwrap();
        assert_eq!(fake.calls[2].method, "POST");
        assert_eq!(fake.calls[2].path, format!("/v1/jobs/{JOB}/cancel"));
        assert_eq!(fake.calls[2].body.as_deref(), Some(b"{}".as_slice()));

        let mut fake2 = Fake::new(200, json!({"object":"x"}));
        invoke_with("duetomation_quota", &json!({}), &mut fake2).unwrap();
        assert_eq!(fake2.calls[0].path, "/v1/quota");
    }

    #[test]
    fn runs_after_validation_and_path() {
        let record = json!({"object":"list","data":[{"command":"make test","outcome":"exited","exit_code":0}]});
        let mut fake = Fake::new(200, record.clone());
        let out = invoke_with(
            "duetomation_runs",
            &json!({"id": JOB, "after": 7}),
            &mut fake,
        )
        .unwrap();
        assert_eq!(out, record);
        assert_eq!(fake.calls[0].path, format!("/v1/jobs/{JOB}/runs?after=7"));

        for bad in [
            json!({"id": format!("{JOB}/runs")}),
            json!({"id": JOB, "after": -1}),
            json!({"id": JOB, "after": "7"}),
            json!({"id": JOB, "after": 2.0}),
        ] {
            let mut f = Fake::new(200, record.clone());
            assert!(matches!(
                invoke_with("duetomation_runs", &bad, &mut f),
                Err(InvokeError::Invalid(_))
            ));
            assert!(f.calls.is_empty());
        }
        // A job-shaped body on the runs path is bad_response, like.
        let mut f = Fake::new(200, json!({"id": JOB, "state": "queued"}));
        let err = invoke_with("duetomation_runs", &json!({"id": JOB}), &mut f).unwrap_err();
        assert_eq!(err, InvokeError::Client(ClientError::bad_response()));
    }

    #[test]
    fn accounts_rows_and_scoped_controls() {
        let row = json!({"account":"team-a","paused":null,"dispatches_5h":1});
        let mut fake = Fake::new(200, json!({"object":"list","data":[row.clone()]}));
        let out = invoke_with("duetomation_accounts", &json!({}), &mut fake).unwrap();
        assert_eq!(out["data"][0]["account"], "team-a");

        let mut fake = Fake::new(200, row.clone());
        account_control_with("team-a", "pause", &mut fake).unwrap();
        assert_eq!(fake.calls[0].path, "/v1/accounts/team-a/pause");
        // Receipt for a different account is rejected.
        let mut fake = Fake::new(200, row.clone());
        let err = account_control_with("team-b", "pause", &mut fake).unwrap_err();
        assert_eq!(err, InvokeError::Client(ClientError::bad_response()));
        // Path traversal in the account name never reaches the wire.
        let mut fake = Fake::new(200, row);
        assert!(matches!(
            account_control_with("a/../b", "resume", &mut fake),
            Err(InvokeError::Invalid(_))
        ));
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn status_accepts_only_this_products_document() {
        let good = json!({"object":"duetforge.capabilities","version":"0.1.0","limits":{}});
        let mut fake = Fake::new(200, good.clone());
        assert_eq!(status_with(&mut fake).unwrap(), good);
        assert_eq!(fake.calls[0].path, "/v1/capabilities");
        for other in [
            json!({}),
            json!({"object":"other.capabilities","version":"0.3.0"}),
            json!({"object":"duetforge.capabilities"}),
            json!({"object":"duetforge.capabilities","version":3}),
        ] {
            let mut f = Fake::new(200, other);
            assert_eq!(
                status_with(&mut f),
                Err(InvokeError::Client(ClientError::bad_response()))
            );
        }
        let legacy = json!({"object":"duetomation.capabilities","version":"0.3.0"});
        let mut f = Fake::new(200, legacy.clone());
        assert_eq!(status_with(&mut f).unwrap(), legacy);
    }

    #[test]
    fn response_gate_rejects_smuggling() {
        // Duplicate keys.
        assert_eq!(
            validate_response(200, br#"{"data":1,"data":2}"#, "/v1/quota", TOKEN),
            Err(ClientError::bad_response())
        );
        // Oversize.
        let big = vec![b'X'; MAX_WIRE + 1];
        assert_eq!(
            validate_response(200, &big, "/v1/quota", TOKEN),
            Err(ClientError::bad_response())
        );
        // Redirect.
        assert_eq!(
            validate_response(307, br#"{"Location":"https://x"}"#, "/v1/quota", TOKEN),
            Err(ClientError::bad_response())
        );
        // Non-object.
        assert_eq!(
            validate_response(200, b"[]", "/v1/quota", TOKEN),
            Err(ClientError::bad_response())
        );
        // Token echoed in an error message -> generic bad_response, no leak.
        let raw = encode(&json!({"error":{"code":"bad","message":TOKEN}})).into_bytes();
        let err = validate_response(403, &raw, "/v1/quota", TOKEN).unwrap_err();
        assert_eq!(err, ClientError::bad_response());
        assert!(!err.message.contains(TOKEN));
    }

    #[test]
    fn server_error_object_is_surfaced() {
        let raw = br#"{"error":{"code":"unauthorized","message":"Denied"}}"#;
        assert_eq!(
            validate_response(401, raw, "/v1/quota", TOKEN),
            Err(ClientError::new("unauthorized", "Denied"))
        );
        // Malformed error object -> bad_response.
        assert_eq!(
            validate_response(503, b"not json", "/v1/quota", TOKEN),
            Err(ClientError::bad_response())
        );
        assert_eq!(
            validate_response(
                503,
                br#"{"error":{"code":1,"message":"x"}}"#,
                "/v1/quota",
                TOKEN
            ),
            Err(ClientError::bad_response())
        );
    }

    #[test]
    fn wrong_job_receipt_rejected() {
        let other = format!("b{}", &JOB[1..]);
        let raw = encode(&json!({"id": other, "state": "queued"})).into_bytes();
        assert_eq!(
            validate_response(200, &raw, &format!("/v1/jobs/{JOB}"), TOKEN),
            Err(ClientError::bad_response())
        );
    }

    #[test]
    fn transport_failure_is_uncertain_and_terminal() {
        let mut fake = Fake::new(201, json!({"id": JOB, "state": "queued"}));
        fake.fail_transport = true;
        let err = invoke_with("duetomation_submit", &submit_args(), &mut fake).unwrap_err();
        assert_eq!(err, InvokeError::Client(ClientError::transport()));
        assert_eq!(fake.calls.len(), 1); // exactly one attempt, never retried
    }

    #[test]
    fn request_bytes_pin_loopback_and_headers() {
        let req = HttpRequest {
            method: "POST".into(),
            path: "/v1/jobs".into(),
            body: Some(b"{}".to_vec()),
            idempotency_key: Some("task:1".into()),
            timeout_secs: 5,
        };
        let wire = String::from_utf8(build_request_bytes(&req, 8787, TOKEN)).unwrap();
        assert!(wire.starts_with("POST /v1/jobs HTTP/1.1\r\n"), "{wire}");
        assert!(wire.contains("Host: 127.0.0.1:8787\r\n"));
        assert!(wire.contains(&format!("Authorization: Bearer {TOKEN}\r\n")));
        assert!(wire.contains("Idempotency-Key: task:1\r\n"));
        assert!(wire.ends_with("Content-Length: 2\r\n\r\n{}"));
    }

    #[test]
    fn owner_config_env_port_and_token_rules() {
        let cfg = owner_config_from(None, None, Some(TOKEN)).unwrap();
        assert_eq!(cfg.port, 8787);
        assert_eq!(cfg.token, TOKEN);
        assert!(cfg.home.ends_with(".duetforge"));
        for bad_port in ["0", "65536", "localhost", ""] {
            let err = owner_config_from(Some(bad_port), None, Some(TOKEN)).unwrap_err();
            assert_eq!(err.code, "config");
        }
        for bad_key in ["short", "", &"a".repeat(129)] {
            let err = owner_config_from(None, None, Some(bad_key)).unwrap_err();
            assert_eq!(err.code, "config");
        }
        // Env key is not trimmed (fullmatch on the raw value).
        let crlf = format!("{TOKEN}\r\nX: secret");
        assert!(owner_config_from(None, None, Some(&crlf)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn owner_key_file_permissions_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("df-cli-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = dir.to_str().unwrap();

        // Missing file -> config error.
        assert_eq!(
            owner_config_from(None, Some(home), None).unwrap_err().code,
            "config"
        );
        // World-readable key file -> rejected.
        let key = dir.join("owner_key");
        std::fs::write(&key, format!("{TOKEN}\n")).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(owner_config_from(None, Some(home), None).is_err());
        // Private file -> accepted, trailing newline trimmed.
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            owner_config_from(None, Some(home), None).unwrap().token,
            TOKEN
        );
        // Env key overrides the file entirely.
        let other = format!("{TOKEN}_override");
        assert_eq!(
            owner_config_from(None, Some(home), Some(&other))
                .unwrap()
                .token,
            other
        );
        // Legacy filename is honoured when the forge name is absent.
        std::fs::remove_file(&key).unwrap();
        let legacy = dir.join("owner.key");
        std::fs::write(&legacy, format!("{TOKEN}\n")).unwrap();
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            owner_config_from(None, Some(home), None).unwrap().token,
            TOKEN
        );
        // Symlinked key file is refused (O_NOFOLLOW parity).
        std::fs::remove_file(&legacy).unwrap();
        let target = dir.join("target.txt");
        std::fs::write(&target, TOKEN).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("owner_key")).unwrap();
        assert!(owner_config_from(None, Some(home), None).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_prompt_stdin_caps_and_decodes() {
        let mut input: &[u8] = "hello".as_bytes();
        assert_eq!(read_prompt_limited(&mut input).unwrap(), "hello");
        let mut input: &[u8] = b"\xff\xfe";
        assert!(read_prompt_limited(&mut input).is_err());
    }
}

//! End-to-end loopback tests: real TCP server thread + real `TcpStream`
//! transport (no mocks). Covers wire headers, content-length and chunked
//! framing, streaming sink, and transport failure semantics.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use duetforge_cli::client::{invoke_with, ClientError, HttpRequest, InvokeError, OwnerTransport};
use serde_json::{json, Value};

const TOKEN: &str = "offline-fake-owner-credential-for-testing-1234";
const JOB: &str = "af438842-cddf-4baf-b1d0-56e3b514d8c0";

struct Recorded {
    request_head: String,
    request_body: Vec<u8>,
}

/// Accept one connection, record the request, reply with `response` verbatim.
fn serve_once(response: Vec<u8>) -> (u16, Arc<Mutex<Option<Recorded>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded: Arc<Mutex<Option<Recorded>>> = Arc::new(Mutex::new(None));
    let slot = recorded.clone();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let rec = read_request(&mut stream);
        *slot.lock().unwrap() = Some(rec);
        stream.write_all(&response).unwrap();
        stream.flush().unwrap();
    });
    (port, recorded)
}

fn read_request(stream: &mut TcpStream) -> Recorded {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    // Read until the header block is complete.
    loop {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if find_subsequence(&buf, b"\r\n\r\n").is_some() {
            break;
        }
    }
    let head_end = find_subsequence(&buf, b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(buf.len());
    let head_str = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let len: usize = head_str
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap_or(0))
        })
        .unwrap_or(0);
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Recorded {
        request_head: head_str,
        request_body: body,
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn http_response(status: u16, body: &Value) -> Vec<u8> {
    let text = serde_json::to_string(body).unwrap();
    format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )
    .into_bytes()
}

fn http_chunked(status: u16, chunks: &[&str]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    for c in chunks {
        out.extend_from_slice(format!("{:x}\r\n{}\r\n", c.len(), c).as_bytes());
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

fn transport(port: u16) -> OwnerTransport {
    OwnerTransport {
        port,
        token: TOKEN.to_string(),
    }
}

#[test]
fn submit_over_real_tcp_pins_wire_format() {
    let (port, recorded) = serve_once(http_response(201, &json!({"id": JOB, "state": "queued"})));
    let mut t = transport(port);
    let args = json!({"model": "duetforge", "prompt": "검토\n요청", "key": "task:1", "role": "reviewer", "ttl_seconds": 15});
    let out = invoke_with("duetomation_submit", &args, &mut t).unwrap();
    assert_eq!(out["id"], JOB);

    let rec = recorded.lock().unwrap().clone().unwrap();
    assert!(
        rec.request_head.starts_with("POST /v1/jobs HTTP/1.1"),
        "{}",
        rec.request_head
    );
    assert!(rec
        .request_head
        .contains(&format!("Host: 127.0.0.1:{port}")));
    assert!(rec
        .request_head
        .contains(&format!("Authorization: Bearer {TOKEN}")));
    assert!(rec.request_head.contains("Idempotency-Key: task:1"));
    let body: Value = serde_json::from_slice(&rec.request_body).unwrap();
    assert_eq!(
        body,
        json!({"model": "duetforge", "role": "reviewer", "prompt": "검토\n요청", "ttl_seconds": 15})
    );
}

impl Clone for Recorded {
    fn clone(&self) -> Self {
        Recorded {
            request_head: self.request_head.clone(),
            request_body: self.request_body.clone(),
        }
    }
}

#[test]
fn chunked_response_decodes() {
    let payload = serde_json::to_string(&json!({"id": JOB, "state": "completed"})).unwrap();
    let (port, _rec) = serve_once(http_chunked(200, &[&payload[..10], &payload[10..]]));
    let mut t = transport(port);
    let out = invoke_with("duetomation_get", &json!({"id": JOB}), &mut t).unwrap();
    assert_eq!(out["state"], "completed");
}

#[test]
fn streaming_sink_receives_sse_verbatim() {
    let sse = "data: {\"a\":1}\n\ndata: [DONE]\n\n";
    let (port, _rec) = serve_once(http_chunked(200, &[sse]));
    let t = transport(port);
    let req = HttpRequest {
        method: "POST".into(),
        path: "/v1/chat/completions".into(),
        body: Some(br#"{"model":"duetforge","stream":true}"#.to_vec()),
        idempotency_key: None,
        timeout_secs: 5,
    };
    let mut collected: Vec<u8> = Vec::new();
    let resp = t
        .execute_streaming(
            &req,
            Some(&mut |bytes: &[u8]| collected.extend_from_slice(bytes)),
        )
        .unwrap();
    assert_eq!(resp.status, 200);
    assert!(resp.streamed);
    assert_eq!(String::from_utf8(collected).unwrap(), sse);
}

#[test]
fn error_status_surfaces_server_code() {
    let (port, _rec) = serve_once(http_response(
        401,
        &json!({"error": {"code": "unauthorized", "message": "Denied"}}),
    ));
    let mut t = transport(port);
    let err = invoke_with("duetomation_quota", &json!({}), &mut t).unwrap_err();
    assert_eq!(
        err,
        InvokeError::Client(ClientError::new("unauthorized", "Denied"))
    );
}

#[test]
fn closed_port_is_transport_error_never_retried() {
    // Bind then drop to get a definitely-closed port.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut t = transport(port);
    let err = invoke_with("duetomation_quota", &json!({}), &mut t).unwrap_err();
    assert_eq!(err, InvokeError::Client(ClientError::transport()));
}

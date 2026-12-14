//! Parity tests for duetforge-server against duetomation
//! server semantics, driven through the axum router in memory
//! (tower::ServiceExt::oneshot). No sockets.

use axum::{
    body::{to_bytes, Body},
    http::{HeaderMap, Request, StatusCode},
};
use duetforge_server::{
    router, AppState, InMemoryBackend, JobBackend, ServerConfig, StoredState, SubmitRequest, MODEL,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

// ---------------------------------------------------------------- helpers

struct Harness {
    router: axum::Router,
    backend: Arc<InMemoryBackend>,
    state: AppState,
}

fn harness(mutate: impl FnOnce(&mut ServerConfig)) -> Harness {
    let backend = Arc::new(InMemoryBackend::default());
    let mut config = ServerConfig::default();
    config.poll_interval = Duration::from_millis(5);
    config.keepalive = Duration::from_millis(120);
    mutate(&mut config);
    let state =
        AppState::new(backend.clone() as Arc<dyn JobBackend>, config).expect("valid config");
    let router = router(state.clone());
    Harness {
        router,
        backend,
        state,
    }
}

fn default_harness() -> Harness {
    harness(|_| {})
}

async fn call(
    h: &Harness,
    method: &str,
    path: &str,
    body: Option<Body>,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req
        .body(body.unwrap_or_else(|| Body::empty()))
        .expect("request");
    let resp = h.router.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let hdrs = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec();
    (status, hdrs, bytes)
}

fn json_body(v: &Value) -> Body {
    Body::from(serde_json::to_vec(v).expect("serialize"))
}

fn raw_body(s: &str) -> Body {
    Body::from(s.to_string())
}

const JSON_CT: &[(&str, &str)] = &[("Content-Type", "application/json")];

fn with_key<'a>(extra: &'a [(&'a str, &'a str)], key: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut v: Vec<(&str, &str)> = vec![("Content-Type", "application/json")];
    v.push(("Idempotency-Key", key));
    v.extend_from_slice(extra);
    v
}

fn as_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

fn err_code(v: &Value) -> String {
    v["error"]["code"].as_str().unwrap_or("").to_string()
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

fn job_body(prompt: &str) -> Value {
    json!({"model": MODEL, "prompt": prompt, "role": "reviewer"})
}

fn chat_body(content: &str) -> Value {
    json!({"model": MODEL, "messages": [{"role": "user", "content": content}]})
}

/// Spawn a worker-simulator: complete (or fail) the first open job after a delay.
fn spawn_finish(backend: Arc<InMemoryBackend>, outcome: Finish, delay: Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        for _ in 0..400 {
            let next = backend.list().into_iter().find(|j| !j.state.is_final());
            if let Some(job) = next {
                match &outcome {
                    Finish::Complete(text) => {
                        let _ = backend.complete(&job.id, text);
                    }
                    Finish::Fail => {
                        let _ = backend.fail(&job.id, "boom");
                    }
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
}

#[derive(Clone)]
enum Finish {
    Complete(String),
    Fail,
}

// ---------------------------------------------------------------- jobs

#[tokio::test]
async fn post_jobs_fresh_201_replay_200_same_id() {
    let h = default_harness();
    let (s1, h1, b1) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "one"),
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b1));
    let v1 = as_json(&b1);
    assert_eq!(v1["state"], "queued");
    assert_eq!(v1["model"], MODEL);
    assert!(v1.get("prompt").is_none());
    assert!(v1.get("output").is_none());
    assert_eq!(header(&h1, "x-should-retry"), None);

    let (s2, _, b2) = call(
        &h,
        "POST",
        "/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "one"),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(as_json(&b2)["id"], v1["id"]);
}

#[tokio::test]
async fn divergent_content_same_key_is_409() {
    let h = default_harness();
    let _ = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "one"),
    )
    .await;
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("different"))),
        &with_key(&[], "one"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(err_code(&as_json(&b)), "idempotency_conflict");
    assert_eq!(header(&hdrs, "x-should-retry"), Some("false"));
}

#[tokio::test]
async fn missing_or_invalid_key_is_400() {
    let h = default_harness();
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err_code(&as_json(&b)), "invalid_idempotency_key");

    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "bad/key"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err_code(&as_json(&b)), "invalid_idempotency_key");
}

#[tokio::test]
async fn header_key_takes_precedence_over_body_key() {
    let h = default_harness();
    let mut body = job_body("hello");
    body["idempotency_key"] = json!("body-key");
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&body)),
        &with_key(&[], "header-key"),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    // Same content with the body key now conflicts under the header key's job,
    // and a fresh submission under "body-key" (different header) is a new job.
    let (s2, _, b2) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&body)),
        &with_key(&[], "other-header"),
    )
    .await;
    assert_eq!(s2, StatusCode::CREATED);
    assert_ne!(as_json(&b2)["id"], as_json(&b)["id"]);
}

#[tokio::test]
async fn jobs_validation_errors() {
    let h = default_harness();
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({"model": "foreign", "prompt": "x"}),
            "invalid_model_or_role",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "fallback": "y"}),
            "invalid_request",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "ttl_seconds": 4}),
            "invalid_ttl",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "ttl_seconds": 86401}),
            "invalid_ttl",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "ttl_seconds": 1.5}),
            "invalid_ttl",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "workspace": "root"}),
            "invalid_workspace",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "role": "admin"}),
            "invalid_model_or_role",
        ),
        (json!({"model": MODEL, "prompt": "   "}), "invalid_prompt"),
        (json!({"model": MODEL}), "invalid_prompt"),
        (
            json!({"model": MODEL, "prompt": "x", "account": "Bad"}),
            "invalid_account",
        ),
        (
            json!({"model": MODEL, "prompt": "x", "account": "ghost"}),
            "unknown_account",
        ),
    ];
    for (i, (body, code)) in cases.iter().enumerate() {
        let key = format!("case-{i}");
        let (s, _, b) = call(
            &h,
            "POST",
            "/v1/jobs",
            Some(json_body(body)),
            &with_key(&[], &key),
        )
        .await;
        let expected = if *code == "unknown_account" {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(
            s,
            expected,
            "case {i} {body}: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(err_code(&as_json(&b)), *code, "case {i}");
    }
    // Oversize prompt (>32 KiB) is invalid_prompt, known model alias accepted.
    let big = "a".repeat(32 * 1024 + 1);
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&json!({"model": MODEL, "prompt": big}))),
        &with_key(&[], "big"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err_code(&as_json(&b)), "invalid_prompt");

    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&json!({"model": "duetomation", "prompt": "x"}))),
        &with_key(&[], "alias"),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(as_json(&b)["model"], MODEL);
}

#[tokio::test]
async fn get_job_wait_validation_and_not_found() {
    let h = default_harness();
    let (_, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "w"),
    )
    .await;
    let id = as_json(&b)["id"].as_str().unwrap_or("").to_string();
    for q in [
        "?wait=26",
        "?wait=100",
        "?wait=x",
        "?other=1",
        "?wait=1&wait=2",
        "?wait=",
    ] {
        let (s, _, b) = call(&h, "GET", &format!("/v1/jobs/{id}{q}"), None, &[]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}");
        assert_eq!(err_code(&as_json(&b)), "invalid_wait", "{q}");
    }
    let (s, _, b) = call(&h, "GET", &format!("/v1/jobs/{id}?wait=0"), None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["id"], id);

    let missing = "00000000-0000-0000-0000-000000000000";
    let (s, _, b) = call(&h, "GET", &format!("/v1/jobs/{missing}"), None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(err_code(&as_json(&b)), "job_not_found");
}

#[tokio::test]
async fn get_job_wait_returns_on_completion() {
    let h = default_harness();
    let (_, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "w2"),
    )
    .await;
    let id = as_json(&b)["id"].as_str().unwrap_or("").to_string();
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("done".into()),
        Duration::from_millis(30),
    );
    let (s, _, b) = call(&h, "GET", &format!("/v1/jobs/{id}?wait=5"), None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    let v = as_json(&b);
    assert_eq!(v["state"], "completed");
    assert_eq!(v["output"], "done");
}

#[tokio::test]
async fn cancel_queued_running_suspends_and_completed_is_sticky() {
    let h = default_harness();
    // queued cancel
    let (_, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("q"))),
        &with_key(&[], "c1"),
    )
    .await;
    let id1 = as_json(&b)["id"].as_str().unwrap_or("").to_string();
    let (s, _, b) = call(
        &h,
        "POST",
        &format!("/v1/jobs/{id1}/cancel"),
        Some(json_body(&json!({}))),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["state"], "cancelled");
    assert!(!h.backend.is_suspended("default"));

    // running cancel suspends the account assignment
    let (_, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("r"))),
        &with_key(&[], "c2"),
    )
    .await;
    let id2 = as_json(&b)["id"].as_str().unwrap_or("").to_string();
    h.backend.mark_running(&id2).expect("running");
    let (s, _, b) = call(
        &h,
        "POST",
        &format!("/jobs/{id2}/cancel"),
        Some(raw_body("{}")),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(as_json(&b)["state"], "cancelled");
    assert!(
        h.backend.is_suspended("default"),
        "running cancel must suspend"
    );

    // completed cancel is a no-op returning the completed job
    let (_, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("c"))),
        &with_key(&[], "c3"),
    )
    .await;
    let id3 = as_json(&b)["id"].as_str().unwrap_or("").to_string();
    h.backend.complete(&id3, "kept").expect("complete");
    let (s, _, b) = call(
        &h,
        "POST",
        &format!("/v1/jobs/{id3}/cancel"),
        Some(json_body(&json!({}))),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["state"], "completed");
    assert_eq!(as_json(&b)["output"], "kept");
}

#[tokio::test]
async fn queue_full_at_100_open_jobs_is_429() {
    let h = default_harness();
    for i in 0..100 {
        let req = SubmitRequest {
            idempotency_key: format!("fill-{i}"),
            fingerprint: format!("fp-{i}"),
            model: MODEL.to_string(),
            role: "worker".to_string(),
            prompt: "x".to_string(),
            ttl_seconds: 3600,
            workspace: "none".to_string(),
            account: None,
        };
        h.backend.submit(&req).expect("fill");
    }
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("overflow"))),
        &with_key(&[], "overflow"),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(err_code(&as_json(&b)), "queue_full");
}

#[tokio::test]
async fn malformed_and_transport_errors() {
    let h = default_harness();
    for raw in ["{", "[]", "{\"a\":NaN}"] {
        let (s, _, b) = call(
            &h,
            "POST",
            "/v1/jobs",
            Some(raw_body(raw)),
            &with_key(&[], "raw"),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "{raw}: {}",
            String::from_utf8_lossy(&b)
        );
    }
    let (_, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(raw_body("{")),
        &with_key(&[], "raw"),
    )
    .await;
    assert_eq!(err_code(&as_json(&b)), "malformed_json");

    // wrong content type → 415
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(raw_body("{}")),
        &[("Content-Type", "text/plain"), ("Idempotency-Key", "ct")],
    )
    .await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(err_code(&as_json(&b)), "json_only");

    // body over the 512 KiB request cap → 413 oversize
    let huge = format!(
        "{{\"model\":\"{MODEL}\",\"prompt\":\"{}\"}}",
        "a".repeat(600 * 1024)
    );
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(Body::from(huge)),
        &with_key(&[], "huge"),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        String::from_utf8_lossy(&b[..200.min(b.len())])
    );
    assert_eq!(err_code(&as_json(&b)), "oversize");
}

// ---------------------------------------------------------------- chat

#[tokio::test]
async fn chat_nonstream_completes_within_wait() {
    let h = harness(|c| c.chat_wait_secs = 5);
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("answer".into()),
        Duration::from_millis(20),
    );
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        &with_key(&[], "chat1"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let v = as_json(&b);
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["choices"][0]["message"]["content"], "answer");
    assert!(v.get("usage").is_none());
    let job_id = header(&hdrs, "x-job-id").unwrap_or("").to_string();
    assert!(!job_id.is_empty());
    assert_eq!(
        header(&hdrs, "location"),
        Some(format!("/v1/jobs/{job_id}").as_str())
    );
    assert!(v["id"].as_str().unwrap_or("").contains(&job_id));
}

#[tokio::test]
async fn chat_still_running_504_with_retry_headers() {
    let h = harness(|c| c.chat_wait_secs = 0);
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        &with_key(&[], "slow"),
    )
    .await;
    assert_eq!(s, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(header(&hdrs, "x-should-retry"), Some("true"));
    assert_eq!(header(&hdrs, "retry-after"), Some("1"));
    let v = as_json(&b);
    assert_eq!(err_code(&v), "still_running");
    assert_eq!(v["error"]["job_id"].as_str(), header(&hdrs, "x-job-id"));
}

#[tokio::test]
async fn chat_legacy_mode_returns_202_job_when_pending() {
    let h = harness(|c| {
        c.chat_wait_secs = 0;
        c.legacy_pending_202 = true;
    });
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        &with_key(&[], "legacy"),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    assert_eq!(header(&hdrs, "x-should-retry"), Some("false"));
    assert_eq!(as_json(&b)["state"], "queued");
}

#[tokio::test]
async fn chat_requires_key_unless_keyless() {
    let h = harness(|c| c.chat_wait_secs = 0);
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err_code(&as_json(&b)), "invalid_idempotency_key");
}

#[tokio::test]
async fn chat_validation_codes() {
    let h = harness(|c| c.chat_wait_secs = 0);
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({"model": MODEL, "tools": [{}], "messages": [{"role": "user", "content": "x"}]}),
            "tools_unsupported",
        ),
        (
            json!({"model": MODEL, "response_format": {"type": "json_object"}, "messages": [{"role": "user", "content": "x"}]}),
            "response_format_unsupported",
        ),
        (
            json!({"model": MODEL, "logprobs": true, "messages": [{"role": "user", "content": "x"}]}),
            "unsupported_chat_fields",
        ),
        (
            json!({"model": MODEL, "stream_options": {"include_usage": true}, "messages": [{"role": "user", "content": "x"}]}),
            "invalid_stream_options",
        ),
        (
            json!({"model": MODEL, "messages": [{"role": "assistant", "content": "x"}]}),
            "last_user_message_required",
        ),
        (json!({"model": MODEL, "messages": []}), "invalid_messages"),
        (
            json!({"model": MODEL, "messages": [{"role": "user", "content": 42}]}),
            "invalid_message_content",
        ),
        (
            json!({"model": MODEL, "messages": [{"role": "tool", "content": "x"}, {"role": "user", "content": "y"}]}),
            "text_messages_only",
        ),
        (
            json!({"model": "foreign", "messages": [{"role": "user", "content": "x"}]}),
            "invalid_model_or_role",
        ),
    ];
    for (i, (body, code)) in cases.iter().enumerate() {
        let key = format!("bad-{i}");
        let (s, _, b) = call(
            &h,
            "POST",
            "/v1/chat/completions",
            Some(json_body(body)),
            &with_key(&[], &key),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "case {i} {code}: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(err_code(&as_json(&b)), *code, "case {i}");
    }
    // transcript over 32 KiB → context_length_exceeded
    let big =
        json!({"model": MODEL, "messages": [{"role": "user", "content": "a".repeat(32 * 1024)}]});
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&big)),
        &with_key(&[], "big-chat"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err_code(&as_json(&b)), "context_length_exceeded");
}

#[tokio::test]
async fn chat_stock_client_fields_and_part_content() {
    let h = harness(|c| c.chat_wait_secs = 5);
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("ok".into()),
        Duration::from_millis(15),
    );
    let body = json!({
        "model": MODEL, "temperature": 0.2, "max_tokens": 64, "user": "u",
        "tools": [], "response_format": {"type": "text"},
        "messages": [
            {"role": "system", "content": "short"},
            {"role": "user", "content": [{"type": "text", "text": "line1"}, {"type": "text", "text": "line2"}]}
        ]
    });
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "stock"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    // canonical prompt carries joined parts, role-first key order
    let jobs = h.backend.list();
    assert_eq!(jobs.len(), 1);
    assert!(
        jobs[0].input.contains("\"content\":\"line1\\nline2\""),
        "{}",
        jobs[0].input
    );
    assert!(jobs[0].input.starts_with("Answer the final user turn"));
}

#[tokio::test]
async fn chat_failed_job_maps_to_502_not_streamed() {
    let h = harness(|c| c.chat_wait_secs = 5);
    spawn_finish(h.backend.clone(), Finish::Fail, Duration::from_millis(15));
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        &with_key(&[], "fail1"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert_eq!(err_code(&as_json(&b)), "failed");
    assert_eq!(header(&hdrs, "x-should-retry"), Some("false"));
}

// ---------------------------------------------------------------- streaming

#[tokio::test]
async fn chat_stream_buffered_frames_and_done() {
    let h = harness(|c| c.chat_wait_secs = 5);
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("streamed".into()),
        Duration::from_millis(20),
    );
    let mut body = chat_body("hi");
    body["stream"] = json!(true);
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "s1"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(header(&hdrs, "content-type")
        .unwrap_or("")
        .starts_with("text/event-stream"));
    let text = String::from_utf8_lossy(&b).to_string();
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert!(text.contains("streamed"), "{text}");
    assert!(
        text.contains("\"finish_reason\":\"stop\"") || text.contains("\"finish_reason\": \"stop\""),
        "{text}"
    );
}

#[tokio::test]
async fn held_stream_keepalive_comments_then_answer() {
    let h = harness(|c| {
        c.keepalive = Duration::from_millis(100);
        c.chat_wait_secs = 5;
    });
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("slow-answer".into()),
        Duration::from_millis(280),
    );
    let mut body = chat_body("hi");
    body["stream"] = json!(true);
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "held"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8_lossy(&b).to_string();
    assert!(text.starts_with(": waiting\n"), "{text}");
    assert!(text.matches(": waiting\n").count() >= 2, "{text}");
    assert!(text.contains("slow-answer"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

#[tokio::test]
async fn held_stream_failure_is_error_event_without_done() {
    let h = harness(|c| {
        c.keepalive = Duration::from_secs(60);
        c.chat_wait_secs = 5;
    });
    spawn_finish(h.backend.clone(), Finish::Fail, Duration::from_millis(40));
    let mut body = chat_body("hi");
    body["stream"] = json!(true);
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "held-fail"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8_lossy(&b).to_string();
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(
        text.contains("\"code\":\"failed\"") || text.contains("\"code\": \"failed\""),
        "{text}"
    );
    assert!(text.contains("data: {"), "{text}");
}

#[tokio::test]
async fn held_stream_shutdown_emits_still_running() {
    let h = harness(|c| {
        c.keepalive = Duration::from_secs(60);
        c.chat_wait_secs = 30;
    });
    let state = h.state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        state.begin_shutdown();
    });
    let mut body = chat_body("hi");
    body["stream"] = json!(true);
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "held-stop"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8_lossy(&b).to_string();
    assert!(text.contains("still_running"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(h.state.drain(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn stream_overflow_falls_back_to_504_json() {
    let h = harness(|c| {
        c.max_streams = 1;
        c.chat_wait_secs = 0;
    });
    let _permit = h
        .state
        .stream_semaphore()
        .clone()
        .try_acquire_owned()
        .expect("permit");
    let mut body = chat_body("hi");
    body["stream"] = json!(true);
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "overflow"),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::GATEWAY_TIMEOUT,
        "{}",
        String::from_utf8_lossy(&b)
    );
    assert_eq!(err_code(&as_json(&b)), "still_running");
    assert_eq!(header(&hdrs, "x-should-retry"), Some("true"));
    assert!(header(&hdrs, "content-type")
        .unwrap_or("")
        .starts_with("application/json"));
}

#[tokio::test]
async fn stream_overflow_answer_inside_wait_is_buffered_sse() {
    let h = harness(|c| {
        c.max_streams = 1;
        c.chat_wait_secs = 5;
    });
    let _permit = h
        .state
        .stream_semaphore()
        .clone()
        .try_acquire_owned()
        .expect("permit");
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("late".into()),
        Duration::from_millis(40),
    );
    let mut body = chat_body("hi");
    body["stream"] = json!(true);
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&body)),
        &with_key(&[], "overflow2"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(header(&hdrs, "content-type")
        .unwrap_or("")
        .starts_with("text/event-stream"));
    let text = String::from_utf8_lossy(&b).to_string();
    assert!(text.contains("late"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

#[tokio::test]
async fn chat_alias_routes_prompt_and_forced_stream() {
    let h = harness(|c| c.chat_wait_secs = 5);
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("alias-answer".into()),
        Duration::from_millis(15),
    );
    let (s, _, b) = call(
        &h,
        "POST",
        "/chat",
        Some(json_body(&json!({"prompt": "hello there"}))),
        &with_key(&[], "alias1"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        as_json(&b)["choices"][0]["message"]["content"],
        "alias-answer"
    );

    spawn_finish(
        h.backend.clone(),
        Finish::Complete("forced".into()),
        Duration::from_millis(15),
    );
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/chat/stream",
        Some(json_body(&chat_body("hi"))),
        &with_key(&[], "alias2"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(header(&hdrs, "content-type")
        .unwrap_or("")
        .starts_with("text/event-stream"));
    assert!(String::from_utf8_lossy(&b).contains("forced"));
}

// ---------------------------------------------------------------- keyless

#[tokio::test]
async fn keyless_chat_joins_and_replays_single_job() {
    let h = harness(|c| {
        c.keyless_chat = true;
        c.chat_wait_secs = 5;
    });
    spawn_finish(
        h.backend.clone(),
        Finish::Complete("once".into()),
        Duration::from_millis(15),
    );
    let (s1, h1, b1) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        JSON_CT,
    )
    .await;
    assert_eq!(s1, StatusCode::OK, "{}", String::from_utf8_lossy(&b1));
    let job1 = header(&h1, "x-job-id").unwrap_or("").to_string();

    let (s2, h2, b2) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        JSON_CT,
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(header(&h2, "x-job-id"), Some(job1.as_str()));
    assert_eq!(as_json(&b2)["choices"][0]["message"]["content"], "once");
    assert_eq!(
        h.backend.list().len(),
        1,
        "replay must not create a second job"
    );
}

#[tokio::test]
async fn keyless_chat_failure_repeats_same_job() {
    let h = harness(|c| {
        c.keyless_chat = true;
        c.chat_wait_secs = 5;
    });
    spawn_finish(h.backend.clone(), Finish::Fail, Duration::from_millis(15));
    let (s1, h1, b1) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        JSON_CT,
    )
    .await;
    assert_eq!(s1, StatusCode::BAD_GATEWAY);
    assert_eq!(err_code(&as_json(&b1)), "failed");
    let job1 = header(&h1, "x-job-id").unwrap_or("").to_string();

    let (s2, h2, _) = call(
        &h,
        "POST",
        "/v1/chat/completions",
        Some(json_body(&chat_body("hi"))),
        JSON_CT,
    )
    .await;
    assert_eq!(s2, StatusCode::BAD_GATEWAY);
    assert_eq!(header(&h2, "x-job-id"), Some(job1.as_str()));
    assert_eq!(
        h.backend.list().len(),
        1,
        "failure window must not redispatch"
    );
}

// ---------------------------------------------------------------- auth & discovery

#[tokio::test]
async fn owner_key_auth_origin_and_bearer() {
    let h = harness(|c| c.owner_key = Some("s3cret".to_string()));
    let (s, hdrs, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &with_key(&[], "a1"),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(err_code(&as_json(&b)), "unauthorized");
    assert_eq!(header(&hdrs, "www-authenticate"), Some("Bearer"));
    assert_eq!(header(&hdrs, "x-should-retry"), Some("false"));

    let (s, _, _) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "a1"),
            ("Authorization", "Bearer wrong"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, _, _) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "a1"),
            ("Authorization", "Bearer s3cret"),
            ("Origin", "https://evil.example"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("hello"))),
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "a1"),
            ("Authorization", "Bearer s3cret"),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
}

#[tokio::test]
async fn discovery_models_capabilities_health() {
    let h = harness(|c| c.chat_wait_secs = 7);
    let (s, _, b) = call(&h, "GET", "/v1/models", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["data"][0]["id"], MODEL);

    let (s, _, b) = call(&h, "GET", "/v1/models/duetforge", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["id"], "duetforge");

    let (s, _, b) = call(&h, "GET", "/v1/models/nope", None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(err_code(&as_json(&b)), "unknown_model");

    let (s, _, b) = call(&h, "GET", "/v1/capabilities", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    let v = as_json(&b);
    assert_eq!(v["object"], format!("{MODEL}.capabilities"));
    assert_eq!(v["limits"]["prompt_bytes"], 32768);
    assert_eq!(v["limits"]["output_bytes"], 65536);
    assert_eq!(v["limits"]["active_jobs"], 100);
    assert_eq!(v["chat_wait_seconds"], 7);
    assert_eq!(v["idempotency"]["required"], true);
    assert_eq!(v["fallback"], false);

    let (s, _, b) = call(&h, "GET", "/v1/health", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["status"], "running");
}

#[tokio::test]
async fn backend_finish_suspends_on_quota_and_uncertain() {
    let backend = InMemoryBackend::default();
    let req = SubmitRequest {
        idempotency_key: "q1".to_string(),
        fingerprint: "fp".to_string(),
        model: MODEL.to_string(),
        role: "worker".to_string(),
        prompt: "x".to_string(),
        ttl_seconds: 3600,
        workspace: "none".to_string(),
        account: None,
    };
    let (job, _) = backend.submit(&req).expect("submit");
    backend.mark_running(&job.id).expect("running");
    backend
        .finish(&job.id, StoredState::QuotaExhausted, None)
        .expect("finish");
    assert!(backend.is_suspended("default"));
    let stored = backend.get(&job.id).expect("get");
    assert_eq!(stored.state.wire(), "quota_exhausted");
    assert_eq!(
        stored.to_core_job().state,
        duetforge_core::JobState::QuotaExhausted
    );
}

// ---------------------------------------------------------------------------
// wave-2 integration routes: job list, accounts, quota (owner API)

#[tokio::test]
async fn jobs_list_accounts_and_quota_routes() {
    let h = default_harness();
    // submit one job through the public route
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/jobs",
        Some(json_body(&job_body("list me"))),
        &with_key(&[], "list-1"),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let job_id = as_json(&b)["id"].as_str().unwrap().to_string();

    // GET /v1/jobs lists it (public view, no input leak)
    let (s, _, b) = call(&h, "GET", "/v1/jobs", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let v = as_json(&b);
    assert_eq!(v["object"], "list");
    assert_eq!(v["data"][0]["id"], job_id);
    assert!(v["data"][0].get("input").is_none());

    // accounts: default present, unpaused with dispatch counters
    let (s, _, b) = call(&h, "GET", "/v1/accounts", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let v = as_json(&b);
    assert_eq!(v["object"], "list");
    assert_eq!(v["data"][0]["account"], "default");
    assert!(v["data"][0]["paused"].is_null());
    assert_eq!(v["data"][0]["dispatches_5h"], 0);
    assert_eq!(v["data"][0]["queued"], 1);

    // single account + unknown account
    let (s, _, b) = call(&h, "GET", "/v1/accounts/default", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(as_json(&b)["account"], "default");
    let (s, _, b) = call(&h, "GET", "/v1/accounts/ghost", None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(err_code(&as_json(&b)), "unknown_account");

    // pause -> row shows manual hold; resume clears it
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/accounts/default/pause",
        Some(json_body(&json!({}))),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(as_json(&b)["paused"], "manual");
    let (s, _, b) = call(
        &h,
        "POST",
        "/v1/accounts/default/resume",
        Some(json_body(&json!({}))),
        JSON_CT,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(as_json(&b)["paused"].is_null());

    // quota: forge key, remote_remaining always null (host-inferred)
    let (s, _, b) = call(&h, "GET", "/v1/quota", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let v = as_json(&b);
    assert!(v[MODEL]["remote_remaining"].is_null(), "{v}");
    assert_eq!(v[MODEL]["accounts"]["total"], 1);
    assert_eq!(v[MODEL]["active"]["queued"], 1);
}

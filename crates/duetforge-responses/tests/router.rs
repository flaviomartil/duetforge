//! Router tests over a fake in-memory `JobSink` (ledger semantics in miniature):
//! background/retrieve/cancel lifecycle, metadata conflicts, keyless grouping,
//! sync 504 + retry, buffered and held streaming. Ports the HTTP-level cases
//! from `test_responses_api` / `test_openai_clients` that belong to this crate.

use duetforge_core::JobState;
use duetforge_responses::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::to_bytes;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use tower::ServiceExt;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Default)]
struct Inner {
    jobs: HashMap<String, JobSnapshot>,
    by_key: HashMap<String, (String, String)>, // key -> (fingerprint, job_id)
    bindings: HashMap<String, (ResponseSettings, String, Option<String>)>,
    auto_base: HashMap<String, String>, // identity digest -> auto key
    told: Vec<String>,
    counter: u64,
    now: i64,
}

pub struct FakeSink {
    inner: Mutex<Inner>,
}

impl FakeSink {
    fn new() -> Arc<Self> {
        Arc::new(FakeSink {
            inner: Mutex::new(Inner {
                now: 100000,
                ..Inner::default()
            }),
        })
    }
    fn count(&self) -> usize {
        self.inner.lock().unwrap().jobs.len()
    }
    fn finish(&self, job_id: &str, output: &str) {
        let mut g = self.inner.lock().unwrap();
        g.now += 1;
        let now = g.now;
        let job = g.jobs.get_mut(job_id).expect("job exists");
        job.state = JobState::Done;
        job.raw_state = None;
        job.output = Some(output.into());
        job.ended_at = Some(now);
    }
    fn finish_state(&self, job_id: &str, state: JobState, raw: Option<&str>) {
        let mut g = self.inner.lock().unwrap();
        g.now += 1;
        let now = g.now;
        let job = g.jobs.get_mut(job_id).expect("job exists");
        job.state = state;
        job.raw_state = raw.map(str::to_string);
        job.ended_at = Some(now);
    }
    fn told_keys(&self) -> Vec<String> {
        self.inner.lock().unwrap().told.clone()
    }
    fn snapshot(&self, job_id: &str) -> Option<JobSnapshot> {
        self.inner.lock().unwrap().jobs.get(job_id).cloned()
    }
}

impl JobSink for FakeSink {
    fn submit<'a>(&'a self, req: &'a SubmitRequest) -> BoxFuture<'a, Result<JobSnapshot, Problem>> {
        Box::pin(async move {
            if !valid_idempotency_key(&req.idempotency_key) {
                return Err(Problem::new(400, "invalid_idempotency_key"));
            }
            // ledger.normalize model gate (subset): only duetomation is known.
            if req.model.as_str() != Some("duetomation") {
                return Err(Problem::new(400, "invalid_model_or_role"));
            }
            let fingerprint = digest_value(&submit_request_value(
                &req.model,
                &req.prompt,
                req.account.as_deref(),
            ));
            let mut g = self.inner.lock().unwrap();
            if let Some((old_fp, job_id)) = g.by_key.get(&req.idempotency_key).cloned() {
                if old_fp != fingerprint {
                    return Err(Problem::new(409, "idempotency_conflict"));
                }
                return Ok(g.jobs.get(&job_id).unwrap().clone());
            }
            g.counter += 1;
            let id = format!("00000000-0000-4000-8000-{:012x}", g.counter);
            let job = JobSnapshot {
                id: id.clone(),
                model: req.model.as_str().map(str::to_string),
                state: JobState::Pending,
                raw_state: None,
                output: None,
                created_at: g.now,
                ended_at: None,
            };
            g.by_key
                .insert(req.idempotency_key.clone(), (fingerprint, id.clone()));
            g.jobs.insert(id, job.clone());
            Ok(job)
        })
    }
    fn get<'a>(
        &'a self,
        job_id: &'a str,
        wait_secs: u64,
    ) -> BoxFuture<'a, Result<JobSnapshot, Problem>> {
        Box::pin(async move {
            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            loop {
                let snap = self.snapshot(job_id);
                match snap {
                    None => return Err(Problem::new(404, "job_not_found")),
                    Some(job) => {
                        if job.is_final() || Instant::now() >= deadline {
                            return Ok(job);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    }
    fn cancel<'a>(&'a self, job_id: &'a str) -> BoxFuture<'a, Result<JobSnapshot, Problem>> {
        Box::pin(async move {
            let mut g = self.inner.lock().unwrap();
            let now = g.now;
            let job = g
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| Problem::new(404, "job_not_found"))?;
            if job.state_str() != "completed" {
                job.state = JobState::Cancelled;
                job.raw_state = None;
                job.ended_at = Some(now);
            }
            Ok(job.clone())
        })
    }
    fn auto_key<'a>(&'a self, req: &'a AutoKeyRequest) -> BoxFuture<'a, Result<String, Problem>> {
        Box::pin(async move {
            let base = digest_value(&submit_request_value(
                &req.model,
                &req.prompt,
                req.account.as_deref(),
            ));
            let mut g = self.inner.lock().unwrap();
            if let Some(k) = g.auto_base.get(&base) {
                return Ok(k.clone());
            }
            g.counter += 1;
            let key = format!(
                "auto.{:032x}",
                g.counter * 2654435761 % (1u64 << 32) + g.counter
            );
            g.auto_base.insert(base, key.clone());
            Ok(key)
        })
    }
    fn told<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), Problem>> {
        Box::pin(async move {
            self.inner.lock().unwrap().told.push(key.to_string());
            Ok(())
        })
    }
    fn bind_response<'a>(
        &'a self,
        job_id: &'a str,
        settings: &'a ResponseSettings,
        auto_key: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(ResponseSettings, Option<String>), Problem>> {
        Box::pin(async move {
            let mut g = self.inner.lock().unwrap();
            if let Some((stored, fp, auto)) = g.bindings.get(job_id) {
                if *fp != settings.fingerprint() {
                    return Err(Problem::new(409, "response_metadata_conflict"));
                }
                return Ok((stored.clone(), auto.clone()));
            }
            g.bindings.insert(
                job_id.to_string(),
                (
                    settings.clone(),
                    settings.fingerprint(),
                    auto_key.map(str::to_string),
                ),
            );
            Ok((settings.clone(), auto_key.map(str::to_string)))
        })
    }
    fn load_response<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFuture<'a, Result<(ResponseSettings, Option<String>), Problem>> {
        Box::pin(async move {
            let g = self.inner.lock().unwrap();
            match g.bindings.get(job_id) {
                Some((s, _, a)) => Ok((s.clone(), a.clone())),
                None => Err(Problem::new(404, "response_not_found")),
            }
        })
    }
}

fn opts() -> Options {
    Options {
        keyless: true,
        chat_wait_secs: 0,
        sse_keepalive_secs: 1,
        ..Options::default()
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    key: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    call_h(app, method, path, body, key, &[]).await
}

async fn call_h(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    key: Option<&str>,
    extra: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    if let Some(k) = key {
        builder = builder.header("idempotency-key", k);
    }
    for (n, v) in extra {
        builder = builder.header(*n, *v);
    }
    let req = builder
        .body(
            body.map(|v| axum::body::Body::from(v.to_string()))
                .unwrap_or(axum::body::Body::empty()),
        )
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|e| panic!("not json: {e}: {}", String::from_utf8_lossy(bytes)))
}

fn events(bytes: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(bytes);
    let mut found = Vec::new();
    for block in text.split("\n\n") {
        let kind = block.lines().find_map(|l| l.strip_prefix("event: "));
        let data_line = block.lines().find_map(|l| l.strip_prefix("data: "));
        if let (Some(kind), Some(data)) = (kind, data_line) {
            let v: Value = serde_json::from_str(data).unwrap();
            assert_eq!(v["type"], kind, "event name and data type differ");
            found.push(v);
        }
    }
    found
}

#[tokio::test]
async fn background_lifecycle_retrieve_and_cancel() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (status, headers, body) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(
            json!({"model": "duetomation", "input": "질문입니다.", "background": true,
                    "instructions": "짧게 답하세요.", "metadata": {"purpose": "offline fixture"}}),
        ),
        Some("request-1"),
    )
    .await;
    let created: Value = parse_json(&body);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["object"], "response");
    assert_eq!(created["status"], "queued");
    assert_eq!(created["background"], true);
    assert_eq!(created["store"], true);
    assert_eq!(created["instructions"], "짧게 답하세요.");
    assert_eq!(created["metadata"], json!({"purpose": "offline fixture"}));
    assert_eq!(created["output"], json!([]));
    assert_eq!(created["usage"], Value::Null);
    let location = headers
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        location,
        format!("/v1/responses/{}", created["id"].as_str().unwrap())
    );
    assert_eq!(
        headers.get("x-response-id").unwrap().to_str().unwrap(),
        created["id"].as_str().unwrap()
    );
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // GET before completion polls the same stored response
    let (status, _, body) = call(&app, "GET", &location, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&body), created);

    fake.finish(&job_id, "완료");
    let (status, _, body) = call(&app, "GET", &location, None, None).await;
    assert_eq!(status, StatusCode::OK);
    let done = parse_json(&body);
    assert_eq!(done["status"], "completed");
    assert_eq!(done["output"][0]["content"][0]["text"], "완료");
    assert_eq!(done["usage"], Value::Null);
    assert_eq!(fake.count(), 1);

    // cancel: only background, idempotent
    let (status, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "취소 질의", "background": true})),
        Some("bg-2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cancel_path = format!(
        "{}/cancel",
        headers.get("location").unwrap().to_str().unwrap()
    );
    let (s1, _, b1) = call(&app, "POST", &cancel_path, Some(json!({})), None).await;
    let (s2, _, b2) = call(&app, "POST", &cancel_path, None, None).await;
    assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK));
    assert_eq!(parse_json(&b1), parse_json(&b2));
    assert_eq!(parse_json(&b1)["status"], "cancelled");
    assert_eq!(parse_json(&b1)["completed_at"], Value::Null);

    // sync response cannot be cancelled
    let (status, headers, body) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "동기 질의"})),
        Some("sync-1"),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT); // chat_wait=0
    assert_eq!(parse_json(&body)["error"]["code"], "still_running");
    let sync_cancel = format!(
        "{}/cancel",
        headers.get("location").unwrap().to_str().unwrap()
    );
    let (status, _, body) = call(&app, "POST", &sync_cancel, Some(json!({})), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&body)["error"]["code"],
        "response_not_background"
    );
}

#[tokio::test]
async fn get_does_not_claim_jobs_from_other_apis() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    // a plain job (created directly through the sink, no Responses binding)
    let job = fake
        .submit(&SubmitRequest {
            idempotency_key: "plain".into(),
            model: json!("duetomation"),
            prompt: "not a Responses request".into(),
            account: None,
            consent: None,
        })
        .await
        .unwrap();
    for (path, method, body) in [
        (format!("/v1/responses/resp_{}", job.id), "GET", None),
        (
            format!("/v1/responses/resp_{}/cancel", job.id),
            "POST",
            Some(json!({})),
        ),
    ] {
        let (status, _, bytes) = call(&app, method, &path, body, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(parse_json(&bytes)["error"]["code"], "response_not_found");
    }
    assert_eq!(fake.snapshot(&job.id).unwrap().state_str(), "queued");
    // malformed resp ids are also 404 response_not_found
    let (status, _, bytes) = call(&app, "GET", "/v1/responses/resp_nope", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(parse_json(&bytes)["error"]["code"], "response_not_found");
}

#[tokio::test]
async fn changed_metadata_cannot_overwrite_a_keyed_response() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let original = json!({"model": "duetomation", "input": "질문입니다.", "background": true,
                         "metadata": {"tag": "original"}});
    let (status, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(original.clone()),
        Some("same-key"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let location = headers
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    for changed in [
        json!({"model": "duetomation", "input": "질문입니다.", "background": true, "metadata": {"tag": "changed"}}),
        json!({"model": "duetomation", "input": "질문입니다.", "background": false, "metadata": {"tag": "original"}}),
    ] {
        let (status, _, body) = call(
            &app,
            "POST",
            "/v1/responses",
            Some(changed),
            Some("same-key"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            parse_json(&body)["error"]["code"],
            "response_metadata_conflict"
        );
    }
    assert_eq!(fake.count(), 1);
    let (_, _, body) = call(&app, "GET", &location, None, None).await;
    assert_eq!(parse_json(&body)["metadata"], json!({"tag": "original"}));
}

#[tokio::test]
async fn keyless_equivalents_share_one_job_changed_metadata_does_not() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (_, _, b1) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "질문입니다.", "background": true})),
        None,
    )
    .await;
    let (_, _, b2) = call(&app, "POST", "/v1/responses",
        Some(json!({"model": "duetomation",
                    "input": [{"content": [{"text": "질문입니다.", "type": "input_text"}], "role": "user"}],
                    "background": true})), None).await;
    let first = parse_json(&b1);
    assert_eq!(first["id"], parse_json(&b2)["id"]);
    let (_, _, b3) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(
            json!({"model": "duetomation", "input": "질문입니다.", "background": true,
                    "metadata": {"new": "request"}}),
        ),
        None,
    )
    .await;
    assert_ne!(first["id"], parse_json(&b3)["id"]);
    assert_eq!(fake.count(), 2);
}

#[tokio::test]
async fn sync_timeout_then_retry_with_same_key_gets_the_answer() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let body = json!({"model": "duetomation", "input": "질문입니다."});
    let (status, headers, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(body.clone()),
        Some("k1"),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(parse_json(&bytes)["error"]["code"], "still_running");
    assert_eq!(headers.get("x-should-retry").unwrap(), "true");
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let location = headers
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    fake.finish(&job_id, "검증된 합성 답변");
    let (status, headers2, bytes) =
        call(&app, "POST", "/v1/responses", Some(body), Some("k1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&bytes)["status"], "completed");
    assert_eq!(
        headers2.get("location").unwrap().to_str().unwrap(),
        location
    );
    assert_eq!(fake.count(), 1);

    // same key with different content is a 409 at the sink
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "다른 질문"})),
        Some("k1"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(parse_json(&bytes)["error"]["code"], "idempotency_conflict");
    assert_eq!(fake.count(), 1);
}

#[tokio::test]
async fn stream_replay_and_held_stream() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    // create + finish, then buffered stream replay of the same job
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "질문입니다."})),
        Some("stream-1"),
    )
    .await;
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    fake.finish(&job_id, "한글\nsecond line");
    let (status, headers, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "질문입니다.", "stream": true})),
        Some("stream-1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let parsed = events(&bytes);
    assert_eq!(parsed.len(), 9);
    assert_eq!(parsed[4]["delta"], "한글\nsecond line");
    assert_eq!(parsed[8]["response"]["status"], "completed");
    assert!(!String::from_utf8_lossy(&bytes).contains("[DONE]"));
    assert_eq!(fake.count(), 1);

    // held stream: job finishes while the stream is open (same settings on both calls)
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "두번째", "metadata": {"origin": "held"}})),
        Some("stream-2"),
    )
    .await;
    let job_id2 = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let fake2 = fake.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        fake2.finish(&job_id2, "held answer");
    });
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(
            json!({"model": "duetomation", "input": "두번째", "stream": true,
                    "metadata": {"origin": "held"}}),
        ),
        Some("stream-2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.starts_with(": waiting\n"),
        "held stream opens with a waiting comment: {text:.80}"
    );
    let parsed = events(&bytes);
    assert_eq!(parsed.len(), 9);
    assert_eq!(parsed[8]["response"]["metadata"], json!({"origin": "held"}));
    assert_eq!(
        parsed[8]["response"]["output"][0]["content"][0]["text"],
        "held answer"
    );
}

#[tokio::test]
async fn held_stream_failure_is_a_typed_error_event() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "실패할 질문"})),
        Some("stream-3"),
    )
    .await;
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let fake2 = fake.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        fake2.finish_state(&job_id, JobState::Failed, None);
    });
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "실패할 질문", "stream": true})),
        Some("stream-3"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed = events(&bytes);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["type"], "error");
    assert_eq!(parsed[0]["sequence_number"], 0);
    assert_eq!(parsed[0]["code"], "failed");
}

#[tokio::test]
async fn no_free_stream_hold_returns_504_without_a_new_job() {
    let fake = FakeSink::new();
    let mut o = opts();
    o.max_streams = 1;
    let app = router(fake.clone(), o);
    let _ = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "q1"})),
        Some("hold-1"),
    )
    .await;
    // first stream occupies the only hold (body not yet read, permit retained)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("idempotency-key", "hold-1")
                .body(axum::body::Body::from(
                    json!({"model": "duetomation", "input": "q1", "stream": true}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let (status, headers, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "q1", "stream": true})),
        Some("hold-1"),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(headers.get("x-should-retry").unwrap(), "true");
    assert_eq!(parse_json(&bytes)["error"]["code"], "still_running");
    assert_eq!(
        headers.get("x-response-id"),
        resp.headers().get("x-response-id")
    );
    assert_eq!(fake.count(), 1);
    drop(resp);
}

#[tokio::test]
async fn chat_alias_key_rules_and_streaming() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let body =
        json!({"model": "duet2api", "messages": [{"role": "user", "content": "기존 Chat 계약"}]});
    let (status, headers, bytes) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(body.clone()),
        Some("chat-alias"),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(parse_json(&bytes)["error"]["code"], "still_running");
    assert_eq!(headers.get("x-should-retry").unwrap(), "true");
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        headers.get("location").unwrap().to_str().unwrap(),
        format!("/v1/jobs/{job_id}")
    );

    // canonical model name with the same key joins the same job
    let (status, headers2, _) = call(&app, "POST", "/v1/chat/completions",
        Some(json!({"model": "duetomation", "messages": [{"role": "user", "content": "기존 Chat 계약"}]})),
        Some("chat-alias")).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(headers2.get("x-job-id").unwrap().to_str().unwrap(), job_id);

    fake.finish(&job_id, "Chat 답변");
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(body.clone()),
        Some("chat-alias"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let done = parse_json(&bytes);
    assert_eq!(done["choices"][0]["message"]["content"], "Chat 답변");
    assert_eq!(done["model"], "duetomation");
    assert!(done.get("usage").is_none());

    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(json!({"model": "duet2api", "stream": true,
                    "messages": [{"role": "user", "content": "기존 Chat 계약"}]})),
        Some("chat-alias"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert!(text.contains("Chat 답변"));
    assert_eq!(fake.count(), 1);

    // keyless disabled -> invalid_idempotency_key, no job
    let app2 = router(
        fake.clone(),
        Options {
            keyless: false,
            chat_wait_secs: 0,
            ..Options::default()
        },
    );
    let (status, _, bytes) = call(
        &app2,
        "POST",
        "/v1/chat/completions",
        Some(body.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&bytes)["error"]["code"],
        "invalid_idempotency_key"
    );
    assert_eq!(fake.count(), 1);

    // keyless enabled: identical transcript joins one (new, keyless) job; the
    // keyed "chat-alias" job above is a different identity, so this one is pending.
    let (s1, h1, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(body.clone()),
        None,
    )
    .await;
    let (s2, h2, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(json!({"model": "duetomation", "temperature": 1,
                    "messages": [{"content": "기존 Chat 계약", "role": "user"}]})),
        None,
    )
    .await;
    assert_eq!(
        (s1, s2),
        (StatusCode::GATEWAY_TIMEOUT, StatusCode::GATEWAY_TIMEOUT)
    );
    assert_eq!(h1.get("x-job-id"), h2.get("x-job-id"));
    assert_ne!(h1.get("x-job-id").unwrap().to_str().unwrap(), job_id);
}

#[tokio::test]
async fn responses_alias_replay_and_validation_before_submit() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(
            json!({"model": "duet2api", "input": "실제 HTTP 경로의 합성 질문", "background": true}),
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first = parse_json(&bytes);
    assert_eq!(first["model"], "duetomation");
    let (status, _, bytes) = call(&app, "POST", "/v1/responses",
        Some(json!({"model": "duetomation", "background": true,
                    "input": [{"role": "user", "content": [{"type": "input_text", "text": "실제 HTTP 경로의 합성 질문"}]}]})), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&bytes)["id"], first["id"]);
    assert_eq!(fake.count(), 1);

    // unsupported wire modes reject before any job exists
    for extra in [
        json!({"store": false}),
        json!({"previous_response_id": "resp_previous"}),
        json!({"tools": [{"type": "function", "name": "unsupported"}]}),
        json!({"text": {"format": {"type": "json_object"}}}),
        json!({"model": "foreign-model"}),
    ] {
        let mut body = json!({"model": "duetomation", "input": "질문"});
        for (k, v) in extra.as_object().unwrap() {
            body.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        let (status, _, _) = call(&app, "POST", "/v1/responses", Some(body), Some("bad-key")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(fake.count(), 1); // unchanged
}

#[tokio::test]
async fn query_and_method_rules_on_response_paths() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "q", "background": true})),
        Some("q1"),
    )
    .await;
    let location = headers
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let (status, _, bytes) = call(
        &app,
        "GET",
        &format!("{location}?stream=true&starting_after=4"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&bytes)["error"]["code"],
        "responses_query_unsupported"
    );

    let (status, headers, _) = call(&app, "POST", &location, Some(json!({})), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get("allow").unwrap(), "GET");

    let (status, headers, _) = call(&app, "GET", &format!("{location}/cancel"), None, None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get("allow").unwrap(), "POST");

    let (status, headers, bytes) = call(&app, "GET", "/v1/responses", None, None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get("allow").unwrap(), "POST");
    assert_eq!(parse_json(&bytes)["error"]["code"], "post_only");
}

#[tokio::test]
async fn sync_failure_states_map_to_http() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "quota?"})),
        Some("f1"),
    )
    .await;
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    fake.finish_state(&job_id, JobState::QuotaExhausted, None);
    let (status, headers, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "quota?"})),
        Some("f1"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(parse_json(&bytes)["error"]["code"], "quota_exhausted");
    assert_eq!(parse_json(&bytes)["error"]["type"], "rate_limit_error");
    assert_eq!(headers.get("x-should-retry").unwrap(), "false");

    // chat path: failed job -> 502
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(json!({"model": "duetomation", "messages": [{"role": "user", "content": "fail?"}]})),
        Some("f2"),
    )
    .await;
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    fake.finish_state(&job_id, JobState::Failed, None);
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        Some(json!({"model": "duetomation", "messages": [{"role": "user", "content": "fail?"}]})),
        Some("f2"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(parse_json(&bytes)["error"]["code"], "failed");
    assert_eq!(parse_json(&bytes)["error"]["job_id"], job_id);
}

#[tokio::test]
async fn keyless_failure_tells_the_sink_once_returned() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let body = json!({"model": "duetomation", "input": "실패 질의", "background": true});
    let (_, headers, _) = call(&app, "POST", "/v1/responses", Some(body.clone()), None).await;
    let location = headers
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    fake.finish_state(&job_id, JobState::Failed, None);
    // a successful readback of the failure starts the retry window via told()
    let (status, _, bytes) = call(&app, "GET", &location, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&bytes)["status"], "failed");
    assert_eq!(parse_json(&bytes)["error"]["code"], "server_error");
    assert_eq!(fake.told_keys().len(), 1);
    // resubmitting keyless replays the same job (window running in the sink)
    let (_, _, bytes) = call(&app, "POST", "/v1/responses", Some(body), None).await;
    assert_eq!(
        parse_json(&bytes)["id"],
        parse_json(&call(&app, "GET", &location, None, None).await.2)["id"]
    );
    assert_eq!(fake.count(), 1);
}

#[tokio::test]
async fn invalid_idempotency_key_from_header_is_400() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let (status, _, bytes) = call_h(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "q"})),
        Some("has space"),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&bytes)["error"]["code"],
        "invalid_idempotency_key"
    );
    assert_eq!(fake.count(), 0);
}

#[test]
fn fake_exercises_header_value_clone_shape() {
    // headers helper smoke (keeps HeaderValue import exercised in test builds)
    let h = HeaderValue::from_static("x");
    assert_eq!(h, "x");
}

async fn call_raw(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    for (n, v) in headers {
        builder = builder.header(*n, *v);
    }
    let req = builder
        .body(
            body.map(|b| axum::body::Body::from(b.to_string()))
                .unwrap_or_else(axum::body::Body::empty),
        )
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let h = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, h, bytes)
}

#[tokio::test]
async fn malformed_bodies_are_rejected_before_any_job() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());

    // duplicate object keys are malformed_json (object_pairs_hook=unique)
    let (status, _, bytes) = call_raw(
        &app,
        "POST",
        "/v1/responses",
        Some(r#"{"model":"duetomation","input":"q","input":"r"}"#),
        &[("content-type", "application/json")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(parse_json(&bytes)["error"]["code"], "malformed_json");

    // Content-Type must be application/json
    let (status, _, bytes) = call_raw(
        &app,
        "POST",
        "/v1/responses",
        Some(r#"{"model":"duetomation","input":"q"}"#),
        &[("content-type", "text/plain")],
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(parse_json(&bytes)["error"]["code"], "json_only");

    // Content-Length: 0 -> 413 oversize; absent length -> 411 length_required
    let (status, _, bytes) = call_raw(
        &app,
        "POST",
        "/v1/responses",
        None,
        &[("content-length", "0")],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(parse_json(&bytes)["error"]["code"], "oversize");
    let (status, _, bytes) = call_raw(&app, "POST", "/v1/responses", None, &[]).await;
    assert_eq!(status, StatusCode::LENGTH_REQUIRED);
    assert_eq!(parse_json(&bytes)["error"]["code"], "length_required");

    assert_eq!(fake.count(), 0);
}

#[tokio::test]
async fn unknown_response_paths_are_json_404_and_query_wins() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    for path in ["/v1/responses/resp_nope", "/v1/responses/resp_nope/extra"] {
        let (status, _, bytes) = call(&app, "GET", path, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(parse_json(&bytes)["error"]["code"], "response_not_found");
    }
    let (status, _, bytes) = call(&app, "GET", "/v1/responses/resp_nope?x=1", None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&bytes)["error"]["code"],
        "responses_query_unsupported"
    );
}

#[tokio::test]
async fn cancel_unknown_id_is_404_before_body_validation() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    let path = "/v1/responses/resp_00000000-0000-4000-8000-000000000000/cancel";
    let (status, _, bytes) = call_raw(
        &app,
        "POST",
        path,
        Some("not json"),
        &[("content-type", "application/json")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(parse_json(&bytes)["error"]["code"], "response_not_found");
}

#[tokio::test]
async fn held_stream_failure_tells_only_the_keyless_sink() {
    let fake = FakeSink::new();
    let app = router(fake.clone(), opts());
    // keyless held stream: the failure event starts the retry window
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "fail stream"})),
        None,
    )
    .await;
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let fake2 = fake.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        fake2.finish_state(&job_id, JobState::Failed, None);
    });
    let (status, _, bytes) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "fail stream", "stream": true})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed = events(&bytes);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["type"], "error");
    assert_eq!(parsed[0]["code"], "failed");
    assert_eq!(fake.told_keys().len(), 1);

    // explicit key: a held failure must not start a keyless window
    let (_, headers, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "keyed stream"})),
        Some("keyed-fail"),
    )
    .await;
    let job_id = headers
        .get("x-job-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let fake2 = fake.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        fake2.finish_state(&job_id, JobState::Failed, None);
    });
    let (status, _, _) = call(
        &app,
        "POST",
        "/v1/responses",
        Some(json!({"model": "duetomation", "input": "keyed stream", "stream": true})),
        Some("keyed-fail"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fake.told_keys().len(), 1);
}

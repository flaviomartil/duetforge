//! Parity tests matching `test_responses_api`
//! (`ResponsesTests` parse/render cases) and `test_openai_clients` chat cases.

use duetforge_core::{limits, ForgeError, JobState};
use duetforge_responses::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn snap(state: JobState, raw: Option<&str>) -> JobSnapshot {
    JobSnapshot {
        id: "11111111-2222-4333-8444-555555555555".into(),
        model: Some("duetomation".into()),
        state,
        raw_state: raw.map(str::to_string),
        output: Some("검증된 합성 답변".into()),
        created_at: 100000,
        ended_at: Some(100500),
    }
}

fn settings() -> ResponseSettings {
    ResponseSettings {
        background: true,
        instructions: Some("Use Korean.".into()),
        metadata: BTreeMap::from([("x".to_string(), "y".to_string())]),
    }
}

#[test]
fn string_and_text_content_spellings_have_one_canonical_transcript() {
    let base_req = json!({"model": "duetomation", "input": "질문입니다."});
    let base = parse_responses(&base_req).unwrap();
    for part in [
        json!({"content": "질문입니다.", "role": "user"}),
        json!({"type": "message", "role": "user", "content": [{"text": "질문입니다.", "type": "input_text"}]}),
    ] {
        assert_eq!(
            parse_responses(&json!({"model": "duetomation", "input": [part]})).unwrap(),
            base
        );
    }
    // prompt is the canonical transcript: role first, compact JSON.
    assert_eq!(
        base.prompt,
        "Answer the final user turn of this supplied Responses transcript.\n\
         [{\"role\":\"user\",\"content\":\"질문입니다.\"}]"
    );
}

#[test]
fn full_history_keeps_roles_instructions_and_assistant_phase() {
    let history = json!([
        {"role": "system", "content": "Keep the source language."},
        {"role": "user", "content": [{"type": "input_text", "text": "첫 질문"}]},
        {"id": "msg_previous", "type": "message", "role": "assistant", "status": "completed",
         "phase": "final_answer",
         "content": [{"type": "output_text", "text": "첫 답변", "annotations": [], "logprobs": []}]},
        {"role": "user", "content": "후속 질문"},
    ]);
    let parsed = parse_responses(&json!({
        "model": "duetomation", "input": history, "instructions": "Be precise."
    }))
    .unwrap();
    let turns: Value = serde_json::from_str(&parsed.prompt[INTRO_RESPONSES.len()..]).unwrap();
    let roles: Vec<&str> = turns
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["developer", "system", "user", "assistant", "user"]);
    assert_eq!(
        turns[3],
        json!({"role": "assistant", "content": "첫 답변", "phase": "final_answer"})
    );
    assert_eq!(turns[4]["content"], "후속 질문");
    assert!(!parsed.stream);
    assert_eq!(parsed.settings.instructions.as_deref(), Some("Be precise."));
}

#[test]
fn unsupported_responses_modes_are_rejected() {
    let base = json!({"model": "duetomation", "input": "질문입니다."});
    let cases: Vec<(Value, &str)> = vec![
        (json!({"store": false}), "responses_store_required"),
        (json!({"store": null}), "responses_store_required"),
        (
            json!({"previous_response_id": "resp_previous"}),
            "responses_history_unsupported",
        ),
        (
            json!({"conversation": "conv_previous"}),
            "responses_history_unsupported",
        ),
        (
            json!({"tools": [{"type": "function", "name": "run"}]}),
            "tools_unsupported",
        ),
        (json!({"tool_choice": "required"}), "tools_unsupported"),
        (json!({"parallel_tool_calls": true}), "tools_unsupported"),
        (json!({"parallel_tool_calls": null}), "tools_unsupported"),
        (
            json!({"text": {"format": {"type": "json_schema", "schema": {}}}}),
            "responses_format_unsupported",
        ),
        (
            json!({"text": {"verbosity": "low"}}),
            "responses_format_unsupported",
        ),
        (
            json!({"include": ["reasoning.encrypted_content"]}),
            "responses_include_unsupported",
        ),
        (
            json!({"truncation": "auto"}),
            "responses_truncation_unsupported",
        ),
        (json!({"temperature": 0.7}), "unsupported_responses_fields"),
        (json!({"background": 1}), "invalid_request"),
        (json!({"stream": "true"}), "invalid_request"),
        (
            json!({"input": [{"type": "function_call_output", "output": "x"}]}),
            "responses_text_only",
        ),
        (
            json!({"input": [{"type": "reasoning", "summary": []}]}),
            "responses_text_only",
        ),
        (
            json!({"input": [{"role": "user", "content": [{"type": "input_image", "image_url": "https://example.com/x"}]}]}),
            "responses_text_only",
        ),
        (
            json!({"input": [{"role": "user", "content": [{"type": "input_file", "file_id": "file_x"}]}]}),
            "responses_text_only",
        ),
        (
            json!({"input": [{"role": "assistant", "content": "An unfinished conversation."}]}),
            "last_user_message_required",
        ),
        (
            json!({"input": [{"role": "user", "content": "question", "unrecognized": true}]}),
            "responses_text_only",
        ),
        (json!({"input": []}), "invalid_messages"),
        (
            json!({"input": [{"role": "user", "content": "  "}]}),
            "invalid_message_content",
        ),
        (
            json!({"input": [{"role": "user", "content": "bad\0content"}]}),
            "invalid_message_content",
        ),
        (
            json!({"input": [{"role": "assistant", "id": "m1", "content": [{"type": "output_text", "text": "x", "annotations": [{"a": 1}]}]},
                          {"role": "user", "content": "q"}]}),
            "responses_text_only",
        ),
    ];
    for (patch, code) in cases {
        let mut body = base.clone();
        for (k, v) in patch.as_object().unwrap() {
            body.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        let err = parse_responses(&body).unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (400, code),
            "patch={patch}"
        );
    }
}

#[test]
fn context_cap_counts_utf8_history_and_instructions() {
    let over = "한".repeat(limits::INPUT_MAX_BYTES / 3);
    let err = parse_responses(&json!({"model": "duetomation", "input": over})).unwrap_err();
    assert_eq!(err.code, "context_length_exceeded");
    let err = parse_responses(&json!({
        "model": "duetomation",
        "input": "a".repeat(limits::INPUT_MAX_BYTES - 100),
        "instructions": "b".repeat(200),
    }))
    .unwrap_err();
    assert_eq!(err.code, "context_length_exceeded");
    // a single part under the 1 MiB part cap still trips the prompt cap:
    let err =
        parse_responses(&json!({"model": "duetomation", "input": "a".repeat(40_000)})).unwrap_err();
    assert_eq!(err.code, "context_length_exceeded");
}

#[test]
fn invalid_metadata_is_rejected() {
    let base = json!({"model": "duetomation", "input": "q"});
    let many: serde_json::Map<String, Value> =
        (0..17).map(|i| (i.to_string(), json!("v"))).collect();
    for meta in [
        json!(["x"]),
        Value::Object(many),
        json!({"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk": "v"}), // 65-char key
        json!({"k": "v".repeat(513)}),
        json!({"k": 1}),
        json!({"k": "bad\0value"}),
    ] {
        let mut body = base.clone();
        body.as_object_mut()
            .unwrap()
            .insert("metadata".into(), meta);
        let err = parse_responses(&body).unwrap_err();
        assert_eq!(err.code, "invalid_response_metadata", "meta={body}");
    }
    // exactly at the limits passes; settings metadata is stored sorted
    let ok = parse_responses(&json!({
        "model": "duetomation", "input": "q",
        "metadata": {"b": "2", "a": "1".repeat(512)},
    }))
    .unwrap();
    let keys: Vec<&String> = ok.settings.metadata.keys().collect();
    assert_eq!(keys, [&"a".to_string(), &"b".to_string()]);
}

#[test]
fn chat_parse_rules_and_canonical_grouping() {
    let base = json!({"model": "duetomation", "messages": [{"role": "user", "content": "질문"}]});
    // field order does not matter: canonical role,content prompt (one conversation)
    let swapped =
        json!({"model": "duetomation", "messages": [{"content": "질문", "role": "user"}]});
    assert_eq!(
        parse_chat(&swapped).unwrap().prompt,
        parse_chat(&base).unwrap().prompt
    );
    // ignored stock-client controls are accepted
    let noisy = json!({"model": "duetomation", "messages": [{"role": "user", "content": "질문"}],
                       "temperature": 1, "max_tokens": 10, "user": "u1", "metadata": {"k": "v"}});
    assert_eq!(
        parse_chat(&noisy).unwrap().prompt,
        parse_chat(&base).unwrap().prompt
    );
    // text parts join with newlines
    let parts = json!({"model": "duetomation", "messages": [
        {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}]});
    assert!(parse_chat(&parts).unwrap().prompt.contains("\"a\\nb\""));

    let cases: Vec<(Value, &str)> = vec![
        (json!({"workspace": "write"}), "unsupported_chat_fields"),
        (
            json!({"tools": [{"type": "function"}]}),
            "tools_unsupported",
        ),
        (json!({"tool_choice": "required"}), "tools_unsupported"),
        (
            json!({"response_format": {"type": "json_object"}}),
            "response_format_unsupported",
        ),
        (json!({"n": 2}), "invalid_request"),
        (json!({"n": 1.0}), "invalid_request"),
        (json!({"stream": "yes"}), "invalid_request"),
        (
            json!({"stream_options": {"include_usage": true}}),
            "invalid_stream_options",
        ),
        (
            json!({"stream": true, "stream_options": {"include_usage": "yes"}}),
            "invalid_stream_options",
        ),
        (
            json!({"stream": true, "stream_options": {"other": true}}),
            "invalid_stream_options",
        ),
        (json!({"messages": []}), "invalid_messages"),
        (
            json!({"messages": [{"role": "assistant", "content": "hi"}]}),
            "last_user_message_required",
        ),
        (
            json!({"messages": [{"role": "tool", "content": "hi"}]}),
            "text_messages_only",
        ),
        (
            json!({"messages": [{"role": "user", "content": [{"type": "image_url", "text": "x"}]}]}),
            "text_messages_only",
        ),
    ];
    for (patch, code) in cases {
        let mut body = base.clone();
        for (k, v) in patch.as_object().unwrap() {
            body.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        let err = parse_chat(&body).unwrap_err();
        assert_eq!(err.code, code, "patch={patch}");
    }
}

#[test]
fn response_object_mapping_per_state() {
    let s = settings();
    let queued = response_object(&snap(JobState::Pending, None), &s);
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["output"], json!([]));
    assert_eq!(queued["completed_at"], Value::Null);
    assert_eq!(queued["error"], Value::Null);
    assert_eq!(queued["usage"], Value::Null);
    assert_eq!(queued["store"], true);
    assert_eq!(queued["background"], true);
    assert_eq!(queued["instructions"], "Use Korean.");
    assert_eq!(queued["metadata"], json!({"x": "y"}));
    assert_eq!(queued["id"], "resp_11111111-2222-4333-8444-555555555555");
    assert_eq!(queued["previous_response_id"], Value::Null);
    assert_eq!(queued["tools"], json!([]));
    assert_eq!(queued["tool_choice"], "none");

    assert_eq!(
        response_object(&snap(JobState::Reserved, None), &s)["status"],
        "queued"
    );
    assert_eq!(
        response_object(&snap(JobState::Running, None), &s)["status"],
        "in_progress"
    );

    let done = response_object(&snap(JobState::Done, None), &s);
    assert_eq!(done["status"], "completed");
    assert_eq!(done["completed_at"], 100500);
    assert_eq!(
        done["output"][0]["id"],
        "msg_11111111-2222-4333-8444-555555555555"
    );
    assert_eq!(done["output"][0]["content"][0]["text"], "검증된 합성 답변");
    assert_eq!(done["output"][0]["content"][0]["annotations"], json!([]));

    assert_eq!(
        response_object(&snap(JobState::Cancelled, None), &s)["status"],
        "cancelled"
    );

    let cases = [
        (
            JobState::Failed,
            None,
            "server_error",
            "The worker reported a failure; the request was not resent.",
        ),
        (
            JobState::Uncertain,
            None,
            "server_error",
            "Delivery could not be confirmed; the request will not be resent automatically.",
        ),
        (
            JobState::QuotaExhausted,
            None,
            "rate_limit_exceeded",
            "The provider reported its usage limit.",
        ),
        (
            JobState::LoginRequired,
            None,
            "server_error",
            "The provider account requires sign-in.",
        ),
    ];
    for (st, raw, code, msg) in cases {
        let r = response_object(&snap(st, raw), &s);
        assert_eq!(r["status"], "failed");
        assert_eq!(r["error"], json!({"code": code, "message": msg}));
        assert_eq!(r["output"], json!([]));
    }
    // core cannot express "expired": raw_state carries it, message still ports
    let expired = response_object(&snap(JobState::Failed, Some("expired")), &s);
    assert_eq!(
        expired["error"]["message"],
        "The request expired before delivery."
    );
}

#[test]
fn failure_mapping_matches_server() {
    let (status, body) = failure(&snap(JobState::Running, None));
    assert_eq!(status, 504);
    assert_eq!(body["error"]["code"], "still_running");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(
        body["error"]["job_id"],
        "11111111-2222-4333-8444-555555555555"
    );

    assert_eq!(failure(&snap(JobState::QuotaExhausted, None)).0, 429);
    assert_eq!(
        failure(&snap(JobState::QuotaExhausted, None)).1["error"]["type"],
        "rate_limit_error"
    );
    assert_eq!(failure(&snap(JobState::Cancelled, None)).0, 409);
    let (status, body) = failure(&snap(JobState::Failed, None));
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (502, Some("failed"))
    );
    let (status, body) = failure(&snap(JobState::Failed, Some("expired")));
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (502, Some("expired"))
    );
}

#[test]
fn responses_sse_typed_sequence_and_no_usage() {
    let s = settings();
    let job = snap(JobState::Done, None);
    let raw = responses_sse(&job, &s).unwrap();
    assert!(!raw.contains("[DONE]"));
    let mut events = Vec::new();
    for block in raw.trim().split("\n\n") {
        let kind = block.lines().find(|l| l.starts_with("event: ")).unwrap()[7..].to_string();
        let data: Value =
            serde_json::from_str(&block.lines().find(|l| l.starts_with("data: ")).unwrap()[6..])
                .unwrap();
        assert_eq!(data["type"], kind);
        events.push(data);
    }
    assert_eq!(events.len(), 9);
    assert_eq!(
        events
            .iter()
            .map(|e| e["sequence_number"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (0..9).collect::<Vec<_>>()
    );
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[0]["response"]["status"], "in_progress");
    assert_eq!(events[0]["response"]["output"], json!([]));
    assert_eq!(events[4]["type"], "response.output_text.delta");
    assert_eq!(events[4]["delta"], "검증된 합성 답변");
    assert_eq!(events[8]["type"], "response.completed");
    assert_eq!(events[8]["response"], response_object(&job, &s));
    assert_eq!(events[8]["response"]["usage"], Value::Null);
    // streaming an unfinished job is still_running, never partial text
    assert_eq!(
        responses_sse(&snap(JobState::Running, None), &s)
            .unwrap_err()
            .status,
        504
    );
}

#[test]
fn responses_and_chat_stream_error_frames() {
    let body = json!({"error": {"code": "failed", "message": "failed"}});
    let raw = responses_stream_error(&body);
    let data: Value =
        serde_json::from_str(&raw.lines().find(|l| l.starts_with("data: ")).unwrap()[6..]).unwrap();
    assert_eq!(
        data,
        json!({"type": "error", "code": "failed", "message": "failed", "param": null, "sequence_number": 0})
    );
    assert_eq!(chat_stream_error(&body), format!("data: {}\n\n", body));
}

#[test]
fn chat_completion_shapes_have_no_usage() {
    let job = snap(JobState::Done, None);
    let obj = chat_completion_object(&job);
    assert_eq!(obj["object"], "chat.completion");
    assert_eq!(
        obj["choices"][0]["message"],
        json!({"role": "assistant", "content": "검증된 합성 답변"})
    );
    assert_eq!(obj["choices"][0]["finish_reason"], "stop");
    assert!(obj.get("usage").is_none(), "usage must not be invented");

    let raw = chat_sse(&job);
    assert!(raw.ends_with("data: [DONE]\n\n"));
    let frames: Vec<Value> = raw
        .lines()
        .filter(|l| l.starts_with("data: {"))
        .map(|l| serde_json::from_str(&l[6..]).unwrap())
        .collect();
    let deltas: Vec<Value> = frames
        .iter()
        .map(|f| f["choices"][0]["delta"].clone())
        .collect();
    assert_eq!(
        deltas,
        [
            json!({"role": "assistant"}),
            json!({"content": "검증된 합성 답변"}),
            json!({})
        ]
    );
    assert_eq!(frames[2]["choices"][0]["finish_reason"], "stop");
    assert!(frames.iter().all(|f| f.get("usage").is_none()));
}

#[test]
fn problem_and_forge_error_mapping() {
    let p = Problem::new(429, "quota_exhausted").with_extra("job_id", json!("j1"));
    assert_eq!(p.body()["error"]["type"], "rate_limit_error");
    assert_eq!(p.body()["error"]["job_id"], "j1");
    assert_eq!(
        Problem::new(401, "unauthorized").kind(),
        "authentication_error"
    );
    assert_eq!(Problem::new(400, "invalid_request").message(),
               "A field is missing, unknown or of the wrong type. Compare the request with the README example for this path.");

    let conv: Problem = ForgeError::ContentConflict.into();
    assert_eq!(
        (conv.status, conv.code.as_str()),
        (409, "idempotency_conflict")
    );
    let conv: Problem = ForgeError::StillRunning.into();
    assert_eq!((conv.status, conv.code.as_str()), (504, "still_running"));
    let conv: Problem = ForgeError::TooManyOpenJobs { max: 100 }.into();
    assert_eq!((conv.status, conv.code.as_str()), (429, "queue_full"));
    let conv: Problem = ForgeError::NotFound("x".into()).into();
    assert_eq!((conv.status, conv.code.as_str()), (404, "job_not_found"));
}

#[test]
fn digest_is_canonical_and_settings_sensitive() {
    let a = json!({"b": 1, "a": {"y": 2, "x": 3}});
    let b = json!({"a": {"x": 3, "y": 2}, "b": 1});
    assert_eq!(digest_value(&a), digest_value(&b));
    let s1 = settings();
    let mut s2 = settings();
    s2.metadata.insert("x".into(), "changed".into());
    assert_ne!(s1.fingerprint(), s2.fingerprint());
    let mut s3 = settings();
    s3.background = false;
    assert_ne!(s1.fingerprint(), s3.fingerprint());
    let mut s4 = settings();
    s4.instructions = None;
    assert_ne!(s1.fingerprint(), s4.fingerprint());
}

#[test]
fn remote_remaining_is_null_when_host_inferred() {
    assert_eq!(remote_remaining(true, Some(42)), None);
    assert_eq!(remote_remaining(false, Some(42)), Some(42));
    assert_eq!(remote_remaining(false, None), None);
}

#[test]
fn model_alias_normalizes_case_insensitively() {
    let data = json!({"model": "Duet2API", "input": "q"});
    let out = normalize_model(&data, "duetomation", Some("duet2api"));
    assert_eq!(out["model"], "duetomation");
    let other = json!({"model": "duetomation", "input": "q"});
    assert_eq!(
        normalize_model(&other, "duetomation", Some("duet2api")),
        other
    );
    let missing = json!({"input": "q"});
    assert_eq!(
        normalize_model(&missing, "duetomation", Some("duet2api")),
        missing
    );
}

#[test]
fn idempotency_key_format_port() {
    assert!(valid_idempotency_key("abc-DEF_1.2:3"));
    assert!(valid_idempotency_key(&"a".repeat(96)));
    assert!(!valid_idempotency_key(""));
    assert!(!valid_idempotency_key(&"a".repeat(97)));
    assert!(!valid_idempotency_key("has space"));
    assert!(!valid_idempotency_key("slash/key"));
}

#[test]
fn core_job_conversion_is_lossy_but_final_aware() {
    let job = duetforge_core::Job {
        id: "j1".into(),
        content_hash: "h".into(),
        idempotency_key: Some("k".into()),
        account: "default".into(),
        state: JobState::Done,
        input: "p".into(),
        answer: Some("answer".into()),
        error: None,
        created_at: 10,
        updated_at: 20,
        reserve_expiry: None,
    };
    let snap = JobSnapshot::from_core_job(&job);
    assert_eq!(snap.state_str(), "completed");
    assert!(snap.is_final());
    assert_eq!(snap.output.as_deref(), Some("answer"));
    assert_eq!(snap.ended_at, Some(20));
    assert_eq!(snap.model, None);
}

//! The interaction API (crate::interaction): the native, OpenAI Responses and OpenAI chat-completions shapes, sync and
//! streamed, over a fake backend; the job guard; the input limits; the unconfigured backend. Real Postgres 18 (one
//! container for this binary).
use crate::common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agent_api::conversations::{state as conv_state, store};
use agent_api::design::CaseDesign;
use agent_api::interaction::apikeys::{self, JobCaller};
use agent_api::interaction::shapes::chat_completions;
use agent_api::interaction::{
    BackendError, BackendEvent, ConversationRef, InteractionBackend, InteractionRequest, Message,
    Party, Role, Scope, Usage,
};
use agent_api::runtime::backend::record_caller_instructions;
use agent_api::runtime::prompt;
use agent_model::compile::Selection;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TestEnv, insert_tenant, insert_user, json, person, send};
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

/// "Hel", "lo", done (3 in, 2 out); remembers the last request.
#[derive(Default)]
struct Hello {
    last: Mutex<Option<InteractionRequest>>,
}

impl InteractionBackend for Hello {
    fn respond(
        &self,
        req: InteractionRequest,
    ) -> BoxStream<'static, Result<BackendEvent, BackendError>> {
        *self.last.lock().unwrap() = Some(req);
        stream::iter(vec![
            Ok(BackendEvent::Delta("Hel".into())),
            Ok(BackendEvent::Delta("lo".into())),
            Ok(BackendEvent::Done {
                usage: Some(Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                }),
                citations: Vec::new(),
                retry_after_s: None,
            }),
        ])
        .boxed()
    }
}

/// One delta, then the upstream fails.
struct Breaks;

impl InteractionBackend for Breaks {
    fn respond(
        &self,
        _req: InteractionRequest,
    ) -> BoxStream<'static, Result<BackendEvent, BackendError>> {
        stream::iter(vec![
            Ok(BackendEvent::Delta("Hel".into())),
            Err(BackendError::Upstream("status 500".into())),
        ])
        .boxed()
    }
}

/// An env whose interaction backend is `backend` (None = as configured: unconfigured), a tenant with an observer
/// `u-member` and a job `faq_agent`, and another tenant with a job `other_job`.
async fn setup(backend: Option<Arc<dyn InteractionBackend>>) -> TestEnv {
    let mut e = common::env().await;
    if let Some(b) = backend {
        e.state.interaction = b;
        e.app = agent_api::router(e.state.clone());
    }
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, "Alpha").await;
    insert_user(&e.owner, "u-member", t, "tenant_user").await;
    let other = Uuid::new_v4();
    insert_tenant(&e.owner, other, "Beta").await;
    for (tenant, key) in [(t, "faq_agent"), (other, "other_job")] {
        sqlx::query(
            "INSERT INTO jobs (tenant_id, key, label, pins, created_by) VALUES ($1, $2, 'J', '[]', 'test')",
        )
        .bind(tenant)
        .bind(key)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    e
}

fn member() -> String {
    person("u-member", &[])
}

fn post(uri: &str, body: Value) -> Request<Body> {
    json("POST", uri, Some(&member()), body)
}

/// Status, content type and the raw body.
async fn raw(e: &TestEnv, req: Request<Body>) -> (StatusCode, String, String) {
    let resp = e.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, ct, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Server-sent events as (event name or "", data).
fn events(body: &str) -> Vec<(String, String)> {
    body.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .filter_map(|block| {
            let mut name = String::new();
            let mut data = Vec::new();
            for line in block.lines() {
                if let Some(n) = line.strip_prefix("event:") {
                    name = n.trim().to_string();
                } else if let Some(d) = line.strip_prefix("data:") {
                    data.push(d.trim_start().to_string());
                }
            }
            (!data.is_empty()).then(|| (name, data.join("\n")))
        })
        .collect()
}

async fn stream_of(e: &TestEnv, uri: &str, body: Value) -> Vec<(String, String)> {
    let (s, ct, text) = raw(e, post(uri, body)).await;
    assert_eq!(s, StatusCode::OK, "{text}");
    assert!(ct.starts_with("text/event-stream"), "{ct}");
    events(&text)
}

fn parse(d: &str) -> Value {
    serde_json::from_str(d).unwrap()
}

const NATIVE: &str = "/api/jobs/faq_agent/interactions";
const RESPONSES: &str = "/api/jobs/faq_agent/responses";
const CHAT: &str = "/api/jobs/faq_agent/chat/completions";

#[tokio::test]
async fn native_sync_and_stream() {
    let hello = Arc::new(Hello::default());
    let e = setup(Some(hello.clone())).await;
    let (s, b) = send(
        &e.app,
        post(
            NATIVE,
            json!({"input": "hi", "channel": "telegram", "metadata": {"k": "v"}}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["id"].as_str().unwrap().starts_with("int_"), "{b}");
    assert_eq!(b["object"], "interaction");
    assert_eq!(b["status"], "completed");
    assert_eq!(b["job"], "faq_agent");
    assert_eq!(b["channel"], "telegram");
    assert!(b["created_at"].as_str().unwrap().contains('T'));
    assert_eq!(
        b["output"],
        json!([{"role": "assistant", "content": [{"type": "text", "text": "Hello"}]}])
    );
    assert_eq!(b["output_text"], "Hello");
    assert_eq!(b["usage"], json!({"input_tokens": 3, "output_tokens": 2}));
    let seen = hello.last.lock().unwrap().clone().unwrap();
    assert_eq!(seen.job_key, "faq_agent");
    assert!(
        seen.party.is_none(),
        "a member without a party: the staff playground"
    );
    assert_eq!(seen.metadata["k"], "v");
    assert_eq!(seen.id.get_version_num(), 7);
    // D109: a body `party` is a customer — a runtime turn, never the playground (this job has no live release)
    let (s, b) = send(
        &e.app,
        post(NATIVE, json!({"input": "hi", "party": {"id": "tg:42"}})),
    )
    .await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("job_not_live")),
        "{b}"
    );
    assert_eq!(
        hello.last.lock().unwrap().clone().unwrap().id,
        seen.id,
        "the playground did not see the customer"
    );

    let ev = stream_of(&e, NATIVE, json!({"input": "hi", "stream": true})).await;
    let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "interaction.created",
            "output_text.delta",
            "output_text.delta",
            "interaction.completed"
        ]
    );
    assert_eq!(parse(&ev[0].1)["status"], "in_progress");
    assert_eq!(parse(&ev[1].1), json!({"delta": "Hel"}));
    assert_eq!(parse(&ev[3].1)["output_text"], "Hello");
    assert_eq!(parse(&ev[3].1)["id"], parse(&ev[0].1)["id"]);
}

#[tokio::test]
async fn native_stream_failure_after_start_is_an_error_event() {
    let e = setup(Some(Arc::new(Breaks))).await;
    let ev = stream_of(&e, NATIVE, json!({"input": "hi", "stream": true})).await;
    let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["interaction.created", "output_text.delta", "error"]);
    assert_eq!(
        parse(&ev[2].1)["error"]["code"],
        "interaction_upstream_error"
    );
    // sync: the whole answer fails as JSON
    let (s, b) = send(&e.app, post(NATIVE, json!({"input": "hi"}))).await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("interaction_upstream_error"))
    );
}

#[tokio::test]
async fn responses_sync_and_stream() {
    let hello = Arc::new(Hello::default());
    let e = setup(Some(hello.clone())).await;
    let mut req = post(
        RESPONSES,
        json!({"model": "gpt-4.1", "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
               "instructions": "be brief", "store": true, "metadata": {"a": "b"}}),
    );
    req.headers_mut()
        .insert("x-interaction-channel", "voice".parse().unwrap());
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["id"].as_str().unwrap().starts_with("resp_"));
    assert_eq!(b["object"], "response");
    assert_eq!(b["status"], "completed");
    assert_eq!(b["model"], "gpt-4.1");
    assert!(b["created_at"].is_i64());
    assert_eq!(b["output"][0]["type"], "message");
    assert_eq!(b["output"][0]["role"], "assistant");
    assert_eq!(
        b["output"][0]["content"],
        json!([{"type": "output_text", "text": "Hello", "annotations": []}])
    );
    assert_eq!(b["output_text"], "Hello");
    assert_eq!(
        b["usage"],
        json!({"input_tokens": 3, "output_tokens": 2, "total_tokens": 5})
    );
    assert_eq!(b["metadata"], json!({"a": "b"}));
    let seen = hello.last.lock().unwrap().clone().unwrap();
    assert_eq!(seen.channel, "voice");
    assert_eq!(seen.instructions.as_deref(), Some("be brief"));

    let ev = stream_of(&e, RESPONSES, json!({"input": "hi", "stream": true})).await;
    let types: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        types,
        [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let mut last = -1i64;
    for (name, data) in &ev {
        let v = parse(data);
        assert_eq!(v["type"], name.as_str());
        let n = v["sequence_number"].as_i64().unwrap();
        assert!(n > last, "sequence_number increases: {n} after {last}");
        last = n;
    }
    assert_eq!(parse(&ev[6].1)["text"], "Hello");
    let done = parse(&ev[9].1);
    assert_eq!(done["response"]["output_text"], "Hello");
    assert_eq!(
        done["response"]["model"], "faq_agent",
        "model defaults to the job key"
    );
}

#[tokio::test]
async fn responses_refuses_state_and_tools() {
    let e = setup(Some(Arc::new(Hello::default()))).await;
    for body in [
        // the staff playground stores no conversation to continue
        json!({"input": "hi", "previous_response_id": format!("resp_{}", Uuid::now_v7().simple())}),
        json!({"input": "hi", "tools": [{"type": "function", "name": "f"}]}),
    ] {
        let (s, b) = send(&e.app, post(RESPONSES, body)).await;
        assert_eq!(
            (s, b["error"]["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("unsupported_parameter")),
            "{b}"
        );
    }
    let mut req = post(RESPONSES, json!({"input": "hi"}));
    req.headers_mut()
        .insert("x-interaction-channel", "Not-A-Channel".parse().unwrap());
    let (s, b) = send(&e.app, req).await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_channel"))
    );
}

#[tokio::test]
async fn chat_completions_sync_and_stream() {
    let hello = Arc::new(Hello::default());
    let e = setup(Some(hello.clone())).await;
    let (s, b) = send(
        &e.app,
        post(
            CHAT,
            json!({"model": "m", "messages": [{"role": "system", "content": "be brief"}, {"role": "user", "content": "hi"}]}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["id"].as_str().unwrap().starts_with("chatcmpl-"));
    assert_eq!(b["object"], "chat.completion");
    assert_eq!(b["model"], "m");
    assert_eq!(
        b["choices"],
        json!([{"index": 0, "message": {"role": "assistant", "content": "Hello"}, "finish_reason": "stop"}])
    );
    assert_eq!(
        b["usage"],
        json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5})
    );
    let seen = hello.last.lock().unwrap().clone().unwrap();
    assert_eq!(seen.instructions.as_deref(), Some("be brief"));
    assert_eq!(seen.input.len(), 1);

    let ev = stream_of(
        &e,
        CHAT,
        json!({"messages": [{"role": "user", "content": "hi"}], "stream": true}),
    )
    .await;
    assert!(ev.iter().all(|(n, _)| n.is_empty()), "data-only lines");
    assert_eq!(ev.last().unwrap().1, "[DONE]");
    let chunks: Vec<Value> = ev[..ev.len() - 1].iter().map(|(_, d)| parse(d)).collect();
    assert_eq!(
        chunks[0]["choices"][0]["delta"],
        json!({"role": "assistant"})
    );
    let text: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, "Hello");
    let last = chunks.last().unwrap();
    assert_eq!(last["choices"][0]["finish_reason"], "stop");
    assert!(
        chunks
            .iter()
            .all(|c| c["object"] == "chat.completion.chunk")
    );
}

#[tokio::test]
async fn auth_and_job_scope() {
    let e = setup(Some(Arc::new(Hello::default()))).await;
    for uri in [NATIVE, RESPONSES, CHAT] {
        let (s, b) = send(&e.app, json("POST", uri, None, json!({"input": "hi"}))).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{uri}: {b}");
    }
    for uri in [
        "/api/jobs/other_job/interactions",
        "/api/jobs/no_such_job/responses",
        "/api/jobs/other_job/chat/completions",
    ] {
        let (s, b) = send(&e.app, post(uri, json!({"input": "hi", "messages": []}))).await;
        assert_eq!(
            (s, b["error"]["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("job_not_found")),
            "{uri}: {b}"
        );
    }
}

#[tokio::test]
async fn input_limits() {
    let e = setup(Some(Arc::new(Hello::default()))).await;
    let cases = [
        (
            json!({"input": "x".repeat(32_001)}),
            StatusCode::PAYLOAD_TOO_LARGE,
            "input_too_large",
        ),
        (
            json!({"input": []}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "empty_input",
        ),
        (
            json!({"input": "   "}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "empty_input",
        ),
        (
            json!({"input": vec![json!({"role": "user", "content": "x"}); 101]}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "too_many_messages",
        ),
        (
            json!({"input": "hi", "channel": "Bad Channel"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_channel",
        ),
        (
            json!({"input": "hi", "metadata": {"k": "v".repeat(513)}}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_metadata",
        ),
    ];
    for (body, status, code) in cases {
        let (s, b) = send(&e.app, post(NATIVE, body)).await;
        assert_eq!(
            (s, b["error"]["code"].as_str()),
            (status, Some(code)),
            "{b}"
        );
    }
    let (s, b) = send(
        &e.app,
        post(
            CHAT,
            json!({"messages": [{"role": "user", "content": "x".repeat(32_001)}]}),
        ),
    )
    .await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("input_too_large"))
    );
    let (s, b) = send(&e.app, post(RESPONSES, json!({"input": ""}))).await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("empty_input"))
    );
}

#[tokio::test]
async fn unconfigured_backend_is_503_unconfigured_sync_and_before_the_stream() {
    let e = setup(None).await;
    for (uri, body) in [
        (NATIVE, json!({"input": "hi"})),
        (NATIVE, json!({"input": "hi", "stream": true})),
        (RESPONSES, json!({"input": "hi", "stream": true})),
        (
            CHAT,
            json!({"messages": [{"role": "user", "content": "hi"}]}),
        ),
    ] {
        let (s, b) = send(&e.app, post(uri, body)).await;
        assert_eq!(
            (s, b["error"]["code"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("unconfigured")),
            "{uri}: {b}"
        );
    }
}

// ---- LAYAPROMPT: an opted-in API-key caller supplies the turn prompt, gates still run ------------------------------

/// A key caller of `faq_agent` with the job's opt-in flag.
fn keyed_caller(caller_instructions: bool) -> JobCaller {
    JobCaller {
        tenant: Uuid::new_v4(),
        job_id: Uuid::new_v4(),
        job_key: "faq_agent".into(),
        key: Some(Uuid::new_v4()),
        caller_instructions,
    }
}

/// A chat-completions body through the shape and the guard's stamping, as the route does it.
fn translated(job: &JobCaller, v: Value) -> InteractionRequest {
    let body: chat_completions::ChatBody = serde_json::from_value(v).unwrap();
    let mut t = chat_completions::to_request(body, &Scope::from(job), "api".into()).unwrap();
    job.stamp(&mut t.req);
    t.req
}

/// The assembled turn system message of an empty design, plus `caller`'s section when any.
fn turn_prompt(caller: Option<&str>) -> prompt::SystemMessage {
    let case = CaseDesign::Live { release_id: None };
    let sel = Selection::default();
    let snap = prompt::Snapshot {
        case: &case,
        selection: &sel,
        instructions: &[],
        refinements: &[],
        template_errors: &[],
    };
    prompt::assemble_with_caller(&snap, None, None, caller)
}

/// An env from [`setup`], plus an API key of `faq_agent` (inserted directly) and, when `caller_instructions`, the
/// job's `settings.caller_instructions` opt-in. Returns the key's secret.
async fn setup_keyed(caller_instructions: bool) -> (TestEnv, String) {
    let e = setup(Some(Arc::new(Hello::default()))).await;
    let (job_id, tenant): (Uuid, Uuid) =
        sqlx::query_as("SELECT id, tenant_id FROM jobs WHERE key = 'faq_agent'")
            .fetch_one(&e.owner)
            .await
            .unwrap();
    if caller_instructions {
        sqlx::query(
            "UPDATE jobs SET settings = jsonb_build_object('caller_instructions', true) WHERE id = $1",
        )
        .bind(job_id)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    let secret = apikeys::new_secret().unwrap();
    let prefix: String = secret.chars().take(10).collect();
    sqlx::query(
        "INSERT INTO job_api_keys (id, tenant_id, job_id, label, prefix, key_hash, created_by) \
         VALUES ($1, $2, $3, 'bot', $4, $5, 'test')",
    )
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(job_id)
    .bind(&prefix)
    .bind(apikeys::hash(&secret))
    .execute(&e.owner)
    .await
    .unwrap();
    (e, secret)
}

fn keyed_chat(secret: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(CHAT)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// @verify=LAYAPROMPT-1: an opted-in job keeps the caller's system message and the request is still a runtime
/// (P1 gate) turn, never the playground. The assembled prompt carries the instructions as its `[caller]` section.
#[tokio::test]
async fn layaprompt_1_an_opted_in_api_key_supplies_the_turn_prompt_and_the_gate_path_runs() {
    let (e, secret) = setup_keyed(true).await;
    let body = json!({"messages": [
        {"role": "system", "content": "X"},
        {"role": "user", "content": "hi"}
    ]});
    // the guard accepts the key and the request takes the runtime (P1 gate) path: no live release is 409 job_not_live
    let (s, b) = send(&e.app, keyed_chat(&secret, body.clone())).await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("job_not_live")),
        "{b}"
    );
    // the same shape at the seam: the system message is kept and reaches the assembled prompt
    let job = keyed_caller(true);
    let req = translated(&job, body);
    assert_eq!(req.instructions.as_deref(), Some("X"));
    assert!(req.caller_instructions);
    assert!(
        agent_api::interaction::is_runtime_caller(&req),
        "the runtime (and its P1 gate) answers, never the playground"
    );
    let m = turn_prompt(req.instructions.as_deref());
    assert!(m.content().contains("[caller]\nX"), "{}", m.content());
}

/// @verify=LAYAPROMPT-2: without the setting the caller's system message is dropped and behaviour is unchanged.
#[test]
fn layaprompt_2_without_the_setting_the_caller_system_message_is_ignored() {
    let job = keyed_caller(false);
    let req = translated(
        &job,
        json!({"messages": [
            {"role": "system", "content": "X"},
            {"role": "user", "content": "hi"}
        ]}),
    );
    assert!(req.instructions.is_none());
    assert!(!req.caller_instructions);
    assert!(agent_api::interaction::is_runtime_caller(&req));
    assert_eq!(turn_prompt(req.instructions.as_deref()).content(), "");
}

/// @verify=LAYAPROMPT-3: a member-token call keeps its instructions and skips the runtime gates exactly as before.
#[tokio::test]
async fn layaprompt_3_a_member_keeps_instructions_and_skips_the_gates() {
    let hello = Arc::new(Hello::default());
    let e = setup(Some(hello.clone())).await;
    let (s, b) = send(
        &e.app,
        post(
            CHAT,
            json!({"messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hi"}
            ]}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let seen = hello.last.lock().unwrap().clone().unwrap();
    assert_eq!(seen.instructions.as_deref(), Some("be brief"));
    assert!(!seen.caller_instructions);
    assert!(
        !agent_api::interaction::is_runtime_caller(&seen),
        "a member without a party is the staff playground"
    );
}

// ---- LAYAPROMPT seam proofs: the settings query, the reserved state key, the marker-gated read -------------------

/// The real job guard (`JobCaller::from_request_parts` → `by_key`, with its `jobs.settings` query) behind a test
/// route that returns what the guard read and stamped (`caller_instructions`, the kept instructions), not a 409
/// that hides it.
async fn probe_caller(
    caller: JobCaller,
    axum::Json(body): axum::Json<chat_completions::ChatBody>,
) -> axum::Json<Value> {
    let mut t = chat_completions::to_request(body, &Scope::from(&caller), "api".into()).unwrap();
    caller.stamp(&mut t.req);
    axum::Json(json!({
        "caller_instructions": caller.caller_instructions,
        "key": caller.key.is_some(),
        "party": t.req.party.as_ref().map(|p| p.id.clone()),
        "instructions": t.req.instructions,
        "stamped": t.req.caller_instructions,
    }))
}

fn probe_app(state: agent_api::state::AppState) -> axum::Router {
    axum::Router::new()
        .route("/api/jobs/{job}/probe", axum::routing::post(probe_caller))
        .with_state(state)
}

fn probe_req(secret: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/jobs/faq_agent/probe")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// @verify=LAYAPROMPT-4: the opt-in is the job's `settings.caller_instructions`, read by the key guard (`by_key`):
/// true keeps the caller's system message and stamps the request; absent or false drops it. Asserting the returned
/// value, not a 409: deleting the settings query (always false) or the stamp's drop fails this test.
#[tokio::test]
async fn layaprompt_4_by_key_reads_the_setting_and_stamp_keeps_or_drops_the_instructions() {
    let (e, secret) = setup_keyed(true).await;
    let app = probe_app(e.state.clone());
    let body = || {
        json!({"messages": [
            {"role": "system", "content": "X"},
            {"role": "user", "content": "hi"}
        ]})
    };
    let (s, b) = send(&app, probe_req(&secret, body())).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (b["caller_instructions"].as_bool(), b["key"].as_bool()),
        (Some(true), Some(true)),
        "{b}"
    );
    assert_eq!(b["instructions"].as_str(), Some("X"), "{b}");
    assert_eq!(b["stamped"].as_bool(), Some(true), "{b}");
    assert!(
        b["party"].as_str().is_some_and(|p| p.starts_with("api:")),
        "{b}"
    );
    for settings in ["{}", r#"{"caller_instructions": false}"#] {
        sqlx::query("UPDATE jobs SET settings = $1::jsonb WHERE key = 'faq_agent'")
            .bind(settings)
            .execute(&e.owner)
            .await
            .unwrap();
        let (s, b) = send(&app, probe_req(&secret, body())).await;
        assert_eq!(s, StatusCode::OK, "{settings}: {b}");
        assert_eq!(
            b["caller_instructions"].as_bool(),
            Some(false),
            "{settings}: {b}"
        );
        assert_eq!(b["instructions"], Value::Null, "{settings}: {b}");
        assert_eq!(b["stamped"].as_bool(), Some(false), "{settings}: {b}");
    }
}

async fn caller_job(e: &TestEnv) -> (Uuid, Uuid) {
    sqlx::query_as("SELECT id, tenant_id FROM jobs WHERE key = 'faq_agent'")
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

/// The intake seam of one request: the job-scoped transaction `record_caller_instructions` runs in.
async fn seam(
    e: &TestEnv,
    tenant: Uuid,
    job_id: Uuid,
    conversation: &str,
    req: &InteractionRequest,
) {
    let mut tx = store::begin_job(&e.state.db, tenant, job_id).await.unwrap();
    record_caller_instructions(&mut tx, conversation, req)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn state_of(
    e: &TestEnv,
    tenant: Uuid,
    job_id: Uuid,
    conversation: &str,
) -> BTreeMap<String, conv_state::StateValue> {
    let mut tx = store::begin_job(&e.state.db, tenant, job_id).await.unwrap();
    let values = conv_state::load(&mut tx, conversation).await.unwrap();
    tx.commit().await.unwrap();
    values
}

/// @verify=LAYAPROMPT-5: the seam stores the caller's text only with the trusted marker, and every non-opted turn
/// clears both keys. Deleting `record_caller_instructions` (or its write/clear) fails this test.
#[tokio::test]
async fn layaprompt_5_the_seam_writes_and_clears_the_caller_state() {
    let e = setup(Some(Arc::new(Hello::default()))).await;
    let (job_id, tenant) = caller_job(&e).await;
    let scope = Scope {
        tenant,
        job_id,
        job_key: "faq_agent".into(),
    };
    let mut tx = store::begin_job(&e.state.db, tenant, job_id).await.unwrap();
    let conv = store::upsert_customer_conversation(
        &mut tx,
        job_id,
        "api",
        &ConversationRef {
            channel: "api".into(),
            id: Uuid::new_v4().to_string(),
            route: BTreeMap::new(),
        },
        "api:key-1",
        None,
        "prod",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut req = InteractionRequest::new(&scope, vec![Message::text(Role::User, "hi")]);
    req.party = Some(Party::system("api:key-1"));

    // an opted-in caller's turn writes the text and the marker, and the prompt carries the section
    req.caller_instructions = true;
    req.instructions = Some("X".into());
    seam(&e, tenant, job_id, &conv.id, &req).await;
    let vals = state_of(&e, tenant, job_id, &conv.id).await;
    assert_eq!(
        vals.get(conv_state::CALLER_INSTRUCTIONS)
            .and_then(conv_state::StateValue::as_value),
        Some("X")
    );
    assert_eq!(
        vals.get(conv_state::CALLER_INSTRUCTIONS_OPTED)
            .and_then(conv_state::StateValue::as_value),
        Some("1")
    );
    assert_eq!(conv_state::caller_instructions(&vals).as_deref(), Some("X"));
    assert!(
        turn_prompt(conv_state::caller_instructions(&vals).as_deref())
            .content()
            .contains("[caller]\nX")
    );

    // the same key caller without the opt-in clears both keys
    req.caller_instructions = false;
    req.instructions = None;
    seam(&e, tenant, job_id, &conv.id, &req).await;
    let vals = state_of(&e, tenant, job_id, &conv.id).await;
    assert!(conv_state::caller_instructions(&vals).is_none());
    for key in [
        conv_state::CALLER_INSTRUCTIONS,
        conv_state::CALLER_INSTRUCTIONS_OPTED,
    ] {
        assert!(!vals.contains_key(key), "{key} survived a non-opted turn");
    }

    // so does any other caller's turn (a customer party cannot inherit a caller's section)
    req.caller_instructions = true;
    req.instructions = Some("Y".into());
    seam(&e, tenant, job_id, &conv.id, &req).await;
    assert!(
        conv_state::caller_instructions(&state_of(&e, tenant, job_id, &conv.id).await).is_some()
    );
    req.party = Some(Party::customer("cust-1", None));
    req.caller_instructions = false;
    req.instructions = Some("ignored".into());
    seam(&e, tenant, job_id, &conv.id, &req).await;
    let vals = state_of(&e, tenant, job_id, &conv.id).await;
    assert!(conv_state::caller_instructions(&vals).is_none());
    assert!(
        !turn_prompt(conv_state::caller_instructions(&vals).as_deref())
            .content()
            .contains("[caller]")
    );
}

/// @verify=LAYAPROMPT-6: a caller key in conversation state without the trusted marker — a stale row, or what a
/// tool could write before the key was reserved — produces no `[caller]` section. Deleting either state read's gate
/// fails this test.
#[tokio::test]
async fn layaprompt_6_a_caller_key_without_the_marker_is_not_a_caller_section() {
    let e = setup(None).await;
    let (job_id, tenant) = caller_job(&e).await;
    let mut tx = store::begin_job(&e.state.db, tenant, job_id).await.unwrap();
    let conv = store::upsert_customer_conversation(
        &mut tx,
        job_id,
        "api",
        &ConversationRef {
            channel: "api".into(),
            id: Uuid::new_v4().to_string(),
            route: BTreeMap::new(),
        },
        "api:key-2",
        None,
        "prod",
    )
    .await
    .unwrap();
    conv_state::put_value(
        &mut tx,
        &conv.id,
        conv_state::CALLER_INSTRUCTIONS,
        "tenant-authored design text",
        "tool:leak",
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let vals = state_of(&e, tenant, job_id, &conv.id).await;
    assert_eq!(
        vals.get(conv_state::CALLER_INSTRUCTIONS)
            .and_then(conv_state::StateValue::as_value),
        Some("tenant-authored design text"),
        "the stale row is present"
    );
    assert_eq!(conv_state::caller_instructions(&vals), None);
    assert!(
        !turn_prompt(conv_state::caller_instructions(&vals).as_deref())
            .content()
            .contains("[caller]")
    );
}

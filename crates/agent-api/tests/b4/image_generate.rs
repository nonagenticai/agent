//! `image.generate`: text-to-image through the conveyor's `media.jeveration_text_to_image` action, stored as a
//! conversation attachment linked to an agent message.
//!
//! A local stub conveyor answers the action and serves the stored document's bytes; its passthrough `image_b64` is
//! deliberately not base64, so only the document read can succeed. The in-process artifact fake receives the PNG on
//! the tenant's minted `agent` licence (pinned). The runner runs on `agent_runtime` (the real grants of 0296): the
//! attachment row, the linked agent message and the web chat customer stream frame are all asserted.
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_api::conversations::store as conv_store;
use agent_api::runtime::conditions::{CondOp, Condition};
use agent_api::runtime::design::{DesignCache, RuntimeDesign};
use agent_api::runtime::domain::{
    CaseOutcome, OpCall, OpState, Phase, ProcedureRef, QualifiedRequest, REQUEST_QUALIFIED,
    REQUEST_RESOLVED, Resolution, Step, call_id,
};
use agent_api::runtime::interaction::{ChatFrame, Delivery, Interaction};
use agent_api::runtime::orchestrator::{Orchestrator, ProcedureSource};
use agent_api::runtime::runner::Runner;
use agent_api::runtime::{Env, Envelope, Scope};
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::StreamExt;
use image::{DynamicImage, ImageFormat, RgbImage};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::common::{self, artifacts_fake, minter, runtime_pool};
use crate::redis_env as r;

const CONVEYOR_TOKEN: &str = "conveyor-token-image-gen";
const AGENT_TOKEN: &str = "agent-token-image-gen";
const PROMPT: &str = "a red fox in snow";

/// A small valid PNG (the attachment validator re-encodes it; dimensions are the stored ones).
fn png() -> Vec<u8> {
    let img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 8, |x, y| {
        image::Rgb([(x * 30) as u8, (y * 30) as u8, 128])
    }));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ok,
    Throttled,
    ThrottledRetryAfter,
    Unavailable,
}

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    auth: Option<String>,
    tenant: Option<String>,
    body: Value,
}

#[derive(Clone)]
struct Stub {
    url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    mode: Arc<Mutex<Mode>>,
}

impl Stub {
    fn record(&self, method: &str, path: &str, headers: &HeaderMap, body: Value) {
        let h = |k: &str| {
            headers
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        self.calls.lock().unwrap().push(Call {
            method: method.to_owned(),
            path: path.to_owned(),
            auth: h("authorization"),
            tenant: h("x-tenant-id"),
            body,
        });
    }
}

async fn action(
    State(st): State<Stub>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    st.record(
        "POST",
        "/api/actions/media.jeveration_text_to_image/invocations",
        &headers,
        body.clone(),
    );
    let throttled = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "type": "action-upstream-throttled", "title": "Service Unavailable",
                "status": 503, "detail": "jeveration is throttled with 429"
            })),
        )
            .into_response()
    };
    match *st.mode.lock().unwrap() {
        Mode::Throttled => return throttled(),
        Mode::ThrottledRetryAfter => {
            let mut resp = throttled();
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("5"),
            );
            return resp;
        }
        Mode::Unavailable => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "type": "action-circuit-open", "title": "Service Unavailable",
                    "status": 503, "detail": "jeveration host circuit is open"
                })),
            )
                .into_response();
        }
        Mode::Ok => {}
    }
    let seed = body["input"]["seed"].as_u64().unwrap_or(99);
    // `image_b64` is not base64 on purpose: the client must read the stored document, not the passthrough field.
    (
        StatusCode::OK,
        Json(json!({"output": {
            "image_b64": "!!not-base64!!",
            "width": 512, "height": 512, "seed": seed, "elapsed_ms": 145.6,
            "cuda": {"allocated": 123},
            "document": {"id": DOC.to_string(), "kind": "document", "title": "Generated image"}
        }})),
    )
        .into_response()
}

async fn document(
    State(st): State<Stub>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> impl axum::response::IntoResponse {
    st.record(
        "GET",
        &format!("/api/documents/{id}/content"),
        &headers,
        json!({"document": id}),
    );
    ([(axum::http::header::CONTENT_TYPE, "image/png")], png())
}

const DOC: Uuid = Uuid::from_u128(0x0000_0000_0000_0000_0000_00aa_bbcc_ddee);

async fn conveyor(mode: Mode) -> Stub {
    let st = Stub {
        url: String::new(),
        calls: Arc::new(Mutex::new(Vec::new())),
        mode: Arc::new(Mutex::new(mode)),
    };
    let app = Router::new()
        .route(
            "/api/actions/media.jeveration_text_to_image/invocations",
            post(action),
        )
        .route("/api/documents/{id}/content", get(document))
        .with_state(st.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Stub {
        url: format!("http://{addr}"),
        ..st
    }
}

struct World {
    e: common::TestEnv,
    artifacts: artifacts_fake::Artifacts,
    conveyor: Stub,
    tenant: Uuid,
    job_id: Uuid,
    job_key: String,
    conv: String,
    msg: String,
    rt: PgPool,
    root: agent_api::runtime::Bus,
}

async fn world(test: &str, mode: Mode) -> World {
    let conveyor = conveyor(mode).await;
    let artifacts = artifacts_fake::artifacts().await;
    let e = common::env_with(|v| {
        v.insert("ARTIFACTS_URL".into(), artifacts.url.clone());
        v.insert("CONVEYOR_URL".into(), conveyor.url.clone());
        v.insert("CONVEYOR_TIMEOUT_SECS".into(), "30".into());
    })
    .await;
    let f = crate::b4::support::new_job(&e).await;
    crate::b4::support::route_prod(&e, &f).await;
    crate::b4::support::route_test(&e, &f).await;
    let (t, job_id, job_key) = (f.tenant, f.job.job_id, f.job.job_key.clone());
    minter::grant_shared(t, "conveyor", CONVEYOR_TOKEN);
    minter::grant_shared(t, "agent", AGENT_TOKEN);
    artifacts.pin(t, AGENT_TOKEN);
    let case = "CS-1";
    let conv = format!("conv-{case}");
    sqlx::query(
        "INSERT INTO conversation (tenant_id, job_id, conversation_id, env, channel, customer_id) \
         VALUES ($1, $2, $3, 'test', 'web_chat', 'C-1')",
    )
    .bind(t)
    .bind(job_id)
    .bind(&conv)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_conversation_refs \
            (tenant_id, job_id, conversation_id, side, item_id, channel, external_id, route, updated_at) \
         VALUES ($1, $2, $3, 'customer', NULL, 'web_chat', 'wc-1', '{}'::jsonb, now())",
    )
    .bind(t)
    .bind(job_id)
    .bind(&conv)
    .execute(&e.owner)
    .await
    .unwrap();
    let msg: String = sqlx::query_scalar(
        "INSERT INTO conversation_message (tenant_id, job_id, conversation_id, role, text, case_id, at_ms) \
         VALUES ($1, $2, $3, 'customer', 'draw me a fox', $4, 1) RETURNING message_id::text",
    )
    .bind(t)
    .bind(job_id)
    .bind(&conv)
    .bind(case)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let rev: i64 = sqlx::query_scalar("SELECT draft_rev FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO agent_case (tenant_id, job_id, case_id, conversation_id, channel, env, release_id, draft_rev, \
                                 qualified_release_id, qualified_draft_rev, status) \
         VALUES ($1, $2, $3, $4, 'web_chat', 'test', NULL, $5, NULL, $5, 'open')",
    )
    .bind(t)
    .bind(job_id)
    .bind(case)
    .bind(&conv)
    .bind(rev)
    .execute(&e.owner)
    .await
    .unwrap();
    let rt = runtime_pool(&e.owner).await;
    let root = r::root(test).await;
    World {
        e,
        artifacts,
        conveyor,
        tenant: t,
        job_id,
        job_key,
        conv,
        msg,
        rt,
        root,
    }
}

/// The runner on the runtime pool with Redis off (so the web chat publish lands in the local hub the test
/// subscribes to; a test runs no Redis→hub bridge).
fn runner(
    w: &World,
) -> (
    Runner,
    tokio::sync::broadcast::Receiver<agent_api::conversations::hub::Frame>,
) {
    let mut st = w.e.state.clone();
    st.db = w.rt.clone();
    st.redis = None;
    let rx = st.events.subscribe();
    let scope = Scope::new(w.tenant, w.job_key.clone(), Env::Test).unwrap();
    let rn = Runner::new(w.root.scoped(&scope), st, Arc::new(DesignCache::default()))
        .unwrap()
        .with_consumer("image-test")
        .with_consume(r::fast());
    (rn, rx)
}

fn op_call(w: &World, step: &str, input: Value) -> OpCall {
    serde_json::from_value(json!({
        "call_id": call_id("CS-1", 0, step, 1),
        "case_id": "CS-1", "conversation_id": w.conv, "phase": 0, "step": step, "attempt": 1,
        "agent_role": "assistant", "operation": "image.generate", "variant": null,
        "input": input, "idempotency_key": format!("CS-1:0:{step}"), "env": Env::Test,
        "release_id": null, "draft_rev": null, "confirm_ref": w.msg, "initiator": "assistant@test",
        "identity_level": 0, "deadline_ms": 0
    }))
    .unwrap()
}

#[tokio::test]
async fn image_generate_stores_an_attachment_and_returns_metadata_only() {
    let w = world("image-generate-ok", Mode::Ok).await;
    let (rn, mut rx) = runner(&w);
    let res = rn
        .handle(&op_call(&w, "draw", json!({"prompt": PROMPT, "seed": 7})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Ok, "{res:?}");
    let out = res.output.as_ref().expect("the ok output");
    let att = &out["attachment"];
    let att_id = Uuid::parse_str(att["id"].as_str().expect("attachment id")).unwrap();
    assert_eq!(att["media_type"], json!("image/png"));
    assert_eq!(att["display_name"], json!("generated.png"));
    let msg_id = out["message_id"].as_str().expect("message id").to_string();
    assert_eq!(out["document"], json!(DOC.to_string()));
    assert_eq!(out["seed"], json!(7));
    assert_eq!(
        out["width"],
        json!(8),
        "the stored (re-encoded) image dimensions"
    );
    assert_eq!(out["height"], json!(8));
    assert_eq!(out["elapsed_ms"], json!(145.6));
    // The model's view never carries the image bytes, the passthrough base64 or the host's cuda detail.
    let rendered = serde_json::to_string(out).unwrap();
    assert!(!rendered.contains("image_b64"), "{rendered}");
    assert!(!rendered.contains("cuda"), "{rendered}");
    assert!(
        !rendered.contains(&base64::engine::general_purpose::STANDARD.encode(png())),
        "no image bytes in the operation output"
    );
    assert!(rendered.len() < 2000, "metadata only: {rendered}");
    // One action call and one document read, on the tenant's conveyor licence, no retry.
    let calls = w.conveyor.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    for c in &calls {
        assert_eq!(
            c.auth.as_deref(),
            Some(format!("Bearer {CONVEYOR_TOKEN}").as_str())
        );
        assert_eq!(c.tenant.as_deref(), Some(w.tenant.to_string().as_str()));
    }
    assert_eq!(calls[0].method, "POST");
    assert_eq!(
        calls[0].body,
        json!({"input": {"prompt": PROMPT, "seed": 7}})
    );
    assert_eq!(calls[1].method, "GET");
    assert_eq!(calls[1].path, format!("/api/documents/{DOC}/content"));
    // The attachment row (direction agent, created_by agent) is linked to the stored agent message.
    let row: (String, String, String, String, Option<String>) = sqlx::query_as(
        "SELECT direction, created_by, media_type, display_name, message_id::text \
           FROM conversation_attachment WHERE id = $1",
    )
    .bind(att_id)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "agent".into(),
            "agent".into(),
            "image/png".into(),
            "generated.png".into(),
            Some(msg_id.clone())
        )
    );
    let m: (String, String, String, String) = sqlx::query_as(
        "SELECT role, author, text, case_id FROM conversation_message WHERE message_id = $1",
    )
    .bind(Uuid::parse_str(&msg_id).unwrap())
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        m,
        ("agent".into(), "agent".into(), String::new(), "CS-1".into())
    );
    // artifact_service received the PNG on the tenant's minted agent licence (the fake pins it).
    let ups = w.artifacts.uploads();
    assert_eq!(ups.len(), 1);
    assert_eq!(ups[0].content_type, "image/png");
    assert_eq!(ups[0].visibility, "user");
    assert_eq!(ups[0].tags, format!("conversation_attachment,att:{att_id}"));
    assert!(ups[0].bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    assert_eq!(w.artifacts.bad_auth.load(Ordering::SeqCst), 0);
    // The customer-facing transcript read carries the attachment ref (what web chat history serves).
    let views = {
        let mut tx = conv_store::begin_job(&w.e.owner, w.tenant, w.job_id)
            .await
            .unwrap();
        let views = conv_store::last_views(&mut tx, &w.conv, 20).await.unwrap();
        tx.commit().await.unwrap();
        views
    };
    let view = views
        .iter()
        .map(|(v, _, _)| v)
        .find(|v| v.message_id.to_string() == msg_id)
        .expect("the image message in the transcript");
    assert_eq!(view.attachments.len(), 1);
    assert_eq!(view.attachments[0].id, att_id);
    // The web chat customer stream received the frame with the attachment ref (empty text).
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame is published")
        .expect("the hub is live");
    assert_eq!(frame.event, "webchat");
    assert_eq!(frame.conversation_id.as_deref(), Some(w.conv.as_str()));
    assert_eq!(frame.data["kind"], json!("text"));
    assert_eq!(frame.data["text"], json!(""));
    assert_eq!(
        frame.data["attachments"][0]["id"],
        json!(att_id.to_string())
    );
}

/// The real runner path preserves the conveyor's `Retry-After` on the runner `OpResult` (and its `op.result` wire):
/// a 503 `action-upstream-throttled` with `Retry-After: 5` reaches `OpResult.retry_after_s`; the same refusal
/// without the header leaves the field absent.
#[tokio::test]
async fn a_throttled_host_preserves_retry_after_on_the_runner_op_result() {
    let w = world("image-generate-retry-after", Mode::ThrottledRetryAfter).await;
    let (rn, _rx) = runner(&w);
    let res = rn
        .handle(&op_call(&w, "retry-after", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error, "{res:?}");
    assert_eq!(res.outcome_code.as_deref(), Some("image_throttled"));
    assert_eq!(res.retry_after_s, Some(5));
    let wire = serde_json::to_value(&res).unwrap();
    assert_eq!(wire["retry_after_s"], json!(5), "{wire}");

    let w2 = world("image-generate-retry-after-absent", Mode::Throttled).await;
    let (rn2, _rx2) = runner(&w2);
    let res2 = rn2
        .handle(&op_call(&w2, "no-header", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(res2.state, OpState::Error, "{res2:?}");
    assert_eq!(res2.outcome_code.as_deref(), Some("image_throttled"));
    assert_eq!(res2.retry_after_s, None);
    let wire2 = serde_json::to_value(&res2).unwrap();
    assert!(
        wire2.get("retry_after_s").is_none(),
        "no Retry-After header leaves the field absent: {wire2}"
    );
}

/// A one-phase procedure running the real `image.generate` built-in through the real orchestrator → runner path.
struct ImageProcedure;

impl ProcedureSource for ImageProcedure {
    fn plan(
        &self,
        _design: &RuntimeDesign,
        _req: &QualifiedRequest,
    ) -> Option<(Option<ProcedureRef>, Vec<Phase>)> {
        Some((
            None,
            vec![Phase {
                steps: vec![Step::op(
                    "draw",
                    "image.generate",
                    None,
                    json!({"prompt": PROMPT}),
                )],
            }],
        ))
    }
}

/// End-to-end through the real runner, orchestrator and interaction daemon: a throttled image.generate
/// (`503 action-upstream-throttled` + `Retry-After: 5`, mock conveyor) carries `retry_after_s: 5` in the published
/// `request.resolved` resolution, the stored `reply` case event, and the webchat `message` frame payload.
#[tokio::test]
async fn a_throttled_image_turn_carries_retry_after_to_resolution_and_webchat_frame() {
    let w = world("image-generate-retry-after-e2e", Mode::ThrottledRetryAfter).await;
    let scope = Scope::new(w.tenant, w.job_key.clone(), Env::Test).unwrap();
    let bus = w.root.scoped(&scope);
    let mut ps = bus.client().get_async_pubsub().await.unwrap();
    ps.subscribe(bus.streams.chat()).await.unwrap();
    let mut chat = ps.into_on_message();

    let (rn, _rx) = runner(&w);
    let orch = Orchestrator::new(
        bus.clone(),
        w.rt.clone(),
        w.e.state.design.clone(),
        Arc::new(DesignCache::default()),
        ImageProcedure,
    )
    .unwrap()
    .with_consumer("image-e2e-orchestrator")
    .with_consume(r::fast());

    let req: QualifiedRequest = serde_json::from_value(json!({
        "case_id": "CS-1",
        "conversation_id": w.conv,
        "area": "order-support",
        "context_space": "retail:order-support:returns",
        "request_type": "return",
        "slots": {},
        "customer_id": "C-1",
        "identity_level": 0,
        "message_id": w.msg,
    }))
    .unwrap();
    orch.on_qualified(
        Envelope::new(&req.topic(REQUEST_QUALIFIED), "drain", &req.case_id, &req).unwrap(),
    )
    .await
    .unwrap();
    let op_calls = r::wait_entries(&bus, &bus.streams.op(), 1, |e| {
        e.event() == Some("op.call") && e.correlation_id == "CS-1"
    })
    .await;
    let call: OpCall = op_calls[0].payload_as().unwrap();
    assert_eq!(call.operation, "image.generate");

    // Real runner produces the op.result with the preserved Retry-After; deliver it to the real orchestrator.
    let res = rn.handle(&call).await.unwrap();
    assert_eq!(res.outcome_code.as_deref(), Some("image_throttled"));
    assert_eq!(res.retry_after_s, Some(5));
    let op_result = Envelope::new("op.result", "runner", &call.case_id, &res).unwrap();
    orch.on_result(op_result).await.unwrap();

    let resolved = r::wait_entries(&bus, &bus.streams.customer(&req.area), 1, |e| {
        e.event() == Some(REQUEST_RESOLVED) && e.correlation_id == "CS-1"
    })
    .await;
    let resolved_env = &resolved[0];
    let resolution: Resolution = resolved_env.payload_as().unwrap();
    assert_eq!(resolution.outcome, CaseOutcome::Failed, "{resolution:?}");
    assert_eq!(resolution.code.as_deref(), Some("image_throttled"));
    assert_eq!(resolution.retry_after_s, Some(5), "{resolution:?}");

    // Real interaction daemon writes the reply and publishes the webchat `message` frame.
    let daemon = Interaction::new(w.rt.clone(), w.e.state.design.clone(), bus.clone()).unwrap();
    let delivery = daemon.handle(resolved_env).await.unwrap().unwrap();
    assert!(matches!(delivery, Delivery::Replied { .. }), "{delivery:?}");
    let frame = tokio::time::timeout(Duration::from_secs(5), chat.next())
        .await
        .expect("a webchat frame arrives")
        .expect("the pubsub stream is live");
    let text: String = frame.get_payload().unwrap();
    let frame: ChatFrame = serde_json::from_str(&text).unwrap();
    assert_eq!(frame.event, "message");
    assert_eq!(
        frame.data["retry_after_s"],
        json!(5),
        "the webchat frame payload carries Retry-After: {frame:?}"
    );
    let reply_body: Value = sqlx::query_scalar(
        "SELECT body FROM case_event WHERE case_id = 'CS-1' AND kind = 'reply' ORDER BY seq DESC LIMIT 1",
    )
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(reply_body["retry_after_s"], json!(5), "{reply_body}");
    let reply_text: String = sqlx::query_scalar(
        "SELECT text FROM conversation_message WHERE conversation_id = $1 AND role = 'agent' AND author = 'agent' \
          ORDER BY at_ms DESC LIMIT 1",
    )
    .bind(&w.conv)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert!(!reply_text.trim().is_empty());
}

#[tokio::test]
async fn a_throttled_host_is_a_clear_retryable_refusal_and_stores_nothing() {
    let w = world("image-generate-throttled", Mode::Throttled).await;
    let (rn, mut rx) = runner(&w);
    let res = rn
        .handle(&op_call(&w, "draw", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error, "{res:?}");
    assert_eq!(res.outcome_code.as_deref(), Some("image_throttled"));
    assert!(!res.retryable, "no automatic retry of a throttled render");
    assert_eq!(res.output, None);
    assert_eq!(
        w.conveyor.calls.lock().unwrap().len(),
        1,
        "one request, no retry"
    );
    assert!(w.artifacts.uploads().is_empty());
    let attachments: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_attachment")
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(attachments, 0);
    let messages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_message WHERE role = 'agent'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(messages, 0);
    let detail: Option<String> =
        sqlx::query_scalar("SELECT detail FROM operation_call WHERE operation = 'image.generate'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    let detail = detail.expect("the refusal detail");
    assert!(
        detail.contains("try again"),
        "a clear retryable message: {detail}"
    );
    assert!(
        rx.try_recv().is_err(),
        "nothing is published for a refused render"
    );
}

#[tokio::test]
async fn bad_input_is_refused_before_any_conveyor_call() {
    let w = world("image-generate-input", Mode::Ok).await;
    let (rn, _rx) = runner(&w);
    let too_long = "a".repeat(4001);
    let res = rn
        .handle(&op_call(&w, "long", json!({"prompt": too_long})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error);
    assert_eq!(res.outcome_code.as_deref(), Some("invalid_input"));
    let res = rn
        .handle(&op_call(&w, "seed", json!({"prompt": PROMPT, "seed": -3})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error);
    assert_eq!(res.outcome_code.as_deref(), Some("invalid_input"));
    let res = rn
        .handle(&op_call(&w, "empty", json!({"prompt": "   "})))
        .await
        .unwrap();
    assert_eq!(res.outcome_code.as_deref(), Some("invalid_input"));
    assert!(
        w.conveyor.calls.lock().unwrap().is_empty(),
        "no conveyor call for invalid input"
    );
    assert!(w.artifacts.uploads().is_empty());
    // Invalid input never consumes the conversation's image budget.
    let ok = rn
        .handle(&op_call(&w, "valid", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(ok.state, OpState::Ok, "{ok:?}");
}

/// The per-conversation rate cap: three renders per 5-minute window; the fourth is refused `image_rate_limited`
/// without a conveyor request, an artifact upload or a message.
#[tokio::test]
async fn a_conversation_is_capped_at_three_images_per_window() {
    let w = world("image-generate-rate", Mode::Ok).await;
    let (rn, _rx) = runner(&w);
    for step in ["one", "two", "three"] {
        let res = rn
            .handle(&op_call(&w, step, json!({"prompt": PROMPT})))
            .await
            .unwrap();
        assert_eq!(res.state, OpState::Ok, "{step}: {res:?}");
    }
    assert_eq!(
        w.conveyor.calls.lock().unwrap().len(),
        6,
        "three renders = three action calls and three document reads"
    );
    let res = rn
        .handle(&op_call(&w, "four", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error, "{res:?}");
    assert_eq!(res.outcome_code.as_deref(), Some("image_rate_limited"));
    assert!(!res.retryable, "the rate cap is never auto-retried");
    assert_eq!(res.output, None);
    assert_eq!(
        w.conveyor.calls.lock().unwrap().len(),
        6,
        "the capped call makes no conveyor request"
    );
    assert_eq!(w.artifacts.uploads().len(), 3);
    let messages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_message WHERE role = 'agent'")
            .fetch_one(&w.e.owner)
            .await
            .unwrap();
    assert_eq!(messages, 3);
    let detail: Option<String> = sqlx::query_scalar(
        "SELECT detail FROM operation_call WHERE operation = 'image.generate' \
          AND outcome_code = 'image_rate_limited'",
    )
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    let detail = detail.expect("the rate-cap detail");
    assert!(
        detail.contains("at most 3 images") && detail.contains("try again"),
        "a documented cap with a retryable message: {detail}"
    );
}

/// Failed renders do not consume the conversation's image budget: three throttled host answers (and three
/// unavailable answers) leave the budget untouched, so the next request renders; only successful renders count and
/// still cap at three per window.
#[tokio::test]
async fn failed_and_throttled_renders_do_not_consume_the_image_budget() {
    let w = world("image-generate-failed-budget", Mode::Throttled).await;
    let (rn, _rx) = runner(&w);
    for step in ["throttled-1", "throttled-2", "throttled-3"] {
        let res = rn
            .handle(&op_call(&w, step, json!({"prompt": PROMPT})))
            .await
            .unwrap();
        assert_eq!(res.state, OpState::Error, "{step}: {res:?}");
        assert_eq!(res.outcome_code.as_deref(), Some("image_throttled"));
    }
    *w.conveyor.mode.lock().unwrap() = Mode::Unavailable;
    for step in ["unavailable-1", "unavailable-2", "unavailable-3"] {
        let res = rn
            .handle(&op_call(&w, step, json!({"prompt": PROMPT})))
            .await
            .unwrap();
        assert_eq!(res.state, OpState::Error, "{step}: {res:?}");
        assert_eq!(res.outcome_code.as_deref(), Some("image_unavailable"));
    }
    assert!(
        w.artifacts.uploads().is_empty(),
        "no failed render stored anything"
    );
    // The host recovers: after six failed calls the next render is still allowed (no budget was consumed).
    *w.conveyor.mode.lock().unwrap() = Mode::Ok;
    for step in ["ok-1", "ok-2", "ok-3"] {
        let res = rn
            .handle(&op_call(&w, step, json!({"prompt": PROMPT})))
            .await
            .unwrap();
        assert_eq!(res.state, OpState::Ok, "{step}: {res:?}");
    }
    // Successful renders still cap at three per window.
    let res = rn
        .handle(&op_call(&w, "ok-4", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error, "{res:?}");
    assert_eq!(res.outcome_code.as_deref(), Some("image_rate_limited"));
    assert!(!res.retryable);
    assert_eq!(w.artifacts.uploads().len(), 3);
}

/// A render whose postcondition is false still consumes the budget: step 10b records `state = 'ok'` with
/// `outcome_code = 'postcondition_failed'` after the attachment, message and transaction commit, so the image was
/// rendered and stored. Three such calls must cap a fourth, not let a false postcondition bypass the cap.
#[tokio::test]
async fn postcondition_failed_renders_still_consume_the_image_budget() {
    let w = world("image-generate-postcondition-budget", Mode::Ok).await;
    let (rn, _rx) = runner(&w);
    let never_holds = |step: &str| Condition {
        id: "never_holds".into(),
        fact: format!("steps.{step}.out.attachment"),
        op: CondOp::Absent,
        value: None,
    };
    for step in ["dc-1", "dc-2", "dc-3"] {
        let mut call = op_call(&w, step, json!({"prompt": PROMPT}));
        call.postconditions = vec![never_holds(step)];
        let res = rn.handle(&call).await.unwrap();
        assert_eq!(res.state, OpState::Ok, "{step}: {res:?}");
        assert_eq!(res.outcome_code.as_deref(), Some("postcondition_failed"));
        assert!(
            res.output.is_some(),
            "{step}: the render output is still stored"
        );
    }
    assert_eq!(
        w.artifacts.uploads().len(),
        3,
        "three images were rendered and stored"
    );
    // The three rendered-and-stored calls consumed the budget even though each ended postcondition_failed.
    let res = rn
        .handle(&op_call(&w, "dc-4", json!({"prompt": PROMPT})))
        .await
        .unwrap();
    assert_eq!(res.state, OpState::Error, "{res:?}");
    assert_eq!(res.outcome_code.as_deref(), Some("image_rate_limited"));
    assert!(!res.retryable);
    assert_eq!(w.artifacts.uploads().len(), 3);
}

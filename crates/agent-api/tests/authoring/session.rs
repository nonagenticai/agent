//! Slice S1 tests: ja-scope.1, ja-doubt.1, ja-doubt.2.
//!
//! Real Postgres through the shared harness, real routes through `common::send`. The only fake is
//! the external OpenAI-compatible HTTP boundary on 127.0.0.1: a tenant `generator` provider bound
//! via the ordinary provider routes. The fake answers the authoring engine from a scripted queue
//! (recognised by the engine's source-language rule in its system prompt) and answers any other
//! caller (e.g. S3's `classify` LLM call through the same tenant `generator` binding) with a
//! shaped classification candidate answer, so the tool call is exercised end-to-end.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use agent_api::authoring::engine::SOURCE_LANGUAGE_RULE;
use agent_api::connectors::transport::Transport;
use agent_api::netguard::Policy;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common;

/// The provider keyring environment (the provider secret is sealed with `p1`).
fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "PROVIDER_SECRET_KEYS".to_string(),
        format!(r#"{{"p1":"{key}"}}"#),
    );
    vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
}

/// A candidate answer shaped like S3's classification contract (and drawn from the real platform
/// fixture: industry `retail`, department `customer_service`, axis `order_type` = `discrete`).
fn candidate_answer() -> Value {
    json!({
        "candidates": [{
            "industry": "retail",
            "department": "customer_service",
            "layer_keys": ["industry/retail", "industry_dept/retail/customer_service"],
            "axis_values": [{
                "axis": "order_type",
                "value": "discrete",
                "why": "sells physical goods"
            }],
            "evidence": [
                {
                    "kind": "passage",
                    "quote": "refunds take five business days",
                    "source": "handbook.pdf"
                },
                {"kind": "layer_key", "quote": "industry/retail"}
            ],
            "confidence": 0.86
        }]
    })
}

struct Fake {
    /// Scripted authoring-engine answers, in call order.
    engine: Mutex<VecDeque<Value>>,
    /// Scripted answers for other callers (S3 classification on the same tenant binding).
    classify: Mutex<VecDeque<Value>>,
    /// Every `/chat/completions` request body received, for context assertions.
    seen: Mutex<Vec<Value>>,
}

async fn completions(State(f): State<Arc<Fake>>, Json(body): Json<Value>) -> Json<Value> {
    f.seen.lock().unwrap().push(body.clone());
    let system = body["messages"][0]["content"].as_str().unwrap_or_default();
    let content = if system.contains(SOURCE_LANGUAGE_RULE) {
        f.engine.lock().unwrap().pop_front().unwrap_or_else(
            || json!({"reply": "", "tool_calls": [], "questions": [], "complete": false}),
        )
    } else {
        f.classify
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(candidate_answer)
    };
    Json(json!({
        "choices": [{
            "message": {"role": "assistant", "content": content.to_string()},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 120, "completion_tokens": 30},
    }))
}

async fn fake(engine: Vec<Value>, classify: Vec<Value>) -> (String, Arc<Fake>) {
    let f = Arc::new(Fake {
        engine: Mutex::new(engine.into()),
        classify: Mutex::new(classify.into()),
        seen: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}/v1"), f)
}

struct World {
    e: common::TestEnv,
    app: Router,
    tenant: Uuid,
    admin: String,
    fake: Arc<Fake>,
}

/// A tenant with a tenant_admin, a scripted fake generator provider bound to the `generator` use,
/// and the API rebuilt with the test-only loopback netguard policy.
async fn world(engine: Vec<Value>, classify: Vec<Value>) -> World {
    let (url, fake) = fake(engine, classify).await;
    let e = common::env_with(with_keys).await;
    let tenant = Uuid::new_v4();
    common::insert_tenant(&e.owner, tenant, "Authoring Test").await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    common::insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = common::person(&sub, &[]);
    // One real business-model axis/value so S3's sanitise keeps the scripted axis hit.
    sqlx::query(
        "INSERT INTO axis (key, label, description, cardinality, object, milestone) \
         VALUES ('order_type', 'Order type', '', 'one', 'Order', 'M1') ON CONFLICT (key) DO NOTHING",
    )
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO axis_value (axis, key, label, added_by) \
         VALUES ('order_type', 'discrete', 'Discrete', 'test') ON CONFLICT (axis, key) DO NOTHING",
    )
    .execute(&e.owner)
    .await
    .unwrap();

    let mut st = e.state.clone();
    let mut cfg = (*st.cfg).clone();
    cfg.connector_policy.allow_loopback = true;
    st.cfg = Arc::new(cfg);
    st.connectors = Transport::new(Policy {
        allow_loopback: true,
        private_targets: vec![],
    });
    let app = agent_api::router(st);

    let (s, p) = common::send(
        &app,
        common::json(
            "POST",
            "/api/providers",
            Some(&admin),
            json!({
                "name": "Fake Gen",
                "kind": "openai",
                "base_url": url,
                "models": ["gpt-authoring"],
                "secret": "sk-good-1",
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create provider: {p}");
    let pid = p["id"].as_str().expect("provider id").to_string();
    let (s, b) = common::send(
        &app,
        common::json(
            "PUT",
            "/api/providers/uses/generator",
            Some(&admin),
            json!({"provider_id": pid, "model": "gpt-authoring"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "bind generator use: {b}");

    World {
        e,
        app,
        tenant,
        admin,
        fake,
    }
}

impl World {
    async fn create_session(&self, title: &str, scope: &str) -> String {
        let (s, b) = common::send(
            &self.app,
            common::json(
                "POST",
                "/api/authoring/sessions",
                Some(&self.admin),
                json!({"title": title, "scope": scope}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create session: {b}");
        assert_eq!(b["title"], json!(title));
        assert_eq!(b["scope"], json!(scope));
        b["id"].as_str().expect("session id").to_string()
    }

    async fn send_message(
        &self,
        session_id: &str,
        text: &str,
        attachments: Vec<Uuid>,
    ) -> (StatusCode, Value) {
        common::send(
            &self.app,
            common::json(
                "POST",
                &format!("/api/authoring/sessions/{session_id}/messages"),
                Some(&self.admin),
                json!({"text": text, "attachments": attachments, "stream": false}),
            ),
        )
        .await
    }

    /// Insert a stored artifact row directly (the upload route is S2's; here we seed stored
    /// passages as the DB holds them).
    async fn insert_artifact(
        &self,
        session_id: &str,
        file_name: &str,
        ext: &str,
        passages: Value,
    ) -> Uuid {
        let sid: Uuid = session_id.parse().expect("session id");
        sqlx::query_scalar(
            "INSERT INTO authoring_artifact \
             (tenant_id, session_id, file_name, ext, bytes, state, passages) \
             VALUES ($1, $2, $3, $4, 1024, 'stored', $5) RETURNING id",
        )
        .bind(self.tenant)
        .bind(sid)
        .bind(file_name)
        .bind(ext)
        .bind(passages)
        .fetch_one(&self.e.owner)
        .await
        .expect("insert authoring_artifact")
    }
}

/// ja-scope.1: a tenant with `unassigned` industry and no jobs describes its business and has two
/// stored documents; the assistant runs the classify_industry tool (S3 over the same tenant
/// generator binding), receives ranked candidates with layer keys / axis values / evidence quote,
/// considers the artifacts, and writes nothing to job configuration (`job_target` stays empty).
#[tokio::test]
async fn ja_scope_1_ranked_candidates_with_evidence_and_no_write() {
    // Engine round 1: ask for classification and artifact summaries. Round 2: final answer wording
    // the ranked candidates (also echoed by the fake classification answer below).
    let engine = vec![
        json!({
            "reply": "",
            "tool_calls": [
                {"tool": "classify_industry", "args": {}},
                {"tool": "read_artifacts", "args": {}}
            ],
            "questions": [],
            "complete": false
        }),
        json!({
            "reply": "Ranked candidates: 1) retail / customer_service — layer keys \
                      industry/retail, industry_dept/retail/customer_service; axis \
                      order_type=discrete; evidence \"refunds take five business days\".",
            "tool_calls": [],
            "questions": [],
            "complete": false
        }),
    ];
    let classify = vec![candidate_answer()];
    let w = world(engine, classify).await;

    // The tenant starts unassigned and with no jobs.
    let industry: String = sqlx::query_scalar("SELECT industry FROM tenants WHERE id = $1")
        .bind(w.tenant)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(industry, "unassigned");

    let id = w.create_session("Describe the business", "create").await;
    let a1 = w
        .insert_artifact(
            &id,
            "handbook.pdf",
            "pdf",
            json!([
                {"text": "refunds take five business days"},
                {"text": "where is my parcel"}
            ]),
        )
        .await;
    let a2 = w
        .insert_artifact(
            &id,
            "catalogue.docx",
            "docx",
            json!([{"text": "We sell outdoor clothing online to consumers."}]),
        )
        .await;

    let (s, b) = w
        .send_message(
            &id,
            "We sell outdoor clothing online and need an agent for customer questions.",
            vec![a1, a2],
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let turn = &b["turn"];
    let view = &b["session"];
    assert_eq!(turn["role"], json!("assistant"));
    let text = turn["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("retail") && text.contains("customer_service"),
        "reply names the candidate: {text}"
    );
    assert!(
        text.contains("layer_keys") || text.contains("industry/retail"),
        "reply carries layer keys: {text}"
    );
    let calls = turn["tool_calls"].as_array().expect("tool_calls array");
    let classify_call = calls
        .iter()
        .find(|c| c["tool"] == json!("classify_industry"))
        .expect("classify_industry tool record");
    // S3's classify runs against the same fake tenant binding; it returns candidates with evidence.
    assert_eq!(
        classify_call["status"],
        json!("ok"),
        "classify tool should succeed with the scripted candidate answer: {classify_call}"
    );
    let classify_note = classify_call["note"].as_str().unwrap_or_default();
    assert!(
        classify_note.contains("industry_dept/retail/customer_service")
            && classify_note.contains("order_type")
            && classify_note.contains("refunds take five business days"),
        "classify result carries candidates with layer keys, axis values and evidence quote: {classify_note}"
    );
    let artifacts_call = calls
        .iter()
        .find(|c| c["tool"] == json!("read_artifacts"))
        .expect("read_artifacts tool record");
    assert_eq!(artifacts_call["status"], json!("ok"));
    assert!(
        artifacts_call["note"]
            .as_str()
            .unwrap_or_default()
            .contains("handbook.pdf"),
        "artifact summary names the stored file: {artifacts_call}"
    );

    // The engine's model request carried the stored artifact passage as untrusted documents data.
    let seen = w.fake.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|req| {
            let msg = req["messages"].to_string();
            msg.contains("UNTRUSTED DOCUMENTS")
                && msg.contains("refunds take five business days")
                && msg.contains("handbook.pdf")
        }),
        "the authoring request includes stored artifact passages and file names"
    );

    // Session view reports the artifacts and the assistant turn.
    assert_eq!(view["artifacts"].as_array().map(|a| a.len()), Some(2));
    assert_eq!(view["turns"].as_array().map(|t| t.len()), Some(2));
    assert_eq!(view["complete"], json!(true));

    // Metering: one authoring usage_event per engine round, tokens summed on the assistant turn,
    // and the provider snapshot recorded on the session on the first turn.
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM usage_event WHERE tenant_id = $1 AND source = 'authoring'",
    )
    .bind(w.tenant)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert!(events >= 2, "usage_events for the turn: {events}");
    // Every successful model call the fake served is metered against this session's conversation:
    // the two engine rounds plus the one classify call the classify_industry tool made.
    let served = w.fake.seen.lock().unwrap().len();
    assert_eq!(served, 3, "two engine rounds plus one classify call");
    let session_metered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM usage_event \
          WHERE tenant_id = $1 AND source = 'authoring' \
            AND conversation_id = $2 AND job_id IS NULL",
    )
    .bind(w.tenant)
    .bind(&id)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(
        session_metered, served as i64,
        "every successful model call (engine rounds + classify) is metered, job-less, \
         on the session conversation"
    );
    assert_eq!(events, served as i64, "no other authoring usage rows exist");
    assert_eq!(turn["tokens_in"], json!(240));
    assert_eq!(turn["tokens_out"], json!(60));
    assert_eq!(turn["model"], json!("gpt-authoring"));
    assert_eq!(turn["funding"], json!("tenant_byo"));
    assert_eq!(view["session"]["provider"]["model"], json!("gpt-authoring"));

    // Nothing was written to job configuration.
    let targets: i64 = sqlx::query_scalar("SELECT count(*) FROM job_target WHERE tenant_id = $1")
        .bind(w.tenant)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(targets, 0, "the assistant never writes job_target");
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE tenant_id = $1")
        .bind(w.tenant)
        .fetch_one(&w.e.owner)
        .await
        .unwrap();
    assert_eq!(jobs, 0, "no job was created");
}

/// ja-doubt.1: the model raises a blocking question about the department, drafts a proposal through
/// `draft_job_proposal`, and claims `complete`. The question is stored `asked` + blocking, the
/// session view is not complete, the proposal names the open question (and no waived ones), and the
/// reply names the open question and says the configuration is not complete.
#[tokio::test]
async fn ja_doubt_1_blocking_question_prevents_complete() {
    let engine = vec![
        json!({
            "reply": "",
            "tool_calls": [{"tool": "draft_job_proposal", "args": {}}],
            "questions": [{
                "field": "department",
                "prompt": "Which department handles refunds?",
                "blocking": true
            }],
            "complete": false
        }),
        json!({
            "reply": "Here is the finished configuration.",
            "tool_calls": [],
            "questions": [],
            "complete": true
        }),
    ];
    // draft_job_proposal runs S3's classify through the same tenant binding: one candidate answer.
    let w = world(engine, vec![candidate_answer()]).await;
    let id = w.create_session("Doubt", "create").await;
    let (s, b) = w
        .send_message(&id, "give me the finished configuration", vec![])
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let view = &b["session"];
    assert_eq!(view["complete"], json!(false), "{view}");
    let open = view["open_question_ids"]
        .as_array()
        .expect("open_question_ids");
    assert_eq!(open.len(), 1, "{view}");
    let qid = open[0].as_str().expect("question id");
    let question = view["questions"]
        .as_array()
        .expect("questions")
        .iter()
        .find(|q| q["id"].as_str() == Some(qid))
        .expect("question in view");
    assert_eq!(question["state"], json!("asked"));
    assert_eq!(question["blocking"], json!(true));
    assert_eq!(question["field"], json!("department"));
    assert_eq!(
        question["prompt"],
        json!("Which department handles refunds?")
    );

    // A proposal exists in the session and carries the still-open blocking question id (derived
    // fresh from authoring_question), with no waived question.
    let proposals = view["proposals"].as_array().expect("proposals array");
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    let proposal = &proposals[0];
    assert_eq!(proposal["kind"], json!("create_job"), "{proposal}");
    assert_eq!(proposal["state"], json!("open"), "{proposal}");
    assert_eq!(
        proposal["open_question_ids"],
        json!([qid]),
        "the proposal names the open blocking question: {proposal}"
    );
    assert_eq!(
        proposal["waived_question_ids"],
        json!([]),
        "nothing was waived: {proposal}"
    );
    let calls = b["turn"]["tool_calls"]
        .as_array()
        .expect("tool_calls array");
    let draft = calls
        .iter()
        .find(|c| c["tool"] == json!("draft_job_proposal"))
        .expect("draft_job_proposal tool record");
    assert_eq!(draft["status"], json!("ok"), "{draft}");

    // The authoring_question row is persisted as asked + blocking.
    let row: (String, bool) = sqlx::query_as(
        "SELECT state, blocking FROM authoring_question \
          WHERE tenant_id = $1 AND session_id = $2 AND id = $3",
    )
    .bind(w.tenant)
    .bind(id.parse::<Uuid>().unwrap())
    .bind(qid.parse::<Uuid>().unwrap())
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(row, ("asked".to_string(), true));

    let text = b["turn"]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("Which department handles refunds?"),
        "reply names the open question: {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("not complete"),
        "reply refuses to present as complete: {text}"
    );
}

/// ja-doubt.2: with a proposal in the session, waiving a blocking question records state `waived`;
/// the session view and the proposal's freshly derived `waived_question_ids` name it, the proposal
/// has no open questions left, and the session becomes complete.
#[tokio::test]
async fn ja_doubt_2_waive_is_recorded() {
    let engine = vec![
        json!({
            "reply": "",
            "tool_calls": [{"tool": "draft_job_proposal", "args": {}}],
            "questions": [{
                "field": "department",
                "prompt": "Which department handles refunds?",
                "blocking": true
            }],
            "complete": false
        }),
        json!({
            "reply": "I need one answer before finishing.",
            "tool_calls": [],
            "questions": [],
            "complete": true
        }),
    ];
    // draft_job_proposal runs S3's classify through the same tenant binding: one candidate answer.
    let w = world(engine, vec![candidate_answer()]).await;
    let id = w.create_session("Waive", "create").await;
    let (s, b) = w.send_message(&id, "make the configuration", vec![]).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let qid = b["session"]["open_question_ids"][0]
        .as_str()
        .expect("open question id")
        .to_string();
    assert_eq!(b["session"]["complete"], json!(false), "{b}");
    let proposals = b["session"]["proposals"]
        .as_array()
        .expect("proposals array");
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    assert_eq!(
        proposals[0]["open_question_ids"],
        json!([qid.as_str()]),
        "the proposal names the open blocking question: {}",
        proposals[0]
    );
    assert_eq!(
        proposals[0]["waived_question_ids"],
        json!([]),
        "nothing is waived yet: {}",
        proposals[0]
    );

    // The questions list route returns the open question.
    let (s, qs) = common::send(
        &w.app,
        common::get(
            &format!("/api/authoring/sessions/{id}/questions"),
            Some(&w.admin),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{qs}");
    let listed = qs["questions"]
        .as_array()
        .expect("questions array")
        .iter()
        .find(|q| q["id"].as_str() == Some(qid.as_str()))
        .expect("question listed");
    assert_eq!(listed["state"], json!("asked"));

    // Waive it (not an answer): recorded as waived, never dropped.
    let (s, b) = common::send(
        &w.app,
        common::json(
            "POST",
            &format!("/api/authoring/sessions/{id}/questions/{qid}/answer"),
            Some(&w.admin),
            json!({"waive": true}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["question"]["id"].as_str(), Some(qid.as_str()));
    assert_eq!(b["question"]["state"], json!("waived"));
    assert!(b["question"]["answer"].is_null(), "{b}");

    let row: (String, Option<String>) = sqlx::query_as(
        "SELECT state, answer FROM authoring_question \
          WHERE tenant_id = $1 AND session_id = $2 AND id = $3",
    )
    .bind(w.tenant)
    .bind(id.parse::<Uuid>().unwrap())
    .bind(qid.parse::<Uuid>().unwrap())
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert_eq!(row, ("waived".to_string(), None));

    // Reading the session back: the waived id is named on the session and on the proposal (derived
    // fresh from the question rows), the proposal has no open questions left, and the session is
    // complete.
    let (s, view) = common::send(
        &w.app,
        common::get(&format!("/api/authoring/sessions/{id}"), Some(&w.admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{view}");
    assert_eq!(view["complete"], json!(true), "{view}");
    assert_eq!(view["open_question_ids"], json!([]));
    let waived = view["waived_question_ids"]
        .as_array()
        .expect("waived_question_ids");
    assert!(
        waived.iter().any(|v| v.as_str() == Some(qid.as_str())),
        "waived question is named: {waived:?}"
    );
    let proposals = view["proposals"].as_array().expect("proposals array");
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    let proposal = &proposals[0];
    assert_eq!(
        proposal["open_question_ids"],
        json!([]),
        "no blocking question remains open on the proposal: {proposal}"
    );
    let proposal_waived = proposal["waived_question_ids"]
        .as_array()
        .expect("proposal waived_question_ids");
    assert!(
        proposal_waived
            .iter()
            .any(|v| v.as_str() == Some(qid.as_str())),
        "the proposal names the waived question: {proposal}"
    );
}

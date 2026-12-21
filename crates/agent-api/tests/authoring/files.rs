//! Slice S2 tests: ja-files.1, ja-files.2 (DESIGN.md §6).
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_api::connectors::transport::Transport;
use agent_api::netguard::Policy;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{Value, json};
use uuid::Uuid;

use agent_api::knowledge::coverage;
use agent_api::providers::llm::{INTERNAL_PROVIDER_ID, tenant_level_project_id};

use crate::common;
use crate::common::strata_fake::{self, lock};
use crate::common::{insert_tenant, insert_user, person, send};

const BOUNDARY: &str = "ja-files-boundary-1";

type Field<'a> = (&'a str, Option<&'a str>, Vec<u8>);

fn form(fields: &[Field<'_>]) -> Vec<u8> {
    let mut b = Vec::new();
    for (name, file, data) in fields {
        b.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        match file {
            Some(f) => b.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\
                     Content-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            ),
            None => b.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            ),
        }
        b.extend_from_slice(data);
        b.extend_from_slice(b"\r\n");
    }
    b.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    b
}

fn file<'a>(name: &'a str, data: &[u8]) -> Field<'a> {
    ("file", Some(name), data.to_vec())
}

fn upload_req(uri: &str, token: &str, fields: &[Field<'_>]) -> Request<Body> {
    Request::post(uri)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(form(fields)))
        .unwrap()
}

async fn insert_session(
    e: &common::TestEnv,
    tenant: Uuid,
    created_by: &str,
    leaf_store_id: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO authoring_session (tenant_id, id, created_by, title, scope, leaf_store_id) \
         VALUES ($1, $2, $3, 'files', 'create', $4)",
    )
    .bind(tenant)
    .bind(id)
    .bind(created_by)
    .bind(leaf_store_id)
    .execute(&e.owner)
    .await
    .unwrap();
    id
}

/// A `knowledge_store` leaf of `tenant` (bound when `strata_store_id` is set); its id.
async fn insert_leaf(
    e: &common::TestEnv,
    tenant: Uuid,
    key: &str,
    strata_store_id: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, parent_id, kind, strata_store_id, region, \
                                     updated_by) \
         VALUES ($1, $2, $3, $3, NULL, 'leaf', $4, 'eu', 'test')",
    )
    .bind(tenant)
    .bind(id)
    .bind(key)
    .bind(strata_store_id)
    .execute(&e.owner)
    .await
    .unwrap();
    id
}

/// The provider keyring environment (the provider secret is sealed with `p1`).
fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "PROVIDER_SECRET_KEYS".to_string(),
        format!(r#"{{"p1":"{key}"}}"#),
    );
    vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
}

struct LlmFake {
    calls: AtomicUsize,
    bodies: std::sync::Mutex<Vec<Value>>,
    headers: std::sync::Mutex<Vec<HashMap<String, String>>>,
}

impl LlmFake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            bodies: std::sync::Mutex::new(Vec::new()),
            headers: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    fn request_headers(&self) -> Vec<HashMap<String, String>> {
        self.headers.lock().unwrap().clone()
    }
}

async fn llm_chat(
    State(f): State<Arc<LlmFake>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    f.calls.fetch_add(1, Ordering::SeqCst);
    f.bodies.lock().unwrap().push(body);
    f.headers.lock().unwrap().push(
        headers
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_ascii_lowercase(), v.to_string()))
            })
            .collect(),
    );
    let content = json!({
        "reply": "ok", "tool_calls": [], "questions": [], "complete": false
    })
    .to_string();
    Json(json!({
        "choices": [{"message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 50, "completion_tokens": 10},
    }))
}

async fn llm_models() -> Json<Value> {
    Json(json!({"data": [{"id": "gpt-4.1"}]}))
}

/// ja-files.1: a .pptx chat upload is accepted, creates a strata_ingest job for the session's leaf
/// store (fake strata captures the multipart POST), and the existing 7-type knowledge upload route
/// still refuses .pptx with 415 `unsupported_type`.
#[tokio::test]
async fn ja_files_1_pptx_accepted_chat_and_existing_route_still_refuses() {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| fake.env(&[tenant], v)).await;
    insert_tenant(&e.owner, tenant, &format!("Files 1 {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);

    let strata_store_id = Uuid::new_v4();
    let store_id = insert_leaf(&e, tenant, "authoring_files", Some(strata_store_id)).await;
    let session_id = insert_session(&e, tenant, &sub, Some(store_id)).await;

    let req = upload_req(
        &format!("/api/authoring/sessions/{session_id}/attachments"),
        &admin,
        &[file("deck.pptx", b"PK\x03\x04fake deck")],
    );
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let arts = b["artifacts"].as_array().expect("artifacts array");
    assert_eq!(arts.len(), 1, "{b}");
    let a = &arts[0];
    assert_eq!(a["file_name"], json!("deck.pptx"));
    assert_eq!(a["ext"], json!("pptx"));
    assert_eq!(a["state"], json!("ingesting"));
    assert_eq!(a["leaf_store_id"], json!(store_id));
    let job_id = a["strata_ingest_job_id"]
        .as_str()
        .expect("strata ingest job id set")
        .to_string();
    assert!(Uuid::parse_str(&job_id).is_ok(), "{job_id}");
    let artifact_id: Uuid = a["id"].as_str().unwrap().parse().unwrap();

    // the row was persisted as ingesting with the ingest job id
    let (state, db_job, db_leaf): (String, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT state, strata_ingest_job_id, leaf_store_id FROM authoring_artifact \
          WHERE session_id = $1 AND id = $2",
    )
    .bind(session_id)
    .bind(artifact_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state, "ingesting");
    assert_eq!(db_job.unwrap().to_string(), job_id);
    assert_eq!(db_leaf, Some(store_id));

    // the fake strata_ingest captured exactly one multipart POST /api/ingest/jobs: fake store id,
    // authoring_artifact source id, language options and one file part
    let calls: Vec<_> = fake
        .ingest_requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == "/api/ingest/jobs")
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0]
            .content_type
            .as_deref()
            .unwrap_or_default()
            .starts_with("multipart/form-data"),
        "{:?}",
        calls[0].content_type
    );
    let parts = {
        let g = lock(&fake.ingest);
        g.forms
            .iter()
            .find(|(t, _)| *t == tenant)
            .map(|(_, p)| p.clone())
            .expect("recorded multipart form")
    };
    let field = |n: &str| {
        parts
            .iter()
            .find(|p| p.name == n && p.file_name.is_none())
            .map(|p| p.value.clone())
    };
    let sid_str = strata_store_id.to_string();
    assert_eq!(field("store_id").as_deref(), Some(sid_str.as_str()));
    assert_eq!(
        field("source_id"),
        Some(format!("authoring_artifact:{artifact_id}"))
    );
    let options: Value =
        serde_json::from_str(&field("options").expect("options field sent")).unwrap();
    assert_eq!(options["language"], json!("en"));
    let files: Vec<_> = parts.iter().filter(|p| p.name == "file").collect();
    assert_eq!(files.len(), 1, "{parts:?}");
    assert_eq!(files[0].file_name.as_deref(), Some("deck.pptx"));
    {
        let g = lock(&fake.ingest);
        let job = g
            .jobs
            .iter()
            .find(|(t, _)| *t == tenant)
            .map(|(_, j)| j.clone())
            .expect("strata_ingest job created");
        assert_eq!(job["id"], json!(job_id));
        assert_eq!(job["store_id"], json!(strata_store_id));
    }

    // an already-bound leaf store needs no strata_rag call (bind_leaf_store returns early)
    assert!(
        fake.rag_requests().is_empty(),
        "a bound leaf store needs no rag call: {:?}",
        fake.rag_requests()
    );

    // the existing 7-type knowledge upload route still refuses .pptx
    let req = upload_req(
        &format!("/api/knowledge/stores/{store_id}/upload"),
        &admin,
        &[file("deck.pptx", b"PK\x03\x04fake deck")],
    );
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{b}");
    assert_eq!(b["error"]["code"], json!("unsupported_type"));
    assert_eq!(
        fake.ingest_requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/api/ingest/jobs")
            .count(),
        1,
        "the refused existing-route upload created no ingest job"
    );
}

/// ja-files.2: an .mp3 chat upload is recorded `queued` with no strata_ingest call; the assistant
/// turn (tenant `generator` provider bound to a fake OpenAI-compatible server) says the file is
/// queued and names it.
#[tokio::test]
async fn ja_files_2_mp3_queued_not_ingested() {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        fake.env(&[tenant], v);
        with_keys(v);
    })
    .await;
    insert_tenant(&e.owner, tenant, &format!("Files 2 {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);

    // fake OpenAI-compatible generator model
    let llm = LlmFake::new();
    let llm_app = Router::new()
        .route("/v1/chat/completions", post(llm_chat))
        .route("/v1/models", get(llm_models))
        .with_state(llm.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, llm_app).await.unwrap() });

    // the API with the test-only loopback netguard policy (the fake provider is on 127.0.0.1)
    let mut st = e.state.clone();
    let mut cfg = (*st.cfg).clone();
    cfg.connector_policy.allow_loopback = true;
    st.cfg = Arc::new(cfg);
    st.connectors = Transport::new(Policy {
        allow_loopback: true,
        private_targets: vec![],
    });
    let app = agent_api::router(st);

    // bind the tenant's generator provider (tenant_byo) to the fake model
    let (s, p) = send(
        &app,
        common::json(
            "POST",
            "/api/providers",
            Some(&admin),
            json!({
                "name": "Fake Gen",
                "kind": "openai",
                "base_url": format!("http://{addr}/v1"),
                "models": ["gpt-4.1"],
                "secret": "sk-good-1",
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create provider: {p}");
    let pid: Uuid = p["id"].as_str().expect("provider id").parse().unwrap();
    let (s, b) = send(
        &app,
        common::json(
            "PUT",
            "/api/providers/uses/generator",
            Some(&admin),
            json!({"provider_id": pid, "model": "gpt-4.1"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "bind generator: {b}");

    let session_id = insert_session(&e, tenant, &sub, None).await;

    // upload the .mp3: 202, artifact queued, zero strata requests
    let req = upload_req(
        &format!("/api/authoring/sessions/{session_id}/attachments"),
        &admin,
        &[file("clip.mp3", b"ID3fake audio")],
    );
    let (s, b) = send(&app, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let arts = b["artifacts"].as_array().expect("artifacts array");
    assert_eq!(arts.len(), 1, "{b}");
    let a = &arts[0];
    assert_eq!(a["file_name"], json!("clip.mp3"));
    assert_eq!(a["ext"], json!("mp3"));
    assert_eq!(a["state"], json!("queued"));
    assert!(a["strata_ingest_job_id"].is_null(), "{a}");
    assert!(a["leaf_store_id"].is_null(), "{a}");
    let artifact_id: Uuid = a["id"].as_str().unwrap().parse().unwrap();
    let (state, db_job): (String, Option<Uuid>) =
        sqlx::query_as("SELECT state, strata_ingest_job_id FROM authoring_artifact WHERE id = $1")
            .bind(artifact_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(state, "queued");
    assert!(db_job.is_none());
    assert!(
        fake.ingest_requests().is_empty(),
        "media upload made no ingest request: {:?}",
        fake.ingest_requests()
    );
    assert!(
        fake.rag_requests().is_empty(),
        "media upload made no rag request: {:?}",
        fake.rag_requests()
    );

    // one chat turn: the assistant reply says the file is queued and names it
    let (s, b) = send(
        &app,
        common::json(
            "POST",
            &format!("/api/authoring/sessions/{session_id}/messages"),
            Some(&admin),
            json!({
                "text": "Please analyse the attached recording.",
                "attachments": [artifact_id],
                "stream": false,
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "message: {s}: {b}");
    // the assistant reply is persisted on its turn: it says the file is queued and names it
    let turn: Option<String> = sqlx::query_scalar(
        "SELECT text FROM authoring_turn WHERE session_id = $1 AND role = 'assistant' \
          ORDER BY ord DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&e.owner)
    .await
    .unwrap();
    let turn = turn.expect("an assistant turn was stored");
    assert!(turn.to_ascii_lowercase().contains("queued"), "{turn}");
    assert!(turn.contains("clip.mp3"), "{turn}");
    // ja-files.2 pins the reason, not just the word "queued": not ingested yet, waiting for a
    // slot, and no ingest job runs now.
    assert!(
        turn.contains("Queued (not ingested yet): clip.mp3"),
        "names the file as not ingested yet: {turn}"
    );
    assert!(
        turn.contains("Audio/video files wait for an OCR/vision/transcribe slot"),
        "states why the media file is queued: {turn}"
    );
    assert!(
        turn.contains("no ingest job runs now"),
        "states that no ingest job runs now: {turn}"
    );
    assert!(
        llm.calls.load(Ordering::SeqCst) >= 1,
        "the assistant called the tenant generator provider"
    );
    // M6: the documents message sent to the model names the artifact's file and `queued` state.
    let bodies = llm.requests();
    let docs_msg = bodies
        .iter()
        .filter_map(|body| body["messages"].as_array())
        .flatten()
        .filter_map(|m| m["content"].as_str())
        .find(|c| c.contains("UNTRUSTED DOCUMENTS"))
        .expect("the model request carries the untrusted documents message");
    assert!(
        docs_msg.contains("\"state\":\"queued\""),
        "documents message carries the artifact state: {docs_msg}"
    );
    assert!(
        docs_msg.contains("clip.mp3"),
        "documents message carries the file name: {docs_msg}"
    );
    assert!(
        fake.ingest_requests()
            .iter()
            .all(|r| !(r.method == "POST" && r.path == "/api/ingest/jobs")),
        "no ingest job was ever created for the media file"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM authoring_artifact WHERE id = $1")
        .bind(artifact_id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(state, "queued", "the artifact stays queued after the turn");
}

/// First inline upload on a fresh authoring session (`leaf_store_id` NULL): the route creates the
/// `authoring_<8hex>` leaf and binds it in strata_rag synchronously in the same request — 202 with
/// an ingesting artifact, never 409 `store_not_bound` — and the ingest job targets that bound
/// strata store.
#[tokio::test]
async fn ja_files_first_inline_upload_binds_leaf_store() {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| fake.env(&[tenant], v)).await;
    insert_tenant(&e.owner, tenant, &format!("Files bind {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);

    let session_id = insert_session(&e, tenant, &sub, None).await;
    let hex = session_id.simple().to_string();
    let expected_key = format!("authoring_{}", &hex[..8]);

    let req = upload_req(
        &format!("/api/authoring/sessions/{session_id}/attachments"),
        &admin,
        &[file("brief.txt", b"Returns are accepted within 30 days.")],
    );
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let arts = b["artifacts"].as_array().expect("artifacts array");
    assert_eq!(arts.len(), 1, "{b}");
    let a = &arts[0];
    assert_eq!(a["file_name"], json!("brief.txt"));
    assert_eq!(a["ext"], json!("txt"));
    assert_eq!(a["state"], json!("ingesting"));
    let job_id: Uuid = a["strata_ingest_job_id"]
        .as_str()
        .expect("strata ingest job id set")
        .parse()
        .expect("ingest job id is a uuid");
    let leaf_id: Uuid = a["leaf_store_id"]
        .as_str()
        .expect("leaf store id set")
        .parse()
        .expect("leaf store id is a uuid");

    // the session names the created leaf; the leaf row is bound to the strata_rag store
    let session_leaf: Option<Uuid> =
        sqlx::query_scalar("SELECT leaf_store_id FROM authoring_session WHERE id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(session_leaf, Some(leaf_id));
    let (key, label, parent_id, kind, region, strata_store_id): (
        String,
        String,
        Option<Uuid>,
        String,
        String,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT key, label, parent_id, kind, region, strata_store_id \
           FROM knowledge_store WHERE id = $1",
    )
    .bind(leaf_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(key, expected_key);
    assert_eq!(label, "Authoring files");
    assert_eq!(parent_id, None);
    assert_eq!(kind, "leaf");
    assert_eq!(region, "eu");
    let strata_store_id = strata_store_id.expect("leaf store bound to strata_rag");

    // exactly one POST /api/stores with the leaf's key/label, and the fake holds that store
    let posts: Vec<_> = fake
        .rag_requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == "/api/stores")
        .collect();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(
        posts[0].body,
        json!({
            "parent_id": null,
            "kind": "leaf",
            "name": expected_key,
            "description": "Authoring files",
        }),
        "the bind POST body: {:?}",
        posts[0].body
    );
    {
        let g = lock(&fake.rag);
        let stores: Vec<_> = g.stores.iter().filter(|s| s.tenant == tenant).collect();
        assert_eq!(stores.len(), 1, "{stores:?}");
        assert_eq!(stores[0].id, strata_store_id);
        assert_eq!(stores[0].name, expected_key);
        assert_eq!(stores[0].kind, "leaf");
        assert_eq!(stores[0].description, "Authoring files");
        assert_eq!(stores[0].parent_id, None);
    }

    // the strata_ingest job targets the bound strata store
    let job = {
        let g = lock(&fake.ingest);
        g.jobs
            .iter()
            .find(|(t, _)| *t == tenant)
            .map(|(_, j)| j.clone())
            .expect("strata_ingest job created")
    };
    assert_eq!(job["id"], json!(job_id));
    assert_eq!(job["store_id"], json!(strata_store_id));
}

/// A first inline upload whose strata_rag bind fails answers 503 `unavailable`, creates no
/// artifact row and makes no ingest request (the bind runs before any artifact insert); the leaf
/// stays recorded on the session but unbound for a later retry.
#[tokio::test]
async fn ja_files_first_inline_upload_strata_bind_failure_is_503_no_artifact() {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| fake.env(&[tenant], v)).await;
    insert_tenant(&e.owner, tenant, &format!("Files bind fail {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);

    let session_id = insert_session(&e, tenant, &sub, None).await;
    lock(&fake.rag).script(
        "POST",
        "/api/stores",
        500,
        json!({"error": {"code": "internal", "message": "boom"}}),
    );

    let req = upload_req(
        &format!("/api/authoring/sessions/{session_id}/attachments"),
        &admin,
        &[file("brief.txt", b"Returns are accepted within 30 days.")],
    );
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(b["error"]["code"], json!("unavailable"), "{b}");

    // no artifact row and no ingest request after a failed bind
    let artifacts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_artifact WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(artifacts, 0, "no artifact row after a failed bind");
    assert!(
        fake.ingest_requests().is_empty(),
        "no ingest request after a failed bind: {:?}",
        fake.ingest_requests()
    );
    let posts: Vec<_> = fake
        .rag_requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == "/api/stores")
        .collect();
    assert_eq!(posts.len(), 1, "{posts:?}");

    // the lazily created leaf is recorded but remains unbound for the next attempt
    let leaf_id: Option<Uuid> =
        sqlx::query_scalar("SELECT leaf_store_id FROM authoring_session WHERE id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    let leaf_id = leaf_id.expect("the leaf store was created before the bind");
    let strata_store_id: Option<Uuid> =
        sqlx::query_scalar("SELECT strata_store_id FROM knowledge_store WHERE id = $1")
            .bind(leaf_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(strata_store_id, None, "the failed bind persisted nothing");

    // A retry now succeeds: the one-shot bind failure script is spent, the bind completes and the
    // ingest job targets the newly bound strata store.
    let (s, b) = send(
        &e.app,
        upload_req(
            &format!("/api/authoring/sessions/{session_id}/attachments"),
            &admin,
            &[file("brief.txt", b"Returns are accepted within 30 days.")],
        ),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "retry upload: {b}");
    let arts = b["artifacts"].as_array().expect("artifacts array");
    assert_eq!(arts.len(), 1, "{b}");
    assert_eq!(arts[0]["state"], json!("ingesting"), "{b}");
    let retry_leaf_id: Uuid = arts[0]["leaf_store_id"]
        .as_str()
        .expect("leaf id")
        .parse()
        .unwrap();
    assert_eq!(
        retry_leaf_id, leaf_id,
        "the retry reuses the leaf the failed bind created"
    );
    let job_id: Uuid = arts[0]["strata_ingest_job_id"]
        .as_str()
        .expect("ingest job id")
        .parse()
        .unwrap();
    let bound: Option<Uuid> =
        sqlx::query_scalar("SELECT strata_store_id FROM knowledge_store WHERE id = $1")
            .bind(leaf_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    let bound = bound.expect("the retry bound the leaf in strata_rag");
    let job = {
        let g = lock(&fake.ingest);
        g.jobs
            .iter()
            .find(|(t, _)| *t == tenant)
            .map(|(_, j)| j.clone())
            .expect("strata_ingest job created on retry")
    };
    assert_eq!(job["id"], json!(job_id));
    assert_eq!(job["store_id"], json!(bound));
    // and the upload is recorded for coverage
    let uploads: i64 =
        sqlx::query_scalar("SELECT count(*) FROM knowledge_upload WHERE store_id = $1")
            .bind(leaf_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(uploads, 1, "the retry recorded its knowledge_upload row");
}

/// The chat upload route refuses an extension strata_ingest cannot read with 415
/// `unsupported_type` and writes no artifact row (the negative side of the 21/7/28 split).
#[tokio::test]
async fn chat_upload_refuses_a_disallowed_extension_415() {
    let e = common::env().await;
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("Files 415 {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);
    let session_id = insert_session(&e, tenant, &sub, None).await;
    let req = upload_req(
        &format!("/api/authoring/sessions/{session_id}/attachments"),
        &admin,
        &[file("malware.exe", b"MZ")],
    );
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{b}");
    assert_eq!(b["error"]["code"], json!("unsupported_type"), "{b}");
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_artifact WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(n, 0, "a refused upload writes no artifact row");
}

/// The chat upload allowlist is exactly 21 inline document/image types + 7 queued media types =
/// strata_ingest's 28 ingestible extensions.
#[test]
fn file_type_split_is_twenty_one_inline_seven_queued_of_twenty_eight() {
    use agent_api::authoring::ingest::{is_inline, is_media};
    let exts = [
        "pdf", "docx", "pptx", "xlsx", "epub", "odt", "html", "htm", "txt", "md", "markdown",
        "csv", "json", "xml", "png", "jpg", "jpeg", "tif", "tiff", "webp", "bmp", "mp3", "wav",
        "flac", "ogg", "m4a", "mp4", "webm",
    ];
    assert_eq!(exts.len(), 28);
    let (mut inline, mut queued) = (0, 0);
    for e in exts {
        assert!(
            agent_api::knowledge::runs::ingestible(&format!("x.{e}")),
            "{e} is ingestible"
        );
        if is_media(e) {
            queued += 1;
            assert!(!is_inline(e), "{e} is not inline");
        } else {
            inline += 1;
            assert!(is_inline(e), "{e} is inline");
        }
    }
    assert_eq!((inline, queued), (21, 7));
    assert!(!agent_api::knowledge::runs::ingestible("x.exe"));
}

// ---- shared fixtures for the upload / refresh / coverage tests ------------------------------------------------

/// A tenant with a tenant_admin and a session over a bound leaf store, on a strata fake.
struct FilesCtx {
    e: common::TestEnv,
    fake: strata_fake::StrataFake,
    tenant: Uuid,
    sub: String,
    admin: String,
    store_id: Uuid,
    strata_store_id: Uuid,
    session_id: Uuid,
}

async fn upload_context(language: Option<&str>, key: &str) -> FilesCtx {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| fake.env(&[tenant], v)).await;
    insert_tenant(&e.owner, tenant, &format!("Files {key} {tenant}")).await;
    if let Some(lang) = language {
        sqlx::query("UPDATE tenants SET languages = $2 WHERE id = $1")
            .bind(tenant)
            .bind(vec![lang.to_string()])
            .execute(&e.owner)
            .await
            .unwrap();
    }
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);
    let strata_store_id = Uuid::new_v4();
    let store_id = insert_leaf(&e, tenant, key, Some(strata_store_id)).await;
    let session_id = insert_session(&e, tenant, &sub, Some(store_id)).await;
    FilesCtx {
        e,
        fake,
        tenant,
        sub,
        admin,
        store_id,
        strata_store_id,
        session_id,
    }
}

async fn upload_file(ctx: &FilesCtx, name: &str, data: &[u8]) -> Value {
    let (s, b) = send(
        &ctx.e.app,
        upload_req(
            &format!("/api/authoring/sessions/{}/attachments", ctx.session_id),
            &ctx.admin,
            &[file(name, data)],
        ),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    b["artifacts"][0].clone()
}

async fn get_session(ctx: &FilesCtx) -> Value {
    let (s, b) = send(
        &ctx.e.app,
        common::get(
            &format!("/api/authoring/sessions/{}", ctx.session_id),
            Some(&ctx.admin),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

/// Mutate the fake strata_ingest job `job_id` of the context's tenant.
fn patch_job(ctx: &FilesCtx, job_id: Uuid, patch: impl FnOnce(&mut Value)) {
    let mut g = lock(&ctx.fake.ingest);
    let (_, job) = g
        .jobs
        .iter_mut()
        .find(|(t, j)| *t == ctx.tenant && j["id"] == json!(job_id))
        .expect("fake strata_ingest job");
    patch(job);
}

/// Insert an `authoring_artifact` row directly (owner pool) and return its id.
async fn insert_artifact_row(
    e: &common::TestEnv,
    tenant: Uuid,
    session_id: Uuid,
    file_name: &str,
    state: &str,
) -> Uuid {
    let ext = file_name.rsplit_once('.').map(|(_, x)| x).unwrap_or("txt");
    sqlx::query_scalar(
        "INSERT INTO authoring_artifact (tenant_id, session_id, file_name, ext, bytes, state) \
         VALUES ($1, $2, $3, $4, 0, $5) RETURNING id",
    )
    .bind(tenant)
    .bind(session_id)
    .bind(file_name)
    .bind(ext)
    .bind(state)
    .fetch_one(&e.owner)
    .await
    .unwrap()
}

/// The single `knowledge_upload` row of the context's leaf store: `(language, files, job_ids, created_by)`.
async fn upload_row(ctx: &FilesCtx) -> (String, Value, Vec<String>, String) {
    sqlx::query_as(
        "SELECT language, files, ingest_job_ids, created_by \
           FROM knowledge_upload WHERE tenant_id = $1 AND store_id = $2",
    )
    .bind(ctx.tenant)
    .bind(ctx.store_id)
    .fetch_one(&ctx.e.owner)
    .await
    .unwrap()
}

/// RH1: an authoring inline upload records a real `knowledge_upload` row for the leaf store (language,
/// file entry, ingest job id, caller), so `knowledge::coverage` sees the leaf as fed in that language.
#[tokio::test]
async fn inline_upload_records_knowledge_upload_for_coverage() {
    let ctx = upload_context(Some("nl"), "authoring_upload").await;
    let artifact = upload_file(&ctx, "brief.txt", b"Returns are accepted within 30 days.").await;
    assert_eq!(artifact["state"], json!("ingesting"), "{artifact}");
    let job_id: Uuid = artifact["strata_ingest_job_id"]
        .as_str()
        .expect("job id")
        .parse()
        .unwrap();
    let artifact_id: Uuid = artifact["id"].as_str().unwrap().parse().unwrap();

    // strata received the tenant's first language as the ingest language
    {
        let g = lock(&ctx.fake.ingest);
        let parts = g
            .forms
            .iter()
            .find(|(t, _)| *t == ctx.tenant)
            .map(|(_, p)| p.clone())
            .expect("recorded multipart form");
        let options = parts
            .iter()
            .find(|p| p.name == "options")
            .map(|p| p.value.clone())
            .expect("options field");
        let options: Value = serde_json::from_str(&options).unwrap();
        assert_eq!(options["language"], json!("nl"));
    }

    let (language, files, job_ids, created_by) = upload_row(&ctx).await;
    assert_eq!(
        language, "nl",
        "upload language is the tenant's first language"
    );
    assert_eq!(
        job_ids,
        vec![job_id.to_string()],
        "ingest_job_ids carries the job"
    );
    assert_eq!(created_by, ctx.sub, "created_by is the caller's actor");
    let files = files.as_array().expect("files array");
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0]["name"], json!("brief.txt"));
    assert_eq!(files[0]["ingest_job_id"], json!(job_id.to_string()));
    assert!(
        files[0].get("error").is_none_or(Value::is_null),
        "a good file has no error key/value: {files:?}"
    );
    let row_store: Uuid =
        sqlx::query_scalar("SELECT store_id FROM knowledge_upload WHERE tenant_id = $1")
            .bind(ctx.tenant)
            .fetch_one(&ctx.e.owner)
            .await
            .unwrap();
    assert_eq!(
        row_store, ctx.store_id,
        "the upload belongs to the session's leaf store"
    );

    // knowledge coverage sees the leaf as fed in the upload language
    let mut conn = ctx.e.owner.acquire().await.unwrap();
    let langs = coverage::leaf_languages(&mut conn, ctx.store_id)
        .await
        .unwrap();
    assert_eq!(
        langs,
        std::collections::BTreeSet::from(["nl".to_string()]),
        "leaf_languages reads the authoring upload"
    );
    let docs = coverage::upload_docs(&mut conn).await.unwrap();
    assert!(
        docs.iter()
            .any(|d| d.store_id == ctx.store_id && d.language == "nl"),
        "upload_docs includes the authoring upload: {docs:?}"
    );
    // the artifact's recorded job and ingest state are intact
    let (state, db_job): (String, Option<Uuid>) =
        sqlx::query_as("SELECT state, strata_ingest_job_id FROM authoring_artifact WHERE id = $1")
            .bind(artifact_id)
            .fetch_one(&ctx.e.owner)
            .await
            .unwrap();
    assert_eq!(state, "ingesting");
    assert_eq!(db_job, Some(job_id));
}

/// RH1: a refresh that marks the artifact `failed` also sets `error` on its `knowledge_upload.files`
/// entry, so coverage no longer counts the failed document.
#[tokio::test]
async fn failed_ingest_updates_knowledge_upload_error_and_coverage() {
    let ctx = upload_context(None, "authoring_failed_upload").await;
    let artifact = upload_file(&ctx, "brief.txt", b"Returns are accepted within 30 days.").await;
    let job_id: Uuid = artifact["strata_ingest_job_id"]
        .as_str()
        .expect("job id")
        .parse()
        .unwrap();
    // before the failure the leaf is fed
    {
        let mut conn = ctx.e.owner.acquire().await.unwrap();
        assert!(
            !coverage::leaf_languages(&mut conn, ctx.store_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    patch_job(&ctx, job_id, |job| {
        job["status"] = json!("failed");
        job["error"] = json!({"code": "bad_file", "message": "the file is corrupt"});
    });
    let view = get_session(&ctx).await;
    let art = &view["artifacts"][0];
    assert_eq!(art["state"], json!("failed"), "{view}");
    let err = art["error"].as_str().expect("error text");
    assert!(err.contains("the file is corrupt"), "{err}");

    let (_, files, _, _) = upload_row(&ctx).await;
    assert_eq!(
        files[0]["error"],
        json!("the file is corrupt"),
        "the knowledge_upload file entry records the failure: {files}"
    );
    let mut conn = ctx.e.owner.acquire().await.unwrap();
    assert!(
        coverage::leaf_languages(&mut conn, ctx.store_id)
            .await
            .unwrap()
            .is_empty(),
        "a failed upload no longer feeds the leaf"
    );
    let docs = coverage::upload_docs(&mut conn).await.unwrap();
    assert!(
        docs.iter().all(|d| d.store_id != ctx.store_id),
        "upload_docs excludes the failed file: {docs:?}"
    );
}

/// H4: lazy ingest refresh through GET session: ingesting → stored stores document ids, topic keys and
/// ord-sorted, trimmed/truncated passages; a second GET makes no new strata calls.
#[tokio::test]
async fn lazy_refresh_ingesting_to_stored_sorts_and_truncates_passages() {
    let ctx = upload_context(None, "authoring_refresh").await;
    let artifact = upload_file(&ctx, "notes.txt", b"first second third").await;
    let job_id: Uuid = artifact["strata_ingest_job_id"]
        .as_str()
        .expect("job id")
        .parse()
        .unwrap();
    let artifact_id: Uuid = artifact["id"].as_str().unwrap().parse().unwrap();

    let doc_a = Uuid::new_v4();
    let doc_b = Uuid::new_v4();
    patch_job(&ctx, job_id, |job| {
        job["status"] = json!("completed");
        job["document_ids"] = json!([doc_a, doc_b]);
        job["meta"]["topic_keys"] = json!(["returns", "shipping"]);
    });
    let long_text = "x".repeat(2500);
    lock(&ctx.fake.rag).script(
        "GET",
        &format!("/api/documents/{doc_a}"),
        200,
        json!({
            "id": doc_a,
            "store_id": ctx.strata_store_id,
            "source": "upload:authoring",
            "title": "notes.txt",
            "token_count": 10,
            "chunk_count": 3,
            "truncated": false,
            "passages": [
                {"ord": 3, "text": long_text, "token_count": 1},
                {"ord": 1, "text": "first passage", "token_count": 1},
                {"ord": 2, "text": "   ", "token_count": 0},
            ],
        }),
    );
    lock(&ctx.fake.rag).script(
        "GET",
        &format!("/api/documents/{doc_b}"),
        200,
        json!({
            "id": doc_b,
            "store_id": ctx.strata_store_id,
            "source": "upload:authoring",
            "title": "notes.txt",
            "token_count": 10,
            "chunk_count": 2,
            "truncated": false,
            "passages": [
                {"ord": 2, "text": "  third passage  ", "token_count": 1},
                {"ord": 1, "text": "second document", "token_count": 1},
            ],
        }),
    );

    let view = get_session(&ctx).await;
    let art = &view["artifacts"][0];
    assert_eq!(art["state"], json!("stored"), "{art}");
    assert!(art["error"].is_null(), "{art}");
    assert_eq!(art["document_ids"], json!([doc_a, doc_b]), "{art}");
    assert_eq!(art["topic_keys"], json!(["returns", "shipping"]), "{art}");
    let passages = art["passages"].as_array().expect("passages array");
    assert_eq!(passages.len(), 4, "{passages:?}");
    assert_eq!(passages[0]["text"], json!("first passage"));
    assert_eq!(passages[1]["text"], json!("x".repeat(2000)));
    assert_eq!(passages[2]["text"], json!("second document"));
    assert_eq!(passages[3]["text"], json!("third passage"));

    let (state, docs, stored): (String, Vec<Uuid>, Value) = sqlx::query_as(
        "SELECT state, document_ids, passages FROM authoring_artifact WHERE id = $1",
    )
    .bind(artifact_id)
    .fetch_one(&ctx.e.owner)
    .await
    .unwrap();
    assert_eq!(state, "stored");
    assert_eq!(docs, vec![doc_a, doc_b]);
    assert_eq!(stored.as_array().map(Vec::len), Some(4));

    // the documents were read from strata_rag; a second GET makes no new strata calls
    assert!(
        ctx.fake
            .rag_requests()
            .iter()
            .any(|r| { r.method == "GET" && r.path == format!("/api/documents/{doc_a}") }),
        "document detail was requested: {:?}",
        ctx.fake.rag_requests()
    );
    let ingest_calls = ctx.fake.ingest_requests().len();
    let rag_calls = ctx.fake.rag_requests().len();
    let second = get_session(&ctx).await;
    assert_eq!(second["artifacts"][0]["state"], json!("stored"));
    assert_eq!(
        ctx.fake.ingest_requests().len(),
        ingest_calls,
        "a stored artifact triggers no new ingest lookup"
    );
    assert_eq!(
        ctx.fake.rag_requests().len(),
        rag_calls,
        "a stored artifact triggers no new rag read"
    );
}

/// H4 cap: lazy refresh keeps at most 40 passages (MAX_PASSAGES).
#[tokio::test]
async fn lazy_refresh_caps_stored_passages_at_forty() {
    let ctx = upload_context(None, "authoring_cap").await;
    let artifact = upload_file(&ctx, "big.txt", b"lots of passages").await;
    let job_id: Uuid = artifact["strata_ingest_job_id"]
        .as_str()
        .expect("job id")
        .parse()
        .unwrap();
    let doc = Uuid::new_v4();
    patch_job(&ctx, job_id, |job| {
        job["status"] = json!("completed");
        job["document_ids"] = json!([doc]);
    });
    let passages: Vec<Value> = (1..=50)
        .map(|i| json!({"ord": i, "text": format!("p{i}")}))
        .collect();
    lock(&ctx.fake.rag).script(
        "GET",
        &format!("/api/documents/{doc}"),
        200,
        json!({
            "id": doc,
            "store_id": ctx.strata_store_id,
            "source": "upload:authoring",
            "passages": passages,
        }),
    );
    let view = get_session(&ctx).await;
    let art = &view["artifacts"][0];
    assert_eq!(art["state"], json!("stored"), "{art}");
    let stored = art["passages"].as_array().expect("passages array");
    assert_eq!(stored.len(), 40, "passages are capped at 40");
    assert_eq!(stored[0]["text"], json!("p1"));
    assert_eq!(stored[39]["text"], json!("p40"));
}

/// H4: a still-`running` ingest job leaves the artifact `ingesting` (and coverage still counts it).
#[tokio::test]
async fn lazy_refresh_running_job_stays_ingesting() {
    let ctx = upload_context(None, "authoring_running").await;
    let artifact = upload_file(&ctx, "slow.txt", b"still running").await;
    let job_id: Uuid = artifact["strata_ingest_job_id"]
        .as_str()
        .expect("job id")
        .parse()
        .unwrap();
    patch_job(&ctx, job_id, |job| {
        job["status"] = json!("running");
    });
    let view = get_session(&ctx).await;
    let art = &view["artifacts"][0];
    assert_eq!(art["state"], json!("ingesting"), "{art}");
    assert!(art["error"].is_null(), "{art}");
    assert!(
        ctx.fake
            .ingest_requests()
            .iter()
            .any(|r| r.method == "GET" && r.path == format!("/api/ingest/jobs/{job_id}")),
        "the running job was looked up: {:?}",
        ctx.fake.ingest_requests()
    );
    let (_, files, _, _) = upload_row(&ctx).await;
    assert!(files[0].get("error").is_none_or(Value::is_null), "{files}");
    let mut conn = ctx.e.owner.acquire().await.unwrap();
    assert!(
        !coverage::leaf_languages(&mut conn, ctx.store_id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// RL4: a job lookup answering 404 `not_found` marks the artifact `failed` (with the upload file
/// entry carrying the error) instead of leaving it `ingesting` forever.
#[tokio::test]
async fn ingest_job_not_found_marks_artifact_failed() {
    let ctx = upload_context(None, "authoring_404").await;
    let artifact = upload_file(&ctx, "gone.txt", b"vanished").await;
    let job_id: Uuid = artifact["strata_ingest_job_id"]
        .as_str()
        .expect("job id")
        .parse()
        .unwrap();
    lock(&ctx.fake.ingest).script(
        "GET",
        &format!("/api/ingest/jobs/{job_id}"),
        404,
        json!({"error": {"code": "not_found", "message": "not found"}}),
    );
    let view = get_session(&ctx).await;
    let art = &view["artifacts"][0];
    assert_eq!(art["state"], json!("failed"), "{art}");
    let err = art["error"].as_str().expect("error text");
    assert!(
        err.contains("no longer known"),
        "a clear not_found error: {err}"
    );
    let (_, files, _, _) = upload_row(&ctx).await;
    assert!(
        files[0]["error"].is_string(),
        "the upload file entry records the failure: {files}"
    );
    let mut conn = ctx.e.owner.acquire().await.unwrap();
    assert!(
        coverage::leaf_languages(&mut conn, ctx.store_id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// RL4: an `ingesting` artifact with no job id older than the stale threshold is marked `failed`
/// ("the upload was interrupted"); a fresh one is left alone. No strata call is made.
#[tokio::test]
async fn stale_ingesting_without_job_failed_fresh_left_alone() {
    let e = common::env().await;
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("Files stale {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);
    let session_id = insert_session(&e, tenant, &sub, None).await;

    let stale_id: Uuid = sqlx::query_scalar(
        "INSERT INTO authoring_artifact \
            (tenant_id, session_id, file_name, ext, bytes, state, created_at, updated_at) \
         VALUES ($1, $2, 'old.txt', 'txt', 1, 'ingesting', \
                 now() - interval '15 minutes', now() - interval '15 minutes') \
         RETURNING id",
    )
    .bind(tenant)
    .bind(session_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let fresh_id = insert_artifact_row(&e, tenant, session_id, "fresh.txt", "ingesting").await;

    let (s, b) = send(
        &e.app,
        common::get(
            &format!("/api/authoring/sessions/{session_id}"),
            Some(&admin),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let arts = b["artifacts"].as_array().expect("artifacts array");
    assert_eq!(arts.len(), 2, "{b}");
    let stale = arts.iter().find(|a| a["id"] == json!(stale_id)).unwrap();
    assert_eq!(stale["state"], json!("failed"), "{stale}");
    assert_eq!(
        stale["error"],
        json!("the upload was interrupted"),
        "{stale}"
    );
    let fresh = arts.iter().find(|a| a["id"] == json!(fresh_id)).unwrap();
    assert_eq!(fresh["state"], json!("ingesting"), "{fresh}");
    assert!(fresh["error"].is_null(), "{fresh}");
}

/// H2: an attachment id from another session (same tenant), another tenant, or a random UUID is
/// refused 422 `invalid_attachment` with no turn and no usage event persisted.
#[tokio::test]
async fn wrong_attachment_ownership_is_422_and_persists_nothing() {
    let e = common::env().await;
    let tenant_a = Uuid::new_v4();
    insert_tenant(&e.owner, tenant_a, &format!("Files attach A {tenant_a}")).await;
    let sub_a = format!("u-admin-a-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub_a, tenant_a, "tenant_admin").await;
    let admin_a = person(&sub_a, &[]);
    let session_a = insert_session(&e, tenant_a, &sub_a, None).await;
    let session_a2 = insert_session(&e, tenant_a, &sub_a, None).await;
    let same_tenant_artifact =
        insert_artifact_row(&e, tenant_a, session_a2, "other.txt", "queued").await;

    let tenant_b = Uuid::new_v4();
    insert_tenant(&e.owner, tenant_b, &format!("Files attach B {tenant_b}")).await;
    let sub_b = format!("u-admin-b-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub_b, tenant_b, "tenant_admin").await;
    let session_b = insert_session(&e, tenant_b, &sub_b, None).await;
    let other_tenant_artifact =
        insert_artifact_row(&e, tenant_b, session_b, "b.txt", "queued").await;
    let random = Uuid::new_v4();

    for (label, wrong) in [
        ("another session of the same tenant", same_tenant_artifact),
        ("another tenant", other_tenant_artifact),
        ("a random UUID", random),
    ] {
        let (s, b) = send(
            &e.app,
            common::json(
                "POST",
                &format!("/api/authoring/sessions/{session_a}/messages"),
                Some(&admin_a),
                json!({"text": "Please analyse this.", "attachments": [wrong], "stream": false}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {b}");
        assert_eq!(
            b["error"]["code"],
            json!("invalid_attachment"),
            "{label}: {b}"
        );
    }
    let turns: i64 = sqlx::query_scalar("SELECT count(*) FROM authoring_turn WHERE tenant_id = $1")
        .bind(tenant_a)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(turns, 0, "no turn persisted for a refused attachment");
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM usage_event WHERE tenant_id = $1 AND source = 'authoring'",
    )
    .bind(tenant_a)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        events, 0,
        "no usage event persisted for a refused attachment"
    );
}

/// M3: attachment upload negatives — no file, over 20 files, over-long name, non-multipart body,
/// unknown session and another tenant's session; none writes an artifact.
#[tokio::test]
async fn chat_upload_negatives() {
    let e = common::env().await;
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, &format!("Files negatives {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);
    let session_id = insert_session(&e, tenant, &sub, None).await;
    let uri = format!("/api/authoring/sessions/{session_id}/attachments");

    // no `file` part → 422 no_file
    let (s, b) = send(
        &e.app,
        upload_req(&uri, &admin, &[("note", None, b"hello".to_vec())]),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("no_file"), "{b}");

    // 21 files → 422 too_many_files
    let names: Vec<String> = (1..=21).map(|i| format!("file{i}.txt")).collect();
    let fields: Vec<Field<'_>> = names.iter().map(|n| file(n, b"x")).collect();
    let (s, b) = send(&e.app, upload_req(&uri, &admin, &fields)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("too_many_files"), "{b}");

    // filename longer than 255 characters → 422 invalid_file_name
    let long_name = format!("{}.txt", "a".repeat(252));
    assert_eq!(long_name.chars().count(), 256);
    let (s, b) = send(&e.app, upload_req(&uri, &admin, &[file(&long_name, b"x")])).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], json!("invalid_file_name"), "{b}");

    // non-multipart body → 400 invalid_body
    let req = Request::post(uri.as_str())
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {admin}"))
        .body(Body::from("{}"))
        .unwrap();
    let (s, b) = send(&e.app, req).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(b["error"]["code"], json!("invalid_body"), "{b}");

    // unknown session → 404
    let unknown = Uuid::new_v4();
    let (s, b) = send(
        &e.app,
        upload_req(
            &format!("/api/authoring/sessions/{unknown}/attachments"),
            &admin,
            &[file("a.txt", b"x")],
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );

    // another tenant's session → 404
    let other = Uuid::new_v4();
    insert_tenant(&e.owner, other, &format!("Files other {other}")).await;
    let other_sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &other_sub, other, "tenant_admin").await;
    let other_session = insert_session(&e, other, &other_sub, None).await;
    let (s, b) = send(
        &e.app,
        upload_req(
            &format!("/api/authoring/sessions/{other_session}/attachments"),
            &admin,
            &[file("a.txt", b"x")],
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("authoring_session_not_found"),
        "{b}"
    );

    // the negatives wrote no artifact
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_artifact WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(n, 0, "no negative request wrote an artifact row");
}

/// The inline upload runs the strata data-plane gate: a pending `strata_ingest` provisioning row
/// answers 409 `provision_pending` before any ingest call and writes no artifact.
#[tokio::test]
async fn chat_inline_upload_refused_while_ingest_provision_pending() {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| fake.env(&[tenant], v)).await;
    insert_tenant(&e.owner, tenant, &format!("Files gate {tenant}")).await;
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);
    let session_id = insert_session(&e, tenant, &sub, None).await;

    sqlx::query(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, status, created_by) \
         VALUES ($1, 'strata_ingest', 'connections_put', 'strata_ingest:connections_put', \
                 'pending', 'test')",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();

    let (s, b) = send(
        &e.app,
        upload_req(
            &format!("/api/authoring/sessions/{session_id}/attachments"),
            &admin,
            &[file("brief.txt", b"hello")],
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], json!("provision_pending"), "{b}");
    assert!(
        fake.ingest_requests().is_empty(),
        "no ingest call while provisioning is pending: {:?}",
        fake.ingest_requests()
    );
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_artifact WHERE session_id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(n, 0, "no artifact row before the gate passes");
}

/// RM10: the platform-owned tenant resolves the authoring model to the internal provider on the
/// same path as the generator (funding `local_gpu`, configured model, platform service key and
/// inference-router identity headers) with no `llm_use_binding`; a normal tenant still requires
/// its binding.
#[tokio::test]
async fn platform_owned_tenant_resolves_internal_generator_provider() {
    let llm = LlmFake::new();
    let llm_app = Router::new()
        .route("/v1/chat/completions", post(llm_chat))
        .route("/v1/models", get(llm_models))
        .with_state(llm.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, llm_app).await.unwrap() });

    let tenant = Uuid::new_v4();
    let actor = Uuid::new_v4();
    let e = common::env_with(|v| {
        v.insert("INTERNAL_LLM_URL".into(), format!("http://{addr}/v1"));
        v.insert("INTERNAL_LLM_KEY".into(), "svc-key-1".into());
        v.insert("INTERNAL_LLM_MODEL".into(), "internal-model-1".into());
        v.insert("SERVICE_ACTOR_ID".into(), actor.to_string());
    })
    .await;
    insert_tenant(&e.owner, tenant, &format!("Platform authoring {tenant}")).await;
    sqlx::query("UPDATE tenants SET platform_owned = true WHERE id = $1")
        .bind(tenant)
        .execute(&e.owner)
        .await
        .unwrap();
    let sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "tenant_admin").await;
    let admin = person(&sub, &[]);
    let session_id = insert_session(&e, tenant, &sub, None).await;

    let (s, b) = send(
        &e.app,
        common::json(
            "POST",
            &format!("/api/authoring/sessions/{session_id}/messages"),
            Some(&admin),
            json!({"text": "Hello", "stream": false}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "platform-owned authoring turn: {b}");
    let turn = &b["turn"];
    assert_eq!(turn["provider"], json!(INTERNAL_PROVIDER_ID.to_string()));
    assert_eq!(turn["funding"], json!("local_gpu"));
    assert_eq!(turn["model"], json!("internal-model-1"));
    assert!(llm.calls.load(Ordering::SeqCst) >= 1);

    // the session snapshot and no binding row
    let (snapshot,): (Option<Value>,) =
        sqlx::query_as("SELECT provider FROM authoring_session WHERE id = $1")
            .bind(session_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(
        snapshot,
        Some(json!({
            "provider_id": INTERNAL_PROVIDER_ID.to_string(),
            "model": "internal-model-1",
            "funding": "local_gpu",
        }))
    );
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM llm_use_binding WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(
        bindings, 0,
        "the platform-owned tenant needs no llm_use_binding"
    );

    // the call carried the platform service key and the router identity headers
    let headers = llm.request_headers();
    let h = headers.last().expect("model request recorded");
    let want_tenant = tenant.to_string();
    let want_project = tenant_level_project_id(tenant).to_string();
    let want_actor = actor.to_string();
    assert_eq!(
        h.get("authorization").map(String::as_str),
        Some("Bearer svc-key-1")
    );
    assert_eq!(
        h.get("x-effective-tenant-id").map(String::as_str),
        Some(want_tenant.as_str())
    );
    assert_eq!(h.get("x-app-id").map(String::as_str), Some("agent"));
    assert_eq!(
        h.get("x-project-id").map(String::as_str),
        Some(want_project.as_str())
    );
    assert_eq!(
        h.get("x-actor-id").map(String::as_str),
        Some(want_actor.as_str())
    );

    // a normal (not platform-owned) tenant still requires its generator binding
    let other = Uuid::new_v4();
    insert_tenant(&e.owner, other, &format!("Normal authoring {other}")).await;
    let other_sub = format!("u-admin-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &other_sub, other, "tenant_admin").await;
    let other_admin = person(&other_sub, &[]);
    let other_session = insert_session(&e, other, &other_sub, None).await;
    let (s, b) = send(
        &e.app,
        common::json(
            "POST",
            &format!("/api/authoring/sessions/{other_session}/messages"),
            Some(&other_admin),
            json!({"text": "Hello", "stream": false}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(
        b["error"]["code"],
        json!("generator_provider_missing"),
        "{b}"
    );
}

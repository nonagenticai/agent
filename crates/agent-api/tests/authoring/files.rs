//! Slice S2 tests: ja-files.1, ja-files.2 (DESIGN.md §6).
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_api::connectors::transport::Transport;
use agent_api::netguard::Policy;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{Value, json};
use uuid::Uuid;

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
}

async fn llm_chat(State(f): State<Arc<LlmFake>>, Json(_body): Json<Value>) -> Json<Value> {
    f.calls.fetch_add(1, Ordering::SeqCst);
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
    let llm = Arc::new(LlmFake {
        calls: AtomicUsize::new(0),
    });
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
    assert!(s.is_success(), "message: {s}: {b}");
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

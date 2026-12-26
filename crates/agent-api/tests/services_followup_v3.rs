//! Tenant-services contract v2 close-out (agent#261): contract pins, destination-policy convergence,
//! typed runtime refusals, RFC 9457 `/api/services*` problems (instance/request_id/Allow), truthful
//! draft probes, `media_discovery` catalogue parity and slot-sync block reasons computed outside DB
//! transactions.
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_api::error::ApiError;
use agent_api::services::{self, ServiceError, policy};
use agent_api::strata::{self, Service};
use agent_api::tenancy::begin_scoped;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

use crate::common;

const ADMIN: &str = "u-admin";

fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "PROVIDER_SECRET_KEYS".to_string(),
        format!(r#"{{"p1":"{key}"}}"#),
    );
    vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
}

async fn world() -> (common::TestEnv, Uuid, String) {
    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    common::insert_tenant(&e.owner, tenant, &format!("Followup3 {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);
    (e, tenant, admin)
}

async fn call(
    e: &common::TestEnv,
    method: &str,
    uri: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    common::send(&e.app, common::json(method, uri, Some(token), body)).await
}

struct Raw {
    status: StatusCode,
    content_type: String,
    headers: HeaderMap,
    body: Value,
}

async fn raw_with(
    e: &common::TestEnv,
    method: &str,
    uri: &str,
    token: Option<&str>,
    request_id: Option<&str>,
    body: Value,
) -> Raw {
    let mut req = common::json(method, uri, token, body);
    if let Some(id) = request_id {
        req.headers_mut()
            .insert("x-request-id", id.parse().expect("request id header"));
    }
    let resp = e.app.clone().oneshot(req).await.expect("router");
    let status = resp.status();
    let headers = resp.headers().clone();
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Raw {
        status,
        content_type,
        headers,
        body,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// @verify=TSA3.1.1
#[tokio::test]
async fn contract_v2_files_are_pinned() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/contracts/tenant-services/v1");
    let catalogue = std::fs::read(dir.join("catalogue.json")).expect("catalogue.json");
    let policy_json =
        std::fs::read(dir.join("destination-policy.json")).expect("destination-policy.json");
    let contract = std::fs::read(dir.join("contract.md")).expect("contract.md");
    assert_eq!(
        sha256_hex(&catalogue),
        "ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db"
    );
    assert_eq!(
        services::contract_sha256(&catalogue),
        "ec6699b7f134a52332d69ad1f856756b784da0302c0b93652c61a1e1ee1373db"
    );
    assert_eq!(
        sha256_hex(&policy_json),
        "dbc6f095fb67fb3c70e08a050d7e4c97c9e8642db2d876ebc7ccc4ffcaa14f0f"
    );
    assert_eq!(
        sha256_hex(&contract),
        "26c152110b7cb0da82c99bac51522027caedbddae5edd675803acbbb91949760"
    );
    let c: Value = serde_json::from_slice(&catalogue).expect("catalogue parses");
    let keys: Vec<&str> = c["services"]
        .as_array()
        .expect("services")
        .iter()
        .map(|s| s["key"].as_str().expect("key"))
        .collect();
    assert_eq!(keys.len(), 19, "19 canonical keys: {keys:?}");
    assert_eq!(keys[3], "gate_judge");
    assert_eq!(keys[15], "docling");
    assert_eq!(keys[16], "media_discovery");
    assert_eq!(keys[17], "strata_rag");
    let p: Value = serde_json::from_slice(&policy_json).expect("policy parses");
    assert_eq!(p["policy"]["query_string"], "allow_preserve");
    assert_eq!(p["policy"]["url_fragment"], "refuse");
    assert_eq!(p["policy"]["refuse_hosts"][0]["host"], "internal");
    assert_eq!(
        p["policy"]["refuse_hosts"][0]["reason_code"],
        "host_not_allowed"
    );
    for code in [
        "host_not_allowed",
        "invalid_url",
        "not_public",
        "unresolved_host",
    ] {
        assert!(p["reason_codes"].get(code).is_some(), "reason code {code}");
    }
}

/// @verify=TSA3.2.2
#[tokio::test]
async fn query_string_survives_join() {
    let base = "https://provider.example/v1?api-version=2024-02-01";
    assert_eq!(
        services::formats::join_url(base, "/v1/models"),
        "https://provider.example/v1/models?api-version=2024-02-01"
    );
    assert_eq!(
        services::formats::probe_url(base, "openai_chat").as_deref(),
        Some("https://provider.example/v1/models?api-version=2024-02-01")
    );
    assert_eq!(
        services::formats::chat_url(base, "openai_chat", "m").as_deref(),
        Some("https://provider.example/v1/chat/completions?api-version=2024-02-01")
    );
    // Base without a path keeps the query too.
    assert_eq!(
        services::formats::join_url(
            "https://provider.example?api-version=2024-02-01",
            "/v1/models"
        ),
        "https://provider.example/v1/models?api-version=2024-02-01"
    );
}

/// @verify=TSA3.2.3
#[tokio::test]
async fn strata_deployment_url_uses_pinned_policy_client() {
    // An http deployment URL is refused by the destination policy as insecure_scheme (no raw code as
    // the top-level type).
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        v.insert(
            "STRATA_RAG_URL".into(),
            "http://strata-rag.example.test:8092".into(),
        );
        v.insert("STRATA_RAG_TOKENS".into(), format!("{tenant}:tok"));
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Strata http {tenant}")).await;
    let err = strata::plane(&e.state, tenant, Service::Rag)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "destination_not_allowed", "{err}");
    assert!(err.to_string().contains("insecure_scheme"), "{err}");

    // An https deployment URL whose host resolves to a refused address is refused by the policy...
    let bad_host = format!("strata-bad-{}.example.test", Uuid::new_v4().simple());
    policy::allow_test_host_resolution(&bad_host, &["127.0.0.1".parse().unwrap()]);
    let tenant_bad = Uuid::new_v4();
    let e_bad = common::env_with(|v| {
        with_keys(v);
        v.insert("STRATA_RAG_URL".into(), format!("https://{bad_host}:8092"));
        v.insert("STRATA_RAG_TOKENS".into(), format!("{tenant_bad}:tok"));
    })
    .await;
    common::insert_tenant(
        &e_bad.owner,
        tenant_bad,
        &format!("Strata bad {tenant_bad}"),
    )
    .await;
    let err = strata::plane(&e_bad.state, tenant_bad, Service::Rag)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "destination_not_allowed", "{err}");
    assert!(err.to_string().contains("loopback"), "{err}");

    // ...and an allowed https deployment URL is admitted and pinned through the policy client.
    let good_host = format!("strata-good-{}.example.test", Uuid::new_v4().simple());
    policy::allow_test_host_resolution(&good_host, &["10.0.0.5".parse().unwrap()]);
    let tenant_good = Uuid::new_v4();
    let e_good = common::env_with(|v| {
        with_keys(v);
        v.insert("STRATA_RAG_URL".into(), format!("https://{good_host}:8092"));
        v.insert("STRATA_RAG_TOKENS".into(), format!("{tenant_good}:tok"));
    })
    .await;
    common::insert_tenant(
        &e_good.owner,
        tenant_good,
        &format!("Strata good {tenant_good}"),
    )
    .await;
    let plane = strata::plane(&e_good.state, tenant_good, Service::Rag)
        .await
        .unwrap();
    assert_eq!(plane.base_url(), format!("https://{good_host}:8092"));
    assert_eq!(plane.bearer(), Some("tok"));
}

/// @verify=TSA3.2.4
#[tokio::test]
async fn runtime_refusal_is_typed_destination_not_allowed() {
    let (e, tenant, _admin) = world().await;

    // A tenant row naming a loopback destination: resolving the runtime endpoint then building the
    // pinned client answers typed 422 destination_not_allowed with the reason in the detail.
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("acme"),
        "openai_chat",
        "https://240.0.0.1/v1",
        "m",
        "secret",
    )
    .await;
    sqlx::query(
        "UPDATE tenant_service_endpoint SET destination_url = 'https://127.0.0.1:9/v1' \
          WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let ep = services::resolve_endpoint(
        &mut tx,
        e.state.provider_keyring.as_deref(),
        tenant,
        "llm_small",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let err = services::pinned_client(&ep.destination_url, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(
        err.status_and_code(),
        (StatusCode::UNPROCESSABLE_ENTITY, "destination_not_allowed"),
        "{err}"
    );
    assert!(err.to_string().contains("loopback"), "{err}");
    assert_ne!(err.code(), "loopback");

    // A reserved/non-public address is the same typed refusal, never `not_public` as the type.
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("acme"),
        "openai_chat",
        "https://240.0.0.1/v1",
        "m",
        "secret",
    )
    .await;
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let ep = services::resolve_endpoint(
        &mut tx,
        e.state.provider_keyring.as_deref(),
        tenant,
        "llm_small",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let err = services::pinned_client(&ep.destination_url, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "destination_not_allowed", "{err}");
    assert!(err.to_string().contains("not_public"), "{err}");
    assert_ne!(err.code(), "not_public");

    // A host that does not resolve is 503 unavailable with unresolved_host in the detail.
    let host = format!("missing-{}.example", Uuid::new_v4().simple());
    policy::fail_test_host_resolution(&host);
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("acme"),
        "openai_chat",
        &format!("https://{host}/v1"),
        "m",
        "secret",
    )
    .await;
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let ep = services::resolve_endpoint(
        &mut tx,
        e.state.provider_keyring.as_deref(),
        tenant,
        "llm_small",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let err = services::pinned_client(&ep.destination_url, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(
        err.status_and_code(),
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        "{err}"
    );
    assert!(err.to_string().contains("unresolved_host"), "{err}");
}

fn allow_set(raw: &Raw) -> BTreeSet<String> {
    raw.headers
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// @verify=TSA3.3.1
#[tokio::test]
async fn services_problems_carry_instance_request_id_and_allow() {
    let (e, _tenant, admin) = world().await;

    // A validation refusal is a problem with instance and request_id.
    let r = raw_with(
        &e,
        "PUT",
        "/api/services/llm_medium",
        Some(&admin),
        Some("req-261-validate"),
        json!({}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.body);
    assert_eq!(r.content_type, "application/problem+json");
    assert_eq!(r.body["type"], "missing_required_field", "{:?}", r.body);
    assert_eq!(r.body["instance"], "/api/services/llm_medium");
    assert_eq!(r.body["request_id"], "req-261-validate");
    assert_eq!(
        r.headers.get("x-request-id").and_then(|v| v.to_str().ok()),
        Some("req-261-validate")
    );

    // An unknown subpath under /api/services is an RFC 9457 404 problem.
    let r = raw_with(
        &e,
        "GET",
        "/api/services/llm_medium/unknown/path",
        Some(&admin),
        Some("req-261-404"),
        json!({}),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
    assert_eq!(r.content_type, "application/problem+json");
    assert_eq!(r.body["type"], "not_found", "{:?}", r.body);
    assert_eq!(r.body["instance"], "/api/services/llm_medium/unknown/path");
    assert_eq!(r.body["request_id"], "req-261-404");

    // A trailing slash on the collection or a service path is a 404 problem too.
    for (path, rid) in [
        ("/api/services/", "req-261-slash-a"),
        ("/api/services/llm_medium/", "req-261-slash-b"),
    ] {
        let r = raw_with(&e, "GET", path, Some(&admin), Some(rid), json!({})).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {:?}", r.body);
        assert_eq!(r.content_type, "application/problem+json", "{path}");
        assert_eq!(r.body["type"], "not_found", "{path}: {:?}", r.body);
        assert_eq!(r.body["instance"], path);
        assert_eq!(r.body["request_id"], rid);
    }

    // A wrong method is a problem 405 carrying the RFC-required Allow header.
    let r = raw_with(
        &e,
        "PUT",
        "/api/services",
        Some(&admin),
        Some("req-261-405a"),
        json!({}),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{:?}", r.body);
    assert_eq!(r.content_type, "application/problem+json");
    assert_eq!(r.body["type"], "method_not_allowed", "{:?}", r.body);
    assert_eq!(r.body["instance"], "/api/services");
    assert_eq!(r.body["request_id"], "req-261-405a");
    assert_eq!(allow_set(&r), BTreeSet::from(["GET".to_string()]));

    let r = raw_with(
        &e,
        "POST",
        "/api/services/llm_medium",
        Some(&admin),
        Some("req-261-405b"),
        json!({}),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{:?}", r.body);
    assert_eq!(r.content_type, "application/problem+json");
    assert_eq!(
        allow_set(&r),
        BTreeSet::from(["GET".to_string(), "PUT".to_string(), "DELETE".to_string()])
    );

    let r = raw_with(
        &e,
        "GET",
        "/api/services/llm_medium/test",
        Some(&admin),
        Some("req-261-405c"),
        json!({}),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{:?}", r.body);
    assert_eq!(r.content_type, "application/problem+json");
    assert_eq!(allow_set(&r), BTreeSet::from(["POST".to_string()]));

    // A request without X-Request-Id gets a generated id in the body and the echoed header.
    let r = raw_with(
        &e,
        "GET",
        "/api/services/llm_medium/extra",
        Some(&admin),
        None,
        json!({}),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let generated = r.body["request_id"].as_str().expect("generated request_id");
    assert!(!generated.is_empty());
    assert_eq!(
        r.headers.get("x-request-id").and_then(|v| v.to_str().ok()),
        Some(generated)
    );

    // ERR-2: Retry-After survives the ApiError -> ServiceError conversion.
    let resp = ServiceError::from(ApiError::Unavailable(
        "unavailable",
        "busy".into(),
        Some(17),
    ))
    .into_response();
    assert_eq!(
        resp.headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("17")
    );
}

/// @verify=TSA3.4.1
#[tokio::test]
async fn draft_probe_never_echoes_draft_destination() {
    let (e, tenant, admin) = world().await;
    let draft = "https://127.0.0.1:9/v1";

    // No stored row: the probe reports null, not the draft destination.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        &admin,
        json!({"destination_url": draft, "token": "draft-secret"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "draft", "{b}");
    assert_eq!(b["state"], "destination_not_allowed", "{b}");
    assert!(
        b["destination_url"].is_null(),
        "never echoes the draft: {b}"
    );

    // A stored row: the probe reports the stored destination, never the draft one.
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("acme"),
        "openai_chat",
        "https://stored.example/v1",
        "m",
        "stored-token",
    )
    .await;
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        &admin,
        json!({"destination_url": draft}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "draft", "{b}");
    assert_eq!(b["state"], "destination_not_allowed", "{b}");
    assert_eq!(b["destination_url"], "https://stored.example/v1", "{b}");
}

/// @verify=TSA3.4.2
#[tokio::test]
async fn any_draft_field_marks_source_draft() {
    let (e, tenant, admin) = world().await;
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("acme"),
        "openai_chat",
        "https://240.0.0.1/v1",
        "m",
        "stored-token",
    )
    .await;

    // A body carrying only `model` (any draft field) probes with source `draft`.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        &admin,
        json!({"model": "other-model"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "draft", "{b}");
    assert_eq!(b["destination_url"], "https://240.0.0.1/v1", "{b}");

    // No draft field probes the stored registration (`source: tenant`).
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
}

/// @verify=TSA3.4.3
#[tokio::test]
async fn draft_probe_refuses_overlong_field() {
    let (e, _tenant, admin) = world().await;
    let model = "m".repeat(300);
    let r = raw_with(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        Some(&admin),
        None,
        json!({"model": model, "destination_url": "https://127.0.0.1:9/v1"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.body);
    assert_eq!(r.content_type, "application/problem+json");
    assert_eq!(r.body["type"], "invalid_field", "{:?}", r.body);
    assert_eq!(r.body["errors"][0]["field"], "model", "{:?}", r.body);

    let url = format!("https://provider.example/{}", "a".repeat(2100));
    let r = raw_with(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        Some(&admin),
        None,
        json!({"destination_url": url}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.body);
    assert_eq!(r.body["type"], "invalid_field", "{:?}", r.body);
    assert_eq!(
        r.body["errors"][0]["field"], "destination_url",
        "{:?}",
        r.body
    );
}

/// @verify=TSA3.4.4
#[tokio::test]
async fn strata_absent_row_probe_source() {
    let (e, _tenant, admin) = world().await;
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "standard_dependency", "{b}");
    assert_eq!(b["state"], "unconfigured", "{b}");
    assert!(b["destination_url"].is_null(), "{b}");
}

/// @verify=TSA3.5.1
#[tokio::test]
async fn media_discovery_registers_lists_and_probes() {
    let hits: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct Fake {
        hits: Arc<Mutex<Vec<(String, String)>>>,
        count: Arc<AtomicUsize>,
    }
    async fn health(State(f): State<Fake>, headers: HeaderMap) -> StatusCode {
        f.count.fetch_add(1, Ordering::SeqCst);
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        f.hits.lock().unwrap().push(("/health".to_string(), auth));
        StatusCode::OK
    }
    let fake_state = Fake {
        hits: hits.clone(),
        count: count.clone(),
    };
    let app = Router::new()
        .route("/health", get(health))
        .with_state(fake_state);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    common::services::allow_loopback_url(&base);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let (e, tenant, admin) = world().await;

    // Absent row: unconfigured, no request sent.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/media_discovery/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "unconfigured", "{b}");
    assert_eq!(b["state"], "unconfigured", "{b}");
    assert_eq!(count.load(Ordering::SeqCst), 0, "no probe on an absent row");

    // PUT with destination_url and token registers it (no slot sync).
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/media_discovery",
        &admin,
        json!({"destination_url": base, "token": "md-secret"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["service"], "media_discovery", "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    assert_eq!(b["destination_url"], base, "{b}");
    let outbox: i64 =
        sqlx::query_scalar("SELECT count(*) FROM provision_outbox WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(outbox, 0, "media_discovery has slot_sync null");

    // Listed in catalogue order: 19 keys (gate_judge in the LLM group after llm_large); media_discovery sits
    // between docling and strata_rag.
    let (s, list) = common::send(&e.app, common::get("/api/services", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let items = list["services"].as_array().expect("services");
    assert_eq!(items.len(), 19, "{list}");
    let keys: Vec<&str> = items
        .iter()
        .map(|v| v["service"].as_str().unwrap_or(""))
        .collect();
    let idx = keys
        .iter()
        .position(|k| *k == "media_discovery")
        .expect("media_discovery listed");
    assert_eq!(keys[idx - 1], "docling");
    assert_eq!(keys[idx + 1], "strata_rag");

    // The test probe targets GET /health with the format's Bearer token.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/media_discovery/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    assert_eq!(b["http_status"], 200, "{b}");
    let seen = hits.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, "/health");
    assert_eq!(seen[0].1, "Bearer md-secret");
}

/// @verify=W1JUDGE-SVC-1
#[tokio::test]
async fn gate_judge_registers_lists_and_probes_write_only() {
    let hits: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct Fake {
        hits: Arc<Mutex<Vec<(String, String)>>>,
        count: Arc<AtomicUsize>,
    }
    async fn health(State(f): State<Fake>, headers: HeaderMap) -> StatusCode {
        f.count.fetch_add(1, Ordering::SeqCst);
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        f.hits.lock().unwrap().push(("/health".to_string(), auth));
        StatusCode::OK
    }
    let fake_state = Fake {
        hits: hits.clone(),
        count: count.clone(),
    };
    let app = Router::new()
        .route("/health", get(health))
        .with_state(fake_state);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    common::services::allow_loopback_url(&base);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let (e, tenant, admin) = world().await;

    // Absent row: unconfigured, no probe request.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/gate_judge/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "unconfigured", "{b}");
    assert_eq!(b["state"], "unconfigured", "{b}");
    assert_eq!(count.load(Ordering::SeqCst), 0, "no probe on an absent row");

    // PUT registers the 19th service (the 0307 CHECK accepts gate_judge) with a write-only token.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/gate_judge",
        &admin,
        json!({
            "destination_url": base,
            "provider": "inference-router",
            "api_format": "inference_router",
            "model": "local-llm",
            "token": "gj-secret",
            "settings": {}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["service"], "gate_judge", "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    assert!(b.get("token").is_none(), "{b}");
    assert!(!b.to_string().contains("gj-secret"), "{b}");

    // Read back: write-only token never returned; listed 19th in catalogue order.
    let (s, got) = common::send(
        &e.app,
        common::get("/api/services/gate_judge", Some(&admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{got}");
    assert_eq!(got["token_present"], true, "{got}");
    assert!(!got.to_string().contains("gj-secret"), "{got}");
    let (s, list) = common::send(&e.app, common::get("/api/services", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let items = list["services"].as_array().expect("services");
    assert_eq!(items.len(), 19, "{list}");
    assert_eq!(items[3]["service"], "gate_judge", "{list}");
    let outbox: i64 =
        sqlx::query_scalar("SELECT count(*) FROM provision_outbox WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(outbox, 0, "gate_judge has slot_sync null");

    // The probe uses the inference_router /health path with the format's Bearer token.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/gate_judge/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    assert_eq!(b["http_status"], 200, "{b}");
    let seen = hits.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, "/health");
    assert_eq!(seen[0].1, "Bearer gj-secret");
}

/// @verify=TSA3.6.1
#[tokio::test]
async fn slot_block_reasons_computed_outside_connection() {
    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    let f = common::design_contract::new_job_for(&e, tenant).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);
    let host = format!("ready-probe-{}.example", Uuid::new_v4().simple());
    policy::allow_test_host_resolution(&host, &["93.184.216.34".parse().unwrap()]);
    sqlx::query(
        "UPDATE tenant_service_endpoint SET destination_url = $2 \
          WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(tenant)
    .bind(format!("https://{host}/v1"))
    .execute(&e.owner)
    .await
    .unwrap();

    let seen: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let owner = e.owner.clone();
        let target = host.clone();
        let seen = seen.clone();
        policy::set_test_host_resolution_probe(move |h| {
            let owner = owner.clone();
            let target = target.clone();
            let seen = seen.clone();
            Box::pin(async move {
                if h != target {
                    return;
                }
                let open: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                      WHERE datname = current_database() AND usename = 'agent_app' \
                        AND pid <> pg_backend_pid() AND xact_start IS NOT NULL",
                )
                .fetch_one(&owner)
                .await
                .unwrap();
                seen.lock().unwrap().push(open);
            }) as Pin<Box<dyn Future<Output = ()> + Send>>
        });
    }

    let uri = format!("/api/jobs/{}/readiness/board?of=draft", f.job.job_key);
    let (s, b) = common::send(&e.app, common::get(&uri, Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let checks = seen.lock().unwrap().clone();
    assert!(
        !checks.is_empty(),
        "the host resolver ran while evaluating readiness slot block reasons"
    );
    assert!(
        checks.iter().all(|&open| open == 0),
        "no agent_app transaction was open when slot-sync block reasons were resolved: {checks:?}"
    );
}

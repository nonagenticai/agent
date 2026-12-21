//! Tenant services v1 (issue #180): BYO service registry, write-only tokens, destination policy,
//! migration backfill and runtime resolution (including the unconfigured typed refusal and strata's
//! standard dependency override).
use crate::common;

use std::collections::HashMap;

use agent_api::design::{DesignOf, JobRef};
use agent_api::providers::llm::{self, Use};
use agent_api::providers::secret::{self, SecretKind};
use agent_api::services;
use agent_api::strata::{self, Service};
use agent_api::tenancy::begin_scoped;
use axum::http::StatusCode;
use base64::Engine as _;
use serde_json::{Value, json};
use uuid::Uuid;

const ADMIN: &str = "u-admin";
const OBSERVER: &str = "u-observer";

fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "PROVIDER_SECRET_KEYS".to_string(),
        format!(r#"{{"p1":"{key}"}}"#),
    );
    vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
}

fn keyring() -> agent_api::crypto::keyring::Keyring {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    let raw = format!(r#"{{"p1":"{key}"}}"#);
    let set = agent_api::crypto::keyring::KeySet::parse(
        agent_api::crypto::keyring::Purpose::ProviderSecret,
        Some(&raw),
        Some("p1"),
    )
    .unwrap()
    .unwrap();
    agent_api::crypto::keyring::Keyring::new(
        agent_api::crypto::keyring::Purpose::ProviderSecret,
        &set,
    )
}

async fn world() -> (common::TestEnv, Uuid, String, String) {
    let tenant = Uuid::new_v4();
    let e = common::env_with(with_keys).await;
    common::insert_tenant(&e.owner, tenant, &format!("Services {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    common::insert_user(&e.owner, OBSERVER, tenant, "tenant_user").await;
    let admin = common::person(ADMIN, &[]);
    let observer = common::person(OBSERVER, &[]);
    (e, tenant, admin, observer)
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

#[tokio::test]
async fn a_model_service_without_a_tenant_row_is_unconfigured() {
    let (e, tenant, _admin, _observer) = world().await;
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let job = JobRef {
        id: Uuid::new_v4(),
        key: "any".into(),
    };
    let err = llm::resolve(
        &mut tx,
        &e.state,
        tenant,
        &job,
        Use::Qualify,
        &DesignOf::Live,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.status_and_code(),
        (StatusCode::SERVICE_UNAVAILABLE, "unconfigured")
    );
    drop(tx);
}

#[tokio::test]
async fn services_api_is_write_only_for_tokens_and_guards_destinations() {
    let (e, tenant, admin, observer) = world().await;

    // Role guard uses the contract error shape.
    let (s, b) = common::send(&e.app, common::get("/api/services", Some(&observer))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "forbidden", "{b}");

    // A first save with a token succeeds; no response ever carries the token.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_small",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "model-name",
            "token": "write-only-secret-123",
            "settings": {}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["service"], "llm_small");
    assert_eq!(b["source"], "tenant");
    assert_eq!(b["token_present"], true);
    assert!(b.get("token").is_none());
    assert!(!b.to_string().contains("write-only-secret-123"), "{b}");

    // Read back and list: no token, catalogue order.
    let (s, got) = common::send(&e.app, common::get("/api/services/llm_small", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{got}");
    assert_eq!(got["token_present"], true);
    assert!(!got.to_string().contains("write-only-secret-123"), "{got}");
    let (s, list) = common::send(&e.app, common::get("/api/services", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let items = list["services"].as_array().unwrap();
    assert_eq!(items.len(), 17);
    assert_eq!(items[0]["service"], "llm_small");
    assert_eq!(items[16]["service"], "strata_ingest");
    assert_eq!(items[0]["token_present"], true);
    let first_sealed: Option<String> = sqlx::query_scalar(
        "SELECT token_sealed FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert!(
        first_sealed
            .as_deref()
            .is_some_and(|x| x.starts_with("v2:"))
    );

    // Blank/omitted token preserves the stored credential.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_small",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "model-name-2",
            "token": "   "
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], true);
    assert_eq!(b["model"], "model-name-2");
    let kept_sealed: Option<String> = sqlx::query_scalar(
        "SELECT token_sealed FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        kept_sealed, first_sealed,
        "blank token preserves the stored bytes"
    );

    // clear_token deletes the token and cannot be combined with a new token.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/image_gen",
        &admin,
        json!({
            "destination_url": "https://images.example/v1",
            "model": "image-model",
            "token": "image-token"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], true);
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/image_gen",
        &admin,
        json!({
            "destination_url": "https://images.example/v1",
            "model": "image-model",
            "token": "another-token",
            "clear_token": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["code"], "clear_token_conflict", "{b}");
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/image_gen",
        &admin,
        json!({
            "destination_url": "https://images.example/v1",
            "model": "image-model",
            "clear_token": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], false);

    // A refused destination returns destination_not_allowed in the contract shape.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://127.0.0.1/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["code"], "destination_not_allowed", "{b}");
    assert_eq!(b["fields"][0]["field"], "destination_url", "{b}");

    // The probe accepts a draft destination/token, reports destination_not_allowed for loopback,
    // and never echoes the draft token or persists it.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_small/test",
        &admin,
        json!({
            "destination_url": "https://127.0.0.1/v1",
            "token": "draft-secret-never-stored"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["service"], "llm_small");
    assert_eq!(b["source"], "draft");
    assert_eq!(b["state"], "destination_not_allowed");
    assert!(!b.to_string().contains("draft-secret-never-stored"), "{b}");
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT token_sealed FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(stored, first_sealed, "draft test never persists");

    // A missing row tests as unconfigured without any request.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_large/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "unconfigured");
    assert_eq!(b["state"], "unconfigured");

    // Closed validation and typed errors.
    for (uri, body, want) in [
        ("/api/services/unknown", json!({}), "unknown_service"),
        (
            "/api/services/llm_large",
            json!({
                "destination_url": "https://provider.example/v1",
                "provider": "acme",
                "api_format": "openai_chat",
                "model": "m"
            }),
            "token_required",
        ),
        (
            "/api/services/embedding",
            json!({
                "destination_url": "https://provider.example/v1",
                "model": "e",
                "token": "t",
                "settings": {"unknown": 1}
            }),
            "unknown_setting",
        ),
        (
            "/api/services/embedding",
            json!({
                "destination_url": "https://provider.example/v1",
                "model": "e",
                "token": "t",
                "settings": {"dimensions": 0}
            }),
            "invalid_setting",
        ),
        (
            "/api/services/embedding",
            json!({
                "destination_url": "https://provider.example/v1",
                "model": "e",
                "api_format": "openai_chat",
                "token": "t"
            }),
            "invalid_format",
        ),
        (
            "/api/services/embedding",
            json!({
                "destination_url": "https://provider.example/v1",
                "model": "e",
                "token": "t",
                "mystery": true
            }),
            "invalid_field",
        ),
    ] {
        let (s, b) = call(&e, "PUT", uri, &admin, body).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {b}");
        assert_eq!(b["code"], want, "{uri}: {b}");
    }

    // Runtime resolution reads the tenant service row: Use::Qualify -> llm_small and opens the token.
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let job = JobRef {
        id: Uuid::new_v4(),
        key: "any".into(),
    };
    let r = llm::resolve(
        &mut tx,
        &e.state,
        tenant,
        &job,
        Use::Qualify,
        &DesignOf::Live,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r.service, "llm_small");
    assert_eq!(r.base_url, "https://provider.example/v1");
    assert_eq!(r.model, "model-name-2");
    assert_eq!(r.api_format, "openai_chat");
    assert_eq!(
        r.key.as_ref().map(|k| k.expose()),
        Some("write-only-secret-123")
    );
    drop(tx);
}

#[tokio::test]
async fn migrated_provider_rows_keep_credential_and_map_to_tiers() {
    let (e, tenant, _admin, _observer) = world().await;
    let kr = keyring();
    let id_openai = Uuid::new_v4();
    let id_laya = Uuid::new_v4();
    let id_w2v = Uuid::new_v4();
    let sealed_openai = secret::seal(
        Some(&kr),
        tenant,
        SecretKind::LlmKey,
        id_openai,
        "legacy-openai-key",
    )
    .unwrap();
    let sealed_laya = secret::seal(
        Some(&kr),
        tenant,
        SecretKind::LlmKey,
        id_laya,
        "legacy-laya-key",
    )
    .unwrap();
    let sealed_w2v = secret::seal(
        Some(&kr),
        tenant,
        SecretKind::LlmKey,
        id_w2v,
        "legacy-w2v-key",
    )
    .unwrap();
    let providers = [
        (
            id_openai,
            "Legacy OpenAI",
            "openai",
            "https://legacy.example/v1/",
            vec!["m2".to_string(), "legacy-model-fallback".to_string()],
            Some(&sealed_openai),
        ),
        (
            id_laya,
            "Legacy Laya",
            "laya",
            "https://laya.example",
            vec!["jev-latest".to_string()],
            Some(&sealed_laya),
        ),
        (
            id_w2v,
            "Legacy speech",
            "w2v",
            "https://speech.example",
            vec!["whisper".to_string()],
            Some(&sealed_w2v),
        ),
    ];
    for (id, name, kind, base, models, sealed) in providers {
        sqlx::query(
            "INSERT INTO llm_provider (tenant_id, id, name, kind, base_url, models, secret_sealed, secret_fpr, \
                                       secret_updated_at, updated_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now(), 'legacy')",
        )
        .bind(tenant)
        .bind(id)
        .bind(name)
        .bind(kind)
        .bind(base)
        .bind(&models)
        .bind(sealed.map(|s| s.sealed.as_str()))
        .bind(sealed.map(|s| s.fingerprint.as_str()))
        .execute(&e.owner)
        .await
        .unwrap();
    }
    for (use_name, pid, model, voice) in [
        ("qualify", id_openai, Some("q-model"), None),
        ("generator", id_openai, None::<&str>, None),
        ("gates", id_laya, Some("jev-latest"), None),
        ("asr", id_w2v, Some("whisper"), None),
        ("tts", id_w2v, Some("tts-model"), Some("alloy")),
    ] {
        sqlx::query(
            "INSERT INTO llm_use_binding (tenant_id, \"use\", provider_id, model, voice, updated_by) \
             VALUES ($1, $2, $3, $4, $5, 'legacy')",
        )
        .bind(tenant)
        .bind(use_name)
        .bind(pid)
        .bind(model)
        .bind(voice)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    let secret_id = Uuid::new_v4();
    let sealed_slot = secret::seal(
        Some(&kr),
        tenant,
        SecretKind::SlotKey,
        secret_id,
        "legacy-slot-key",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'embed', $3, $4, 'legacy')",
    )
    .bind(tenant)
    .bind(secret_id)
    .bind(&sealed_slot.sealed)
    .bind(&sealed_slot.fingerprint)
    .execute(&e.owner)
    .await
    .unwrap();
    for (slot, service, kind, model, secret) in [
        (
            "embed",
            "strata_rag",
            "openai_compatible",
            "slot-embed-model",
            Some(secret_id),
        ),
        ("rerank", "strata_rag", "cohere", "slot-rerank-model", None),
        (
            "chat",
            "strata_rag",
            "openai_compatible",
            "slot-chat-model",
            None,
        ),
        (
            "ocr",
            "strata_ingest",
            "mistral_ocr",
            "slot-ocr-model",
            None,
        ),
        (
            "vision",
            "strata_ingest",
            "openai_compatible",
            "slot-vision-model",
            None,
        ),
        (
            "transcribe",
            "strata_ingest",
            "openai_compatible",
            "slot-transcribe-model",
            None,
        ),
    ] {
        sqlx::query(
            "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                        version, updated_by, source) \
             VALUES ($1, $2, $3, true, $4, 'https://slot.example/v1', $5, $6, 1, 'legacy', 'tenant')",
        )
        .bind(tenant)
        .bind(slot)
        .bind(service)
        .bind(kind)
        .bind(model)
        .bind(secret)
        .execute(&e.owner)
        .await
        .unwrap();
    }

    // Re-run the expand migration's backfill (the migration itself already ran at boot, before these rows).
    sqlx::raw_sql(include_str!(
        "../migrations/0300_tenant_service_endpoint.sql"
    ))
    .execute(&e.owner)
    .await
    .unwrap();

    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let rows = services::rows(&mut tx, tenant).await.unwrap();
    drop(tx);
    let find = |key: &str| {
        rows.iter()
            .find(|r| r.service == key)
            .unwrap_or_else(|| panic!("no {key}"))
    };
    let small = find("llm_small");
    assert_eq!(small.provider.as_deref(), Some("openai"));
    assert_eq!(small.api_format.as_deref(), Some("openai_chat"));
    assert_eq!(
        small.destination_url.as_deref(),
        Some("https://legacy.example/v1")
    );
    assert_eq!(small.model.as_deref(), Some("q-model"));
    assert_eq!(
        small.token_aad,
        Some(format!("{tenant}:llm_key:{id_openai}"))
    );
    assert_eq!(
        small.token_sealed.as_deref(),
        Some(sealed_openai.sealed.as_str())
    );

    // generator wins over the chat slot for the shared llm_medium key; model NULL falls back to models[1].
    let medium = find("llm_medium");
    assert_eq!(medium.model.as_deref(), Some("m2"));
    assert_eq!(
        medium.destination_url.as_deref(),
        Some("https://legacy.example/v1")
    );

    let decision = find("decision_model");
    assert_eq!(decision.api_format.as_deref(), Some("systemone_jev"));
    assert_eq!(decision.model.as_deref(), Some("jev-latest"));
    assert_eq!(
        decision.token_aad,
        Some(format!("{tenant}:llm_key:{id_laya}"))
    );

    let asr = find("asr");
    assert_eq!(asr.api_format.as_deref(), Some("/v1/audio/transcriptions"));
    assert_eq!(asr.model.as_deref(), Some("whisper"));
    assert_eq!(asr.token_aad, Some(format!("{tenant}:llm_key:{id_w2v}")));

    let tts = find("tts");
    assert_eq!(tts.api_format.as_deref(), Some("/api/tts/synthesize"));
    assert_eq!(tts.model.as_deref(), Some("tts-model"));
    assert_eq!(tts.settings["voice"], "alloy");

    let embedding = find("embedding");
    assert_eq!(embedding.api_format.as_deref(), Some("openai_embeddings"));
    assert_eq!(embedding.model.as_deref(), Some("slot-embed-model"));
    assert_eq!(embedding.settings["dimensions"], 1024);
    assert_eq!(
        embedding.token_aad,
        Some(format!("{tenant}:slot_key:{secret_id}"))
    );
    assert_eq!(
        embedding.token_sealed.as_deref(),
        Some(sealed_slot.sealed.as_str())
    );
    for (key, model) in [
        ("reranker", "slot-rerank-model"),
        ("ocr", "slot-ocr-model"),
        ("vlm", "slot-vision-model"),
    ] {
        assert_eq!(find(key).model.as_deref(), Some(model), "{key}");
    }

    // The legacy sealed credentials still open through the runtime resolver.
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let ep = services::resolve_endpoint(
        &mut tx,
        e.state.provider_keyring.as_deref(),
        tenant,
        "llm_small",
    )
    .await
    .unwrap();
    assert_eq!(ep.token.as_deref(), Some("legacy-openai-key"));
    let ep = services::resolve_endpoint(
        &mut tx,
        e.state.provider_keyring.as_deref(),
        tenant,
        "embedding",
    )
    .await
    .unwrap();
    assert_eq!(ep.token.as_deref(), Some("legacy-slot-key"));
    drop(tx);
}

#[tokio::test]
async fn optional_fields_are_enforced_and_cleared_required_token_is_typed() {
    let (e, tenant, admin, _observer) = world().await;

    // A field outside the service's required/optional fields is refused.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://embed.example/v1",
            "provider": "acme",
            "model": "embed-1",
            "token": "embed-token"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["code"], "invalid_field", "{b}");
    assert_eq!(b["fields"][0]["field"], "provider", "{b}");
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/embedding/test",
        &admin,
        json!({"provider": "acme"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["code"], "invalid_field", "{b}");

    // clear_token keeps its contract behavior (deletes the token) on a required-token service;
    // runtime resolution then answers the typed token_required instead of "provider missing".
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_small",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "token-to-clear"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_small",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "clear_token": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], false, "{b}");
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    let job = JobRef {
        id: Uuid::new_v4(),
        key: "any".into(),
    };
    let err = llm::resolve(
        &mut tx,
        &e.state,
        tenant,
        &job,
        Use::Qualify,
        &DesignOf::Live,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "token_required");
    drop(tx);
}

#[tokio::test]
async fn strata_override_requires_tenant_token_and_policy_checks_destination() {
    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Strata {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    // Token-only override uses the deployment URL with the tenant token (runtime and probe).
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"token": "tenant-only-token"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    let plane = strata::plane(&e.state, tenant, Service::Rag).await.unwrap();
    assert_eq!(plane.base_url(), fake.rag_url.trim_end_matches('/'));
    assert_eq!(plane.bearer(), Some("tenant-only-token"));
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(
        b["destination_url"],
        fake.rag_url.trim_end_matches('/'),
        "{b}"
    );

    // A tenant destination URL without a tenant token is never probed or called with a
    // deployment/minted token: runtime answers unconfigured and probe makes no request.
    let (s, b) = call(&e, "DELETE", "/api/services/strata_rag", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"destination_url": "https://10.0.0.5"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], false, "{b}");
    let err = strata::plane(&e.state, tenant, Service::Rag)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unconfigured");
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/strata_rag/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["state"], "unconfigured", "{b}");
    assert_eq!(b["destination_url"], "https://10.0.0.5", "{b}");

    // A tenant destination URL that bypasses write validation is still refused by the destination
    // policy at resolution (loopback is never allowed).
    let (s, b) = call(&e, "DELETE", "/api/services/strata_rag", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"token": "tenant-only-token"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    sqlx::query(
        "UPDATE tenant_service_endpoint SET destination_url = 'https://127.0.0.1' \
          WHERE tenant_id = $1 AND service = 'strata_rag'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let err = strata::plane(&e.state, tenant, Service::Rag)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "loopback");
}

#[tokio::test]
async fn slot_sync_omits_api_key_when_token_is_unchanged() {
    let (e, tenant, admin, _observer) = world().await;
    let body = json!({
        "destination_url": "https://provider.example/v1",
        "provider": "acme",
        "api_format": "openai_chat",
        "model": "m",
        "token": "slot-secret"
    });
    let (s, b) = call(&e, "PUT", "/api/services/llm_medium", &admin, body.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let slot = payload["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["slot"] == "chat")
        .unwrap();
    assert!(slot["key_ref"].is_string(), "{slot}");
    let secret_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT secret_id FROM provider_slot WHERE tenant_id = $1 AND slot = 'chat'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert!(secret_id.is_some());

    let keep = json!({
        "destination_url": "https://provider.example/v1",
        "provider": "acme",
        "api_format": "openai_chat",
        "model": "m"
    });
    let (s, b) = call(&e, "PUT", "/api/services/llm_medium", &admin, keep).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let slot = payload["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["slot"] == "chat")
        .unwrap();
    assert!(!slot["key_ref"].is_string(), "{slot}");
    let kept_secret: Option<Uuid> = sqlx::query_scalar(
        "SELECT secret_id FROM provider_slot WHERE tenant_id = $1 AND slot = 'chat'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(kept_secret, secret_id);
}

#[tokio::test]
async fn strata_remains_a_standard_dependency_with_an_optional_tenant_override() {
    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Strata {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    let (s, b) = common::send(
        &e.app,
        common::get("/api/services/strata_rag", Some(&admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "standard_dependency", "{b}");

    let plane = strata::plane(&e.state, tenant, Service::Rag).await.unwrap();
    let standard_token = common::strata_fake::rag_token(tenant);
    assert_eq!(plane.base_url(), fake.rag_url.trim_end_matches('/'));
    assert_eq!(plane.bearer(), Some(standard_token.as_str()));

    // Tenant override wins for both base URL and token.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({
            "destination_url": "https://10.0.0.5",
            "token": "tenant-rag-token"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    assert!(!b.to_string().contains("tenant-rag-token"), "{b}");
    let plane = strata::plane(&e.state, tenant, Service::Rag).await.unwrap();
    assert_eq!(plane.base_url(), "https://10.0.0.5");
    assert_eq!(plane.bearer(), Some("tenant-rag-token"));

    // DELETE removes the override and restores the standard dependency.
    let (s, b) = call(&e, "DELETE", "/api/services/strata_rag", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "standard_dependency", "{b}");
    let plane = strata::plane(&e.state, tenant, Service::Rag).await.unwrap();
    let standard_token = common::strata_fake::rag_token(tenant);
    assert_eq!(plane.base_url(), fake.rag_url.trim_end_matches('/'));
    assert_eq!(plane.bearer(), Some(standard_token.as_str()));
}

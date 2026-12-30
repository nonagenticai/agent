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
    assert_eq!(b["type"], "forbidden", "{b}");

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
    assert_eq!(items.len(), 19);
    assert_eq!(items[0]["service"], "llm_small");
    assert_eq!(items[3]["service"], "gate_judge");
    assert_eq!(items[16]["service"], "media_discovery");
    assert_eq!(items[18]["service"], "strata_ingest");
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
    assert_eq!(b["type"], "clear_token_conflict", "{b}");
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
    assert_eq!(b["type"], "destination_not_allowed", "{b}");
    assert_eq!(b["errors"][0]["field"], "destination_url", "{b}");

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
        assert_eq!(b["type"], want, "{uri}: {b}");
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
async fn legacy_backfill_preserves_tokens_and_0302_drops_legacy_tables() {
    // Build the pre-0300 schema, seed the legacy provider/slot rows, then run 0300 + 0302 as production will.
    let url = common::fresh_database().await;
    let owner = common::owner_pool(&url).await;
    sqlx::migrate!("./migrations")
        .run_to(299, &owner)
        .await
        .expect("migrate to 0299");
    let tenant = Uuid::new_v4();
    common::insert_tenant(&owner, tenant, &format!("Services {tenant}")).await;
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
        .execute(&owner)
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
        .execute(&owner)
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
    .execute(&owner)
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
        .execute(&owner)
        .await
        .unwrap();
    }
    sqlx::migrate!("./migrations")
        .run(&owner)
        .await
        .expect("0300 backfill then 0302 contract drop");

    for table in [
        "llm_provider",
        "llm_use_binding",
        "provider_slot",
        "provider_slot_secret",
        "provider_slot_remote",
    ] {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(format!("public.{table}"))
            .fetch_one(&owner)
            .await
            .unwrap();
        assert!(!exists, "{table} dropped by 0302");
    }
    let rls: bool = sqlx::query_scalar(
        "SELECT relrowsecurity FROM pg_class WHERE oid = 'public.tenant_service_endpoint'::regclass",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(rls, "tenant_service_endpoint keeps RLS");
    let policies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_policies WHERE schemaname = 'public' \
            AND tablename = 'tenant_service_endpoint' AND policyname = 'tenant_isolation'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(policies, 1);

    let mut conn = owner.acquire().await.unwrap();
    let rows = services::rows(&mut conn, tenant).await.unwrap();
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

    // The backfilled legacy sealed credentials still open through the runtime resolver (token_aad preserved).
    let ep = services::resolve_endpoint(&mut conn, Some(&kr), tenant, "llm_small")
        .await
        .unwrap();
    assert_eq!(ep.token.as_deref(), Some("legacy-openai-key"));
    let ep = services::resolve_endpoint(&mut conn, Some(&kr), tenant, "embedding")
        .await
        .unwrap();
    assert_eq!(ep.token.as_deref(), Some("legacy-slot-key"));
    drop(conn);

    let tables: Vec<String> = sqlx::query_scalar("SELECT unnest(agent_tenant_tables())")
        .fetch_all(&owner)
        .await
        .unwrap();
    assert!(tables.iter().any(|t| t == "tenant_service_endpoint"));
    assert!(tables.iter().any(|t| t == "tenant_service_slot_state"));
    for dropped in [
        "llm_provider",
        "llm_use_binding",
        "provider_slot",
        "provider_slot_secret",
        "provider_slot_remote",
    ] {
        assert!(
            !tables.iter().any(|t| t == dropped),
            "agent_tenant_tables() no longer names {dropped}"
        );
    }
}

#[tokio::test]
async fn legacy_token_aad_mismatch_blocks_the_drop_and_versions_are_migrated() {
    let url = common::fresh_database().await;
    let owner = common::owner_pool(&url).await;
    sqlx::migrate!("./migrations")
        .run_to(299, &owner)
        .await
        .expect("migrate to 0299");
    let tenant = Uuid::new_v4();
    common::insert_tenant(&owner, tenant, &format!("Guard {tenant}")).await;
    let kr = keyring();

    let pid = Uuid::new_v4();
    let sealed = secret::seal(Some(&kr), tenant, SecretKind::LlmKey, pid, "llm-key").unwrap();
    sqlx::query(
        "INSERT INTO llm_provider (tenant_id, id, name, kind, base_url, models, secret_sealed, secret_fpr, \
                                   secret_updated_at, updated_by) \
         VALUES ($1, $2, 'Legacy', 'openai', 'https://legacy.example/v1', ARRAY['m', 'm2'], $3, $4, now(), 'legacy')",
    )
    .bind(tenant)
    .bind(pid)
    .bind(&sealed.sealed)
    .bind(&sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_use_binding (tenant_id, \"use\", provider_id, model, updated_by) \
         VALUES ($1, 'qualify', $2, 'm', 'legacy')",
    )
    .bind(tenant)
    .bind(pid)
    .execute(&owner)
    .await
    .unwrap();

    let secret_id = Uuid::new_v4();
    let slot_sealed = secret::seal(
        Some(&kr),
        tenant,
        SecretKind::SlotKey,
        secret_id,
        "slot-key",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'embed', $3, $4, 'legacy')",
    )
    .bind(tenant)
    .bind(secret_id)
    .bind(&slot_sealed.sealed)
    .bind(&slot_sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                    version, updated_by, source) \
         VALUES ($1, 'embed', 'strata_rag', true, 'openai_compatible', 'https://slot.example/v1', \
                 'slot-embed-model', $2, 7, 'legacy', 'tenant')",
    )
    .bind(tenant)
    .bind(secret_id)
    .execute(&owner)
    .await
    .unwrap();

    sqlx::migrate!("./migrations")
        .run_to(301, &owner)
        .await
        .expect("migrate to 0301");

    // Corrupt the slot token's AAD scope while leaving the legacy sealed bytes on the endpoint.
    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_aad = 'wrong' WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(tenant)
    .execute(&owner)
    .await
    .unwrap();
    let (err, owner) = common::refused_migration(
        &sqlx::migrate!("./migrations"),
        owner,
        &url,
        "0302 refuses a slot token with lost AAD scope",
    )
    .await;
    assert!(
        format!("{err:#}").contains("legacy_token_aad_mismatch"),
        "{err:#}"
    );
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('public.llm_provider') IS NOT NULL")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert!(exists, "the failed migration leaves legacy tables in place");

    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_aad = $2 || ':slot_key:' || $3 \
          WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(tenant)
    .bind(tenant.to_string())
    .bind(secret_id)
    .execute(&owner)
    .await
    .unwrap();

    // Same invariant for a backfilled LLM binding token.
    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_aad = 'wrong' WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .execute(&owner)
    .await
    .unwrap();
    let (err, owner) = common::refused_migration(
        &sqlx::migrate!("./migrations"),
        owner,
        &url,
        "0302 refuses an LLM token with lost AAD scope",
    )
    .await;
    assert!(
        format!("{err:#}").contains("legacy_token_aad_mismatch"),
        "{err:#}"
    );

    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_aad = $2 || ':llm_key:' || $3 \
          WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .bind(tenant.to_string())
    .bind(pid)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::migrate!("./migrations")
        .run(&owner)
        .await
        .expect("the drop succeeds after the AAD scopes are repaired");

    let version: i32 = sqlx::query_scalar(
        "SELECT version FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(tenant)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        version, 7,
        "backfilled slot version becomes provider_ref slot_version"
    );
}

#[tokio::test]
async fn legitimate_post_cutover_cleared_deleted_and_llm_precedence_rows_do_not_block() {
    let url = common::fresh_database().await;
    let owner = common::owner_pool(&url).await;
    sqlx::migrate!("./migrations")
        .run_to(299, &owner)
        .await
        .expect("migrate to 0299");
    let kr = keyring();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    for t in [a, b] {
        common::insert_tenant(&owner, t, &format!("Post {t}")).await;
    }

    // Tenant A: legacy provider key + configured embed slot; after 0300 the service row is deleted and the slot token
    // is cleared (both normal post-cutover operations through /api/services).
    let pid = Uuid::new_v4();
    let sealed = secret::seal(Some(&kr), a, SecretKind::LlmKey, pid, "legacy-llm").unwrap();
    sqlx::query(
        "INSERT INTO llm_provider (tenant_id, id, name, kind, base_url, models, secret_sealed, secret_fpr, \
                                   secret_updated_at, updated_by) \
         VALUES ($1, $2, 'Legacy A', 'openai', 'https://a.example/v1', ARRAY['m'], $3, $4, now(), 'legacy')",
    )
    .bind(a)
    .bind(pid)
    .bind(&sealed.sealed)
    .bind(&sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_use_binding (tenant_id, \"use\", provider_id, model, updated_by) \
         VALUES ($1, 'qualify', $2, 'm', 'legacy')",
    )
    .bind(a)
    .bind(pid)
    .execute(&owner)
    .await
    .unwrap();
    let slot_secret = Uuid::new_v4();
    let slot_sealed = secret::seal(
        Some(&kr),
        a,
        SecretKind::SlotKey,
        slot_secret,
        "legacy-slot",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'embed', $3, $4, 'legacy')",
    )
    .bind(a)
    .bind(slot_secret)
    .bind(&slot_sealed.sealed)
    .bind(&slot_sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                    version, updated_by, source) \
         VALUES ($1, 'embed', 'strata_rag', true, 'openai_compatible', 'https://slot-a.example/v1', \
                 'embed-a', $2, 1, 'legacy', 'tenant')",
    )
    .bind(a)
    .bind(slot_secret)
    .execute(&owner)
    .await
    .unwrap();

    // Tenant B: LLM precedence over the chat slot leaves llm_medium without a token because the bound LLM provider
    // has no key; that is valid legacy state (the slot key was intentionally superseded).
    let pid_b = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO llm_provider (tenant_id, id, name, kind, base_url, models, updated_by) \
         VALUES ($1, $2, 'No-key LLM', 'openai', 'https://b.example/v1', ARRAY['b-model'], 'legacy')",
    )
    .bind(b)
    .bind(pid_b)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_use_binding (tenant_id, \"use\", provider_id, model, updated_by) \
         VALUES ($1, 'generator', $2, 'b-model', 'legacy')",
    )
    .bind(b)
    .bind(pid_b)
    .execute(&owner)
    .await
    .unwrap();
    let chat_secret = Uuid::new_v4();
    let chat_sealed = secret::seal(
        Some(&kr),
        b,
        SecretKind::SlotKey,
        chat_secret,
        "legacy-chat",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'chat', $3, $4, 'legacy')",
    )
    .bind(b)
    .bind(chat_secret)
    .bind(&chat_sealed.sealed)
    .bind(&chat_sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                    version, updated_by, source) \
         VALUES ($1, 'chat', 'strata_rag', true, 'openai_compatible', 'https://chat-b.example/v1', \
                 'chat-b', $2, 1, 'legacy', 'tenant')",
    )
    .bind(b)
    .bind(chat_secret)
    .execute(&owner)
    .await
    .unwrap();
    // Intentional exclusions recorded in NOTICE only: a deployment-default slot and an unconfigured slot.
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, source, updated_by) \
         VALUES ($1, 'rerank', 'strata_rag', true, 'default', 'legacy')",
    )
    .bind(b)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, updated_by) \
         VALUES ($1, 'ocr', 'strata_ingest', false, 'legacy')",
    )
    .bind(b)
    .execute(&owner)
    .await
    .unwrap();
    // NOTICE-only cleanup branches: a dangling binding, an unbound provider and an orphan secret.
    sqlx::query(
        "INSERT INTO llm_use_binding (tenant_id, \"use\", provider_id, model, updated_by) \
         VALUES ($1, 'qualify', $2, 'dangling', 'legacy')",
    )
    .bind(b)
    .bind(Uuid::new_v4())
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_provider (tenant_id, id, name, kind, base_url, models, updated_by) \
         VALUES ($1, $2, 'Unbound', 'openai', 'https://unbound.example/v1', ARRAY['u'], 'legacy')",
    )
    .bind(b)
    .bind(Uuid::new_v4())
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'embed', $3, $4, 'legacy')",
    )
    .bind(b)
    .bind(Uuid::new_v4())
    .bind(&chat_sealed.sealed)
    .bind(&chat_sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();

    sqlx::migrate!("./migrations")
        .run_to(301, &owner)
        .await
        .expect("migrate to 0301");

    sqlx::query(
        "DELETE FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(a)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_sealed = NULL, token_fpr = NULL, token_aad = NULL \
          WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(a)
    .execute(&owner)
    .await
    .unwrap();
    let a_embedding: Uuid = sqlx::query_scalar(
        "SELECT id FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(a)
    .fetch_one(&owner)
    .await
    .unwrap();
    // Obsolete mutable design rows of the retired kinds are removed by 0302 (immutable history stays).
    let legacy_job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'cleanup', 'Cleanup', '[]', 'legacy') RETURNING id",
    )
    .bind(b)
    .fetch_one(&owner)
    .await
    .unwrap();
    let legacy_release = "cfg-2026-10-20.1";
    sqlx::query(
        "INSERT INTO job_release (tenant_id, job_id, release_id, hash, bundle_hash, bundle, selection, pins, \
                                  provenance, requires, causes, state, approved_by, approved_at, snapshot_kinds) \
         VALUES ($1, $2, $3, $4, $4, '{}', '{}', '[]', '{}', '{}', '{}', 'approved', 'test', now(), '{}')",
    )
    .bind(b)
    .bind(legacy_job)
    .bind(legacy_release)
    .bind(format!("sha256:{}", "0".repeat(64)))
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO draft_ledger (tenant_id, job_id, key, kind, ref, area, page, label, before, after, by_sub) \
         VALUES ($1, $2, 'llm-use:legacy', 'llm_use', '{\"use\":\"legacy\"}', 'providers', 'T6', \
                 'Legacy', NULL, '{\"v\":{}}', 'legacy')",
    )
    .bind(b)
    .bind(legacy_job)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO release_bundled_draft (tenant_id, job_id, release_id, key, ledger_id, kind, ref, area, page, \
                                            label, after, at, by_sub) \
         VALUES ($1, $2, $3, 'slot:embed', 1, 'provider_slot', '{\"slot\":\"embed\"}', 'providers', 'T6', \
                 'Legacy', '{\"v\":{}}', now(), 'legacy')",
    )
    .bind(b)
    .bind(legacy_job)
    .bind(legacy_release)
    .execute(&owner)
    .await
    .unwrap();

    // A shared `llm_medium` endpoint whose token differs from the legacy chat secret must not satisfy that
    // secret's outgoing key_ref: the outbox remap requires the exact sealed token to match.
    let shared_secret = Uuid::new_v4();
    let shared_sealed = secret::seal(
        Some(&kr),
        a,
        SecretKind::SlotKey,
        shared_secret,
        "legacy-shared-chat",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'chat', $3, $4, 'legacy')",
    )
    .bind(a)
    .bind(shared_secret)
    .bind(&shared_sealed.sealed)
    .bind(&shared_sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                    version, updated_by, source) \
         VALUES ($1, 'chat', 'strata_rag', true, 'openai_compatible', 'https://chat-a.example/v1', 'chat-a', \
                 $2, 1, 'legacy', 'tenant')",
    )
    .bind(a)
    .bind(shared_secret)
    .execute(&owner)
    .await
    .unwrap();
    let a_llm_medium = Uuid::new_v4();
    let other_chat = secret::seal(
        Some(&kr),
        a,
        SecretKind::ServiceToken,
        a_llm_medium,
        "other-chat-key",
    )
    .unwrap();
    let other_chat_aad = secret::aad(a, SecretKind::ServiceToken, a_llm_medium);
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, updated_by) \
         VALUES ($1, 'llm_medium', $2, 'acme', 'openai_chat', 'https://chat-a.example/v1', 'chat-a', \
                 $3, $4, $5, 'test')",
    )
    .bind(a)
    .bind(a_llm_medium)
    .bind(&other_chat.sealed)
    .bind(&other_chat.fingerprint)
    .bind(&other_chat_aad)
    .execute(&owner)
    .await
    .unwrap();

    // Post-0300 legacy rows that no endpoint covers (a rolling old pod): preserved owner-only, never dropped.
    let late_secret = Uuid::new_v4();
    let late_sealed = secret::seal(
        Some(&kr),
        a,
        SecretKind::SlotKey,
        late_secret,
        "late-rerank-key",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'rerank', $3, $4, 'legacy')",
    )
    .bind(a)
    .bind(late_secret)
    .bind(&late_sealed.sealed)
    .bind(&late_sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                    version, updated_by, source) \
         VALUES ($1, 'rerank', 'strata_rag', true, 'cohere', 'https://rerank.example/v1', 'r-late', $2, 1, \
                 'legacy', 'tenant')",
    )
    .bind(a)
    .bind(late_secret)
    .execute(&owner)
    .await
    .unwrap();
    let late_provider = Uuid::new_v4();
    let late_llm = secret::seal(
        Some(&kr),
        a,
        SecretKind::LlmKey,
        late_provider,
        "late-tts-key",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_provider (tenant_id, id, name, kind, base_url, models, secret_sealed, secret_fpr, \
                                   secret_updated_at, updated_by) \
         VALUES ($1, $2, 'Late speech', 'w2v', 'https://speech.example/v1', ARRAY['w'], $3, $4, now(), 'legacy')",
    )
    .bind(a)
    .bind(late_provider)
    .bind(&late_llm.sealed)
    .bind(&late_llm.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_use_binding (tenant_id, \"use\", provider_id, model, updated_by) \
         VALUES ($1, 'tts', $2, 'w', 'legacy')",
    )
    .bind(a)
    .bind(late_provider)
    .execute(&owner)
    .await
    .unwrap();

    // Outbox rows written after 0300 already carry the canonical endpoint id: 0302 must leave them alone.
    let keep_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, payload, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'keep-endpoint:connections_put', $2, 'post-0300') \
         RETURNING id",
    )
    .bind(a)
    .bind(json!({"slots": [{
        "slot": "embed", "configured": true, "kind": "openai_compatible",
        "base_url": "https://slot-a.example/v1", "model": "embed-a",
        "key_ref": a_embedding, "version": 1, "release": Value::Null
    }]}))
    .fetch_one(&owner)
    .await
    .unwrap();
    // A legacy secret id whose endpoint token is cleared or replaced cannot match the sealed bytes -> null.
    let cleared_ref_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, payload, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'legacy-ref:connections_put', $2, 'legacy') \
         RETURNING id",
    )
    .bind(a)
    .bind(json!({"slots": [{
        "slot": "embed", "configured": true, "kind": "openai_compatible",
        "base_url": "https://slot-a.example/v1", "model": "embed-a",
        "key_ref": slot_secret, "version": 1, "release": Value::Null
    }]}))
    .fetch_one(&owner)
    .await
    .unwrap();
    let shared_ref_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, payload, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'shared-ref:connections_put', $2, 'legacy') \
         RETURNING id",
    )
    .bind(a)
    .bind(json!({"slots": [{
        "slot": "chat", "configured": true, "kind": "openai_compatible",
        "base_url": "https://chat-a.example/v1", "model": "chat-a",
        "key_ref": shared_secret, "version": 1, "release": Value::Null
    }]}))
    .fetch_one(&owner)
    .await
    .unwrap();

    sqlx::migrate!("./migrations")
        .run(&owner)
        .await
        .expect("normal post-cutover cleaned state must not block 0302");
    let kept: Value = sqlx::query_scalar("SELECT payload FROM provision_outbox WHERE id = $1")
        .bind(keep_id)
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(
        kept["slots"][0]["key_ref"],
        json!(a_embedding),
        "already-canonical endpoint key_ref survives 0302"
    );
    let cleared_ref: Value =
        sqlx::query_scalar("SELECT payload FROM provision_outbox WHERE id = $1")
            .bind(cleared_ref_id)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert!(
        cleared_ref["slots"][0]["key_ref"].is_null(),
        "a legacy secret without matching sealed endpoint token becomes null: {cleared_ref}"
    );
    let shared_ref: Value =
        sqlx::query_scalar("SELECT payload FROM provision_outbox WHERE id = $1")
            .bind(shared_ref_id)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert!(
        shared_ref["slots"][0]["key_ref"].is_null(),
        "shared llm_medium rotated token must not be mapped to an old chat secret: {shared_ref}"
    );

    // Unbackfilled rows are non-lossy recovered; cleared endpoints and bound endpoints stay out of recovery.
    let slot_recovered: (Value, Option<Value>) = sqlx::query_as(
        "SELECT slot_data, secret_data FROM legacy_unbackfilled_provider_slot_recovery \
          WHERE tenant_id = $1 AND slot = 'rerank'",
    )
    .bind(a)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(slot_recovered.0["configured"], true);
    assert_eq!(slot_recovered.0["model"], "r-late");
    assert_eq!(
        slot_recovered
            .1
            .as_ref()
            .and_then(|v| v["key_sealed"].as_str()),
        Some(late_sealed.sealed.as_str())
    );
    let cleared_slot_recovered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM legacy_unbackfilled_provider_slot_recovery \
          WHERE tenant_id = $1 AND slot IN ('embed', 'chat')",
    )
    .bind(a)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        cleared_slot_recovered, 0,
        "cleared endpoints are NOTICE-only"
    );
    let recovered_uses: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT tenant_id, \"use\" FROM legacy_unbackfilled_llm_use_recovery ORDER BY tenant_id, \"use\"",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert!(
        recovered_uses.contains(&(a, "qualify".to_string())),
        "{recovered_uses:?}"
    );
    assert!(
        recovered_uses.contains(&(a, "tts".to_string())),
        "{recovered_uses:?}"
    );
    assert!(
        recovered_uses.contains(&(b, "qualify".to_string())),
        "{recovered_uses:?}"
    );
    assert!(
        !recovered_uses.contains(&(b, "generator".to_string())),
        "{recovered_uses:?}"
    );
    let late_binding: (Value, Option<Value>) = sqlx::query_as(
        "SELECT binding_data, provider_data FROM legacy_unbackfilled_llm_use_recovery \
          WHERE tenant_id = $1 AND \"use\" = 'tts'",
    )
    .bind(a)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(late_binding.0["provider_id"], json!(late_provider));
    assert_eq!(
        late_binding
            .1
            .as_ref()
            .and_then(|v| v["secret_sealed"].as_str()),
        Some(late_llm.sealed.as_str())
    );
    let old_drafts: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM draft_ledger WHERE job_id = $1 AND kind IN ('llm_use', 'provider_slot')) \
              + (SELECT count(*) FROM release_bundled_draft WHERE job_id = $1 AND kind IN ('llm_use', 'provider_slot'))",
    )
    .bind(legacy_job)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(old_drafts, 0, "0302 cleans retired mutable design rows");

    for table in [
        "llm_provider",
        "llm_use_binding",
        "provider_slot",
        "provider_slot_secret",
        "provider_slot_remote",
    ] {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(format!("public.{table}"))
            .fetch_one(&owner)
            .await
            .unwrap();
        assert!(!exists, "{table} dropped");
    }
    let deleted: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM tenant_service_endpoint \
                             WHERE tenant_id = $1 AND service = 'llm_small')",
    )
    .bind(a)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(deleted, "a deleted service stays deleted");
    let cleared: (String, Option<String>) = sqlx::query_as(
        "SELECT model, token_sealed FROM tenant_service_endpoint \
          WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(a)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!((cleared.0.as_str(), cleared.1), ("embed-a", None));
    let llm_medium: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT model, token_sealed FROM tenant_service_endpoint \
          WHERE tenant_id = $1 AND service = 'llm_medium'",
    )
    .bind(b)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        (llm_medium.0.as_deref(), llm_medium.1),
        (Some("b-model"), None),
        "LLM precedence endpoint remains with no token"
    );
}

#[tokio::test]
async fn drop_0302_copies_the_slot_baseline_remaps_outbox_refs_and_restores_model_refs() {
    let url = common::fresh_database().await;
    let owner = common::owner_pool(&url).await;
    sqlx::migrate!("./migrations")
        .run_to(299, &owner)
        .await
        .expect("migrate to 0299");
    let tenant = Uuid::new_v4();
    common::insert_tenant(&owner, tenant, &format!("Baseline {tenant}")).await;
    let kr = keyring();
    let secret_id = Uuid::new_v4();
    let sealed = secret::seal(
        Some(&kr),
        tenant,
        SecretKind::SlotKey,
        secret_id,
        "legacy-embed-key",
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_secret (tenant_id, id, slot, key_sealed, fingerprint, created_by) \
         VALUES ($1, $2, 'embed', $3, $4, 'legacy')",
    )
    .bind(tenant)
    .bind(secret_id)
    .bind(&sealed.sealed)
    .bind(&sealed.fingerprint)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot (tenant_id, slot, service, configured, kind, base_url, model, secret_id, \
                                    version, updated_by, source) \
         VALUES ($1, 'embed', 'strata_rag', true, 'openai_compatible', 'https://slot.example/v1', \
                 'current-desired-model', $2, 4, 'legacy', 'tenant')",
    )
    .bind(tenant)
    .bind(secret_id)
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_slot_remote (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, pushed_release, \
                                           observed_fpr, observed, observed_at, pushed_key_ref) \
         VALUES ($1, 'embed', 4, 'pushedfpr0000000', now(), 'cfg-old.1', 'pushedfpr0000000', \
                 $2, now(), $3)",
    )
    .bind(tenant)
    .bind(json!({"source": "tenant", "base_url": "https://slot.example/v1", "dialect": "openai",
                 "model": "observed-strata-model", "has_api_key": true}))
    .bind(secret_id)
    .execute(&owner)
    .await
    .unwrap();

    let slot_json = json!([{
        "slot": "embed", "configured": true, "kind": "openai_compatible",
        "base_url": "https://slot.example/v1", "model": "observed-strata-model",
        "key_ref": secret_id, "version": 4, "release": Value::Null
    }]);
    let pending_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, payload, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'strata_rag:connections_put', $2, 'legacy') RETURNING id",
    )
    .bind(tenant)
    .bind(json!({"slots": slot_json}))
    .fetch_one(&owner)
    .await
    .unwrap();
    let stale = Uuid::new_v4();
    let stale_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, status, payload, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'stale:connections_put', 'dead', $2, 'legacy') RETURNING id",
    )
    .bind(tenant)
    .bind(json!({"slots": [{
        "slot": "embed", "configured": true, "kind": "openai_compatible",
        "base_url": "https://slot.example/v1", "model": "stale",
        "key_ref": stale, "version": 1, "release": Value::Null
    }]}))
    .fetch_one(&owner)
    .await
    .unwrap();
    let withheld_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, status, payload, result, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'withheld:connections_put', 'succeeded', \
                 '{\"slots\":[]}'::jsonb, $2, 'legacy') RETURNING id",
    )
    .bind(tenant)
    .bind(json!({"withheld": [{
        "slot": "embed", "configured": true, "kind": "openai_compatible",
        "base_url": "https://slot.example/v1", "model": "observed-strata-model",
        "key_ref": secret_id, "version": 4, "release": Value::Null
    }], "withheld_roots": ["root-a"]}))
    .fetch_one(&owner)
    .await
    .unwrap();

    sqlx::migrate!("./migrations")
        .run(&owner)
        .await
        .expect("0300 + 0302");

    let mut conn = owner.acquire().await.unwrap();
    let ep = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .expect("embedding endpoint");
    assert_eq!(ep.model.as_deref(), Some("current-desired-model"));
    assert_eq!(ep.version, 4);
    let resolved = services::resolve_endpoint(&mut conn, Some(&kr), tenant, "embedding")
        .await
        .unwrap();
    assert_eq!(resolved.token.as_deref(), Some("legacy-embed-key"));

    let state: (i32, String, Option<Uuid>, Option<String>, Option<String>, Option<Value>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad, observed \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(state.0, 4);
    assert_eq!(state.1, "pushedfpr0000000");
    assert_eq!(
        state.2,
        Some(ep.id),
        "baseline key_ref maps to the endpoint row"
    );
    assert_eq!(state.3.as_deref(), Some(sealed.sealed.as_str()));
    assert_eq!(state.4, Some(format!("{tenant}:slot_key:{secret_id}")));
    assert_eq!(
        state.5.as_ref().and_then(|v| v["model"].as_str()),
        Some("observed-strata-model")
    );

    let payload: Value = sqlx::query_scalar("SELECT payload FROM provision_outbox WHERE id = $1")
        .bind(pending_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(payload["slots"][0]["key_ref"], json!(ep.id));
    let stale_payload: Value =
        sqlx::query_scalar("SELECT payload FROM provision_outbox WHERE id = $1")
            .bind(stale_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert!(stale_payload["slots"][0]["key_ref"].is_null());
    let result: Value = sqlx::query_scalar("SELECT result FROM provision_outbox WHERE id = $1")
        .bind(withheld_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(result["withheld"][0]["key_ref"], json!(ep.id));

    // Compute the slot-sync block reasons outside any DB connection/transaction.
    let rows = {
        let mut rc = owner.acquire().await.unwrap();
        let r = agent_api::services::rows(&mut rc, tenant).await.unwrap();
        drop(rc);
        r
    };
    let blocks = agent_api::services::slot_blocks_for_rows(&rows).await;
    let (desired, desired_refs) =
        agent_api::knowledge::generations::tenant_models_with(&mut conn, tenant, &blocks)
            .await
            .unwrap();
    assert_eq!(desired.embed.as_deref(), Some("current-desired-model"));
    assert_eq!(
        desired_refs["embed"],
        json!({"source": "tenant", "slot_version": 4})
    );
    let (effective, effective_refs) =
        agent_api::knowledge::generations::effective_models(&mut conn, tenant)
            .await
            .unwrap();
    assert_eq!(
        effective.embed.as_deref(),
        Some("observed-strata-model"),
        "effective models follow the observation baseline, not the desired endpoint"
    );
    assert_eq!(
        effective_refs["embed"],
        json!({"source": "tenant", "slot_version": 4})
    );
    drop(conn);

    let counts: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT purpose, kid, sealed FROM agent_credential_kek_counts() \
          WHERE purpose = 'service_token' ORDER BY kid",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        counts,
        vec![("service_token".to_string(), "p1".to_string(), 1)]
    );
}

#[tokio::test]
async fn fresh_database_has_no_legacy_provider_or_slot_tables() {
    let e = common::env().await;
    for table in [
        "llm_provider",
        "llm_use_binding",
        "provider_slot",
        "provider_slot_secret",
        "provider_slot_remote",
    ] {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(format!("public.{table}"))
            .fetch_one(&e.owner)
            .await
            .unwrap();
        assert!(!exists, "{table} must not exist on a fresh database");
    }
    let endpoint: bool =
        sqlx::query_scalar("SELECT to_regclass('public.tenant_service_endpoint') IS NOT NULL")
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert!(endpoint);
    let tables: Vec<String> = sqlx::query_scalar("SELECT unnest(agent_tenant_tables())")
        .fetch_all(&e.owner)
        .await
        .unwrap();
    assert!(tables.iter().any(|t| t == "tenant_service_endpoint"));
    assert!(tables.iter().any(|t| t == "tenant_service_slot_state"));
    for dropped in [
        "llm_provider",
        "llm_use_binding",
        "provider_slot",
        "provider_slot_secret",
        "provider_slot_remote",
    ] {
        assert!(!tables.iter().any(|t| t == dropped));
    }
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
    assert_eq!(b["type"], "invalid_field", "{b}");
    assert_eq!(b["errors"][0]["field"], "provider", "{b}");
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/embedding/test",
        &admin,
        json!({"provider": "acme"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["type"], "invalid_field", "{b}");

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
    // A runtime policy refusal is typed destination_not_allowed with the reason in the detail
    // (never the raw reason code as the top-level code).
    assert_eq!(err.code(), "destination_not_allowed");
    assert!(err.to_string().contains("loopback"), "{err}");
}

#[tokio::test]
async fn strata_token_only_put_clears_url() {
    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Strata token {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"destination_url": "https://10.0.0.5", "token": "t1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = common::send(
        &e.app,
        common::get("/api/services/strata_rag", Some(&admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["destination_url"], "https://10.0.0.5", "{b}");
    assert_eq!(b["token_present"], true, "{b}");

    // Token-only PUT clears the stored tenant destination: the deployment URL is used with t2.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"token": "t2"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = common::send(
        &e.app,
        common::get("/api/services/strata_rag", Some(&admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert!(b["destination_url"].is_null(), "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    let plane = strata::plane(&e.state, tenant, Service::Rag).await.unwrap();
    assert_eq!(plane.base_url(), fake.rag_url.trim_end_matches('/'));
    assert_eq!(plane.bearer(), Some("t2"));

    // Explicit null/blank destination with a token also clears it.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"destination_url": "https://10.0.0.5", "token": "t3"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"destination_url": "   ", "token": "t4"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["destination_url"].is_null(), "{b}");
    assert_eq!(b["token_present"], true, "{b}");
    let plane = strata::plane(&e.state, tenant, Service::Rag).await.unwrap();
    assert_eq!(plane.base_url(), fake.rag_url.trim_end_matches('/'));
    assert_eq!(plane.bearer(), Some("t4"));

    // clear_token alone does not satisfy required_any_of (destination_url or token).
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/strata_rag",
        &admin,
        json!({"clear_token": true}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["type"], "missing_required_field", "{b}");
    let (s, b) = common::send(
        &e.app,
        common::get("/api/services/strata_rag", Some(&admin)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "tenant", "{b}");
    assert_eq!(b["token_present"], true, "{b}");

    // DELETE removes the override and falls back to the standard dependency.
    let (s, b) = call(&e, "DELETE", "/api/services/strata_rag", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "standard_dependency", "{b}");
    assert_eq!(b["token_present"], false, "{b}");
    assert!(b["destination_url"].is_null(), "{b}");
}

#[tokio::test]
async fn slot_sync_preserves_unsent_token_key_ref_and_omits_it_after_confirmation() {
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
    let row_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_medium'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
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
    assert_eq!(slot["key_ref"], json!(row_id), "{slot}");
    assert_eq!(slot["model"], "m", "{slot}");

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
    assert_eq!(
        slot["key_ref"],
        json!(row_id),
        "the pending token rotation is carried onto the model-only save: {slot}"
    );
    let kept_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'llm_medium'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(kept_id, row_id);

    // Once a push is confirmed, a later unchanged-token save omits api_key as before.
    sqlx::query(
        "UPDATE provision_outbox SET status = 'succeeded', completed_at = now() \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND status = 'pending'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let keep_after = json!({
        "destination_url": "https://provider.example/v1",
        "provider": "acme",
        "api_format": "openai_chat",
        "model": "m-2"
    });
    let (s, b) = call(&e, "PUT", "/api/services/llm_medium", &admin, keep_after).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND status = 'pending' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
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
    assert!(slot["key_ref"].is_null(), "{slot}");
}

#[tokio::test]
async fn embed_pin_uses_pushed_key_baseline_across_token_rotation_and_keeps_it_when_key_omitted_or_withheld()
 {
    use agent_api::providers::slots::{self, PushSlot, PushedKey};
    use agent_api::provision::senders::connections::ConnectionsPut;
    use agent_api::provision::{OutboxRow, SendAttempt, SendResult, Sender};

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Pin {tenant}")).await;

    let old_secret_id = Uuid::new_v4();
    let old_sealed = secret::seal(
        e.state.provider_keyring.as_deref(),
        tenant,
        SecretKind::SlotKey,
        old_secret_id,
        "old-embed-key",
    )
    .unwrap();
    let old_aad = format!("{tenant}:slot_key:{old_secret_id}");
    let old_cap = json!({
        "source": "tenant", "base_url": "https://old.example/v1", "dialect": "openai",
        "model": "old-model", "dims": 1024, "has_api_key": true
    });
    let old_fpr = slots::remote_fpr(Some(&old_cap));
    let root = {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.tenant_providers.insert(
            tenant,
            json!({
                "embed": old_cap.clone(),
                "rerank": {"source": "default"},
                "chat": {"source": "default"}
            }),
        );
        g.add_store(tenant, None, "router", "kb")
    };
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, pushed_key_ref, pushed_key_sealed, \
             pushed_key_aad, observed_fpr, observed, observed_at) \
         VALUES ($1, 'embed', 1, $2, now(), $3, $4, $5, $2, $6, now())",
    )
    .bind(tenant)
    .bind(&old_fpr)
    .bind(old_secret_id)
    .bind(&old_sealed.sealed)
    .bind(&old_aad)
    .bind(&old_cap)
    .execute(&e.owner)
    .await
    .unwrap();

    let ep_id = common::services::put(
        &e,
        tenant,
        "embedding",
        Some("openai_compatible"),
        "openai_embeddings",
        "https://new.example/v1",
        "new-model",
        "new-embed-key",
    )
    .await;
    let make_row = |entry: PushSlot| {
        let now = chrono::Utc::now();
        OutboxRow {
            id: Uuid::now_v7(),
            tenant_id: tenant,
            target: "strata_rag".into(),
            op: "connections_put".into(),
            dedupe_key: "strata_rag:connections_put".into(),
            payload: serde_json::to_value(agent_api::providers::slots::PushPayload {
                slots: vec![entry],
            })
            .unwrap(),
            status: "running".into(),
            attempts: 1,
            max_attempts: 5,
            next_attempt_at: now,
            lease_until: None,
            lease_token: None,
            last_http_status: None,
            last_error_code: None,
            last_error: None,
            result: None,
            created_by: "test".into(),
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    };
    let new_entry = PushSlot {
        slot: "embed".into(),
        configured: true,
        kind: Some("openai_compatible".into()),
        base_url: Some("https://new.example/v1".into()),
        model: Some("new-model".into()),
        key_ref: Some(ep_id),
        version: 1,
        release: None,
        dims: None,
    };
    let row = make_row(new_entry.clone());
    let sent = ConnectionsPut.send(&e.state, &row).await;
    let body = match sent {
        SendResult::Http { status, body, .. } => {
            assert_eq!(status, 200, "{body}");
            body
        }
        other => panic!("expected 200, got {other:?}"),
    };
    let reqs = fake.rag_requests();
    let pin = reqs
        .iter()
        .find(|q| q.method == "PUT" && q.path == format!("/api/stores/{root}/providers"))
        .unwrap_or_else(|| panic!("no pin PUT in {reqs:?}"));
    assert_eq!(
        pin.body["embed"]["api_key"],
        json!("old-embed-key"),
        "the pin uses the pushed baseline key, not the rotated endpoint token: {}",
        pin.body
    );
    assert_eq!(pin.body["embed"]["model"], json!("old-model"));
    let tenant_put = reqs
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert_eq!(tenant_put.body["embed"]["api_key"], json!("new-embed-key"));

    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success(&ConnectionsPut, &mut tx, &row, &body)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut conn = e.owner.acquire().await.unwrap();
    let ep = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let state: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state.0, 1);
    assert_eq!(state.1, slots::remote_fpr(body.get("embed")));
    assert_eq!(state.2, Some(ep_id));
    assert_eq!(state.3, ep.token_sealed.clone());
    assert_eq!(state.4, ep.token_aad);

    // A model-only push (`key_ref: None`) whose endpoint token does not match the confirmed baseline
    // includes that endpoint key in the PUT (an earlier rotation is unsent) and records the exact
    // endpoint token/version identity with the response fingerprint.
    sqlx::query(
        "UPDATE tenant_service_slot_state SET pushed_version = 1, pushed_fpr = $2, pushed_key_ref = $3, \
                pushed_key_sealed = $4, pushed_key_aad = $5 WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .bind(&old_fpr)
    .bind(old_secret_id)
    .bind(&old_sealed.sealed)
    .bind(&old_aad)
    .execute(&e.owner)
    .await
    .unwrap();
    let omit = make_row(PushSlot {
        key_ref: None,
        ..new_entry.clone()
    });
    let requests_before = fake.rag_requests().len();
    let omit_attempt = ConnectionsPut.send_attempt(&e.state, &omit).await;
    let omit_body = match omit_attempt.result() {
        SendResult::Http { status, body, .. } => {
            assert_eq!(*status, 200, "{body}");
            body.clone()
        }
        other => panic!("expected 200 for model-only push, got {other:?}"),
    };
    let reqs = fake.rag_requests();
    let omit_put = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert_eq!(
        omit_put.body["embed"]["api_key"],
        json!("new-embed-key"),
        "an unconfirmed endpoint token is included rather than trusted as already held: {}",
        omit_put.body
    );
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &omit, &omit_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let kept: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(kept.0, 1);
    assert_eq!(kept.1, slots::remote_fpr(omit_body.get("embed")));
    assert_eq!(
        kept.2,
        Some(ep_id),
        "model-only push records the endpoint key_ref"
    );
    assert_eq!(kept.3, ep.token_sealed.clone());
    assert_eq!(kept.4, ep.token_aad.clone());

    // A payload built for a version the endpoint has since left is rejected by the sender before any
    // PUT; the existing paired baseline stays untouched.
    let baseline_before: (i32, String, Option<Uuid>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
               FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
        )
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let mut mismatch_entry = new_entry.clone();
    mismatch_entry.version = 2;
    let mismatch_row = make_row(mismatch_entry);
    match ConnectionsPut.send(&e.state, &mismatch_row).await {
        SendResult::Wait("secret_version_changed") => {}
        other => panic!("stale version must requeue without sending: {other:?}"),
    }
    let mismatch: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        mismatch, baseline_before,
        "a stale payload leaves pushed_version, pushed_fpr and the baseline key untouched together"
    );
    let mut mismatch_omitted = new_entry.clone();
    mismatch_omitted.key_ref = None;
    mismatch_omitted.version = 2;
    match ConnectionsPut
        .send(&e.state, &make_row(mismatch_omitted))
        .await
    {
        SendResult::Wait("secret_version_changed") => {}
        other => panic!("stale model-only version must requeue without sending: {other:?}"),
    }

    sqlx::query(
        "UPDATE tenant_service_slot_state SET pushed_version = 9, pushed_fpr = 'unchanged' \
          WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    let withheld_entry = PushSlot {
        model: Some("withheld-model".into()),
        ..new_entry.clone()
    };
    let withheld_row = make_row(withheld_entry.clone());
    let withheld_body = json!({
        "embed": body.get("embed").cloned().unwrap_or(Value::Null),
        "withheld": [withheld_entry],
        "withheld_roots": ["kb"]
    });
    let withheld_attempt = SendAttempt::with_context(
        SendResult::Done(withheld_body),
        vec![PushedKey {
            slot: "embed".into(),
            version: 1,
            key_ref: Some(ep_id),
            key_sealed: ep.token_sealed.clone(),
            key_aad: ep.token_aad.clone(),
            preserve_existing_key: false,
        }],
    );
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &withheld_row, &withheld_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (fpr, version): (String, i32) = sqlx::query_as(
        "SELECT pushed_fpr, pushed_version FROM tenant_service_slot_state \
          WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        (fpr.as_str(), version),
        ("unchanged", 9),
        "a withheld entry is not recorded as pushed"
    );

    // Without a pushed baseline the pinner cannot prove the key strata holds is the one agent pushed:
    // fail the row `embed_pin_failed` before touching the tenant registration.
    sqlx::query("DELETE FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'")
        .bind(tenant)
        .execute(&e.owner)
        .await
        .unwrap();
    {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.store_providers.remove(&root);
        g.tenant_providers.insert(
            tenant,
            json!({
                "embed": old_cap,
                "rerank": {"source": "default"},
                "chat": {"source": "default"}
            }),
        );
    }
    let before = fake.rag_requests().len();
    let no_base = make_row(PushSlot {
        model: Some("newer-model".into()),
        ..new_entry.clone()
    });
    let refused = ConnectionsPut.send(&e.state, &no_base).await;
    match refused {
        SendResult::Http { status, code, .. } => {
            assert_eq!(status, 409);
            assert_eq!(code.as_deref(), Some("embed_pin_failed"));
        }
        other => panic!("expected embed_pin_failed, got {other:?}"),
    }
    let after = fake.rag_requests();
    assert!(
        !after[before..]
            .iter()
            .any(|q| q.method == "PUT" && q.path == "/api/tenant/providers"),
        "a failed pin leaves the tenant registration untouched"
    );

    // An endpoint id whose token was cleared fails the sender `secret_missing` (the ref resolves
    // against `tenant_service_endpoint.id`, not the dropped `provider_slot_secret`).
    sqlx::query(
        "UPDATE tenant_service_endpoint SET token_sealed = NULL, token_fpr = NULL, token_aad = NULL \
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(ep_id)
    .execute(&e.owner)
    .await
    .unwrap();
    let missing = ConnectionsPut.send(&e.state, &make_row(new_entry)).await;
    match missing {
        SendResult::Fail("secret_missing") => {}
        other => panic!("cleared endpoint token should fail secret_missing: {other:?}"),
    }
}

#[tokio::test]
async fn stale_payload_after_real_token_rotation_waits_and_current_push_pins_baseline_key() {
    use agent_api::providers::slots;
    use agent_api::provision::senders::connections::ConnectionsPut;
    use agent_api::provision::{OutboxRow, SendResult, Sender};

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Pin rotation {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    // First real save: endpoint version 1, token/model as strata last accepted them.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://old.example/v1",
            "model": "old-model",
            "token": "old-embed-key"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let mut conn = e.owner.acquire().await.unwrap();
    let first = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(first.version, 1);
    let stale_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(stale_payload["slots"][0]["version"], json!(1));
    assert_eq!(stale_payload["slots"][0]["key_ref"], json!(first.id));

    let old_cap = json!({
        "source": "tenant", "base_url": "https://old.example/v1", "dialect": "openai",
        "model": "old-model", "dims": 1024, "has_api_key": true
    });
    let old_fpr = slots::remote_fpr(Some(&old_cap));
    let root = {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.tenant_providers.insert(
            tenant,
            json!({
                "embed": old_cap.clone(),
                "rerank": {"source": "default"},
                "chat": {"source": "default"}
            }),
        );
        g.add_store(tenant, None, "router", "kb")
    };
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, pushed_key_ref, pushed_key_sealed, \
             pushed_key_aad, observed_fpr, observed, observed_at) \
         VALUES ($1, 'embed', 1, $2, now(), $3, $4, $5, $2, $6, now())",
    )
    .bind(tenant)
    .bind(&old_fpr)
    .bind(first.id)
    .bind(first.token_sealed.as_deref().unwrap())
    .bind(first.token_aad.as_deref().unwrap())
    .bind(&old_cap)
    .execute(&e.owner)
    .await
    .unwrap();

    // Second real save rotates the endpoint token and model, bumping the working version to 2.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://new.example/v1",
            "model": "new-model",
            "token": "new-embed-key"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let mut conn = e.owner.acquire().await.unwrap();
    let second = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(second.id, first.id);
    assert_eq!(second.version, 2);
    let current_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(current_payload["slots"][0]["version"], json!(2));
    assert_eq!(current_payload["slots"][0]["key_ref"], json!(second.id));
    assert_eq!(current_payload["slots"][0]["model"], json!("new-model"));

    let make_row = |payload: Value| {
        let now = chrono::Utc::now();
        OutboxRow {
            id: Uuid::now_v7(),
            tenant_id: tenant,
            target: "strata_rag".into(),
            op: "connections_put".into(),
            dedupe_key: "strata_rag:connections_put".into(),
            payload,
            status: "running".into(),
            attempts: 1,
            max_attempts: 5,
            next_attempt_at: now,
            lease_until: None,
            lease_token: None,
            last_http_status: None,
            last_error_code: None,
            last_error: None,
            result: None,
            created_by: "test".into(),
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    };

    // The payload built before the rotation is stale: the sender must not open/send token v2 under v1.
    let stale_row = make_row(stale_payload);
    let requests_before = fake.rag_requests().len();
    match ConnectionsPut.send(&e.state, &stale_row).await {
        SendResult::Wait("secret_version_changed") => {}
        other => panic!("stale version must requeue without sending: {other:?}"),
    }
    assert_eq!(
        fake.rag_requests().len(),
        requests_before,
        "a stale payload must not touch strata"
    );

    // The current payload sends the rotated token, while the root pin keeps using the old baseline key.
    let current_row = make_row(current_payload);
    let sent = ConnectionsPut.send(&e.state, &current_row).await;
    let body = match sent {
        SendResult::Http { status, body, .. } => {
            assert_eq!(status, 200, "{body}");
            body
        }
        other => panic!("expected 200, got {other:?}"),
    };
    let reqs = fake.rag_requests();
    let pin = reqs
        .iter()
        .find(|q| q.method == "PUT" && q.path == format!("/api/stores/{root}/providers"))
        .unwrap_or_else(|| panic!("no pin PUT in {reqs:?}"));
    assert_eq!(
        pin.body["embed"]["api_key"],
        json!("old-embed-key"),
        "held_key opens the old baseline key after the real rotation: {}",
        pin.body
    );
    assert_eq!(pin.body["embed"]["model"], json!("old-model"));
    let tenant_put = reqs
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert_eq!(tenant_put.body["embed"]["api_key"], json!("new-embed-key"));
    assert_eq!(tenant_put.body["embed"]["model"], json!("new-model"));

    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success(&ConnectionsPut, &mut tx, &current_row, &body)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let state: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state.0, 2);
    assert_eq!(state.1, slots::remote_fpr(body.get("embed")));
    assert_eq!(state.2, Some(second.id));
    assert_eq!(state.3, second.token_sealed);
    assert_eq!(state.4, second.token_aad);
}

#[tokio::test]
async fn model_only_save_racing_token_rotation_records_exact_token_baseline_and_pins() {
    use agent_api::providers::slots;
    use agent_api::provision::senders::connections::ConnectionsPut;
    use agent_api::provision::{OutboxRow, SendResult, Sender};

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Model-only race {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    async fn save_embedding(e: &common::TestEnv, admin: &str, model: &str, token: &str) {
        let (s, b) = call(
            e,
            "PUT",
            "/api/services/embedding",
            admin,
            json!({
                "destination_url": "https://old.example/v1",
                "model": model,
                "token": token
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }

    // First save (v1): endpoint token/model old; the baseline records that exact identity.
    save_embedding(&e, &admin, "old-model", "old-embed-key").await;
    let mut conn = e.owner.acquire().await.unwrap();
    let first = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(first.version, 1);
    let old_cap = json!({
        "source": "tenant", "base_url": "https://old.example/v1", "dialect": "openai",
        "model": "old-model", "dims": 1024, "has_api_key": true
    });
    let old_fpr = slots::remote_fpr(Some(&old_cap));
    let _root = {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.tenant_providers.insert(
            tenant,
            json!({
                "embed": old_cap.clone(),
                "rerank": {"source": "default"},
                "chat": {"source": "default"}
            }),
        );
        g.add_store(tenant, None, "router", "kb")
    };
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, pushed_key_ref, pushed_key_sealed, \
             pushed_key_aad, observed_fpr, observed, observed_at) \
         VALUES ($1, 'embed', 1, $2, now(), $3, $4, $5, $2, $6, now())",
    )
    .bind(tenant)
    .bind(&old_fpr)
    .bind(first.id)
    .bind(first.token_sealed.as_deref().unwrap())
    .bind(first.token_aad.as_deref().unwrap())
    .bind(&old_cap)
    .execute(&e.owner)
    .await
    .unwrap();

    // Token-rotation save (v2) starts its push before a model-only save (v3) arrives.
    save_embedding(&e, &admin, "rotated-model", "new-embed-key").await;
    let mut conn = e.owner.acquire().await.unwrap();
    let rotated = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(rotated.version, 2);
    let rot_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(rot_payload["slots"][0]["version"], json!(2));
    assert_eq!(rot_payload["slots"][0]["key_ref"], json!(rotated.id));

    let make_row = |payload: Value| {
        let now = chrono::Utc::now();
        OutboxRow {
            id: Uuid::now_v7(),
            tenant_id: tenant,
            target: "strata_rag".into(),
            op: "connections_put".into(),
            dedupe_key: "strata_rag:connections_put".into(),
            payload,
            status: "running".into(),
            attempts: 1,
            max_attempts: 5,
            next_attempt_at: now,
            lease_until: None,
            lease_token: None,
            last_http_status: None,
            last_error_code: None,
            last_error: None,
            result: None,
            created_by: "test".into(),
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    };

    let rot_row = make_row(rot_payload);
    let rot_attempt = ConnectionsPut.send_attempt(&e.state, &rot_row).await;
    let rot_body = match rot_attempt.result() {
        SendResult::Http { status, body, .. } => {
            assert_eq!(*status, 200, "{body}");
            body.clone()
        }
        other => panic!("expected 200 for rotation push, got {other:?}"),
    };
    // A root created after the rotation follows the rotated tenant registration; it is the root
    // the later model-only save must pin with the baseline key.
    let second_root = {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.add_store(tenant, None, "router", "kb2")
    };

    // Real model-only save while the token-rotation push is finishing: endpoint v3, key_ref None,
    // token bytes unchanged. Mark the rotation row terminal so this test reaches the key_ref-None
    // sender path; the in-flight push's baseline write is still delayed below.
    sqlx::query(
        "UPDATE provision_outbox SET status = 'succeeded', completed_at = now() \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND status = 'pending'",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();
    save_embedding(&e, &admin, "model-only-model", "   ").await;
    let mut conn = e.owner.acquire().await.unwrap();
    let model_only_ep = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(model_only_ep.version, 3);
    assert_eq!(model_only_ep.token_sealed, rotated.token_sealed);
    let model_only_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(model_only_payload["slots"][0]["version"], json!(3));
    assert!(model_only_payload["slots"][0]["key_ref"].is_null());
    assert_eq!(
        model_only_payload["slots"][0]["model"],
        json!("model-only-model")
    );

    // Finishing the in-flight rotation push now records v2 + the exact sealed token it opened,
    // even though the endpoint row has already moved to v3.
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &rot_row, &rot_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let rot_state: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(rot_state.0, 2);
    assert_eq!(rot_state.1, slots::remote_fpr(rot_body.get("embed")));
    assert_eq!(rot_state.2, Some(rotated.id));
    assert_eq!(rot_state.3, rotated.token_sealed);
    assert_eq!(rot_state.4, rotated.token_aad);

    // The newer model-only push (v3, key_ref None) pins the existing root with the baseline's new
    // key, sends no api_key, and records v3 + the endpoint token identity with its response.
    let model_only_row = make_row(model_only_payload);
    let requests_before = fake.rag_requests().len();
    let model_attempt = ConnectionsPut.send_attempt(&e.state, &model_only_row).await;
    let model_body = match model_attempt.result() {
        SendResult::Http { status, body, .. } => {
            assert_eq!(*status, 200, "{body}");
            body.clone()
        }
        other => panic!("expected 200 for model-only push, got {other:?}"),
    };
    let reqs = fake.rag_requests();
    let pin = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == format!("/api/stores/{second_root}/providers"))
        .unwrap_or_else(|| panic!("no pin PUT after rotation baseline: {reqs:?}"));
    assert_eq!(
        pin.body["embed"]["api_key"],
        json!("new-embed-key"),
        "held_key uses the baseline key recorded by the in-flight rotation: {}",
        pin.body
    );
    assert_eq!(pin.body["embed"]["model"], json!("rotated-model"));
    let tenant_put = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert!(
        tenant_put.body["embed"].get("api_key").is_none(),
        "model-only save omits api_key: {}",
        tenant_put.body
    );
    assert_eq!(tenant_put.body["embed"]["model"], json!("model-only-model"));
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &model_only_row, &model_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let model_state: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
               FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(model_state.0, 3);
    assert_eq!(model_state.1, slots::remote_fpr(model_body.get("embed")));
    assert_eq!(model_state.2, Some(model_only_ep.id));
    assert_eq!(model_state.3, model_only_ep.token_sealed);
    assert_eq!(model_state.4, model_only_ep.token_aad);

    // A root created after the model-only push follows that registration; the further model-only
    // save must pin it with the same baseline key.
    let third_root = {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.add_store(tenant, None, "router", "kb3")
    };
    save_embedding(&e, &admin, "final-model", "   ").await;
    let final_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(final_payload["slots"][0]["version"], json!(4));
    assert!(final_payload["slots"][0]["key_ref"].is_null());
    let final_row = make_row(final_payload);
    let requests_before = fake.rag_requests().len();
    let final_attempt = ConnectionsPut.send_attempt(&e.state, &final_row).await;
    let final_body = match final_attempt.result() {
        SendResult::Http { status, body, .. } => {
            assert_eq!(*status, 200, "{body}");
            body.clone()
        }
        other => panic!("expected 200 for final model-only push, got {other:?}"),
    };
    let reqs = fake.rag_requests();
    let pin = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == format!("/api/stores/{third_root}/providers"))
        .unwrap_or_else(|| panic!("no pin PUT after model-only baseline: {reqs:?}"));
    assert_eq!(pin.body["embed"]["api_key"], json!("new-embed-key"));
    assert_eq!(pin.body["embed"]["model"], json!("model-only-model"));
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &final_row, &final_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let final_state: (i32, String, Option<Uuid>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(final_state.0, 4);
    assert_eq!(final_state.1, slots::remote_fpr(final_body.get("embed")));
    assert_eq!(final_state.2, Some(model_only_ep.id));
}

#[tokio::test]
async fn token_rotation_then_model_only_before_drain_preserves_pending_key_ref_and_baseline() {
    use agent_api::providers::slots;
    use agent_api::provision::drain_once;

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Pending rotation {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    async fn save_embedding(e: &common::TestEnv, admin: &str, model: &str, token: &str) {
        let (s, b) = call(
            e,
            "PUT",
            "/api/services/embedding",
            admin,
            json!({
                "destination_url": "https://old.example/v1",
                "model": model,
                "token": token
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }

    async fn pending_payload(e: &common::TestEnv, tenant: Uuid) -> Value {
        sqlx::query_scalar(
            "SELECT payload FROM provision_outbox \
              WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
                AND status = 'pending' \
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap()
    }

    async fn last_result(e: &common::TestEnv, tenant: Uuid) -> Value {
        sqlx::query_scalar(
            "SELECT result FROM provision_outbox \
              WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
                AND status = 'succeeded' \
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap()
    }

    async fn baseline(
        e: &common::TestEnv,
        tenant: Uuid,
    ) -> (i32, String, Option<Uuid>, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
               FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
        )
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap()
    }

    // First token save then a model-only save before any drain: the pending token key_ref survives.
    save_embedding(&e, &admin, "model-1", "embed-A").await;
    save_embedding(&e, &admin, "model-2", "   ").await;
    let mut conn = e.owner.acquire().await.unwrap();
    let ep = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(ep.version, 2);
    let payload = pending_payload(&e, tenant).await;
    assert_eq!(payload["slots"][0]["version"], json!(2));
    assert_eq!(payload["slots"][0]["key_ref"], json!(ep.id));

    let requests_before = fake.rag_requests().len();
    let report = drain_once(&e.state).await;
    assert_eq!((report.claimed, report.succeeded), (1, 1), "{report:?}");
    let reqs = fake.rag_requests();
    let put = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert_eq!(put.body["embed"]["api_key"], json!("embed-A"));
    assert_eq!(put.body["embed"]["model"], json!("model-2"));
    let state = baseline(&e, tenant).await;
    let result = last_result(&e, tenant).await;
    assert_eq!(state.0, 2);
    assert_eq!(state.1, slots::remote_fpr(result.get("embed")));
    assert_eq!(state.2, Some(ep.id));
    assert_eq!(state.3, ep.token_sealed.clone());
    assert_eq!(state.4, ep.token_aad.clone());
    let current = common::strata_fake::lock(&fake.rag)
        .tenant_providers
        .get(&tenant)
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(state.1, slots::remote_fpr(current.get("embed")));

    // Token replacement followed by a model-only save before the next drain: B reaches strata.
    save_embedding(&e, &admin, "model-3", "embed-B").await;
    save_embedding(&e, &admin, "model-4", "   ").await;
    let mut conn = e.owner.acquire().await.unwrap();
    let ep = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(ep.version, 4);
    let payload = pending_payload(&e, tenant).await;
    assert_eq!(payload["slots"][0]["version"], json!(4));
    assert_eq!(payload["slots"][0]["key_ref"], json!(ep.id));

    let requests_before = fake.rag_requests().len();
    let report = drain_once(&e.state).await;
    assert_eq!((report.claimed, report.succeeded), (1, 1), "{report:?}");
    let reqs = fake.rag_requests();
    let put = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert_eq!(put.body["embed"]["api_key"], json!("embed-B"));
    assert_eq!(put.body["embed"]["model"], json!("model-4"));
    let state = baseline(&e, tenant).await;
    let result = last_result(&e, tenant).await;
    assert_eq!(state.0, 4);
    assert_eq!(state.1, slots::remote_fpr(result.get("embed")));
    assert_eq!(state.2, Some(ep.id));
    assert_eq!(state.3, ep.token_sealed.clone());
    assert_eq!(state.4, ep.token_aad.clone());
    let current = common::strata_fake::lock(&fake.rag)
        .tenant_providers
        .get(&tenant)
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(state.1, slots::remote_fpr(current.get("embed")));
}

#[tokio::test]
async fn cleared_token_fallback_uses_confirmed_baseline_at_finish_not_sender_capture() {
    use agent_api::providers::slots;
    use agent_api::provision::senders::connections::ConnectionsPut;
    use agent_api::provision::{OutboxRow, SendResult, Sender};

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Clear fallback {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://old.example/v1",
            "model": "old-model",
            "token": "clear-A"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let mut conn = e.owner.acquire().await.unwrap();
    let first = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(first.version, 1);
    let old_cap = json!({
        "source": "tenant", "base_url": "https://old.example/v1", "dialect": "openai",
        "model": "old-model", "dims": 1024, "has_api_key": true
    });
    let old_fpr = slots::remote_fpr(Some(&old_cap));
    {
        let mut g = common::strata_fake::lock(&fake.rag);
        g.tenant_providers.insert(
            tenant,
            json!({
                "embed": old_cap.clone(),
                "rerank": {"source": "default"},
                "chat": {"source": "default"}
            }),
        );
    }
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, pushed_key_ref, pushed_key_sealed, \
             pushed_key_aad, observed_fpr, observed, observed_at) \
         VALUES ($1, 'embed', 1, $2, now(), $3, $4, $5, $2, $6, now())",
    )
    .bind(tenant)
    .bind(&old_fpr)
    .bind(first.id)
    .bind(first.token_sealed.as_deref().unwrap())
    .bind(first.token_aad.as_deref().unwrap())
    .bind(&old_cap)
    .execute(&e.owner)
    .await
    .unwrap();

    let make_row = |payload: Value| {
        let now = chrono::Utc::now();
        OutboxRow {
            id: Uuid::now_v7(),
            tenant_id: tenant,
            target: "strata_rag".into(),
            op: "connections_put".into(),
            dedupe_key: "strata_rag:connections_put".into(),
            payload,
            status: "running".into(),
            attempts: 1,
            max_attempts: 5,
            next_attempt_at: now,
            lease_until: None,
            lease_token: None,
            last_http_status: None,
            last_error_code: None,
            last_error: None,
            result: None,
            created_by: "test".into(),
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    };

    // Token rotation B starts; its on_success is delayed while a clear-token save arrives.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://old.example/v1",
            "model": "old-model",
            "token": "clear-B"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let mut conn = e.owner.acquire().await.unwrap();
    let rotated = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(rotated.version, 2);
    let rot_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(rot_payload["slots"][0]["version"], json!(2));
    assert_eq!(rot_payload["slots"][0]["key_ref"], json!(rotated.id));
    let rot_row = make_row(rot_payload);
    let rot_attempt = ConnectionsPut.send_attempt(&e.state, &rot_row).await;
    let rot_body = match rot_attempt.result() {
        SendResult::Http { status, body, .. } => {
            assert_eq!(*status, 200, "{body}");
            body.clone()
        }
        other => panic!("expected 200 for token rotation, got {other:?}"),
    };

    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://old.example/v1",
            "model": "old-model",
            "clear_token": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["token_present"], false, "{b}");
    let mut conn = e.owner.acquire().await.unwrap();
    let cleared = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(cleared.version, 3);
    assert!(cleared.token_sealed.is_none());
    let clear_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(clear_payload["slots"][0]["version"], json!(3));
    assert!(clear_payload["slots"][0]["key_ref"].is_null());
    let clear_row = make_row(clear_payload);
    let requests_before = fake.rag_requests().len();
    let clear_attempt = ConnectionsPut.send_attempt(&e.state, &clear_row).await;
    let clear_body = match clear_attempt.result() {
        SendResult::Http { status, body, .. } => {
            assert_eq!(*status, 200, "{body}");
            body.clone()
        }
        other => panic!("expected 200 for cleared-token push, got {other:?}"),
    };
    let reqs = fake.rag_requests();
    let clear_put = reqs[requests_before..]
        .iter()
        .find(|q| q.method == "PUT" && q.path == "/api/tenant/providers")
        .unwrap_or_else(|| panic!("no tenant provider PUT in {reqs:?}"));
    assert!(
        clear_put.body["embed"].get("api_key").is_none(),
        "cleared-token push omits api_key: {}",
        clear_put.body
    );

    // Finish B first (confirmed baseline), then the clear push: its baseline key resolves at finish
    // to B, not to the stale A captured when the clear push started.
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &rot_row, &rot_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = begin_scoped(&e.state.db, tenant).await.unwrap();
    Sender::on_success_attempt(&ConnectionsPut, &mut tx, &clear_row, &clear_attempt)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let state: (i32, String, Option<Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pushed_version, pushed_fpr, pushed_key_ref, pushed_key_sealed, pushed_key_aad \
           FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = 'embed'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state.0, 3);
    assert_eq!(state.1, slots::remote_fpr(clear_body.get("embed")));
    assert_eq!(state.2, Some(rotated.id));
    assert_eq!(state.3, rotated.token_sealed);
    assert_ne!(state.3, first.token_sealed);
    assert_eq!(state.4, rotated.token_aad);
    let opened = secret::open_aad(
        e.state.provider_keyring.as_deref(),
        state.4.as_deref().unwrap(),
        state.3.as_deref().unwrap(),
    )
    .unwrap();
    assert_eq!(opened.expose(), "clear-B");
    assert_eq!(
        slots::remote_fpr(rot_body.get("embed")),
        slots::remote_fpr(clear_body.get("embed")),
        "same model/key-possession registration"
    );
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

#[tokio::test]
async fn slot_sync_skips_a_router_format_chat_without_outbox_row() {
    let (e, tenant, admin, _observer) = world().await;
    let body = json!({
        "destination_url": "https://api.nonagentic.ai/inference-router",
        "provider": "inference-router",
        "api_format": "inference_router",
        "model": "local-llm",
        "token": "slot-secret"
    });
    let (s, b) = call(&e, "PUT", "/api/services/llm_medium", &admin, body).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        rows, 0,
        "strata speaks no inference_router chat, so nothing is queued"
    );
}

/// The estate gateway is an ordinary provider: its registrations validate and each save queues a push that
/// names the registration's own stored token.
#[tokio::test]
async fn slot_sync_queues_the_url_as_strata_writes_it() {
    let (e, tenant, admin, _observer) = world().await;
    let url = "https://API.nonagentic.ai:443/embedding/v1";
    let body = json!({"destination_url": url, "model": "m-1", "token": "gateway-secret"});
    let (s, b) = call(&e, "PUT", "/api/services/embedding", &admin, body).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' AND status = 'pending'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        payload["slots"][0]["base_url"], "https://api.nonagentic.ai/embedding/v1",
        "{payload}"
    );
}

#[tokio::test]
async fn slot_sync_queues_estate_gateway_registrations() {
    let (e, tenant, admin, _observer) = world().await;
    for (service, target, slot, url) in [
        (
            "embedding",
            "strata_rag",
            "embed",
            "https://api.nonagentic.ai/embedding/v1",
        ),
        (
            "reranker",
            "strata_rag",
            "rerank",
            "https://api.nonagentic.ai/embedding/v1",
        ),
        (
            "ocr",
            "strata_ingest",
            "ocr",
            "https://api.nonagentic.ai/ocr/v1",
        ),
    ] {
        let body = json!({"destination_url": url, "model": "m-1", "token": "gateway-secret"});
        let (s, b) = call(&e, "PUT", &format!("/api/services/{service}"), &admin, body).await;
        assert_eq!(s, StatusCode::OK, "{service}: {b}");
        assert_eq!(b["destination_url"], url, "{b}");
        let id: Uuid = sqlx::query_scalar(
            "SELECT id FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = $2",
        )
        .bind(tenant)
        .bind(service)
        .fetch_one(&e.owner)
        .await
        .unwrap();
        let payload: Value = sqlx::query_scalar(
            "SELECT payload FROM provision_outbox \
              WHERE tenant_id = $1 AND target = $2 AND op = 'connections_put' AND status = 'pending'",
        )
        .bind(tenant)
        .bind(target)
        .fetch_one(&e.owner)
        .await
        .unwrap();
        let entry = payload["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["slot"] == slot)
            .unwrap_or_else(|| panic!("{service} is not queued: {payload}"));
        assert_eq!(entry["configured"], true, "{entry}");
        assert_eq!(entry["base_url"], url, "{entry}");
        assert_eq!(entry["key_ref"], json!(id), "{entry}");
        assert!(!payload.to_string().contains("gateway-secret"), "{payload}");
    }
}

type SeenRouter = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

/// A loopback fake router answering `GET /health` and `GET /api/health`, recording the path and the
/// `Authorization` header of every request.
async fn router_probe_fake(status: u16) -> (std::net::SocketAddr, SeenRouter) {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;

    #[derive(Clone)]
    struct Fake {
        status: u16,
        seen: SeenRouter,
    }
    async fn hit(State(f): State<Fake>, uri: axum::http::Uri, headers: HeaderMap) -> StatusCode {
        f.seen.lock().unwrap().push((
            uri.path().to_string(),
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        ));
        StatusCode::from_u16(f.status).expect("status")
    }
    let seen: SeenRouter = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route("/health", get(hit))
        .route("/api/health", get(hit))
        .with_state(Fake {
            status,
            seen: seen.clone(),
        });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    (addr, seen)
}

/// @verify=TSAF.4.2b: an estate `inference_router` dependency is probed at the configured internal endpoint's
/// origin `/health` with its Bearer token; the response keeps the stored estate destination (never leaking
/// the internal host). A BYO `inference_router` destination ignores the internal endpoint and probes its
/// stored URL through the destination policy.
#[tokio::test]
async fn estate_inference_router_probe_uses_the_internal_endpoint_and_byo_ignores_it() {
    let (internal_addr, internal_seen) = router_probe_fake(200).await;
    let (byo_addr, byo_seen) = router_probe_fake(200).await;
    let internal_host = format!("router-{}.test", Uuid::new_v4().simple());
    agent_api::providers::llm::allow_test_internal_host(
        &internal_host,
        "127.0.0.1".parse().expect("loopback ip"),
    );
    let internal_url = format!("http://{internal_host}:{}/api", internal_addr.port());
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        v.insert("INTERNAL_INFERENCE_ROUTER_URL".to_string(), internal_url);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Probe {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    // Estate row: stored public gateway destination, runtime internal endpoint.
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("inference-router"),
        "inference_router",
        "https://api.nonagentic.ai/inference-router",
        "local-llm",
        "router-token",
    )
    .await;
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
    assert_eq!(b["state"], "reachable", "{b}");
    assert_eq!(b["http_status"], 200, "{b}");
    assert_eq!(b["detail"], "internal_endpoint", "{b}");
    assert_eq!(
        b["destination_url"], "https://api.nonagentic.ai/inference-router",
        "reported destination stays the stored estate URL: {b}"
    );
    assert!(
        !b.to_string().contains(&internal_host),
        "the internal host is never echoed to the tenant: {b}"
    );
    let seen = internal_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, "/health");
    assert_eq!(seen[0].1.as_deref(), Some("Bearer router-token"));

    // BYO `inference_router` row: ignores the internal endpoint, probes the stored destination.
    let byo_url = format!("http://{byo_addr}/api");
    common::services::put(
        &e,
        tenant,
        "llm_small",
        Some("acme"),
        "inference_router",
        &byo_url,
        "byo-model",
        "byo-token",
    )
    .await;
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_small/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    assert!(b["detail"].is_null(), "{b}");
    assert_eq!(b["destination_url"], byo_url, "{b}");
    let seen = byo_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, "/api/health");
    assert_eq!(seen[0].1.as_deref(), Some("Bearer byo-token"));
    assert_eq!(
        internal_seen.lock().unwrap().len(),
        1,
        "the internal endpoint is not called for a BYO row"
    );
}

/// @verify=TSAF.4.6: when the configured internal endpoint is down, an estate `inference_router` probe is
/// `unreachable` (never sent to the stored public destination).
#[tokio::test]
async fn estate_inference_router_probe_is_unreachable_when_the_internal_endpoint_is_down() {
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let internal_host = format!("router-{}.test", Uuid::new_v4().simple());
    agent_api::providers::llm::allow_test_internal_host(
        &internal_host,
        "127.0.0.1".parse().expect("loopback ip"),
    );
    let internal_url = format!("http://{internal_host}:{dead_port}/api");
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        v.insert("INTERNAL_INFERENCE_ROUTER_URL".to_string(), internal_url);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Probe down {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("inference-router"),
        "inference_router",
        "https://api.nonagentic.ai/inference-router",
        "local-llm",
        "router-token",
    )
    .await;
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "unreachable", "{b}");
    assert_eq!(b["detail"], "internal_endpoint", "{b}");
    assert_eq!(
        b["destination_url"], "https://api.nonagentic.ai/inference-router",
        "{b}"
    );
}

/// @verify=TSAF.4.7: the draft probe skips the destination policy ONLY for the internal target. A stored
/// estate destination whose stored URL the policy would refuse (plain http on the internal host) still
/// probes the internal endpoint; a BYO `inference_router` destination (unadmitted loopback) is refused
/// `destination_not_allowed` even while `INTERNAL_INFERENCE_ROUTER_URL` is configured.
#[tokio::test]
async fn draft_probe_policy_skip_is_scoped_to_the_internal_target() {
    let (internal_addr, internal_seen) = router_probe_fake(200).await;
    let internal_host = format!("router-{}.test", Uuid::new_v4().simple());
    agent_api::providers::llm::allow_test_internal_host(
        &internal_host,
        "127.0.0.1".parse().expect("loopback ip"),
    );
    let internal_url = format!("http://{internal_host}:{}/api", internal_addr.port());
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        v.insert("INTERNAL_INFERENCE_ROUTER_URL".to_string(), internal_url);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Probe policy {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    // Stored destination on the same host as the internal endpoint (estate): its plain-http URL would be
    // refused by the destination policy, but the internal branch skips the policy and probes the endpoint.
    let stored_estate = format!("http://{internal_host}:{}/api", internal_addr.port());
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("inference-router"),
        "inference_router",
        &stored_estate,
        "local-llm",
        "router-token",
    )
    .await;
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_medium/test",
        &admin,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "reachable", "{b}");
    assert_eq!(b["detail"], "internal_endpoint", "{b}");
    assert_eq!(b["destination_url"], stored_estate, "{b}");
    assert_eq!(
        internal_seen.lock().unwrap().len(),
        1,
        "the internal endpoint is probed"
    );

    // A BYO `inference_router` draft destination (unadmitted loopback) is NOT the internal target and is
    // still refused by the destination policy while the internal URL is configured.
    let (s, b) = call(
        &e,
        "POST",
        "/api/services/llm_small/test",
        &admin,
        json!({
            "destination_url": "https://127.0.0.1:9/api",
            "provider": "acme",
            "api_format": "inference_router"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["source"], "draft", "{b}");
    assert_eq!(b["state"], "destination_not_allowed", "{b}");
    assert_eq!(b["detail"], "loopback", "{b}");
    assert_eq!(
        internal_seen.lock().unwrap().len(),
        1,
        "the internal endpoint is not called for a refused BYO destination"
    );
}

#[tokio::test]
async fn slot_sync_skips_hostname_resolving_non_public_without_outbox_row() {
    let (e, tenant, admin, _observer) = world().await;
    agent_api::services::policy::allow_test_host_resolution(
        "resolved-private.example",
        &["10.0.0.5"
            .parse::<std::net::IpAddr>()
            .expect("private address")],
    );
    let body = json!({
        "destination_url": "https://resolved-private.example/v1",
        "model": "e-1",
        "token": "embed-secret"
    });
    let (s, b) = call(&e, "PUT", "/api/services/embedding", &admin, body).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        rows, 0,
        "a hostname resolving to a private address must not queue a strata slot push"
    );
}

#[tokio::test]
async fn slot_sync_skip_to_platform_internal_cancels_stale_public_push_and_queues_removal() {
    let (e, tenant, admin, _observer) = world().await;
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let stale: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT id, status::text, payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at, id",
    )
    .bind(tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0].1, "pending");
    assert_eq!(
        stale[0].2["slots"][0]["base_url"],
        "https://provider.example/v1"
    );

    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://api.nonagentic.ai/inference-router",
            "provider": "inference-router",
            "api_format": "inference_router",
            "model": "local-llm",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT id, status::text, payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
          ORDER BY created_at, id",
    )
    .bind(tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    let old = rows
        .iter()
        .find(|(id, _, _)| *id == stale[0].0)
        .expect("the superseded pending row");
    assert_eq!(old.1, "cancelled", "stale public push cancelled: {rows:?}");
    let pending: Vec<&Value> = rows
        .iter()
        .filter(|(_, status, _)| status == "pending")
        .map(|(_, _, payload)| payload)
        .collect();
    assert_eq!(pending.len(), 1, "{rows:?}");
    assert_eq!(pending[0]["slots"].as_array().unwrap().len(), 1);
    let entry = &pending[0]["slots"][0];
    assert_eq!(entry["slot"], "chat", "{entry}");
    assert_eq!(entry["configured"], false, "{entry}");
    assert!(entry["base_url"].is_null(), "{entry}");
    for (_, status, payload) in &rows {
        if status == "cancelled" {
            // The superseded row keeps its historical payload; it is never claimed or sent.
            continue;
        }
        let text = payload.to_string();
        assert!(!text.contains("provider.example"), "{status}: {text}");
        assert!(!text.contains("api.nonagentic.ai"), "{status}: {text}");
    }
}

#[tokio::test]
async fn slot_sync_skip_preserves_multi_slot_pending_row_and_replaces_own_entry() {
    let (e, tenant, admin, _observer) = world().await;
    let row_id: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, payload, created_by) \
         VALUES ($1, 'strata_rag', 'connections_put', 'strata_rag:connections_put', $2, 'test') \
         RETURNING id",
    )
    .bind(tenant)
    .bind(json!({"slots": [
        {"slot": "chat", "configured": true, "kind": "openai_compatible",
         "base_url": "https://provider.example/v1", "model": "m", "key_ref": null,
         "version": 1, "release": null},
        {"slot": "embed", "configured": true, "kind": "openai_compatible",
         "base_url": "https://embed.example/v1", "model": "e", "key_ref": null,
         "version": 1, "release": null}
    ]}))
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://api.nonagentic.ai/inference-router",
            "provider": "inference-router",
            "api_format": "inference_router",
            "model": "local-llm",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (status, payload): (String, Value) =
        sqlx::query_as("SELECT status::text, payload FROM provision_outbox WHERE id = $1")
            .bind(row_id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(
        status, "pending",
        "a pending row carrying another slot is not cancelled"
    );
    let slots = payload["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 2, "{payload}");
    let chat = slots.iter().find(|e| e["slot"] == "chat").unwrap();
    assert_eq!(chat["configured"], false, "{chat}");
    assert!(chat["base_url"].is_null(), "{chat}");
    let embed = slots.iter().find(|e| e["slot"] == "embed").unwrap();
    assert_eq!(embed["base_url"], "https://embed.example/v1", "{embed}");
    assert!(
        !payload.to_string().contains("provider.example"),
        "{payload}"
    );
    assert!(
        !payload.to_string().contains("api.nonagentic.ai"),
        "{payload}"
    );
}

#[tokio::test]
async fn slot_sync_skips_ipv6_ula_literal_destinations_and_reconcile_expects_default() {
    use agent_api::providers::kinds::Slot;
    use agent_api::providers::slots;
    use agent_api::provision::reconcile::run_once;

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("IPv6 {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/embedding",
        &admin,
        json!({
            "destination_url": "https://[fd12:3456::10]/v1",
            "model": "e-1",
            "token": "embed-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://[fd12:3456::10]/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "chat-model",
            "token": "chat-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provision_outbox \
          WHERE tenant_id = $1 AND op = 'connections_put'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        rows, 0,
        "IPv6 ULA destinations must not queue a strata push"
    );

    let mut conn = e.owner.acquire().await.unwrap();
    let embed = services::row(&mut conn, tenant, "embedding")
        .await
        .unwrap()
        .unwrap();
    let chat = services::row(&mut conn, tenant, "llm_medium")
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    for (slot, row) in [(Slot::Embed, &embed), (Slot::Chat, &chat)] {
        let blocked = services::row_slot_sync_block_reason(row).await;
        let expected = slots::expected_cap_with(slot, Some(row), blocked);
        assert_eq!(expected, json!({"source": "default"}), "{slot:?}");
        assert_eq!(
            slots::remote_fpr(Some(&expected)),
            slots::remote_fpr(None),
            "{slot:?}"
        );
    }

    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.tenants, r.drift_found, r.failed), (1, 0, 0), "{r:?}");
    let d: Option<Value> = sqlx::query_scalar(
        "SELECT drift FROM provision_state WHERE tenant_id = $1 AND target = 'strata_rag'",
    )
    .bind(tenant)
    .fetch_optional(&e.owner)
    .await
    .unwrap()
    .flatten();
    assert_eq!(d, None);
}

#[tokio::test]
async fn non_openai_chat_format_slot_is_not_synced_as_openai() {
    use agent_api::providers::kinds::Slot;
    use agent_api::providers::slots;
    use agent_api::provision::reconcile::run_once;

    let fake = common::strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        with_keys(v);
        fake.env(&[tenant], v);
    })
    .await;
    common::insert_tenant(&e.owner, tenant, &format!("Chat format {tenant}")).await;
    common::insert_user(&e.owner, ADMIN, tenant, "tenant_admin").await;
    let admin = common::person(ADMIN, &[]);

    for format in [
        "anthropic_messages",
        "google_generate_content",
        "inference_router",
    ] {
        let (s, b) = call(
            &e,
            "PUT",
            "/api/services/llm_medium",
            &admin,
            json!({
                "destination_url": "https://provider.example/v1",
                "provider": "acme",
                "api_format": format,
                "model": "m",
                "token": "slot-secret"
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{format}: {b}");
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM provision_outbox \
              WHERE tenant_id = $1 AND op = 'connections_put'",
        )
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap();
        assert_eq!(rows, 0, "{format} must not queue a connections_put");

        let mut conn = e.owner.acquire().await.unwrap();
        let row = services::row(&mut conn, tenant, "llm_medium")
            .await
            .unwrap()
            .unwrap();
        drop(conn);
        let blocked = services::row_slot_sync_block_reason(&row).await;
        assert_eq!(
            slots::expected_cap_with(Slot::Chat, Some(&row), blocked),
            json!({"source": "default"}),
            "{format} expected_cap"
        );
        let view = slots::slot_json_with(Slot::Chat, Some(&row), None, None, blocked);
        assert_eq!(view["configured"], false, "{format}: {view}");
        assert_eq!(view["source"], "default", "{format}: {view}");

        let r = run_once(&e.state).await.unwrap();
        assert_eq!(
            (r.tenants, r.drift_found, r.failed),
            (1, 0, 0),
            "{format}: {r:?}"
        );
    }

    // Switching a public openai_chat registration to an unsupported chat format cancels the
    // superseded push and queues the removal so strata falls back to its default.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let first: Uuid = sqlx::query_scalar(
        "SELECT id FROM provision_outbox \
          WHERE tenant_id = $1 AND op = 'connections_put' ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_medium",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "anthropic_messages",
            "model": "m",
            "token": "slot-secret"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT id, status::text, payload FROM provision_outbox \
          WHERE tenant_id = $1 AND op = 'connections_put' ORDER BY created_at, id",
    )
    .bind(tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    let old = rows
        .iter()
        .find(|(id, _, _)| *id == first)
        .expect("superseded row");
    assert_eq!(old.1, "cancelled", "{rows:?}");
    let pending: Vec<&Value> = rows
        .iter()
        .filter(|(_, status, _)| status == "pending")
        .map(|(_, _, payload)| payload)
        .collect();
    assert_eq!(pending.len(), 1, "{rows:?}");
    let entry = &pending[0]["slots"][0];
    assert_eq!(entry["slot"], "chat", "{entry}");
    assert_eq!(entry["configured"], false, "{entry}");
    assert!(entry["base_url"].is_null(), "{entry}");
    assert!(
        !pending[0].to_string().contains("openai_compatible"),
        "{}",
        pending[0]
    );
}

#[tokio::test]
async fn delete_format_blocked_chat_row_queues_slot_removal() {
    let (e, tenant, admin, _observer) = world().await;
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("acme"),
        "anthropic_messages",
        "https://provider.example/v1",
        "m",
        "slot-secret",
    )
    .await;
    // A registration pushed before the chat-dialect check left a tenant baseline in strata.
    sqlx::query(
        "INSERT INTO tenant_service_slot_state \
            (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, observed_fpr, observed, observed_at) \
         VALUES ($1, 'chat', 1, 'pushedfpr0000000', now(), 'pushedfpr0000000', \
                 jsonb_build_object('source', 'tenant', 'model', 'm'), now())",
    )
    .bind(tenant)
    .execute(&e.owner)
    .await
    .unwrap();

    let (s, b) = call(&e, "DELETE", "/api/services/llm_medium", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND target = 'strata_rag' AND op = 'connections_put' \
            AND status = 'pending' \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let entry = &payload["slots"][0];
    assert_eq!(entry["slot"], "chat", "{entry}");
    assert_eq!(entry["configured"], false, "{entry}");
    assert!(entry["base_url"].is_null(), "{entry}");
}

#[tokio::test]
async fn tenant_models_treats_blocked_slot_rows_as_default() {
    use agent_api::providers::kinds::Slot;

    let (e, tenant, _admin, _observer) = world().await;
    common::services::put(
        &e,
        tenant,
        "llm_medium",
        Some("acme"),
        "anthropic_messages",
        "https://provider.example/v1",
        "chat-model",
        "chat-secret",
    )
    .await;
    common::services::put(
        &e,
        tenant,
        "embedding",
        Some("acme"),
        "openai_embeddings",
        "https://10.0.0.5/v1",
        "embed-model",
        "embed-secret",
    )
    .await;

    let blocks = agent_api::services::load_slot_blocks(&e.state.db, tenant)
        .await
        .unwrap();
    let mut conn = e.owner.acquire().await.unwrap();
    let (models, refs) =
        agent_api::knowledge::generations::tenant_models_with(&mut conn, tenant, &blocks)
            .await
            .unwrap();
    drop(conn);
    assert_eq!(models.get(Slot::Chat), None);
    assert_eq!(models.get(Slot::Embed), None);
    assert_eq!(refs["chat"], json!({"source": "default"}));
    assert_eq!(refs["embed"], json!({"source": "default"}));
}

/// @verify=CALGUARD-1: a tenant_admin's PUT and DELETE of a service endpoint each leave one `audit_event` row
/// naming the service, provider, api_format, model, destination and a `token_changed` boolean — never the
/// token value, its plaintext or its fingerprint.
#[tokio::test]
async fn calguard_1_service_writes_are_audited_without_token_material() {
    async fn rows(
        e: &common::TestEnv,
        tenant: Uuid,
        action: &str,
    ) -> Vec<(String, String, String, String, Value)> {
        sqlx::query_as(
            "SELECT action, actor_id, resource_type, resource_id, details FROM audit_event \
              WHERE tenant_id = $1 AND action = $2 ORDER BY id",
        )
        .bind(tenant)
        .bind(action)
        .fetch_all(&e.owner)
        .await
        .unwrap()
    }

    let (e, tenant, admin, _observer) = world().await;
    const SECRET: &str = "calguard-secret-token-123";

    // PUT with a new token: one audit row, token_changed = true.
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
            "token": SECRET,
            "settings": {}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let set = rows(&e, tenant, "service.endpoint.set").await;
    assert_eq!(set.len(), 1, "{set:?}");
    let (action, actor, rtype, rid, details) = &set[0];
    assert_eq!(action, "service.endpoint.set");
    assert_eq!(actor, ADMIN);
    assert_eq!(rtype, "service");
    assert_eq!(rid, "llm_small");
    assert_eq!(
        details,
        &json!({
            "service": "llm_small",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "model-name",
            "destination": "https://provider.example/v1",
            "token_changed": true
        }),
        "{details}"
    );

    // The stored sealed token and fingerprint never reach the audit log (nor the plaintext).
    let (sealed, fpr): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT token_sealed, token_fpr FROM tenant_service_endpoint \
          WHERE tenant_id = $1 AND service = 'llm_small'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let fpr = fpr.expect("the fingerprint is stored");
    let sealed = sealed.expect("the sealed token is stored");
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event \
          WHERE tenant_id = $1 AND (strpos(details::text, $2) > 0 OR strpos(details::text, $3) > 0 \
                                    OR strpos(details::text, $4) > 0)",
    )
    .bind(tenant)
    .bind(SECRET)
    .bind(&fpr)
    .bind(&sealed)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        leaked, 0,
        "no token value, plaintext or fingerprint in the audit log"
    );

    // A model-only PUT keeps the token: token_changed = false.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_small",
        &admin,
        json!({
            "destination_url": "https://provider.example/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "model-name-2"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let set = rows(&e, tenant, "service.endpoint.set").await;
    assert_eq!(set.len(), 2, "{set:?}");
    assert_eq!(set[1].4["model"], json!("model-name-2"));
    assert_eq!(set[1].4["token_changed"], json!(false));

    // clear_token removes the stored token: token_changed = true.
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
            "clear_token": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let set = rows(&e, tenant, "service.endpoint.set").await;
    assert_eq!(set.len(), 3, "{set:?}");
    assert_eq!(set[2].4["token_changed"], json!(true));

    // DELETE of a configured endpoint records the row it removed and whether a token went with it.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/image_gen",
        &admin,
        json!({
            "destination_url": "https://images.example/v1",
            "model": "image-model",
            "token": "calguard-image-token-456"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let stored_view = b.clone();
    let (s, b) = call(&e, "DELETE", "/api/services/image_gen", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let del = rows(&e, tenant, "service.endpoint.delete").await;
    assert_eq!(del.len(), 1, "{del:?}");
    let (action, actor, rtype, rid, details) = &del[0];
    assert_eq!(action, "service.endpoint.delete");
    assert_eq!(actor, ADMIN);
    assert_eq!(rtype, "service");
    assert_eq!(rid, "image_gen");
    assert_eq!(
        details,
        &json!({
            "service": "image_gen",
            "provider": stored_view["provider"],
            "api_format": stored_view["api_format"],
            "model": "image-model",
            "destination": "https://images.example/v1",
            "token_changed": true
        }),
        "{details}"
    );
    assert_eq!(
        details["model"], stored_view["model"],
        "the deleted row's model is the one the view showed"
    );
    let image_leak: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE tenant_id = $1 AND strpos(details::text, $2) > 0",
    )
    .bind(tenant)
    .bind("calguard-image-token-456")
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        image_leak, 0,
        "the deleted endpoint's token is never audited"
    );

    // DELETE of an unconfigured service is audited too: null fields, nothing changed.
    let (s, b) = call(&e, "DELETE", "/api/services/llm_large", &admin, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let del = rows(&e, tenant, "service.endpoint.delete").await;
    assert_eq!(del.len(), 2, "{del:?}");
    assert_eq!(
        del[1].4,
        json!({
            "service": "llm_large",
            "provider": null,
            "api_format": null,
            "model": null,
            "destination": null,
            "token_changed": false
        }),
        "{}",
        del[1].4
    );

    // Every successful endpoint write left exactly one audit row; failed writes leave none.
    let (s, b) = call(
        &e,
        "PUT",
        "/api/services/llm_large",
        &admin,
        json!({"destination_url": "https://127.0.0.1/v1", "provider": "acme", "api_format": "openai_chat", "model": "m", "token": "t"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE tenant_id = $1 AND action LIKE 'service.endpoint.%'",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(
        total, 6,
        "3 + 1 PUTs and 2 DELETEs, none for the refused write"
    );
}

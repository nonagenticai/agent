//! Test helpers for BYO tenant service registrations (tenant-services v1, `/api/services`): insert a
//! `tenant_service_endpoint` row with a sealed token, and admit a local HTTP fake's loopback port to the
//! debug-only test hook of the destination policy.
use std::collections::HashMap;

use agent_api::providers::secret::{self, SecretKind};
use agent_api::services::policy::allow_test_loopback_port;
use base64::Engine as _;
use reqwest::Url;
use sqlx::PgPool;
use uuid::Uuid;

use super::TestEnv;

/// Register the test provider keyring (`PROVIDER_SECRET_KEYS` / `CURRENT`) that service tokens and slot
/// secrets are sealed with.
pub fn with_keys(vars: &mut HashMap<String, String>) {
    let key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
    vars.insert(
        "PROVIDER_SECRET_KEYS".to_string(),
        format!(r#"{{"p1":"{key}"}}"#),
    );
    vars.insert("PROVIDER_SECRET_KEY_CURRENT".to_string(), "p1".to_string());
}

/// Admit a loopback fake server's port to the services destination policy for this test process. A
/// non-loopback URL (e.g. `https://provider.example`) registers nothing so it can never open port 443 for
/// a later loopback test destination.
pub fn allow_loopback_url(raw: &str) {
    let Ok(url) = Url::parse(raw) else {
        return;
    };
    let host = url.host_str().unwrap_or("");
    let loopback = host
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or_else(|_| host == "localhost" || host.ends_with(".localhost"));
    if loopback && let Some(port) = url.port_or_known_default() {
        allow_test_loopback_port(port);
    }
}

/// Insert or replace one tenant service registration directly (owner pool), sealing `token` through the
/// state's provider keyring. A loopback `destination_url` is admitted for this process.
#[allow(clippy::too_many_arguments)]
pub async fn put(
    e: &TestEnv,
    tenant: Uuid,
    service: &str,
    provider: Option<&str>,
    api_format: &str,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    allow_loopback_url(destination_url);
    let id = Uuid::now_v7();
    let sealed = secret::seal(
        e.state.provider_keyring.as_deref(),
        tenant,
        SecretKind::ServiceToken,
        id,
        token,
    )
    .expect("seal the service token (set PROVIDER_SECRET_KEYS in the test env)");
    let aad = secret::aad(tenant, SecretKind::ServiceToken, id);
    insert_row(
        &e.owner,
        tenant,
        service,
        id,
        provider,
        api_format,
        destination_url,
        model,
        &sealed.sealed,
        &sealed.fingerprint,
        &aad,
    )
    .await;
    id
}

#[allow(clippy::too_many_arguments)]
async fn insert_row(
    owner: &PgPool,
    tenant: Uuid,
    service: &str,
    id: Uuid,
    provider: Option<&str>,
    api_format: &str,
    destination_url: &str,
    model: &str,
    token_sealed: &str,
    token_fpr: &str,
    token_aad: &str,
) {
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, settings, updated_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, '{}'::jsonb, 'test') \
         ON CONFLICT (tenant_id, service) DO UPDATE \
            SET id = EXCLUDED.id, provider = EXCLUDED.provider, api_format = EXCLUDED.api_format, \
                destination_url = EXCLUDED.destination_url, model = EXCLUDED.model, \
                token_sealed = EXCLUDED.token_sealed, token_fpr = EXCLUDED.token_fpr, \
                token_aad = EXCLUDED.token_aad, settings = EXCLUDED.settings, \
                updated_at = clock_timestamp(), updated_by = EXCLUDED.updated_by",
    )
    .bind(tenant)
    .bind(service)
    .bind(id)
    .bind(provider)
    .bind(api_format)
    .bind(destination_url)
    .bind(model)
    .bind(token_sealed)
    .bind(token_fpr)
    .bind(token_aad)
    .execute(owner)
    .await
    .expect("insert tenant service endpoint");
}

/// A tenant's `llm_small` service (`qualify`) using the OpenAI chat format.
pub async fn llm_small(
    e: &TestEnv,
    tenant: Uuid,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    put(
        e,
        tenant,
        "llm_small",
        Some("acme"),
        "openai_chat",
        destination_url,
        model,
        token,
    )
    .await
}

/// A tenant's `llm_medium` service (`generator`) using the OpenAI chat format.
pub async fn llm_medium(
    e: &TestEnv,
    tenant: Uuid,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    put(
        e,
        tenant,
        "llm_medium",
        Some("acme"),
        "openai_chat",
        destination_url,
        model,
        token,
    )
    .await
}

/// A tenant's `decision_model` service (`gates`) speaking the Jev System-1 format.
pub async fn decision_model(
    e: &TestEnv,
    tenant: Uuid,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    put(
        e,
        tenant,
        "decision_model",
        Some("laya"),
        "systemone_jev",
        destination_url,
        model,
        token,
    )
    .await
}

/// A tenant's `gate_judge` service (dedicated R1 F3/F5/F7 judge) using the OpenAI chat format.
pub async fn gate_judge(
    e: &TestEnv,
    tenant: Uuid,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    put(
        e,
        tenant,
        "gate_judge",
        Some("inference-router"),
        "openai_chat",
        destination_url,
        model,
        token,
    )
    .await
}

/// A tenant's `asr` service (OpenAI-compatible transcription).
pub async fn asr(
    e: &TestEnv,
    tenant: Uuid,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    put(
        e,
        tenant,
        "asr",
        None,
        "/v1/audio/transcriptions",
        destination_url,
        model,
        token,
    )
    .await
}

/// A tenant's `tts` service (the w2v synthesise contract).
pub async fn tts(
    e: &TestEnv,
    tenant: Uuid,
    destination_url: &str,
    model: &str,
    token: &str,
) -> Uuid {
    put(
        e,
        tenant,
        "tts",
        None,
        "/api/tts/synthesize",
        destination_url,
        model,
        token,
    )
    .await
}

/// Seed the three model services every job release's W5 slots need (`embedding`, `reranker`,
/// `llm_medium`) with placeholder rows so fixtures that are not exercising the service registry
/// can still cut a release. Tests that exercise specific services overwrite these rows via [`put`]
/// or [`remove`] them first. Idempotent.
pub async fn seed_strata_services(owner: &PgPool, tenant: Uuid) {
    for (service, format, model) in [
        ("embedding", "openai_embeddings", "test-embed"),
        ("reranker", "cohere_rerank", "test-rerank"),
        ("llm_medium", "openai_chat", "test-chat"),
    ] {
        sqlx::query(
            "WITH id AS (SELECT gen_random_uuid() AS v) \
             INSERT INTO tenant_service_endpoint \
                (tenant_id, service, id, provider, api_format, destination_url, model, \
                 token_sealed, token_fpr, token_aad, settings, updated_by) \
             SELECT $1, $2, id.v, 'test', $3, 'https://provider.example/v1', $4, \
                    'v2:p1:seed', '00000000', $1::text || ':service_token:' || id.v::text, \
                    '{}'::jsonb, 'test' \
               FROM id \
             ON CONFLICT (tenant_id, service) DO NOTHING",
        )
        .bind(tenant)
        .bind(service)
        .bind(format)
        .bind(model)
        .execute(owner)
        .await
        .expect("seed strata model service");
    }
}

/// Clear one service row (owner pool).
pub async fn remove(e: &TestEnv, tenant: Uuid, service: &str) {
    sqlx::query("DELETE FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = $2")
        .bind(tenant)
        .bind(service)
        .execute(&e.owner)
        .await
        .expect("delete tenant service endpoint");
}

/// Set one service row's closed `settings` object.
pub async fn set_settings(e: &TestEnv, tenant: Uuid, service: &str, settings: serde_json::Value) {
    sqlx::query(
        "UPDATE tenant_service_endpoint SET settings = $3, updated_at = clock_timestamp() \
          WHERE tenant_id = $1 AND service = $2",
    )
    .bind(tenant)
    .bind(service)
    .bind(settings)
    .execute(&e.owner)
    .await
    .expect("update tenant service settings");
}

/// Drop a row's stored token (the service stays registered but keyless).
pub async fn clear_token(e: &TestEnv, tenant: Uuid, service: &str) {
    sqlx::query(
        "UPDATE tenant_service_endpoint \
            SET token_sealed = NULL, token_fpr = NULL, token_aad = NULL, updated_at = clock_timestamp() \
          WHERE tenant_id = $1 AND service = $2",
    )
    .bind(tenant)
    .bind(service)
    .execute(&e.owner)
    .await
    .expect("clear tenant service token");
}

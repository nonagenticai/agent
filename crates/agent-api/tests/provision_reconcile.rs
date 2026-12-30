//! P4 T8: the hourly provisioning reconciler (crate::provision::reconcile) against the strata fake: drift is recorded
//! in `provision_state.drift` and cleared when strata matches what agent pushed, nothing is ever written to strata,
//! nothing is queued but an estate-gateway registration no push was ever queued for, and suspended / archived tenants
//! are skipped. Real Postgres 18 (one container for this binary).
use crate::common;

use agent_api::providers::kinds::Slot;
use agent_api::providers::slots;
use agent_api::provision::reconcile::run_once;
use agent_api::services::policy::allow_test_host_resolution;
use common::strata_fake::{self, StrataFake, lock};
use common::{TestEnv, insert_tenant};
use serde_json::{Value, json};
use uuid::Uuid;

/// A strata tenant registration of `model` as the fake reports it.
fn cap(model: &str) -> Value {
    json!({"source": "tenant", "base_url": "https://llm.example/v1", "dialect": "openai",
           "model": model, "has_api_key": true})
}

/// strata_rag holds `embed` = `remote_model` for `tenant`.
fn strata_holds(fake: &StrataFake, tenant: Uuid, remote_model: &str) {
    lock(&fake.rag).tenant_providers.insert(
        tenant,
        json!({"embed": cap(remote_model), "rerank": {"source": "default"}, "chat": {"source": "default"}}),
    );
}

/// agent registered the tenant's `embedding` service with `model` (the expected state the reconciler compares
/// against strata's live provider view).
async fn pushed(e: &TestEnv, tenant: Uuid, model: &str) {
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, updated_by) \
         VALUES ($1, 'embedding', $2, 'openai_compatible', 'openai_embeddings', \
                 'https://llm.example/v1', $3, 'v2:p1:AAAA', 'abcd1234', \
                 $1::text || ':service_token:' || $2::text, 'test') \
         ON CONFLICT (tenant_id, service) DO UPDATE \
            SET destination_url = EXCLUDED.destination_url, model = EXCLUDED.model, \
                token_sealed = EXCLUDED.token_sealed, token_fpr = EXCLUDED.token_fpr, \
                token_aad = EXCLUDED.token_aad, updated_at = clock_timestamp()",
    )
    .bind(tenant)
    .bind(Uuid::new_v4())
    .bind(model)
    .execute(&e.owner)
    .await
    .unwrap();
}

async fn drift(e: &TestEnv, tenant: Uuid, target: &str) -> Option<Value> {
    sqlx::query_scalar::<_, Option<Value>>(
        "SELECT drift FROM provision_state WHERE tenant_id = $1 AND target = $2",
    )
    .bind(tenant)
    .bind(target)
    .fetch_optional(&e.owner)
    .await
    .unwrap()
    .flatten()
}

/// Every request either fake received that is not a GET.
fn writes(fake: &StrataFake) -> Vec<String> {
    fake.rag_requests()
        .into_iter()
        .chain(fake.ingest_requests())
        .filter(|r| r.method != "GET")
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

async fn world(tenants: &[Uuid]) -> (TestEnv, StrataFake) {
    let fake = strata_fake::start().await;
    let e = common::env_with(|v| fake.env(tenants, v)).await;
    for t in tenants {
        insert_tenant(&e.owner, *t, &format!("Reconcile {t}")).await;
    }
    (e, fake)
}

#[tokio::test]
async fn reconciler_records_drift_and_writes_nothing_remote() {
    let t = Uuid::new_v4();
    let (e, fake) = world(&[t]).await;
    pushed(&e, t, "bge-m3").await;
    strata_holds(&fake, t, "mistral-embed");
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.tenants, r.drift_found, r.failed), (1, 1, 0), "{r:?}");
    let d = drift(&e, t, "strata_rag").await.expect("strata_rag drift");
    let entries = d.as_array().expect("ProvisionDrift[]");
    assert_eq!(entries.len(), 1, "{d}");
    assert_eq!(entries[0]["slot"], "embed");
    assert_eq!(entries[0]["local_version"], 1);
    assert_eq!(entries[0]["remote_version"], 2);
    assert!(entries[0]["detected_at"].is_string(), "{d}");
    assert_eq!(
        entries[0]["ours"],
        json!(slots::remote_fpr(Some(&cap("bge-m3"))))
    );
    assert_eq!(
        entries[0]["remote"],
        json!(slots::remote_fpr(Some(&cap("mistral-embed"))))
    );
    assert_eq!(drift(&e, t, "strata_ingest").await, None);
    // the reconciler compares against the service registry and does not mutate it
    let model: String = sqlx::query_scalar(
        "SELECT model FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = 'embedding'",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(model, "bge-m3", "the tenant registration is untouched");
    // read-only remotely, and nothing queued
    assert!(fake.rag_requests().iter().any(|q| q.method == "GET"));
    assert_eq!(writes(&fake), Vec::<String>::new());
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM provision_outbox")
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(queued, 0);
    // a second pass keeps the same drift (the observation time does not move)
    let again = run_once(&e.state).await.unwrap();
    assert_eq!(again.drift_found, 1);
    assert_eq!(drift(&e, t, "strata_rag").await, Some(d));
    assert_eq!(writes(&fake), Vec::<String>::new());
}

#[tokio::test]
async fn reconciler_clears_drift_when_aligned() {
    let t = Uuid::new_v4();
    let (e, fake) = world(&[t]).await;
    pushed(&e, t, "bge-m3").await;
    strata_holds(&fake, t, "mistral-embed");
    run_once(&e.state).await.unwrap();
    assert!(drift(&e, t, "strata_rag").await.is_some());
    // strata is put back to what agent pushed
    strata_holds(&fake, t, "bge-m3");
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.drift_found, r.drift_cleared), (0, 1), "{r:?}");
    assert_eq!(drift(&e, t, "strata_rag").await, None);
    assert_eq!(writes(&fake), Vec::<String>::new());
}

#[tokio::test]
async fn reconciler_skips_suspended_and_archived() {
    let (active, suspended, archived) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (e, fake) = world(&[active, suspended, archived]).await;
    for t in [active, suspended, archived] {
        pushed(&e, t, "bge-m3").await;
        strata_holds(&fake, t, "mistral-embed");
    }
    sqlx::query("UPDATE tenants SET status = 'suspended' WHERE id = $1")
        .bind(suspended)
        .execute(&e.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE tenants SET status = 'archived', archived_at = now() WHERE id = $1")
        .bind(archived)
        .execute(&e.owner)
        .await
        .unwrap();
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.tenants, r.drift_found, r.failed), (1, 1, 0), "{r:?}");
    assert!(drift(&e, active, "strata_rag").await.is_some());
    for t in [suspended, archived] {
        assert_eq!(drift(&e, t, "strata_rag").await, None);
        let asked = fake
            .rag_requests()
            .into_iter()
            .chain(fake.ingest_requests())
            .any(|q| q.tenant == Some(t));
        assert!(!asked, "strata was asked about skipped tenant {t}");
    }
}

#[tokio::test]
async fn platform_owned_tenant_is_reconciled() {
    let t = Uuid::new_v4();
    let (e, fake) = world(&[t]).await;
    sqlx::query("UPDATE tenants SET platform_owned = true WHERE id = $1")
        .bind(t)
        .execute(&e.owner)
        .await
        .unwrap();
    pushed(&e, t, "bge-m3").await;
    strata_holds(&fake, t, "mistral-embed");
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.tenants, r.drift_found, r.failed), (1, 1, 0), "{r:?}");
    assert!(drift(&e, t, "strata_rag").await.is_some());

    // Aligned again: the stale drift row clears even though the tenant is platform-owned.
    strata_holds(&fake, t, "bge-m3");
    let r = run_once(&e.state).await.unwrap();
    assert_eq!(
        (r.tenants, r.drift_found, r.drift_cleared, r.failed),
        (1, 0, 1, 0),
        "{r:?}"
    );
    assert_eq!(drift(&e, t, "strata_rag").await, None);
}

#[tokio::test]
async fn preexisting_drift_for_skipped_destination_is_cleared() {
    let t = Uuid::new_v4();
    let (e, fake) = world(&[t]).await;
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, updated_by) \
         VALUES ($1, 'embedding', $2, 'openai_compatible', 'openai_embeddings', \
                 'https://10.0.0.5/v1', 'bge-m3', 'v2:p1:AAAA', 'abcd1234', \
                 $1::text || ':service_token:' || $2::text, 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provision_state (tenant_id, target, drift) \
         VALUES ($1, 'strata_rag', $2) \
         ON CONFLICT (tenant_id, target) DO UPDATE SET drift = EXCLUDED.drift, updated_at = now()",
    )
    .bind(t)
    .bind(json!([{
        "slot": "embed", "local_version": 1, "remote_version": 2,
        "detected_at": "2026-10-01T00:00:00Z", "ours": "old", "remote": "older"
    }]))
    .execute(&e.owner)
    .await
    .unwrap();
    lock(&fake.rag).tenant_providers.insert(
        t,
        json!({
            "embed": {"source": "default"},
            "rerank": {"source": "default"},
            "chat": {"source": "default"}
        }),
    );

    let r = run_once(&e.state).await.unwrap();
    assert_eq!(
        (r.tenants, r.drift_found, r.drift_cleared, r.failed),
        (1, 0, 1, 0),
        "{r:?}"
    );
    assert_eq!(drift(&e, t, "strata_rag").await, None);
}

#[tokio::test]
async fn router_format_chat_at_the_gateway_is_not_reported_as_drift() {
    let t = Uuid::new_v4();
    let (e, fake) = world(&[t]).await;
    lock(&fake.rag).tenant_providers.insert(
        t,
        json!({
            "embed": {"source": "default"},
            "rerank": {"source": "default"},
            "chat": {"source": "default"}
        }),
    );
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, updated_by) \
         VALUES ($1, 'llm_medium', $2, 'inference-router', 'inference_router', \
                 'https://api.nonagentic.ai/inference-router', 'local-llm', \
                 'v2:p1:AAAA', 'abcd1234', $1::text || ':service_token:' || $2::text, 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.tenants, r.drift_found, r.failed), (1, 0, 0), "{r:?}");
    assert_eq!(drift(&e, t, "strata_rag").await, None);
}

/// @verify=TSAF.1.3: a public-looking row whose hostname resolves to a private address is treated as
/// skipped by the reconciler (deployment default expected, no drift against the tenant).
#[tokio::test]
async fn resolved_private_destination_reconcile_expects_default() {
    let t = Uuid::new_v4();
    let (e, fake) = world(&[t]).await;
    allow_test_host_resolution(
        "private-resolution.example",
        &["10.0.0.5"
            .parse::<std::net::IpAddr>()
            .expect("private address")],
    );
    lock(&fake.rag).tenant_providers.insert(
        t,
        json!({
            "embed": {"source": "default"},
            "rerank": {"source": "default"},
            "chat": {"source": "default"}
        }),
    );
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, updated_by) \
         VALUES ($1, 'embedding', $2, 'openai_compatible', 'openai_embeddings', \
                 'https://private-resolution.example/v1', 'bge-m3', 'v2:p1:AAAA', 'abcd1234', \
                 $1::text || ':service_token:' || $2::text, 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    let mut conn = e.owner.acquire().await.unwrap();
    let row = agent_api::services::row(&mut conn, t, "embedding")
        .await
        .unwrap()
        .expect("the embedding row");
    let blocked = agent_api::services::row_slot_sync_block_reason(&row).await;
    assert_eq!(
        slots::expected_cap_with(Slot::Embed, Some(&row), blocked),
        json!({"source": "default"}),
        "a resolved-private destination expects the deployment default"
    );
    drop(conn);
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.tenants, r.drift_found, r.failed), (1, 0, 0), "{r:?}");
    assert_eq!(drift(&e, t, "strata_rag").await, None);
    assert_eq!(writes(&fake), Vec::<String>::new());
}

/// The queued `connections_put` payloads of `tenant`.
async fn queued(e: &TestEnv, tenant: Uuid) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload FROM provision_outbox \
          WHERE tenant_id = $1 AND op = 'connections_put' ORDER BY created_at, id",
    )
    .bind(tenant)
    .fetch_all(&e.owner)
    .await
    .unwrap()
}

/// A registration at the estate gateway saved while slot sync skipped that host has no outbox row. The reconciler
/// queues it once, with its own token, and leaves every registration that is still skipped alone.
#[tokio::test]
async fn unsent_gateway_registration_is_queued_once() {
    let (t, other) = (Uuid::new_v4(), Uuid::new_v4());
    let fake = strata_fake::start().await;
    let e = common::env_with(|v| {
        fake.env(&[t, other], v);
        common::services::with_keys(v);
    })
    .await;
    for tenant in [t, other] {
        insert_tenant(&e.owner, tenant, &format!("Gateway {tenant}")).await;
    }
    // Saved in a form strata refuses; pushed in the one it writes itself.
    let saved = "https://API.nonagentic.ai:443/embedding/v1";
    let url = "https://api.nonagentic.ai/embedding/v1";
    let id = common::services::put(
        &e,
        t,
        "embedding",
        None,
        "openai_embeddings",
        saved,
        "bge-m3",
        "gateway-secret",
    )
    .await;
    for (service, format, skipped) in [
        (
            "embedding",
            "openai_embeddings",
            "https://api.nonagentic.ai:8443/embedding/v1",
        ),
        ("reranker", "cohere_rerank", "https://10.0.0.5/v1"),
        (
            "llm_medium",
            "inference_router",
            "https://api.nonagentic.ai/inference-router",
        ),
    ] {
        common::services::put(&e, other, service, None, format, skipped, "m", "secret").await;
    }

    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.queued, r.failed), (1, 0), "{r:?}");
    let first = queued(&e, t).await;
    assert_eq!(first.len(), 1, "{first:?}");
    let slots = first[0]["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 1, "{first:?}");
    assert_eq!(slots[0]["slot"], "embed");
    assert_eq!(slots[0]["configured"], true);
    assert_eq!(slots[0]["base_url"], url);
    assert_eq!(slots[0]["model"], "bge-m3");
    assert_eq!(slots[0]["key_ref"], json!(id));
    assert_eq!(queued(&e, other).await, Vec::<Value>::new());
    assert_eq!(writes(&fake), Vec::<String>::new());

    // A second pass queues nothing more, also once the push has failed for good.
    sqlx::query("UPDATE provision_outbox SET status = 'dead' WHERE tenant_id = $1")
        .bind(t)
        .execute(&e.owner)
        .await
        .unwrap();
    let r = run_once(&e.state).await.unwrap();
    assert_eq!((r.queued, r.failed), (0, 0), "{r:?}");
    assert_eq!(queued(&e, t).await, first);
}

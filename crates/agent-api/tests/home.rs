//! B1 T15: the tenant home (crate::readmodel::home via `GET /api/tenant/home`): attention items and the agents'
//! activity. Real Postgres 18 (one container for this binary).
use crate::common;

use axum::http::StatusCode;
use common::{get, insert_tenant, insert_user, person, send};
use serde_json::{Value, json};
use uuid::Uuid;

async fn home(e: &common::TestEnv) -> Value {
    let (s, b) = send(
        &e.app,
        get("/api/tenant/home", Some(&person("u-admin", &[]))),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

async fn tenant(e: &common::TestEnv) -> Uuid {
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, "Alpha").await;
    insert_user(&e.owner, "u-admin", t, "tenant_admin").await;
    t
}

#[tokio::test]
async fn home_attention_lists_failed_provision_and_expired_invite() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let row: Uuid = sqlx::query_scalar(
        "INSERT INTO provision_outbox (tenant_id, target, op, dedupe_key, status, last_error_code, created_by) \
         VALUES ($1, 'strata_rag', 'store_ensure', 'k1', 'dead', 'upstream_5xx', 'test') RETURNING id",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    insert_user(&e.owner, "u-late", t, "tenant_user").await;
    insert_user(&e.owner, "u-fresh", t, "tenant_user").await;
    sqlx::query("UPDATE users SET invited_at = now() - interval '15 days' WHERE sub = 'u-late'")
        .execute(&e.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET invited_at = now() - interval '1 day' WHERE sub = 'u-fresh'")
        .execute(&e.owner)
        .await
        .unwrap();
    let b = home(&e).await;
    let items = b["attention"].as_array().unwrap();
    let kinds: Vec<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    let provision = items
        .iter()
        .find(|i| i["kind"] == "provision")
        .unwrap_or_else(|| panic!("{kinds:?}"));
    assert_eq!(provision["id"], format!("provision:{row}"));
    assert_eq!(provision["severity"], "blocking");
    assert_eq!(items[0]["kind"], "provision", "blocking first: {kinds:?}");
    let invites: Vec<&Value> = items.iter().filter(|i| i["kind"] == "invite").collect();
    assert_eq!(invites.len(), 1, "only the expired invite: {kinds:?}");
    assert_eq!(invites[0]["id"], "invite:u-late");
    assert_eq!(invites[0]["href"], "/admin/users");
    assert!(
        kinds.contains(&"licence"),
        "no tenant licence yet: {kinds:?}"
    );
    assert_eq!(b["activity"]["attributed"], false);
    assert_eq!(b["jobs"], json!([]));
}

#[tokio::test]
async fn home_activity_counts_ai_agent_outcomes() {
    let e = common::env().await;
    let t = tenant(&e).await;
    for (actor_type, status, days) in [
        ("ai_agent", "success", 1),
        ("ai_agent", "success", 2),
        ("ai_agent", "denied", 3),
        ("ai_agent", "error", 1),
        ("ai_agent", "failure", 10),
        ("human", "failure", 1),
    ] {
        sqlx::query(
            "INSERT INTO audit_event (tenant_id, at, actor_id, actor_type, action, resource_type, resource_id, status) \
             VALUES ($1, now() - make_interval(days => $4), 'faq_agent', $2, 'execute', 'operation', 'op-1', $3)",
        )
        .bind(t)
        .bind(actor_type)
        .bind(status)
        .bind(days)
        .execute(&e.owner)
        .await
        .unwrap();
    }
    let b = home(&e).await;
    let a = &b["activity"];
    assert_eq!(
        a["outcomes"],
        json!({"success": 2, "failure": 0, "denied": 1, "error": 1, "fallback": 0}),
        "the last 7 days, agents only"
    );
    let notable: Vec<&str> = a["notable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["status"].as_str().unwrap())
        .collect();
    assert_eq!(notable, ["error", "denied"], "non-success, newest first");
    assert_eq!(a["daily"].as_array().unwrap().len(), 7);
    assert_eq!(a["turns"], 0);
    assert!(a["notable"][0]["id"].is_string());
}

/// The tenant licence attention item is for an active tenant with no licence row yet, and clears as soon as the
/// normal create/reconciler flow stores one.
#[tokio::test]
async fn licence_attention_tracks_the_tenant_licence_only() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let items = home(&e).await["attention"].as_array().unwrap().clone();
    assert!(
        items
            .iter()
            .any(|i| i["code"] == "licence:tenant" && i["kind"] == "licence"),
        "an active tenant without a licence shows the licence item: {items:?}"
    );
    sqlx::query("UPDATE tenants SET licence_id = 'lic-alpha' WHERE id = $1")
        .bind(t)
        .execute(&e.owner)
        .await
        .unwrap();
    let items = home(&e).await["attention"].as_array().unwrap().clone();
    assert!(
        !items.iter().any(|i| i["kind"] == "licence"),
        "a licensed normal tenant has no licence attention: {items:?}"
    );
}

#[tokio::test]
async fn home_activity_uses_live_usage_and_cases() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'support_agent', 'Support', '[]', 'test') RETURNING id",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO usage_event (tenant_id, job_id, event_key, occurred_at, source, use, actor, provider_id, model, \
                                  funding, tokens_in, tokens_out) \
         VALUES ($1, $2, $3, now(), 'turn', 'qualify', 'callers:web_chat', 'internal', 'local-llm', 'local_gpu', \
                 120, 30)",
    )
    .bind(t)
    .bind(job)
    .bind(Uuid::now_v7())
    .execute(&e.owner)
    .await
    .unwrap();
    // Eval runs are metered under their own source and never count as conversation usage on Home.
    sqlx::query(
        "INSERT INTO usage_event (tenant_id, job_id, event_key, occurred_at, source, use, eval_run_id, actor, \
                                  provider_id, model, funding, tokens_in, tokens_out) \
         VALUES ($1, $2, $3, now(), 'eval', 'eval_subject', gen_random_uuid(), 'u-designer', 'internal', \
                 'local-llm', 'local_gpu', 1000, 0)",
    )
    .bind(t)
    .bind(job)
    .bind(Uuid::now_v7())
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_case (tenant_id, job_id, case_id, conversation_id, channel, env, draft_rev, status, \
                                 started_at) \
         VALUES ($1, $2, 'CS-1', 'conv-1', 'web_chat', 'prod', NULL, 'resolved', now())",
    )
    .bind(t)
    .bind(job)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query("UPDATE tenants SET licence_id = 'lic-a' WHERE id = $1")
        .bind(t)
        .execute(&e.owner)
        .await
        .unwrap();

    let b = home(&e).await;
    let a = &b["activity"];
    assert_eq!(a["turns"], 1, "{a}");
    assert_eq!(a["tokens"], 150, "{a}");
    assert_eq!(a["cases"], 1, "{a}");
    assert_eq!(a["containment"].as_f64(), Some(1.0), "{a}");
    assert_eq!(a["attributed"], true, "{a}");
    let daily = a["daily"].as_array().unwrap();
    assert_eq!(daily.len(), 7);
    assert_eq!(daily[6]["turns"], 1, "{a}");
}

#[tokio::test]
async fn home_attention_emits_documented_kinds_from_live_state() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'bare_job', 'Bare', '[]', 'test') RETURNING id",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    // drift
    sqlx::query(
        "INSERT INTO provision_state (tenant_id, target, drift) VALUES ($1, 'strata_rag', $2)",
    )
    .bind(t)
    .bind(json!([{
        "slot": "embed",
        "local_version": 1,
        "remote_version": 2,
        "detected_at": "2026-12-01T00:00:00Z"
    }]))
    .execute(&e.owner)
    .await
    .unwrap();
    // release_waiting
    let hash = format!("sha256:{}", "a".repeat(64));
    sqlx::query(
        "INSERT INTO job_release (tenant_id, job_id, release_id, hash, bundle_hash, bundle, selection, pins, \
                                  provenance, requires, causes, state, approved_by, approved_at, snapshot_kinds) \
         VALUES ($1, $2, 'cfg-2026-12-01.1', $3, $3, '{}', '{}', '[]', '{}', '{}', '{}', 'approved', 'u-admin', \
                 now(), '{}')",
    )
    .bind(t)
    .bind(job)
    .bind(&hash)
    .execute(&e.owner)
    .await
    .unwrap();
    // ingest_failed: one failed source run on the job
    let store = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, kind, region, updated_by) \
         VALUES ($1, $2, 'leaf_a', 'Leaf A', 'leaf', 'eu', 'test')",
    )
    .bind(t)
    .bind(store)
    .execute(&e.owner)
    .await
    .unwrap();
    let source = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO source (tenant_id, job_id, id, name, type, target_store_id, language, updated_by) \
         VALUES ($1, $2, $3, 'Docs', 'website', $4, 'en', 'test')",
    )
    .bind(t)
    .bind(job)
    .bind(source)
    .bind(store)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_run (tenant_id, job_id, id, source_id, status, finished_at, started_by) \
         VALUES ($1, $2, $3, $4, 'failed', now(), 'test')",
    )
    .bind(t)
    .bind(job)
    .bind(Uuid::new_v4())
    .bind(source)
    .execute(&e.owner)
    .await
    .unwrap();
    // llm_small service row without its required token: the home attention flags the incomplete service
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, updated_by) \
         VALUES ($1, 'llm_small', $2, 'acme', 'openai_chat', 'https://llm.example/v1', 'm', 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    // agent_alert: an open case with an alert
    sqlx::query(
        "INSERT INTO agent_case (tenant_id, job_id, case_id, conversation_id, channel, env, draft_rev, status, \
                                 alert, started_at) \
         VALUES ($1, $2, 'CS-1', 'conv-1', 'web_chat', 'prod', NULL, 'open', 'unknown_outcome', now())",
    )
    .bind(t)
    .bind(job)
    .execute(&e.owner)
    .await
    .unwrap();

    let b = home(&e).await;
    let kinds: std::collections::BTreeSet<String> = b["attention"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["kind"].as_str().map(str::to_string))
        .collect();
    // readiness comes from the bare job's missing selection
    for k in [
        "drift",
        "release_waiting",
        "readiness",
        "ingest_failed",
        "llm_service",
        "agent_alert",
    ] {
        assert!(kinds.contains(k), "missing {k} in {kinds:?}: {b}");
    }
}

/// @verify=TSAF.2.2: BYO has no platform-owned exemption: a platform-owned tenant sees its
/// incomplete-service blocking items.
#[tokio::test]
async fn platform_owned_tenant_sees_incomplete_service_items() {
    let e = common::env().await;
    let t = tenant(&e).await;
    sqlx::query("UPDATE tenants SET platform_owned = true WHERE id = $1")
        .bind(t)
        .execute(&e.owner)
        .await
        .unwrap();
    // an incomplete llm_small row: endpoint and model stored, required token missing
    sqlx::query(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, updated_by) \
         VALUES ($1, 'llm_small', $2, 'acme', 'openai_chat', 'https://llm.example/v1', 'm', 'test')",
    )
    .bind(t)
    .bind(Uuid::new_v4())
    .execute(&e.owner)
    .await
    .unwrap();
    let b = home(&e).await;
    let item = b["attention"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "llm_service")
        .unwrap_or_else(|| panic!("no llm_service item for a platform-owned tenant: {b}"));
    assert_eq!(item["id"], "llm_service:qualify_key");
    assert_eq!(item["severity"], "blocking");
}

//! The publish trigger (`POST /api/internal/knowledge/sources/{id}/resync`): a site's deploy pipeline starts one
//! re-sync of a named source once its deploy is green, with no person in scope.
//!
//! - `KNOWLEDGE_REFRESH_KEY` unset → 503 `refresh_not_configured` (the seam is closed until an operator opens it).
//! - A wrong bearer → 401. A right one starts the run through the re-sync button's own path: 202, `started_by`
//!   `service:agent-api-source-refresh`, audit `source.resync {trigger: "publish"}`.
//! - An unknown source is 404 `source_not_found`; a source already running is 409 `run_in_progress`; a disabled one
//!   is 409 `source_disabled` — the same refusals the interactive route gives.
//!
//! Real Postgres and the in-process strata fakes (`common::strata_fake`), as the rest of B3.
use std::collections::HashMap;

use crate::common;
use crate::common::strata_fake::{self, StrataFake, lock};
use crate::common::{TestEnv, insert_tenant, insert_user, json, person, send};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

const JOB: &str = "support";
/// The shortest accepted key is 32 characters (`MIN_EDGE_KEY_CHARS`).
const KEY: &str = "refresh-key-0123456789abcdefghijkl";
const WRONG: &str = "refresh-key-xxxxxxxxxxxxxxxxxxxxxxxx";

fn with_keys(vars: &mut HashMap<String, String>) {
    vars.insert("KNOWLEDGE_REFRESH_KEY".to_string(), KEY.to_string());
}

struct W {
    e: TestEnv,
    fake: StrataFake,
    tenant: Uuid,
    leaf: Uuid,
}

async fn world(refresh_key: bool) -> W {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let e = common::env_with(|v| {
        fake.env(&[tenant], v);
        if refresh_key {
            with_keys(v);
        }
    })
    .await;
    insert_tenant(&e.owner, tenant, &format!("T8 {tenant}")).await;
    sqlx::query(
        "INSERT INTO jobs (tenant_id, key, label, pins, languages, created_by) \
         VALUES ($1, $2, $2, '[]', ARRAY['nl', 'en'], 'test')",
    )
    .bind(tenant)
    .bind(JOB)
    .execute(&e.owner)
    .await
    .unwrap();
    let sid = lock(&fake.rag).add_store(tenant, None, "leaf", "faq.policy");
    let leaf = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO knowledge_store (tenant_id, id, key, label, kind, strata_store_id, region, updated_by) \
         VALUES ($1, $2, 'faq.policy', 'FAQ policy', 'leaf', $3, 'eu', 'test')",
    )
    .bind(tenant)
    .bind(leaf)
    .bind(sid)
    .execute(&e.owner)
    .await
    .unwrap();
    // a knowledge_manager is needed only to CREATE the source; the trigger itself carries no person
    let sub = format!("u-km-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "knowledge_manager").await;
    W {
        e,
        fake,
        tenant,
        leaf,
    }
}

fn code(b: &Value) -> &str {
    b["error"]["code"].as_str().unwrap_or("")
}

fn uri(id: &str) -> String {
    format!("/api/internal/knowledge/sources/{id}/resync")
}

impl W {
    /// Creates a website source (as a person; the trigger path itself takes no person).
    async fn source(&self, name: &str, enabled: bool) -> String {
        let sub = format!("u-km-{}", Uuid::new_v4().simple());
        insert_user(&self.e.owner, &sub, self.tenant, "knowledge_manager").await;
        let tok = person(&sub, &[]);
        let body = json!({
            "name": name, "type": "website",
            "config": {"urls": ["https://help.example.nl/returns"]},
            "mapping": [], "target_store_id": self.leaf, "schedule": null, "enabled": enabled
        });
        let (s, b) = send(
            &self.e.app,
            json(
                "POST",
                &format!("/api/jobs/{JOB}/sources"),
                Some(&tok),
                body,
            ),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b["id"].as_str().unwrap().to_string()
    }

    /// The trigger, with `bearer` instead of a person's token.
    async fn trigger(&self, bearer: &str, id: &str) -> (StatusCode, Value) {
        send(
            &self.e.app,
            json("POST", &uri(id), Some(bearer), Value::Null),
        )
        .await
    }

    async fn scalar_i64(&self, sql: &'static str, id: &str) -> i64 {
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(&self.e.owner)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn unset_key_503_refresh_not_configured() {
    let w = world(false).await;
    let id = w.source("Help centre", true).await;
    let (s, b) = w.trigger("anything-at-all-0123456789abcdef", &id).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "refresh_not_configured"),
        "{b}"
    );
    assert_eq!(
        w.scalar_i64(
            "SELECT count(*) FROM source_run WHERE source_id = $1::uuid",
            &id
        )
        .await,
        0
    );
}

#[tokio::test]
async fn wrong_key_401_no_run() {
    let w = world(true).await;
    let id = w.source("Help centre", true).await;
    let (s, b) = w.trigger(WRONG, &id).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::UNAUTHORIZED, "unauthenticated"),
        "{b}"
    );
    assert_eq!(
        w.scalar_i64(
            "SELECT count(*) FROM source_run WHERE source_id = $1::uuid",
            &id
        )
        .await,
        0
    );
    // no bearer at all is the same 401, never a 500
    let (s, _) = send(&w.e.app, json("POST", &uri(&id), None::<&str>, Value::Null)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn right_key_starts_one_run_as_the_system_actor() {
    let w = world(true).await;
    let id = w.source("Help centre", true).await;
    let (s, run) = w.trigger(KEY, &id).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["status"], "running");
    assert_eq!(
        w.scalar_i64(
            "SELECT count(*) FROM source_run WHERE source_id = $1::uuid \
                AND started_by = 'service:agent-api-source-refresh'",
            &id
        )
        .await,
        1
    );
    // one request to strata_ingest, and the audit names the publish trigger
    assert_eq!(
        w.fake
            .ingest_requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path == "/api/ingest/jobs")
            .count(),
        1
    );
    let details: String = sqlx::query_scalar(
        "SELECT details::text FROM audit_event WHERE tenant_id = $1 AND action = 'source.resync'",
    )
    .bind(w.tenant)
    .fetch_one(&w.e.owner)
    .await
    .unwrap();
    assert!(details.contains("publish"), "{details}");
}

#[tokio::test]
async fn unknown_source_404() {
    let w = world(true).await;
    let (s, b) = w.trigger(KEY, &Uuid::new_v4().to_string()).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "source_not_found"),
        "{b}"
    );
}

#[tokio::test]
async fn running_source_409_run_in_progress() {
    let w = world(true).await;
    let id = w.source("Help centre", true).await;
    let (s, run) = w.trigger(KEY, &id).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{run}");
    let (s, b) = w.trigger(KEY, &id).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "run_in_progress"),
        "{b}"
    );
}

#[tokio::test]
async fn disabled_source_409_source_disabled() {
    let w = world(true).await;
    let id = w.source("Help centre", false).await;
    let (s, b) = w.trigger(KEY, &id).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::CONFLICT, "source_disabled"),
        "{b}"
    );
}

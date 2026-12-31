//! The publish trigger (`POST /api/internal/knowledge/sources/{id}/resync`): a site's deploy pipeline starts one
//! re-sync of a named source once its deploy is green, with no person in scope.
//!
//! - `KNOWLEDGE_REFRESH_KEY` unset → 503 `refresh_not_configured` (the seam is closed until an operator opens it).
//! - A wrong bearer → 401. A right one starts the run through the re-sync button's own path: 202, `started_by`
//!   `service:agent-api-source-refresh`, audit `source.resync {trigger: "publish"}`.
//! - An unknown source is 404 `source_not_found`; a source already running is 409 `run_in_progress`; a disabled one
//!   is 409 `source_disabled` — the same refusals the interactive route gives.
//! - `GET /api/internal/knowledge/sources/{id}/runs/{run}` (#314): the same key reads the run it started, brought up to
//!   date, with every document of the run and its `added_at`; 404 `source_not_found` / `run_not_found`, and never the
//!   run of another tenant through one's own source.
//!
//! Real Postgres and the in-process strata fakes (`common::strata_fake`), as the rest of B3.
use std::collections::HashMap;

use crate::common;
use crate::common::strata_fake::{self, StrataFake, lock};
use crate::common::{TestEnv, get, insert_tenant, insert_user, json, person, send};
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
    /// The strata id of `leaf`.
    sid: Uuid,
    /// A second tenant of the same strata, empty until a test places it.
    other: Uuid,
}

async fn world(refresh_key: bool) -> W {
    let fake = strata_fake::start().await;
    let tenant = Uuid::new_v4();
    let other = Uuid::new_v4();
    let e = common::env_with(|v| {
        fake.env(&[tenant, other], v);
        if refresh_key {
            with_keys(v);
        }
    })
    .await;
    let (leaf, sid) = place(&e, &fake, tenant).await;
    // a knowledge_manager is needed only to CREATE the source; the trigger itself carries no person
    let sub = format!("u-km-{}", Uuid::new_v4().simple());
    insert_user(&e.owner, &sub, tenant, "knowledge_manager").await;
    W {
        e,
        fake,
        tenant,
        leaf,
        sid,
        other,
    }
}

/// Tenant `tenant` with job [`JOB`] and one leaf store: `(agent id, strata id)` of the store.
async fn place(e: &TestEnv, fake: &StrataFake, tenant: Uuid) -> (Uuid, Uuid) {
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
    (leaf, sid)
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
        self.source_of(self.tenant, self.leaf, name, enabled).await
    }

    async fn source_of(&self, tenant: Uuid, leaf: Uuid, name: &str, enabled: bool) -> String {
        let sub = format!("u-km-{}", Uuid::new_v4().simple());
        insert_user(&self.e.owner, &sub, tenant, "knowledge_manager").await;
        let tok = person(&sub, &[]);
        let body = json!({
            "name": name, "type": "website",
            "config": {"urls": ["https://help.example.nl/returns"]},
            "mapping": [], "target_store_id": leaf, "schedule": null, "enabled": enabled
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

    /// The read of run `run` of source `id`.
    async fn run(&self, bearer: Option<&str>, id: &str, run: &str) -> (StatusCode, Value) {
        let uri = format!("/api/internal/knowledge/sources/{id}/runs/{run}");
        send(&self.e.app, get(&uri, bearer)).await
    }

    /// strata_ingest finished `run`'s one job with `docs`.
    fn finish(&self, run: &Value, docs: &[&str]) {
        let job = run["ingest_job_ids"][0].as_str().unwrap();
        let mut g = lock(&self.fake.ingest);
        let (_, j) = g
            .jobs
            .iter_mut()
            .find(|(_, j)| j["id"].as_str() == Some(job))
            .expect("the job is in the fake");
        j["status"] = json!("completed");
        j["document_ids"] = json!(docs);
    }

    /// A document strata_rag holds in the leaf, first written by source `source`.
    fn doc(&self, source: &str, page: &str, added_at: &str) -> String {
        let id = Uuid::new_v4().to_string();
        lock(&self.fake.rag).documents.push((
            self.tenant,
            json!({
                "id": id, "store_id": self.sid, "source": page, "title": page, "content_hash": id,
                "token_count": 100, "chunk_count": 2, "source_id": source, "source_run": null,
                "metadata": {}, "created_at": added_at
            }),
        ));
        id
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

/// @verify=CHAT-RUN-1: a pipeline reads the run it started
/// CHAT-RUN-1: the run is brought up to date by the read, and a document another source wrote first is in it.
#[tokio::test]
async fn the_key_reads_the_run_it_started_with_every_document() {
    let w = world(true).await;
    let id = w.source("Help centre", true).await;
    let (_, run) = w.trigger(KEY, &id).await;
    let rid = run["id"].as_str().unwrap();
    let (s, b) = w.run(Some(KEY), &id, rid).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["run"]["status"], "running");
    assert_eq!(b["documents"], json!([]), "a list from the first read on");

    let own = w.doc(
        &id,
        "https://help.example.nl/returns",
        "2026-12-30T10:00:00Z",
    );
    let shared = w.doc(
        &Uuid::new_v4().to_string(),
        "https://help.example.nl/shipping",
        "2026-12-01T10:00:00Z",
    );
    w.doc(
        &id,
        "https://help.example.nl/older-run",
        "2026-11-01T10:00:00Z",
    );
    let gone = Uuid::new_v4().to_string();
    w.finish(&run, &[&own, &shared, &gone]);
    let (s, b) = w.run(Some(KEY), &id, rid).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["run"]["id"], run["id"]);
    assert_eq!(b["run"]["status"], "completed", "finished by the read: {b}");
    assert_eq!(b["ingest_jobs"].as_array().map(Vec::len), Some(1), "{b}");
    let docs: Vec<(&str, &str, &str)> = b["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["id"].as_str().unwrap(),
                d["source"].as_str().unwrap(),
                d["added_at"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        docs,
        [
            (
                own.as_str(),
                "https://help.example.nl/returns",
                "2026-12-30T10:00:00Z"
            ),
            (
                shared.as_str(),
                "https://help.example.nl/shipping",
                "2026-12-01T10:00:00Z"
            ),
        ],
        "the run's own documents, whoever wrote them first, and only those strata still has"
    );
}

/// @verify=CHAT-RUN-2: the read is guarded
/// CHAT-RUN-2: the read has the trigger's own guard, and its 404s name what is missing.
#[tokio::test]
async fn the_run_read_is_guarded_and_names_what_is_missing() {
    let w = world(true).await;
    let id = w.source("Help centre", true).await;
    let (_, run) = w.trigger(KEY, &id).await;
    let rid = run["id"].as_str().unwrap();
    for bearer in [None, Some(WRONG)] {
        let (s, b) = w.run(bearer, &id, rid).await;
        assert_eq!(
            (s, code(&b)),
            (StatusCode::UNAUTHORIZED, "unauthenticated"),
            "{b}"
        );
    }
    let unknown = Uuid::new_v4().to_string();
    let (s, b) = w.run(Some(KEY), &unknown, rid).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "source_not_found"),
        "{b}"
    );
    let (s, b) = w.run(Some(KEY), &id, &unknown).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "run_not_found"),
        "{b}"
    );

    let closed = world(false).await;
    let (s, b) = closed.run(Some(KEY), &unknown, &unknown).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::SERVICE_UNAVAILABLE, "refresh_not_configured"),
        "{b}"
    );
}

/// @verify=CHAT-RUN-3: a run of another tenant
/// CHAT-RUN-3: a run is only ever read through the source it belongs to, in that source's tenant.
#[tokio::test]
async fn another_tenants_run_is_not_read_through_ones_own_source() {
    let w = world(true).await;
    let mine = w.source("Help centre", true).await;
    let (leaf, _) = place(&w.e, &w.fake, w.other).await;
    let theirs = w.source_of(w.other, leaf, "Help centre", true).await;
    let (s, run) = w.trigger(KEY, &theirs).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{run}");
    let (s, b) = w.run(Some(KEY), &mine, run["id"].as_str().unwrap()).await;
    assert_eq!(
        (s, code(&b)),
        (StatusCode::NOT_FOUND, "run_not_found"),
        "{b}"
    );
}

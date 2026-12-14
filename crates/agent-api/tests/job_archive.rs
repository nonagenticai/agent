//! Owner 2026-12-14: a job's archive (`POST /api/jobs/{job}/archive`): the row and its history stay, everything that
//! hands the job to a caller stops seeing it, and the state is terminal. Real Postgres (one container for this
//! binary); the template tags are the test offering's (`common::platform`).
use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{get, insert_tenant, insert_user, json, person, send, super_admin};
use serde_json::{Value, json};
use uuid::Uuid;

fn in_tenant(mut r: Request<Body>, t: Uuid) -> Request<Body> {
    r.headers_mut()
        .insert("x-active-tenant-id", t.to_string().parse().unwrap());
    r
}

async fn tenant(e: &common::TestEnv) -> Uuid {
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, "Alpha").await;
    insert_user(&e.owner, "u-admin", t, "tenant_admin").await;
    insert_user(&e.owner, "u-user", t, "tenant_user").await;
    t
}

/// A job created from the offering's `job/customer_care_agent@v4`; returns its id.
async fn job(e: &common::TestEnv, t: Uuid) -> Uuid {
    let (s, b) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/jobs",
                Some(&super_admin()),
                json!({"template": "job/customer_care_agent@v4"}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    sqlx::query_scalar("SELECT id FROM jobs WHERE tenant_id = $1 AND key = 'customer_care_agent'")
        .bind(t)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

async fn archive(e: &common::TestEnv, sub: &str, job: &str, body: Value) -> (StatusCode, Value) {
    send(
        &e.app,
        json(
            "POST",
            &format!("/api/jobs/{job}/archive"),
            Some(&person(sub, &[])),
            body,
        ),
    )
    .await
}

#[tokio::test]
async fn archive_hides_the_job_and_is_terminal() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let id = job(&e, t).await;
    let admin = person("u-admin", &[]);
    // the list sees it first
    let (s, b) = send(&e.app, get("/api/jobs", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["items"].as_array().unwrap().len(), 1);

    let (s, b) = archive(
        &e,
        "u-admin",
        "customer_care_agent",
        json!({"confirm_key": "customer_care_agent"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["key"], "customer_care_agent");
    let (status, has_archived_at): (String, bool) =
        sqlx::query_as("SELECT status, archived_at IS NOT NULL FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(status, "archived");
    assert!(has_archived_at);

    // gone from every read: the list, the item, the board
    let (s, b) = send(&e.app, get("/api/jobs", Some(&admin))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["items"].as_array().unwrap().len(), 0);
    for path in [
        "/api/jobs/customer_care_agent",
        "/api/jobs/customer_care_agent/target",
        "/api/jobs/customer_care_agent/releases",
    ] {
        let (s, b) = send(&e.app, get(path, Some(&admin))).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {b}");
        assert_eq!(b["error"]["code"], "job_not_found", "{path}: {b}");
    }
    // terminal: a second archive and a rename are 404; the owner cannot un-archive either
    let (s, b) = archive(
        &e,
        "u-admin",
        "customer_care_agent",
        json!({"confirm_key": "customer_care_agent"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    let (s, b) = send(
        &e.app,
        json(
            "PATCH",
            "/api/jobs/customer_care_agent",
            Some(&admin),
            json!({"label": "Again"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    let err = sqlx::query("UPDATE jobs SET status = 'active', archived_at = NULL WHERE id = $1")
        .bind(id)
        .execute(&e.owner)
        .await
        .expect_err("the guard binds the owner too");
    assert_eq!(
        err.as_database_error().map(|d| d.message().to_string()),
        Some("job_archived".to_string())
    );
    // the audit says what was retired
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_event WHERE tenant_id = $1 AND action = 'job.archive'",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(details["releases"], 0);
}

#[tokio::test]
async fn archive_needs_the_confirm_and_tenant_admin() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let id = job(&e, t).await;
    let (s, b) = archive(
        &e,
        "u-admin",
        "customer_care_agent",
        json!({"confirm_key": "nope"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], "confirm_key_mismatch");
    let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(status, "active");
    let (s, b) = archive(
        &e,
        "u-user",
        "customer_care_agent",
        json!({"confirm_key": "customer_care_agent"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

#[tokio::test]
async fn archive_removes_the_scope_and_fails_a_cut() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let id = job(&e, t).await;
    // the runtime sees the job's scopes while it is active
    let scopes = agent_api::runtime::scopes::tenant_from_db(&e.state.db, t)
        .await
        .unwrap();
    assert!(!scopes.is_empty());
    // a queued cut
    sqlx::query(
        "INSERT INTO release_cut (tenant_id, job_id, job_key, requested_by, input) \
         VALUES ($1, $2, 'customer_care_agent', \
                 '{\"sub\":\"u-admin\",\"actor\":\"person\",\"platform\":false}', '{}')",
    )
    .bind(t)
    .bind(id)
    .execute(&e.owner)
    .await
    .unwrap();
    let (s, b) = archive(
        &e,
        "u-admin",
        "customer_care_agent",
        json!({"confirm_key": "customer_care_agent"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (state, error): (String, Value) =
        sqlx::query_as("SELECT state, error FROM release_cut WHERE tenant_id = $1 AND job_id = $2")
            .bind(t)
            .bind(id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(error["code"], "job_archived");
    assert_eq!(
        agent_api::runtime::scopes::tenant_from_db(&e.state.db, t)
            .await
            .unwrap()
            .len(),
        0
    );
    let all: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT job_id, job_key FROM agent_all_scopes() WHERE tenant_id = $1")
            .bind(t)
            .fetch_all(&e.owner)
            .await
            .unwrap();
    assert!(all.is_empty(), "{all:?}");
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM release_cut_open() WHERE job_id = $1")
        .bind(id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(open, 0, "the archived job is out of the cut queue");
}

#[tokio::test]
async fn archived_keys_stay_taken() {
    let e = common::env().await;
    let t = tenant(&e).await;
    job(&e, t).await;
    let (s, b) = archive(
        &e,
        "u-admin",
        "customer_care_agent",
        json!({"confirm_key": "customer_care_agent"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // a second job from the same template takes the next free key: the archived one is a permanent identity
    let (s, b) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/jobs",
                Some(&super_admin()),
                json!({"template": "job/customer_care_agent@v4"}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["key"], "customer_care_agent_2");
    // an explicit key that belongs to the archived job is refused
    let (s, b) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/jobs",
                Some(&super_admin()),
                json!({"template": "job/customer_care_agent@v4", "key": "customer_care_agent"}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "job_exists");
}

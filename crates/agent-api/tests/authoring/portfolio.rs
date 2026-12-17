//! Slice S5 tests: ja-portfolio.1, ja-portfolio.2.
use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::platform;
use common::{insert_tenant, insert_user, json, licence_active, person, send, super_admin};
use serde_json::{Value, json};
use uuid::Uuid;

fn in_tenant(mut r: Request<Body>, t: Uuid) -> Request<Body> {
    r.headers_mut()
        .insert("x-active-tenant-id", t.to_string().parse().unwrap());
    r
}

/// A tenant with a tenant_admin `u-admin`.
async fn tenant(e: &common::TestEnv) -> Uuid {
    let t = Uuid::new_v4();
    insert_tenant(&e.owner, t, &format!("Portfolio {t}")).await;
    insert_user(&e.owner, "u-admin", t, "tenant_admin").await;
    licence_active(&e.owner, t).await;
    t
}

/// A job of `t` created from the platform offering's template (`POST /api/jobs`, creation hook ran).
async fn create_job(e: &common::TestEnv, t: Uuid, key: &str, label: &str) -> Uuid {
    let template = format!("{}@v{}", platform::JOB_LAYER, platform::VERSION);
    let (s, b) = send(
        &e.app,
        in_tenant(
            json(
                "POST",
                "/api/jobs",
                Some(&super_admin()),
                json!({"template": template, "key": key, "label": label}),
            ),
            t,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    sqlx::query_scalar("SELECT id FROM jobs WHERE tenant_id = $1 AND key = $2")
        .bind(t)
        .bind(key)
        .fetch_one(&e.owner)
        .await
        .unwrap()
}

/// The activities and objects both jobs share (written as tenant `activity` overlay extensions).
const SHARED_ACTIVITIES: [(&str, &str, &str); 4] = [
    ("support:order_status", "Order status", "order"),
    ("support:return_item", "Return item", "case"),
    ("support:refund", "Refund", "case"),
    ("support:track_delivery", "Track delivery", "delivery"),
];

/// Give `job` the shared activity extension rows and objects (owner pool, not the design track: the test seeds
/// the portfolio it analyses).
async fn add_activity_overlays(e: &common::TestEnv, t: Uuid, job: Uuid) {
    for (key, label, object) in SHARED_ACTIVITIES {
        let item = json!({
            "key": key,
            "stage": "support",
            "actor": "customer",
            "label": label,
            "trigger": "",
            "also_in_stages": [],
            "objects": [{
                "object": object,
                "role": "subject",
                "fields": [],
                "required_inputs": []
            }],
            "operations": []
        });
        sqlx::query(
            "INSERT INTO job_overlay_row (tenant_id, job_id, object, key, kind, item, updated_by) \
             VALUES ($1, $2, 'activity', $3, 'extension', $4, 'test')",
        )
        .bind(t)
        .bind(job)
        .bind(key)
        .bind(&item)
        .execute(&e.owner)
        .await
        .unwrap();
    }
}

/// Rows of the three job tables the analysis must never change.
async fn snapshot(e: &common::TestEnv, t: Uuid) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let jobs: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(j) FROM jobs j WHERE j.tenant_id = $1 ORDER BY j.id")
            .bind(t)
            .fetch_all(&e.owner)
            .await
            .unwrap();
    let targets: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(x) FROM job_target x WHERE x.tenant_id = $1 ORDER BY x.job_id",
    )
    .bind(t)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    let kinds: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(k) FROM job_knowledge_kind k WHERE k.tenant_id = $1 \
          ORDER BY k.job_id, k.stage, k.kind",
    )
    .bind(t)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    (jobs, targets, kinds)
}

#[tokio::test]
async fn ja_portfolio_1_overlapping_jobs_combine_recommendation() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;

    let before = snapshot(&e, t).await;
    let admin = person("u-admin", &[]);
    let (s, body) = send(
        &e.app,
        json(
            "POST",
            "/api/authoring/portfolio/analyse",
            Some(&admin),
            json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");

    let recs = body["recommendations"]
        .as_array()
        .expect("recommendations array");
    let combines: Vec<&Value> = recs.iter().filter(|r| r["kind"] == "combine").collect();
    assert_eq!(combines.len(), 1, "{body}");
    let rec = combines[0];
    let ids: Vec<String> = rec["job_ids"]
        .as_array()
        .expect("job_ids array")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    assert_eq!(ids.len(), 2, "{rec}");
    assert!(
        ids.contains(&job_a.to_string()) && ids.contains(&job_b.to_string()),
        "combine names both jobs: {rec}"
    );
    let shared = rec["evidence"]["shared_activities"]
        .as_array()
        .expect("evidence.shared_activities array");
    assert!(!shared.is_empty(), "{rec}");
    let shared_names: Vec<&str> = shared.iter().filter_map(Value::as_str).collect();
    for (key, _, _) in SHARED_ACTIVITIES {
        assert!(
            shared_names.contains(&key),
            "expected shared activity {key} in {shared:?}"
        );
    }

    let after = snapshot(&e, t).await;
    assert_eq!(
        before, after,
        "analyse changed jobs, job_target or job_knowledge_kind"
    );
}

#[tokio::test]
async fn ja_portfolio_2_analysis_is_read_only() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;

    let before = snapshot(&e, t).await;
    let admin = person("u-admin", &[]);
    for _ in 0..2 {
        let (s, body) = send(
            &e.app,
            json(
                "POST",
                "/api/authoring/portfolio/analyse",
                Some(&admin),
                json!({}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert!(body["recommendations"].is_array(), "{body}");
    }
    let after = snapshot(&e, t).await;
    assert_eq!(
        before, after,
        "portfolio analysis must not change jobs, job_target or job_knowledge_kind"
    );
    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authoring_recommendation WHERE tenant_id = $1")
            .bind(t)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert!(written > 0, "analysis wrote its recommendations");
}

/// A recommendation the next analysis no longer produces is closed (`dismissed`), not returned
/// forever: after the shared activities are removed the combine advice disappears.
#[tokio::test]
async fn stale_recommendations_are_closed_by_the_next_analysis() {
    let e = common::env().await;
    let t = tenant(&e).await;
    let job_a = create_job(&e, t, "job_a", "Job A").await;
    let job_b = create_job(&e, t, "job_b", "Job B").await;
    add_activity_overlays(&e, t, job_a).await;
    add_activity_overlays(&e, t, job_b).await;
    let admin = person("u-admin", &[]);
    let analyse = || async {
        let (s, body) = send(
            &e.app,
            json(
                "POST",
                "/api/authoring/portfolio/analyse",
                Some(&admin),
                json!({}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        body
    };

    let first = analyse().await;
    let combines = |b: &Value| -> usize {
        b["recommendations"]
            .as_array()
            .expect("recommendations array")
            .iter()
            .filter(|r| r["kind"] == "combine")
            .count()
    };
    assert_eq!(combines(&first), 1, "{first}");

    // the two jobs no longer share activities
    sqlx::query("DELETE FROM job_overlay_row WHERE tenant_id = $1 AND job_id = $2")
        .bind(t)
        .bind(job_b)
        .execute(&e.owner)
        .await
        .unwrap();

    let second = analyse().await;
    assert_eq!(
        combines(&second),
        0,
        "stale combine advice is not returned: {second}"
    );
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authoring_recommendation \
          WHERE tenant_id = $1 AND kind = 'combine' AND status = 'open'",
    )
    .bind(t)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(open, 0, "the stale row was closed");
}

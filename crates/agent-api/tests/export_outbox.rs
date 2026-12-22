//! Operator replay of failed `conversation_export_outbox` rows (crate::routes::conversation_export): the outbox view
//! shows the last error and attempts before replay, an `operator` returns a failed row to pending with fresh
//! attempts (audited), and the sweeper claims it; other roles and non-failed rows are refused.
use crate::common;

use agent_api::conversation_export::sweep_once;
use axum::http::StatusCode;
use common::{TestEnv, get, insert_tenant, insert_user, json as json_req, person, send};
use serde_json::json;
use uuid::Uuid;

struct Fx {
    e: TestEnv,
    row: i64,
}

const LAST_ERROR: &str = "upsert: the conveyor refused the action (conveyor_action_refused)";

async fn setup() -> Fx {
    let e = common::env().await;
    let tenant = Uuid::new_v4();
    insert_tenant(&e.owner, tenant, "Alpha").await;
    insert_user(&e.owner, "u-op", tenant, "operator").await;
    insert_user(&e.owner, "u-agent", tenant, "support_agent").await;
    insert_user(&e.owner, "u-obs", tenant, "tenant_user").await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'j1', 'J1', '[]', 'test') RETURNING id",
    )
    .bind(tenant)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    let row: i64 = sqlx::query_scalar(
        "INSERT INTO conversation_export_outbox \
             (tenant_id, job_id, conversation_id, message_id, seq, role, body, at_ms, state, attempts, last_error) \
         VALUES ($1, $2, 'conv-1', $3, 1, 'customer', 'hello', 0, 'failed', 8, $4) RETURNING id",
    )
    .bind(tenant)
    .bind(job)
    .bind(Uuid::now_v7())
    .bind(LAST_ERROR)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversation_export_target (tenant_id, job_id, conveyor_tenant_id) VALUES ($1, $2, $3)",
    )
    .bind(tenant)
    .bind(job)
    .bind(Uuid::now_v7())
    .execute(&e.owner)
    .await
    .unwrap();
    Fx { e, row }
}

fn outbox_uri(suffix: &str) -> String {
    format!("/api/jobs/j1/conversation-export/outbox{suffix}")
}

#[tokio::test]
async fn outbox_view_shows_the_last_error_and_attempts_before_replay() {
    let fx = setup().await;
    let op = person("u-op", &[]);
    let (s, b) = send(&fx.e.app, get(&outbox_uri(""), Some(&op))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let items = b["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{b}");
    let row = &items[0];
    assert_eq!(row["id"], fx.row);
    assert_eq!(row["state"], "failed");
    assert_eq!(row["attempts"], 8);
    assert_eq!(row["last_error"], LAST_ERROR);
    assert!(
        row.get("body").is_none(),
        "the view never returns the message body: {row}"
    );
}

#[tokio::test]
async fn operator_replays_a_failed_row_and_the_sweeper_claims_it() {
    let fx = setup().await;
    let uri = outbox_uri(&format!("/{}/replay", fx.row));
    // not a staff operator: refused before anything changes
    for sub in ["u-agent", "u-obs"] {
        let (s, b) = send(
            &fx.e.app,
            json_req("POST", &uri, Some(&person(sub, &[])), json!({})),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{sub}: {b}");
        assert_eq!(b["error"]["missing_role"], "operator", "{sub}: {b}");
    }
    let op = person("u-op", &[]);
    let (s, b) = send(&fx.e.app, json_req("POST", &uri, Some(&op), json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "pending", "{b}");
    assert_eq!(b["attempts"], 0, "fresh attempts: {b}");
    assert_eq!(
        b["last_error"], LAST_ERROR,
        "history kept until the sweep: {b}"
    );
    assert!(b["sent_at"].is_null(), "{b}");
    let audited: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT action, job FROM audit_event WHERE resource_id = $1 AND action = 'conversation_export.replay'",
    )
    .bind(fx.row.to_string())
    .fetch_all(&fx.e.owner)
    .await
    .unwrap();
    assert_eq!(
        audited,
        vec![(
            "conversation_export.replay".to_string(),
            Some("j1".to_string())
        )],
        "the replay is audited in the tenant log"
    );
    // the next sweep claims the row (attempts 0 -> 1); with no conveyor configured it retries pending
    let processed = sweep_once(&fx.e.state).await.unwrap();
    assert_eq!(processed, 1, "the replayed row was claimed by the sweeper");
    let (state, attempts): (String, i32) =
        sqlx::query_as("SELECT state, attempts FROM conversation_export_outbox WHERE id = $1")
            .bind(fx.row)
            .fetch_one(&fx.e.owner)
            .await
            .unwrap();
    assert_eq!(attempts, 1, "fresh attempt counted by the claim");
    assert_eq!(
        state, "pending",
        "a failed export retries while under MAX_ATTEMPTS"
    );
}

#[tokio::test]
async fn replay_refuses_non_failed_and_unknown_rows() {
    let fx = setup().await;
    let op = person("u-op", &[]);
    sqlx::query(
        "UPDATE conversation_export_outbox SET state = 'pending', attempts = 1 WHERE id = $1",
    )
    .bind(fx.row)
    .execute(&fx.e.owner)
    .await
    .unwrap();
    let uri = outbox_uri(&format!("/{}/replay", fx.row));
    let (s, b) = send(&fx.e.app, json_req("POST", &uri, Some(&op), json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "not_replayable", "{b}");
    let (s, b) = send(
        &fx.e.app,
        json_req("POST", &outbox_uri("/999999/replay"), Some(&op), json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "export_row_not_found", "{b}");
    let (s, b) = send(
        &fx.e.app,
        json_req("POST", &outbox_uri("/abc/replay"), Some(&op), json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "export_row_not_found", "{b}");
}

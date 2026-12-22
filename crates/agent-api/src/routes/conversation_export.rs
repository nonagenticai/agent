//! Operator actions for the conversation export outbox (`conversation_export_outbox`, migration 0281).
//!
//! - `GET /api/jobs/{job}/conversation-export/outbox` — any member of the job's tenant: the job's newest 200
//!   outbox rows (ids, state, attempts, `last_error` and timestamps; never the message body).
//! - `POST /api/jobs/{job}/conversation-export/outbox/{id}/replay` — `operator`: a `failed` row returns to
//!   `pending` with fresh attempts (`0`) and `due_at = now()`, keeping its `last_error` until the sweeper
//!   rewrites it; the next sweep claims it. 404 `export_row_not_found`; 409 `not_replayable` for any other
//!   state. Audited `conversation_export.replay` in the tenant log.
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use crate::audit::{self, Event};
use crate::conversations::iso;
use crate::error::{ApiError, ApiPath, ApiResult};
use crate::state::AppState;
use crate::tenancy::{JobMember, JobRequires, role};

#[derive(Debug, Clone, FromRow)]
struct OutboxRow {
    id: i64,
    conversation_id: String,
    message_id: Uuid,
    seq: i64,
    role: String,
    state: String,
    attempts: i32,
    last_error: Option<String>,
    due_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl OutboxRow {
    fn view(&self) -> Value {
        json!({
            "id": self.id,
            "conversation_id": self.conversation_id,
            "message_id": self.message_id.to_string(),
            "seq": self.seq,
            "role": self.role,
            "state": self.state,
            "attempts": self.attempts,
            "last_error": self.last_error,
            "due_at": iso(self.due_at),
            "sent_at": self.sent_at.map(iso),
            "created_at": iso(self.created_at),
        })
    }
}

const COLUMNS: &str = "id, conversation_id, message_id, seq, role, state, attempts, last_error, due_at, \
                       sent_at, created_at";

fn row_not_found() -> ApiError {
    ApiError::Missing(
        "export_row_not_found",
        "No such conversation export outbox row in this job.".into(),
    )
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/jobs/{job}/conversation-export/outbox",
            get(list_outbox),
        )
        .route(
            "/api/jobs/{job}/conversation-export/outbox/{id}/replay",
            post(replay),
        )
}

async fn list_outbox(
    JobMember(j): JobMember,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let mut tx = j.begin(&st.db).await?;
    let rows: Vec<OutboxRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM conversation_export_outbox WHERE job_id = $1 ORDER BY id DESC LIMIT 200"
    )))
    .bind(j.job_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "items": rows.iter().map(OutboxRow::view).collect::<Vec<_>>(),
    })))
}

async fn replay(
    JobRequires(j, _): JobRequires<role::Operator>,
    State(st): State<AppState>,
    ApiPath((_job, raw_id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let id: i64 = raw_id
        .parse()
        .ok()
        .filter(|n: &i64| *n > 0)
        .ok_or_else(row_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let row: Option<OutboxRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM conversation_export_outbox WHERE id = $1 AND job_id = $2 FOR UPDATE"
    )))
    .bind(id)
    .bind(j.job_id)
    .fetch_optional(&mut *tx)
    .await?;
    let row = row.ok_or_else(row_not_found)?;
    if row.state != "failed" {
        return Err(ApiError::Conflict(
            "not_replayable",
            format!(
                "a {} export row cannot be replayed; only a failed row can",
                row.state
            ),
        ));
    }
    sqlx::query(
        "UPDATE conversation_export_outbox \
            SET state = 'pending', attempts = 0, due_at = now(), claim = NULL, sent_at = NULL \
          WHERE id = $1 AND job_id = $2",
    )
    .bind(id)
    .bind(j.job_id)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "conversation_export.replay",
            "conversation_export_outbox",
            id.to_string(),
        )
        .job(&j.job_key)
        .detail("attempts", row.attempts)
        .detail("conversation_id", row.conversation_id.clone())
        .detail("message_id", row.message_id.to_string()),
    )
    .await?;
    let row: OutboxRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM conversation_export_outbox WHERE id = $1 AND job_id = $2"
    )))
    .bind(id)
    .bind(j.job_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(row.view()))
}

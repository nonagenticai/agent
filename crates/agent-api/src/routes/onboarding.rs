//! The tenant onboarding capability questionnaire (spec 17 F-05; owner build 2026-11-30).
//!
//! Optional and tenant-scoped: the workspace-home card asks the tenant to assess its data, process, organisation and
//! technology readiness, and flags data readiness early. The card is shown until the tenant marks it complete.
//!
//! - `GET /api/tenant/onboarding` — any member: `{answers, completed_at, updated_at}` (`answers` is `{}` and the
//!   instants `null` while never saved).
//! - `PUT /api/tenant/onboarding` — `tenant_admin`: `{answers, completed}`. `answers` is a JSON object of at most
//!   16 KiB; `completed: true` stamps `completed_at`, `false` reopens it (`completed_at` cleared). Audited
//!   `tenant.onboarding_update` (size and completion only — never the answers).
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::audit::{self, Event};
use crate::error::{ApiError, ApiJson, ApiResult};
use crate::state::AppState;
use crate::tenancy::{Member, Requires, role};

/// The stored answers are a small questionnaire, not a document store.
const MAX_BYTES: usize = 16 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/tenant/onboarding", get(read).put(save))
}

#[derive(sqlx::FromRow)]
struct Row {
    answers: Value,
    completed_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn view(r: &Row) -> Value {
    json!({
        "answers": r.answers,
        "completed_at": r.completed_at.map(iso),
        "updated_at": iso(r.updated_at),
    })
}

async fn read(Member(t): Member, State(st): State<AppState>) -> ApiResult<Json<Value>> {
    let mut tx = t.begin(&st.db).await?;
    let r: Option<Row> = sqlx::query_as(
        "SELECT answers, completed_at, updated_at FROM onboarding_questionnaire WHERE tenant_id = $1",
    )
    .bind(t.tenant)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(match r {
        Some(r) => view(&r),
        None => json!({"answers": {}, "completed_at": null, "updated_at": null}),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    answers: Value,
    #[serde(default)]
    completed: bool,
}

async fn save(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiJson(b): ApiJson<Save>,
) -> ApiResult<Json<Value>> {
    if !b.answers.is_object() {
        return Err(ApiError::Unprocessable(
            "invalid_answers",
            "answers must be a JSON object of the questionnaire's groups.".into(),
        ));
    }
    let bytes = serde_json::to_vec(&b.answers)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if bytes > MAX_BYTES {
        return Err(ApiError::Unprocessable(
            "answers_too_large",
            format!("The answers are at most {MAX_BYTES} bytes."),
        ));
    }
    let mut tx = t.begin(&st.db).await?;
    let completed_at: Option<DateTime<Utc>> = b.completed.then(Utc::now);
    let r: Row = sqlx::query_as(
        "INSERT INTO onboarding_questionnaire (tenant_id, answers, completed_at, updated_at, updated_by) \
              VALUES ($1, $2, $3, now(), $4) \
         ON CONFLICT (tenant_id) DO UPDATE \
              SET answers = EXCLUDED.answers, completed_at = EXCLUDED.completed_at, \
                  updated_at = now(), updated_by = EXCLUDED.updated_by \
         RETURNING answers, completed_at, updated_at",
    )
    .bind(t.tenant)
    .bind(&b.answers)
    .bind(completed_at)
    .bind(&t.caller.sub)
    .fetch_one(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &t.actor(),
        Event::new("tenant.onboarding_update", "tenant", t.tenant.to_string())
            .detail("completed", b.completed)
            .detail("bytes", bytes as i64),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(view(&r)))
}

//! Surface templates (web presence): the authoring HTTP side of
//! [`crate::interaction::surface_template`], shaped like the tenant rule definitions
//! ([`crate::routes::release::rules`]) because a template is the same kind of design content — an overlay
//! `extension` row that the release snapshot already carries.
//!
//! - `GET /api/jobs/{job}/surface-templates` — any member: the job's authored templates (the designer's draft).
//! - `PUT /api/jobs/{job}/surface-templates/{key}` — job_designer: create or replace one template, validated
//!   against the Basic Catalog (`422 invalid_surface_template`).
//! - `DELETE /api/jobs/{job}/surface-templates/{key}` — job_designer: remove one (`404 surface_template_not_found`).
//!
//! Each handler: job-scoped transaction → `design::ensure_job` → work → commit (reads commit too: `ensure_job` may
//! insert the job's target row and baseline).
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use serde_json::Value;

use crate::design::{self, JobRef};
use crate::error::{ApiJson, ApiPath, ApiResult};
use crate::interaction::surface_template;
use crate::state::AppState;
use crate::tenancy::{JobCtx, JobMember, JobRequires, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/jobs/{job}/surface-templates", get(surface_templates))
        .route(
            "/api/jobs/{job}/surface-templates/{key}",
            put(save_template).delete(delete_template),
        )
}

async fn surface_templates(
    JobMember(j): JobMember,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let templates = surface_template::working(&mut tx, &jr).await?;
    tx.commit().await?;
    Ok(Json(serde_json::to_value(templates).unwrap_or_default()))
}

async fn save_template(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, key)): ApiPath<(String, String)>,
    ApiJson(body): ApiJson<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let exists = surface_template::working(&mut tx, &jr)
        .await?
        .iter()
        .any(|t| t.key == key);
    let saved = surface_template::save(&mut tx, &st.design, &j, &key, body, !exists).await?;
    tx.commit().await?;
    let status = if exists {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(saved)))
}

async fn delete_template(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, key)): ApiPath<(String, String)>,
) -> ApiResult<StatusCode> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    surface_template::remove(&mut tx, &st.design, &j, &key).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

fn job_ref(j: &JobCtx) -> JobRef {
    JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    }
}

//! Slice S5 — portfolio analyse route (owned by slice S5).
//!
//! `POST /api/authoring/portfolio/analyse` (tenant_admin, no request body) -> `{"recommendations": [...]}`.
//! Read-only over the tenant's job data; writes only `authoring_recommendation`.
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::authoring::portfolio;
use crate::error::ApiResult;
use crate::state::AppState;
use crate::tenancy::{Requires, role};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/authoring/portfolio/analyse", post(analyse))
}

async fn analyse(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let recommendations = portfolio::analyse(&st.db, &st, t.tenant).await?;
    Ok(Json(json!({"recommendations": recommendations})))
}

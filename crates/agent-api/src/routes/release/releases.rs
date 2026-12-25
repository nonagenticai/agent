//! The release list and the cut (B2 T11, spec §4/§5, D54/D62):
//!
//! - `GET /api/jobs/{job}/releases` — any member: `Paged<ReleaseRow>`, newest first.
//! - `POST /api/jobs/{job}/releases` `{apply, selection_seen_at, adopt_pins?}` — `release_manager`: queue the cut
//!   (migration 0259). 202 `{cut:{id,state,created_at}}`; the same request while that cut is in flight → 202 with it;
//!   any other request while a cut is in flight → 409 `cut_in_progress`. The worker (crate::release::cut_worker)
//!   compiles out of the request — the cut used to exceed Cloudflare's 100 s origin cap through the edge.
//! - `GET /api/jobs/{job}/releases/cuts/{id}` — any member: the cut's state, phase, release and error; 404
//!   `cut_not_found`.
//! - `GET /api/jobs/{job}/releases/status` — any member: `ReleaseStatus` (static, so it wins over `{id}`); includes
//!   the in-flight `cut`, so the page resumes polling after a reload.
//! - `POST /api/jobs/{job}/releases/{id}/withdraw` — `release_manager`: withdraw an approved, not-applied release
//!   (migration 0286) → 200 `{release}` with state `withdrawn`; 404 `release_not_found`; 409 `release_current`,
//!   `release_applied`, `release_withdrawn`. Audited `release.withdrawn`.
//! - `GET /api/jobs/{job}/releases/{id}` — any member: `ReleaseDetail`; 404 `release_not_found`.
//! - `GET /api/jobs/{job}/releases/{id}/compare?with=current` — any member: `ReleaseCompare`.
//! - `GET /api/jobs/{job}/releases/{id}/design` — any member: the release's `DesignState`; 422 `bundle_invalid`.
//!
//! Every handler runs in a job-scoped transaction and calls `design::ensure_job` first. The cut's post-commit hooks
//! (`ReleaseApproved`) are spawned by the worker after its transaction commits (crate::release::hooks): they can
//! neither undo nor block it.
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::audit::{self, Event};
use crate::design::{self, JobRef};
use crate::error::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult};
use crate::page::paged;
use crate::release::approve::{self, ApproveInput};
use crate::release::cut_worker;
use crate::release::summary;
use crate::release::withdraw;
use crate::state::AppState;
use crate::tenancy::{JobCtx, JobMember, JobRequires, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/jobs/{job}/releases",
            get(release_list).post(approve_release),
        )
        .route(
            "/api/jobs/{job}/releases/cuts/{id}",
            get(release_cut_status),
        )
        .route("/api/jobs/{job}/releases/status", get(release_status))
        .route(
            "/api/jobs/{job}/releases/{id}/withdraw",
            post(withdraw_release),
        )
        .route("/api/jobs/{job}/releases/{id}", get(release_detail))
        .route(
            "/api/jobs/{job}/releases/{id}/compare",
            get(release_compare),
        )
        .route("/api/jobs/{job}/releases/{id}/design", get(release_design))
}

fn job_ref(j: &JobCtx) -> JobRef {
    JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    }
}

async fn release_list(
    JobMember(j): JobMember,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let items = summary::rows(&mut tx, &jr).await?;
    tx.commit().await?;
    Ok(Json(paged(items, None)))
}

/// Queue the cut (migration 0259): the worker runs `prepare_cut` + `approve::approve` out of the request. The
/// preflight here refuses what is already knowably wrong (suspended tenant, stale/missing selection, incomplete
/// hierarchy, unknown region) with the same 409/422 the synchronous cut gave; the worker re-checks everything.
async fn approve_release(
    JobRequires(j, _): JobRequires<role::ReleaseManager>,
    State(st): State<AppState>,
    ApiJson(input): ApiJson<ApproveInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let jr = job_ref(&j);
    let stored = serde_json::to_value(&input).map_err(|e| {
        ApiError::Internal(anyhow::anyhow!("the cut input does not serialise: {e}"))
    })?;
    let requested_by = json!({
        "sub": j.t.caller.sub,
        "actor": j.t.caller.actor,
        "platform": j.t.platform_actor,
    });
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    approve::preflight(&mut tx, &j, &input).await?;
    let inserted: Option<(Uuid,)> = sqlx::query_as(
        "INSERT INTO release_cut (tenant_id, job_id, job_key, requested_by, input) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (job_id) WHERE state IN ('queued', 'running') DO NOTHING \
         RETURNING id",
    )
    .bind(j.t.tenant)
    .bind(j.job_id)
    .bind(&j.job_key)
    .bind(&requested_by)
    .bind(&stored)
    .fetch_optional(&mut *tx)
    .await?;
    let (cut_id, state, created) = match inserted {
        Some((id,)) => {
            audit::record(
                &mut tx,
                &j.t.actor(),
                Event::new("release.cut_requested", "release", id.to_string()).job(&jr.key),
            )
            .await?;
            (id, "queued".to_string(), true)
        }
        None => {
            // One cut is already in flight for this job: the same request joins it; a different one is refused.
            let (id, active_state, active_input): (Uuid, String, Value) = sqlx::query_as(
                "SELECT id, state, input FROM release_cut \
                  WHERE job_id = $1 AND state IN ('queued', 'running')",
            )
            .bind(j.job_id)
            .fetch_one(&mut *tx)
            .await?;
            if active_input != stored {
                return Err(ApiError::Conflict(
                    "cut_in_progress",
                    "A cut is already running for this job; wait for it to finish and review its result."
                        .into(),
                ));
            }
            (id, active_state, false)
        }
    };
    tx.commit().await?;
    if created {
        cut_worker::kick(&st, cut_id, j.t.tenant);
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"cut": {"id": cut_id, "state": state, "created": created}})),
    ))
}

/// The cut's state for the console's poll: any state, 404 `cut_not_found`.
async fn release_cut_status(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    let Ok(cut) = Uuid::parse_str(id.trim()) else {
        return Err(ApiError::Missing(
            "cut_not_found",
            "That cut does not exist.".into(),
        ));
    };
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let v: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object( \
                'id', id, 'state', state, 'phase', phase, 'cache_source', cache_source, \
                'release_id', release_id, 'result', result, 'error', error, 'attempts', attempts, \
                'created_at', created_at, 'updated_at', updated_at) \
           FROM release_cut WHERE id = $1 AND job_id = $2",
    )
    .bind(cut)
    .bind(j.job_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    v.map(Json)
        .ok_or_else(|| ApiError::Missing("cut_not_found", "That cut does not exist.".into()))
}

async fn release_status(
    JobMember(j): JobMember,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    // CONC-1: resolve slot-sync block reasons (DNS) before the transaction opens.
    let slot_blocks = crate::services::load_slot_blocks(&st.db, j.t.tenant).await?;
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let v = summary::status_with_draft_with_blocks(
        &mut tx,
        &st.design,
        st.compiler.as_ref(),
        &st.readiness,
        &jr,
        Some(&slot_blocks),
    )
    .await?
    .0;
    tx.commit().await?;
    Ok(Json(v))
}

/// Withdraw an approved-but-not-applied release (migration 0286): 200 `{release}`; 404 `release_not_found`; 409
/// `release_current` / `release_applied` / `release_withdrawn`. Audited `release.withdrawn`.
async fn withdraw_release(
    JobRequires(j, _): JobRequires<role::ReleaseManager>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    withdraw::withdraw(&mut tx, &j, &id).await?;
    let release = summary::row(&mut tx, &jr, &id).await?;
    tx.commit().await?;
    Ok(Json(json!({"release": release})))
}

async fn release_detail(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let v = summary::detail(&mut tx, &st.design, st.compiler.as_ref(), &jr, &id).await?;
    tx.commit().await?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct CompareQuery {
    /// Only `current` (the fixture's one comparison); absent = `current`.
    #[serde(default)]
    with: Option<String>,
}

async fn release_compare(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiQuery(q): ApiQuery<CompareQuery>,
) -> ApiResult<Json<Value>> {
    if q.with.as_deref().is_some_and(|w| w != "current") {
        return Err(ApiError::BadRequest(
            "invalid_query",
            "with must be current.".into(),
        ));
    }
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let v = summary::compare(&mut tx, &jr, &id).await?;
    tx.commit().await?;
    Ok(Json(v))
}

async fn release_design(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let jr = job_ref(&j);
    let mut tx = j.begin(&st.db).await?;
    design::ensure_job(&mut tx, &st.design, &jr).await?;
    let v = summary::release_design(&mut tx, &st.design, &jr, &id).await?;
    tx.commit().await?;
    Ok(Json(v))
}

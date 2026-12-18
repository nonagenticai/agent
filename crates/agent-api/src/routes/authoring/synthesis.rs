//! Slice S4 — proposal accept: `POST /api/authoring/proposals/{id}/accept`.
//!
//! Accepting an open proposal runs the ordinary D54 handler core of its owning page inside one transaction:
//! `selection` -> `routes/release/target.rs::save_target_core` (kind `selection`, page J14);
//! `knowledge_kind` -> `routes/knowledge_kinds.rs::bind_core` (kind `knowledge`, page J10);
//! `create_job` -> `routes/jobs.rs::create_blank_core` (blank job; tenant_admin), then
//! `routes/release/target.rs::save_target_core` with the proposal's full selection (`areas`, `dimensions.channel`).
//! The assistant itself never writes job configuration; this route only calls those cores and marks the proposal
//! `accepted` with the caller as `accepted_by`.
use agent_model::compile::Selection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::Role;
use crate::authoring::{store, types};
use crate::error::{ApiError, ApiJson, ApiPath, ApiResult};
use crate::routes::knowledge_kinds::{
    BindInput, bind_core, parse_bind_input, prefetch_pack_listing,
};
use crate::routes::release::target::save_target_core;
use crate::state::AppState;
use crate::strata::rag::PlatformPack;
use crate::tenancy::{JobCtx, Member, Requires, TenantCtx, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/authoring/proposals/{id}/accept", post(accept))
        .route(
            "/api/authoring/sessions/{id}/proposals",
            post(draft_proposal_route),
        )
}

/// `POST /api/authoring/sessions/{id}/proposals` (tenant_admin): draft a `create_job` proposal for
/// the admin-picked `(industry, department)` candidate without calling the classifier again.
/// Returns `{"proposal": AuthoringProposal, "session": SessionView}`.
async fn draft_proposal_route(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<types::DraftProposalRequest>,
) -> ApiResult<Json<Value>> {
    let industry = body.industry.trim();
    let department = body.department.trim();
    if industry.is_empty() || department.is_empty() {
        return Err(ApiError::Unprocessable(
            "invalid_candidate",
            "industry and department are required.".into(),
        ));
    }
    let (session, artifacts) = {
        let mut tx = t.begin(&st.db).await?;
        let session = store::get_session(&mut tx, id).await?;
        let artifacts = store::list_artifacts(&mut tx, id).await?;
        tx.commit().await?;
        (session, artifacts)
    };
    let proposals = crate::authoring::synthesis::draft_proposal(
        &st.db,
        &st,
        &t,
        &session,
        "",
        &artifacts,
        Some((industry, department)),
        None,
    )
    .await?;
    let proposal = proposals.into_iter().next().ok_or_else(|| {
        ApiError::Internal(anyhow::anyhow!("proposal synthesis returned no proposal"))
    })?;
    let mut tx = t.begin(&st.db).await?;
    let view = crate::authoring::session::view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({"proposal": proposal, "session": view})))
}

fn unacceptable(message: impl Into<String>) -> ApiError {
    ApiError::Unprocessable("proposal_not_acceptable", message.into())
}

fn proposal_selection(payload: &Value) -> ApiResult<Selection> {
    let raw = payload
        .get("selection")
        .cloned()
        .ok_or_else(|| unacceptable("The proposal has no selection."))?;
    serde_json::from_value(raw)
        .map_err(|e| unacceptable(format!("The proposal's selection is invalid: {e}")))
}

struct KnowledgeRequest {
    stage: String,
    kind: String,
    input: BindInput,
}

fn parse_knowledge_payload(payload: &Value) -> ApiResult<KnowledgeRequest> {
    let part = |name: &str, what: &str| -> ApiResult<String> {
        payload
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| unacceptable(format!("The knowledge proposal names no {what}.")))
    };
    let stage = part("stage", "stage")?;
    let kind = part("kind", "knowledge kind")?;
    let store = payload.get("store").cloned();
    let packs: Option<Vec<String>> = match payload.get("packs") {
        None | Some(Value::Null) => None,
        Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
            unacceptable(format!(
                "The knowledge proposal's packs list is invalid: {e}"
            ))
        })?),
    };
    Ok(KnowledgeRequest {
        stage,
        kind,
        input: BindInput { store, packs },
    })
}

async fn job_ctx_for(c: &mut PgConnection, t: &TenantCtx, job_id: Uuid) -> ApiResult<JobCtx> {
    let key: Option<String> =
        sqlx::query_scalar("SELECT key FROM jobs WHERE id = $1 AND status <> 'archived'")
            .bind(job_id)
            .fetch_optional(&mut *c)
            .await?;
    let key = key.ok_or_else(|| ApiError::Missing("job_not_found", format!("no job {job_id}")))?;
    Ok(JobCtx {
        t: t.clone(),
        job_id,
        job_key: key,
    })
}

/// The tenant's platform-pack listing for a knowledge-kind proposal that carries `packs`: read in a short
/// transaction (never held across the strata call), before the accept transaction opens. `Ok(None)` when the
/// proposal needs no listing.
async fn prefetch_listing(
    st: &AppState,
    t: &TenantCtx,
    id: Uuid,
) -> ApiResult<Option<Vec<PlatformPack>>> {
    let mut tx = t.begin(&st.db).await?;
    let proposal = store::get_proposal(&mut tx, id).await?;
    let mut target: Option<(Uuid, String, String, String)> = None;
    if proposal.kind == "knowledge_kind"
        && proposal.state == "open"
        && let Some(job_id) = proposal.job_id
        && let Ok(req) = parse_knowledge_payload(&proposal.payload)
    {
        let needs_listing =
            req.input.packs.is_some() && parse_bind_input(req.input.clone()).is_ok();
        if needs_listing {
            let key: Option<String> =
                sqlx::query_scalar("SELECT key FROM jobs WHERE id = $1 AND status <> 'archived'")
                    .bind(job_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(key) = key {
                target = Some((job_id, key, req.stage, req.kind));
            }
        }
    }
    tx.commit().await?;
    let Some((job_id, job_key, stage, kind)) = target else {
        return Ok(None);
    };
    let j = JobCtx {
        t: t.clone(),
        job_id,
        job_key,
    };
    Ok(Some(prefetch_pack_listing(st, &j, &stage, &kind).await?))
}

/// The key a blank job gets when the proposal names none: the first department's name (else the industry) as a
/// valid `jobs.key` (`^[a-z][a-z0-9_]{1,62}$`).
fn default_job_key(sel: &Selection) -> String {
    let base = sel
        .departments
        .first()
        .and_then(|d| d.rsplit('/').next())
        .filter(|s| !s.is_empty())
        .unwrap_or(sel.industry.as_str());
    let mut s: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !s.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
        s = format!("job_{s}");
    }
    if s.len() > 63 {
        s.truncate(63);
    }
    if s.len() < 2 {
        s.push('_');
    }
    s
}

fn blank_from_payload(
    payload: &Value,
    sel: &Selection,
) -> ApiResult<crate::routes::jobs::CreateBlank> {
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_job_key(sel));
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let base = sel
                .departments
                .first()
                .and_then(|d| d.rsplit('/').next())
                .unwrap_or(sel.industry.as_str())
                .replace('_', " ");
            let l = format!("{} agent", base.trim());
            l.chars().take(120).collect()
        });
    let audience = payload
        .get("audience")
        .and_then(Value::as_str)
        .map(str::to_string);
    let languages: Option<Vec<String>> =
        match payload.get("languages") {
            None | Some(Value::Null) => None,
            Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
                unacceptable(format!("The proposal's languages list is invalid: {e}"))
            })?),
        };
    Ok(crate::routes::jobs::CreateBlank {
        key,
        label,
        industry: sel.industry.clone(),
        departments: sel.departments.clone(),
        region: sel.region.clone(),
        audience,
        profile: sel.profile.clone(),
        languages,
    })
}

/// `POST /api/authoring/proposals/{id}/accept` (DESIGN.md §5.5). Any member is admitted here and the role is
/// checked before the proposal is read (`ANY_OF` in tests/roles.rs). The route-level any-of precheck is kept
/// before the lookup so an observer (holding none of the three accepting roles) is refused before any read with
/// the §R.1 key `tenant_admin` (pinned by tests/roles.rs). Once the proposal kind is read, the match below enforces
/// the owning role — `create_job` → tenant_admin, `selection` → release_manager, `knowledge_kind` → job_designer —
/// and its error names that owning role (a tenant_admin implies all, D127). Blocking questions block acceptance
/// (`409 open_questions`).
async fn accept(
    Member(t): Member,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
) -> ApiResult<Json<Value>> {
    // role check BEFORE any lookup or strata call: a caller with none of the three accepting roles is refused with
    // the route's §R.1 key; the owning role for the proposal's kind is checked once the kind is read below.
    if t.require(Role::ReleaseManager).is_err()
        && t.require(Role::JobDesigner).is_err()
        && t.require(Role::TenantAdmin).is_err()
    {
        return Err(crate::tenancy::missing_role(Role::TenantAdmin));
    }
    // The owning role for this proposal's kind, checked BEFORE the pack-listing prefetch (an
    // upstream strata call), the row lock and the open-question refusal: a refused caller learns
    // only the role it lacks, and nothing upstream is called for it.
    let kind = {
        let mut tx = t.begin(&st.db).await?;
        let p = store::get_proposal(&mut tx, id).await?;
        tx.commit().await?;
        p.kind
    };
    match kind.as_str() {
        "selection" => t.require(Role::ReleaseManager)?,
        "knowledge_kind" => t.require(Role::JobDesigner)?,
        "create_job" => t.require(Role::TenantAdmin)?,
        other => {
            return Err(unacceptable(format!(
                "Proposal kind {other:?} cannot be accepted."
            )));
        }
    }
    let listing = prefetch_listing(&st, &t, id).await?;
    let on_bus = crate::readmodel::agent_status::bus_up(&st).await;
    let mut tx = t.begin(&st.db).await?;
    // lock the proposal row so a concurrent accept cannot also see it open
    let _ = store::get_proposal(&mut tx, id).await?;
    sqlx::query("SELECT 1 FROM authoring_proposal WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let proposal = store::get_proposal(&mut tx, id).await?;
    if proposal.state != "open" {
        return Err(ApiError::Conflict(
            "proposal_not_open",
            format!(
                "This proposal is {}; only an open proposal can be accepted.",
                proposal.state
            ),
        ));
    }
    let open = store::open_blocking_question_ids(&mut tx, proposal.session_id).await?;
    if !open.is_empty() {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "open_questions",
            "Answer or waive the open questions before accepting this proposal.",
        )
        .with("question_ids", json!(open)));
    }
    match proposal.kind.as_str() {
        "selection" => {
            t.require(Role::ReleaseManager)?;
            let job_id = proposal.job_id.ok_or_else(|| {
                ApiError::Unprocessable(
                    "proposal_missing_job",
                    "This selection proposal names no job.".into(),
                )
            })?;
            let j = job_ctx_for(&mut tx, &t, job_id).await?;
            crate::tenancy::set_job(&mut tx, job_id).await?;
            let selection = proposal_selection(&proposal.payload)?;
            let stored_at: Option<(Option<DateTime<Utc>>,)> =
                sqlx::query_as("SELECT updated_at FROM job_target WHERE job_id = $1")
                    .bind(job_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let expected = stored_at
                .and_then(|r| r.0)
                .map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, true));
            let saved = save_target_core(&mut tx, &st, &j, selection, expected.as_deref()).await?;
            let updated =
                store::mark_proposal_accepted(&mut tx, id, &t.caller.sub, saved.ledger_id).await?;
            tx.commit().await?;
            Ok(Json(json!({
                "proposal": updated,
                "draft_rev": saved.draft_rev,
                "draft_ledger_id": saved.ledger_id,
            })))
        }
        "knowledge_kind" => {
            t.require(Role::JobDesigner)?;
            let job_id = proposal.job_id.ok_or_else(|| {
                ApiError::Unprocessable(
                    "proposal_missing_job",
                    "This knowledge proposal names no job.".into(),
                )
            })?;
            let req = parse_knowledge_payload(&proposal.payload)?;
            let stage = req.stage;
            let kind = req.kind;
            let (store_binding, pins) = parse_bind_input(req.input)?;
            // resolve the job first: an archived/missing job is a 404, never a 503 "try again"
            let j = job_ctx_for(&mut tx, &t, job_id).await?;
            if pins.is_some() && listing.is_none() {
                return Err(ApiError::Unavailable(
                    "unavailable",
                    "The platform pack listing could not be read; try again.".into(),
                    None,
                ));
            }
            crate::tenancy::set_job(&mut tx, job_id).await?;
            let out = bind_core(
                &mut tx,
                &st,
                &j,
                &stage,
                &kind,
                store_binding,
                pins,
                listing.as_deref(),
            )
            .await?;
            let updated =
                store::mark_proposal_accepted(&mut tx, id, &t.caller.sub, out.ledger_id).await?;
            tx.commit().await?;
            Ok(Json(json!({
                "proposal": updated,
                "draft_rev": out.draft_rev,
                "draft_ledger_id": out.ledger_id,
            })))
        }
        "create_job" => {
            t.require(Role::TenantAdmin)?;
            let selection = proposal_selection(&proposal.payload)?;
            let blank = blank_from_payload(&proposal.payload, &selection)?;
            let mut row = crate::routes::jobs::create_blank_core(&mut tx, &st, &t, blank).await?;
            store::set_proposal_job(&mut tx, proposal.id, row.id).await?;
            // the creation hook inserted the job_target row with the blank selection; apply the proposal's full
            // selection (areas, dimensions.channel, ...) through the owning handler core in the same transaction
            let j = JobCtx {
                t: t.clone(),
                job_id: row.id,
                job_key: row.key.clone(),
            };
            crate::tenancy::set_job(&mut tx, row.id).await?;
            let stored_at: Option<(Option<DateTime<Utc>>,)> =
                sqlx::query_as("SELECT updated_at FROM job_target WHERE job_id = $1")
                    .bind(row.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let expected = stored_at
                .and_then(|r| r.0)
                .map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, true));
            let saved = save_target_core(&mut tx, &st, &j, selection, expected.as_deref()).await?;
            // the row was read before the draft write: reflect the new revision in the summary
            row.draft_rev = saved.draft_rev;
            let summary = crate::readmodel::jobs::summary(&mut tx, &row, on_bus).await?;
            let updated =
                store::mark_proposal_accepted(&mut tx, id, &t.caller.sub, saved.ledger_id).await?;
            tx.commit().await?;
            crate::runtime::scopes::changed(&st, t.tenant).await;
            Ok(Json(json!({
                "proposal": updated,
                "job": summary,
                "draft_rev": saved.draft_rev,
                "draft_ledger_id": saved.ledger_id,
            })))
        }
        other => Err(unacceptable(format!(
            "Proposal kind {other:?} cannot be accepted."
        ))),
    }
}

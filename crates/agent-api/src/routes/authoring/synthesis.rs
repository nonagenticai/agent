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
/// the admin-picked `(industry, department)` candidate without calling the classifier again (a `review`
/// session drafts for the required `job` instead: selection, knowledge kinds and a journey draft).
/// Takes the session's single turn slot (409 `turn_in_progress` when busy), validates the pair against the
/// platform catalogue (422 `invalid_candidate`), refreshes the session's artifacts (best effort), and
/// returns an existing open `create_job` proposal for the same pair instead of duplicating it.
/// Returns `{"proposal": AuthoringProposal, "session": SessionView}`.
async fn draft_proposal_route(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<types::DraftProposalRequest>,
) -> ApiResult<Json<Value>> {
    let industry = body.industry.as_deref().unwrap_or("").trim().to_string();
    let department = body.department.as_deref().unwrap_or("").trim().to_string();
    let job_arg = body
        .job
        .as_deref()
        .map(str::trim)
        .filter(|j| !j.is_empty())
        .map(str::to_string);
    // claim the session's single turn slot (and check the scope's job requirement) before any work
    let (session, token, industry, department) = {
        let mut tx = t.begin(&st.db).await?;
        let session = store::get_session(&mut tx, id).await?;
        if session.scope == "review" && job_arg.is_none() {
            return Err(ApiError::Unprocessable(
                "job_required_for_review",
                "A review session needs the job key to propose changes for.".into(),
            ));
        }
        let (industry, department) = if industry.is_empty() && department.is_empty() {
            match (session.scope.as_str(), job_arg.as_deref()) {
                // A review pick may name only the job: the pair is the job's current selection.
                ("review", Some(job_key)) => {
                    let options = crate::release::compile::db_options(&mut tx).await?;
                    match review_pair(&mut tx, job_key, &options).await? {
                        Some(pair) => pair,
                        None => {
                            return Err(ApiError::Unprocessable(
                                "invalid_candidate",
                                "industry and department are required (the job has no current selection)."
                                    .into(),
                            ));
                        }
                    }
                }
                _ => {
                    return Err(ApiError::Unprocessable(
                        "invalid_candidate",
                        "industry and department are required.".into(),
                    ));
                }
            }
        } else if industry.is_empty() || department.is_empty() {
            return Err(ApiError::Unprocessable(
                "invalid_candidate",
                "Give both industry and department, or neither in a review session.".into(),
            ));
        } else {
            (industry, department)
        };
        let Some(token) = store::begin_turn(&mut tx, id).await? else {
            return Err(ApiError::Conflict(
                "turn_in_progress",
                "Another turn is already running for this session.".into(),
            ));
        };
        tx.commit().await?;
        (session, token, industry, department)
    };
    let job = if session.scope == "review" {
        job_arg.as_deref()
    } else {
        None
    };
    let outcome =
        draft_route_inner(&st, &t, id, &session, &industry, &department, job, token).await;
    // release the turn slot whatever the synthesis returned
    if let Ok(mut ctx) = t.begin(&st.db).await {
        let _ = store::clear_turn(&mut ctx, id, token).await;
        let _ = ctx.commit().await;
    }
    outcome
}

/// The `(industry, department)` pair of a job's current draft selection, for a review-scope pick
/// that names only the job. Iterates the job's selected departments and returns the first whose
/// `(industry, department)` is a platform option; when none is valid, falls back to the first
/// parseable department so the caller's `invalid_candidate` refusal matches the old message.
/// `None` when the job is missing/archived or has no parseable department.
async fn review_pair(
    c: &mut PgConnection,
    job_key: &str,
    options: &crate::release::bundle::SelectionOptions,
) -> ApiResult<Option<(String, String)>> {
    let raw: Option<(Option<Value>,)> = sqlx::query_as(
        "SELECT t.selection FROM job_target t JOIN jobs j ON j.id = t.job_id \
          WHERE j.key = $1 AND j.status <> 'archived'",
    )
    .bind(job_key)
    .fetch_optional(&mut *c)
    .await?;
    let Some((Some(value),)) = raw else {
        return Ok(None);
    };
    let Ok(selection) = crate::design::read::selection_of_value(&value) else {
        return Ok(None);
    };
    let mut first_parsed: Option<(String, String)> = None;
    for raw_department in &selection.departments {
        let Some((_, department)) = agent_model::compile::parse_department(raw_department) else {
            continue;
        };
        let (industry, key) =
            crate::authoring::synthesis::normalize_pair(&selection.industry, &department);
        if crate::authoring::synthesis::valid_pair(options, &industry, &key) {
            return Ok(Some((selection.industry.clone(), department)));
        }
        if first_parsed.is_none() {
            first_parsed = Some((selection.industry.clone(), department));
        }
    }
    Ok(first_parsed)
}

#[allow(clippy::too_many_arguments)]
async fn draft_route_inner(
    st: &AppState,
    t: &TenantCtx,
    id: Uuid,
    session: &types::AuthoringSession,
    industry: &str,
    department: &str,
    job: Option<&str>,
    token: Uuid,
) -> ApiResult<Json<Value>> {
    // best-effort lazy refresh of the session's uploaded files (S2)
    let _ = crate::authoring::ingest::refresh_session_artifacts(&st.db, st, t.tenant, id).await;
    let (industry, department) = crate::authoring::synthesis::normalize_pair(industry, department);
    // RL6: the requested pair must be a platform option (never silently fall through to the classifier)
    let valid = {
        let mut tx = t.begin(&st.db).await?;
        let options = crate::release::compile::db_options(&mut tx).await?;
        tx.commit().await?;
        crate::authoring::synthesis::valid_pair(&options, &industry, &department)
    };
    if !valid {
        return Err(ApiError::Unprocessable(
            "invalid_candidate",
            format!("No platform department {department} of industry {industry}."),
        ));
    }
    // RM5: an open create_job proposal for the same pair is returned instead of a duplicate
    if job.is_none() {
        let existing = {
            let mut tx = t.begin(&st.db).await?;
            let proposals = store::list_proposals(&mut tx, id).await?;
            tx.commit().await?;
            proposals.into_iter().find(|p| {
                p.kind == "create_job"
                    && p.state == "open"
                    && p.payload.get("selection").is_some_and(|sel| {
                        sel.get("industry").and_then(Value::as_str) == Some(industry.as_str())
                            && sel
                                .get("departments")
                                .and_then(Value::as_array)
                                .is_some_and(|ds| {
                                    ds.iter().any(|d| d.as_str() == Some(department.as_str()))
                                })
                    })
            })
        };
        if let Some(proposal) = existing {
            let mut tx = t.begin(&st.db).await?;
            let view = crate::authoring::session::view(&mut tx, id).await?;
            tx.commit().await?;
            return Ok(Json(json!({"proposal": proposal, "session": view})));
        }
    }
    let artifacts = {
        let mut tx = t.begin(&st.db).await?;
        let artifacts = store::list_artifacts(&mut tx, id).await?;
        tx.commit().await?;
        artifacts
    };
    // Heartbeat the turn lease after the refresh/validation work, before synthesis calls the
    // classifier: a slow refresh must not let another request take the slot over mid-draft.
    {
        let mut htx = t.begin(&st.db).await?;
        store::touch_turn(&mut htx, id, token).await?;
        htx.commit().await?;
    }
    let proposals = crate::authoring::synthesis::draft_proposal_for_turn(
        &st.db,
        st,
        t,
        session,
        "",
        &artifacts,
        Some((industry.as_str(), department.as_str())),
        job,
        token,
    )
    .await?;
    // A review pick's response contract is the job's open `selection` proposal. With dedupe,
    // synthesis returns only newly inserted proposals: the selection can be an open duplicate while a
    // new `knowledge_kind` is inserted, or the list can be empty. Prefer the existing open selection
    // for this job in either case.
    let preferred_selection = if let Some(job_key) = job {
        let mut tx = t.begin(&st.db).await?;
        let open = store::list_proposals(&mut tx, id).await?;
        tx.commit().await?;
        let mut selections: Vec<types::AuthoringProposal> = open
            .into_iter()
            .filter(|p| p.state == "open" && p.kind == "selection")
            .collect();
        let hit = selections
            .iter()
            .position(|p| p.payload.get("job_key").and_then(Value::as_str) == Some(job_key));
        hit.or(if selections.len() == 1 { Some(0) } else { None })
            .map(|i| selections.swap_remove(i))
    } else {
        None
    };
    let proposal = match preferred_selection.or_else(|| proposals.into_iter().next()) {
        Some(proposal) => proposal,
        None => {
            // Dedupe: an empty list means every proposal for this request is already open.
            let mut tx = t.begin(&st.db).await?;
            let mut open = store::list_proposals(&mut tx, id).await?;
            tx.commit().await?;
            open.retain(|p| p.state == "open");
            if job.is_none() {
                open.iter()
                    .find(|p| {
                        p.kind == "create_job"
                            && p.payload.get("selection").is_some_and(|sel| {
                                sel.get("industry").and_then(Value::as_str)
                                    == Some(industry.as_str())
                                    && sel
                                        .get("departments")
                                        .and_then(Value::as_array)
                                        .is_some_and(|ds| {
                                            ds.iter()
                                                .any(|d| d.as_str() == Some(department.as_str()))
                                        })
                            })
                    })
                    .cloned()
                    .ok_or_else(|| {
                        ApiError::Conflict(
                            "proposal_unchanged",
                            "An open proposal already matches this request.".into(),
                        )
                    })?
            } else {
                return Err(ApiError::Conflict(
                    "proposal_unchanged",
                    "An open proposal already matches this request.".into(),
                ));
            }
        }
    };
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
    let store = match payload.get("store").cloned() {
        None | Some(Value::Null) | Some(Value::String(_)) => payload.get("store").cloned(),
        Some(_) => {
            return Err(unacceptable(
                "The knowledge proposal's store must be a store path or null.",
            ));
        }
    };
    let packs: Option<Vec<String>> = match payload.get("packs") {
        None | Some(Value::Null) => None,
        Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
            unacceptable(format!(
                "The knowledge proposal's packs list is invalid: {e}"
            ))
        })?),
    };
    // RM8: only an actionable binding (a non-empty store path or a non-empty pack pin list) can be accepted
    let actionable_store = store
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let actionable_packs = packs.as_ref().is_some_and(|p| !p.is_empty());
    if !actionable_store && !actionable_packs {
        return Err(unacceptable(
            "The knowledge proposal binds no store or packs.",
        ));
    }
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

/// RM7: the first free job key derived from `base` (`base`, `base_2`, `base_3`, … within the job key rules)
/// in the transaction's tenant. Used when a `create_job` proposal names no explicit key.
async fn first_free_job_key(c: &mut PgConnection, base: &str) -> ApiResult<String> {
    const MAX_SUFFIX: u32 = 100;
    let mut candidates: Vec<String> = Vec::new();
    if crate::routes::jobs::valid_key(base) {
        candidates.push(base.to_string());
    } else {
        let mut fixed = base.to_string();
        if !fixed.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
            fixed = format!("job_{fixed}");
        }
        if fixed.len() > 63 {
            fixed.truncate(63);
        }
        if fixed.len() < 2 {
            fixed.push('_');
        }
        if crate::routes::jobs::valid_key(&fixed) {
            candidates.push(fixed);
        }
    }
    let root = candidates
        .first()
        .cloned()
        .unwrap_or_else(|| "job".to_string());
    for n in 2..=MAX_SUFFIX {
        let suffix = format!("_{n}");
        let keep = 63usize.saturating_sub(suffix.len());
        let shortened: String = root.chars().take(keep).collect();
        let candidate = format!("{shortened}{suffix}");
        if crate::routes::jobs::valid_key(&candidate) {
            candidates.push(candidate);
        }
    }
    let taken: Vec<String> = sqlx::query_scalar("SELECT key FROM jobs WHERE key = ANY($1)")
        .bind(&candidates)
        .fetch_all(&mut *c)
        .await?;
    candidates
        .into_iter()
        .find(|k| !taken.contains(k))
        .ok_or_else(|| {
            ApiError::Conflict(
                "job_exists",
                format!("this tenant already has {MAX_SUFFIX} jobs from {base:?}"),
            )
        })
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
    // only the role it lacks, and nothing upstream is called for it. RM6: a closed proposal and open
    // blocking questions are refused here too, before any upstream call.
    let (kind, state, open) = {
        let mut tx = t.begin(&st.db).await?;
        let p = store::get_proposal(&mut tx, id).await?;
        tx.commit().await?;
        (p.kind, p.state, p.open_question_ids)
    };
    match kind.as_str() {
        "selection" => t.require(Role::ReleaseManager)?,
        "knowledge_kind" | "journey_draft" => t.require(Role::JobDesigner)?,
        "create_job" => t.require(Role::TenantAdmin)?,
        other => {
            return Err(unacceptable(format!(
                "Proposal kind {other:?} cannot be accepted."
            )));
        }
    }
    if state != "open" {
        return Err(ApiError::Conflict(
            "proposal_not_open",
            format!("This proposal is {state}; only an open proposal can be accepted."),
        ));
    }
    if !open.is_empty() {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "open_questions",
            "Answer or waive the open questions before accepting this proposal.",
        )
        .with("question_ids", json!(open)));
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
            // RM1: accept against the draft-time baseline when the payload carries it, so an intervening
            // edit is refused `selection_changed` instead of silently overwritten. Older payloads fall
            // back to re-reading the stored updated_at.
            let expected = match proposal.payload.get("expected_updated_at") {
                Some(Value::String(baseline)) => Some(baseline.clone()),
                // Drafted when the job had no target row: a row created since is an intervening change.
                Some(Value::Null) => {
                    let exists: Option<(i32,)> =
                        sqlx::query_as("SELECT 1 FROM job_target WHERE job_id = $1")
                            .bind(job_id)
                            .fetch_optional(&mut *tx)
                            .await?;
                    if exists.is_some() {
                        return Err(ApiError::Conflict(
                            "selection_changed",
                            "Someone else changed the selection; reload and try again.".into(),
                        ));
                    }
                    None
                }
                // Drafted when a target row existed (possibly with a NULL updated_at): compare the
                // row's current nullable timestamp against the draft-time baseline.
                Some(Value::Object(o)) => {
                    let current: Option<(Option<DateTime<Utc>>,)> =
                        sqlx::query_as("SELECT updated_at FROM job_target WHERE job_id = $1")
                            .bind(job_id)
                            .fetch_optional(&mut *tx)
                            .await?;
                    let Some((current_at,)) = current else {
                        return Err(ApiError::Conflict(
                            "selection_changed",
                            "Someone else changed the selection; reload and try again.".into(),
                        ));
                    };
                    let expected_at = o.get("at").and_then(Value::as_str);
                    if !crate::release::approve::same_instant(expected_at, current_at) {
                        return Err(ApiError::Conflict(
                            "selection_changed",
                            "Someone else changed the selection; reload and try again.".into(),
                        ));
                    }
                    expected_at.map(str::to_string)
                }
                _ => {
                    let stored_at: Option<(Option<DateTime<Utc>>,)> =
                        sqlx::query_as("SELECT updated_at FROM job_target WHERE job_id = $1")
                            .bind(job_id)
                            .fetch_optional(&mut *tx)
                            .await?;
                    stored_at
                        .and_then(|r| r.0)
                        .map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, true))
                }
            };
            let saved = save_target_core(&mut tx, &st, &j, selection, expected.as_deref()).await?;
            let updated = store::mark_proposal_accepted(
                &mut tx,
                id,
                &t.caller.sub,
                saved.ledger_id,
                &json!({}),
            )
            .await?;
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
            let updated = store::mark_proposal_accepted(
                &mut tx,
                id,
                &t.caller.sub,
                out.ledger_id,
                &json!({}),
            )
            .await?;
            tx.commit().await?;
            Ok(Json(json!({
                "proposal": updated,
                "draft_rev": out.draft_rev,
                "draft_ledger_id": out.ledger_id,
            })))
        }
        "journey_draft" => {
            t.require(Role::JobDesigner)?;
            let job_id = proposal.job_id.ok_or_else(|| {
                ApiError::Unprocessable(
                    "proposal_missing_job",
                    "This journey proposal names no job.".into(),
                )
            })?;
            // 404 when the job is archived or missing
            let j = job_ctx_for(&mut tx, &t, job_id).await?;
            let department = proposal
                .payload
                .get("department")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let description = proposal
                .payload
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            // E2: accepting a journey_draft starts a tenant generator run in this transaction; any error
            // rolls the transaction back and leaves the proposal open
            let view = crate::routes::generator_drive::start_tenant_run_tx(
                &mut tx,
                &st,
                &t,
                crate::routes::generator_drive::TenantRunStart {
                    job: &j.job_key,
                    department: &department,
                    description: &description,
                },
            )
            .await?;
            let run_id = view.get("id").and_then(Value::as_i64).ok_or_else(|| {
                ApiError::Internal(anyhow::anyhow!("generator run view carries no id"))
            })?;
            let job_key = j.job_key.clone();
            let updated = store::mark_proposal_accepted(
                &mut tx,
                id,
                &t.caller.sub,
                None,
                &json!({"run_id": run_id, "job_key": job_key}),
            )
            .await?;
            tx.commit().await?;
            Ok(Json(json!({
                "proposal": updated,
                "run_id": run_id,
                "job_key": job_key,
                "run": view,
            })))
        }
        "create_job" => {
            t.require(Role::TenantAdmin)?;
            let selection = proposal_selection(&proposal.payload)?;
            let explicit_key = proposal
                .payload
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|k| !k.is_empty());
            let mut blank = blank_from_payload(&proposal.payload, &selection)?;
            if !explicit_key {
                // RM7: choose the first free key derived from the department
                blank.key = first_free_job_key(&mut tx, &blank.key).await?;
            }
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
            let updated = store::mark_proposal_accepted(
                &mut tx,
                id,
                &t.caller.sub,
                saved.ledger_id,
                &json!({"job_key": row.key.clone(), "job_label": row.label.clone()}),
            )
            .await?;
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

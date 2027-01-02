//! `/api/jobs/{job}/evals`: the evaluation platform's HTTP surface.
//!
//! Reads are any member; instrument/case/metric/version/split/signoff-request/run/regrade/climb writes are
//! `job_designer`; a sign-off decision is `tenant_admin` and — because every `JobRequires` route resolves a
//! person's JWT through `TenantCtx` — can only ever be made by a person, never by a service account.
//!
//! The held-out wall: `GET …/runs/{id}/results` and `GET …/traces` hide `test`-split rows/transcripts from a caller
//! without `job_designer` (the approve role in this platform); asking for a test-split trace as a non-approver is
//! `403 forbidden {missing_role: job_designer}`, never an empty transcript.
//!
//! Every write is audited (`eval.*` actions in `crate::audit::vocab`) with ids and counts only — never case input,
//! the answer key or a subject output.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::climb::{
    self, BucketReport, Decision, Goal, Prediction, Stopping, content_round_refused,
    delta_above_floor, pair_maps, paired_delta_ci, resolved, stopping_reached, triage_required,
};
use super::grade::{CHECKS, GRADER_KINDS, judge_model_of};
use super::judge::JUDGE_SERVICES;
use super::report;
use super::store::{
    self, CaseRow, ClimbRow, MetricRow, NewCase, NewClimb, NewRun, NewSignoff, PlanDigestInput,
    RegradeSlot, RunCtx,
};
use super::{
    CASE_SOURCES, CLIMB_PLAN_GATE, CLIMB_ROUND_GATE, GOLD_PROVENANCES, INSTRUMENT_GATES,
    SUBJECT_KINDS, Z_95, json_sha256, subject_wired,
};
use crate::audit::{self, Event};
use crate::auth::Role;
use crate::design::JobRef;
use crate::error::{ApiError, ApiJson, ApiPath, ApiResult};
use crate::state::AppState;
use crate::tenancy::{JobMember, JobRequires, missing_role, role};

/// Every eval route.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/jobs/{job}/evals",
            get(list_instruments).post(create_instrument),
        )
        .route(
            "/api/jobs/{job}/evals/{id}",
            get(get_instrument).patch(update_instrument),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/cases",
            get(list_cases).post(create_case),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/cases/import",
            post(import_cases),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/cases/{case_id}",
            axum::routing::patch(update_case).delete(delete_case),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/metrics",
            get(list_metrics).post(create_metric),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/metrics/{key}",
            axum::routing::patch(update_metric).delete(delete_metric),
        )
        .route("/api/jobs/{job}/evals/{id}/split", post(draw_split))
        .route(
            "/api/jobs/{job}/evals/{id}/versions",
            get(list_versions).post(create_version),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/versions/{vid}",
            get(get_version),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/runs",
            get(list_runs).post(start_run),
        )
        .route("/api/jobs/{job}/evals/{id}/runs/{run_id}", get(get_run))
        .route(
            "/api/jobs/{job}/evals/{id}/runs/{run_id}/results",
            get(list_results),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/runs/{run_id}/results/{case_id}/{rep}/trace",
            get(get_trace),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/runs/{run_id}/regrade",
            post(regrade_run),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/signoffs",
            get(list_signoffs).post(request_signoff),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/signoffs/{sid}/decide",
            post(decide_signoff),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/climbs",
            get(list_climbs).post(create_climb),
        )
        .route("/api/jobs/{job}/evals/{id}/climbs/{cid}", get(get_climb))
        .route(
            "/api/jobs/{job}/evals/{id}/climbs/{cid}/round",
            post(climb_round),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/climbs/{cid}/compare",
            post(climb_compare),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/climbs/{cid}/stop",
            post(climb_stop),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/runs/{run_id}/export",
            get(export_run),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/runs/{run_id}/results/{case_id}/{rep}/human",
            post(set_human_score),
        )
        .route(
            "/api/jobs/{job}/evals/{id}/audits",
            get(list_audits).post(start_audit),
        )
        .route("/api/jobs/{job}/evals/{id}/audits/{aid}", get(get_audit))
        .route(
            "/api/jobs/{job}/evals/{id}/audits/{aid}/findings/{fid}/decide",
            post(decide_finding),
        )
}

// ── shared helpers ───────────────────────────────────────────────────────────────────────────────

fn id_of(raw: &str, missing: fn() -> ApiError) -> ApiResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| missing())
}

fn bad(code: &'static str, msg: impl Into<String>) -> ApiError {
    ApiError::Unprocessable(code, msg.into())
}

fn not_ready(missing: Vec<&'static str>) -> ApiError {
    let msg = format!("The eval is not ready: missing {}.", missing.join(", "));
    ApiError::detailed(StatusCode::CONFLICT, "eval_not_ready", msg).with("missing", json!(missing))
}

fn check_len(field: &'static str, code: &'static str, value: &str, max: usize) -> ApiResult<()> {
    if value.chars().count() > max {
        return Err(bad(
            code,
            format!("{field} must be at most {max} characters."),
        ));
    }
    Ok(())
}

/// An upper bound on `length(value::text)` in Postgres: jsonb text output puts one space after every `,` and
/// `:` separator, so the DB CHECK (`length(col::text) <= N`) rejects some JSON that its compact byte length
/// would admit. Checking this bound in the handler answers 422 instead of failing the CHECK as a 500.
fn pg_json_len(value: &Value) -> usize {
    let compact = value.to_string();
    let separators = compact.bytes().filter(|b| *b == b',' || *b == b':').count();
    compact.chars().count() + separators
}

fn variant_ok(variant: &str) -> bool {
    variant == "baseline"
        || variant.strip_prefix('v').is_some_and(|n| {
            !n.is_empty()
                && n.len() <= 9
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
}

fn metric_key_ok(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

// ── instruments ──────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstrumentIn {
    name: String,
    #[serde(default)]
    purpose: Option<String>,
    subject_kind: String,
    #[serde(default)]
    entry_point: Option<String>,
    #[serde(default)]
    model_ref: Option<String>,
    #[serde(default)]
    prompt_ref: Option<String>,
    #[serde(default)]
    inputs_schema: Option<Value>,
}

async fn list_instruments(
    JobMember(j): JobMember,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let mut tx = j.begin(&st.db).await?;
    let rows = store::list_instruments(&mut tx).await?;
    tx.commit().await?;
    let items: Vec<Value> = rows.iter().map(|r| r.view()).collect();
    Ok(Json(json!({ "items": items })))
}

async fn create_instrument(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiJson(input): ApiJson<InstrumentIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = input.name.trim().to_owned();
    if name.is_empty() {
        return Err(bad("invalid_name", "name must not be empty."));
    }
    check_len("name", "invalid_name", &name, 200)?;
    if !SUBJECT_KINDS.contains(&input.subject_kind.as_str()) {
        return Err(bad(
            "invalid_subject_kind",
            format!("subject_kind must be one of {}.", SUBJECT_KINDS.join(", ")),
        ));
    }
    let purpose = input.purpose.unwrap_or_default();
    check_len("purpose", "invalid_purpose", &purpose, 4000)?;
    let entry_point = input.entry_point.unwrap_or_default();
    check_len("entry_point", "invalid_input", &entry_point, 200)?;
    let model_ref = input.model_ref.unwrap_or_default();
    check_len("model_ref", "invalid_input", &model_ref, 200)?;
    let prompt_ref = input.prompt_ref.unwrap_or_default();
    check_len("prompt_ref", "invalid_input", &prompt_ref, 200)?;
    let inputs_schema = input.inputs_schema.unwrap_or_else(|| json!({}));
    if !inputs_schema.is_object() {
        return Err(bad(
            "invalid_inputs_schema",
            "inputs_schema must be a JSON object.",
        ));
    }
    if pg_json_len(&inputs_schema) > 8192 {
        return Err(bad(
            "invalid_inputs_schema",
            "inputs_schema must be at most 8192 characters of JSON.",
        ));
    }
    let mut tx = j.begin(&st.db).await?;
    let row = store::insert_instrument(
        &mut tx,
        &store::NewInstrument {
            name: &name,
            purpose: &purpose,
            subject_kind: &input.subject_kind,
            entry_point: &entry_point,
            model_ref: &model_ref,
            prompt_ref: &prompt_ref,
            inputs_schema: &inputs_schema,
            created_by: &j.t.caller.sub,
        },
    )
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "eval.instrument.create",
            "eval_instrument",
            row.id.to_string(),
        )
        .job(&j.job_key)
        .detail("instrument", row.id.to_string())
        .detail("subject_kind", row.subject_kind.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row.view())))
}

async fn get_instrument(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let row = store::get_instrument(&mut tx, instrument_id).await?;
    tx.commit().await?;
    Ok(Json(row.view()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstrumentPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    entry_point: Option<String>,
    #[serde(default)]
    model_ref: Option<String>,
    #[serde(default)]
    prompt_ref: Option<String>,
    #[serde(default)]
    inputs_schema: Option<Value>,
}

async fn update_instrument(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<InstrumentPatch>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let mut row = store::get_instrument(&mut tx, instrument_id).await?;
    if let Some(name) = input.name {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(bad("invalid_name", "name must not be empty."));
        }
        check_len("name", "invalid_name", &name, 200)?;
        row.name = name;
    }
    if let Some(purpose) = input.purpose {
        check_len("purpose", "invalid_purpose", &purpose, 4000)?;
        row.purpose = purpose;
    }
    if let Some(status) = input.status {
        if !matches!(
            status.as_str(),
            "draft" | "running" | "climbing" | "retired"
        ) {
            return Err(bad(
                "invalid_status",
                "status must be draft, running, climbing or retired.",
            ));
        }
        row.status = status;
    }
    if let Some(value) = input.entry_point {
        check_len("entry_point", "invalid_input", &value, 200)?;
        row.entry_point = value;
    }
    if let Some(value) = input.model_ref {
        check_len("model_ref", "invalid_input", &value, 200)?;
        row.model_ref = value;
    }
    if let Some(value) = input.prompt_ref {
        check_len("prompt_ref", "invalid_input", &value, 200)?;
        row.prompt_ref = value;
    }
    if let Some(value) = input.inputs_schema {
        if !value.is_object() {
            return Err(bad(
                "invalid_inputs_schema",
                "inputs_schema must be a JSON object.",
            ));
        }
        if pg_json_len(&value) > 8192 {
            return Err(bad(
                "invalid_inputs_schema",
                "inputs_schema must be at most 8192 characters of JSON.",
            ));
        }
        row.inputs_schema = value;
    }
    let saved = store::save_instrument(&mut tx, &row).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "eval.instrument.update",
            "eval_instrument",
            saved.id.to_string(),
        )
        .job(&j.job_key)
        .detail("instrument", saved.id.to_string()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(saved.view()))
}

// ── cases ────────────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseIn {
    input: Value,
    #[serde(default)]
    expected: Option<Value>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    gold_provenance: Option<String>,
    #[serde(default)]
    meta: Option<Value>,
    #[serde(default)]
    ordinal: Option<i32>,
}

fn check_case_fields(
    input: &Value,
    tags: &[String],
    source: &str,
    gold_provenance: &str,
    meta: &Value,
    ordinal: Option<i32>,
) -> ApiResult<()> {
    if !input.is_object() {
        return Err(bad("invalid_input", "input must be a JSON object."));
    }
    if pg_json_len(input) > 16384 {
        return Err(bad(
            "input_too_large",
            "input must be at most 16384 characters of JSON.",
        ));
    }
    if tags.len() > 20
        || tags
            .iter()
            .any(|t| t.trim().is_empty() || t.chars().count() > 64)
    {
        return Err(bad(
            "invalid_tags",
            "tags must be at most 20 non-empty strings of at most 64 characters.",
        ));
    }
    if !CASE_SOURCES.contains(&source) {
        return Err(bad(
            "invalid_source",
            format!("source must be one of {}.", CASE_SOURCES.join(", ")),
        ));
    }
    if !GOLD_PROVENANCES.contains(&gold_provenance) {
        return Err(bad(
            "invalid_gold_provenance",
            format!(
                "gold_provenance must be one of {}.",
                GOLD_PROVENANCES.join(", ")
            ),
        ));
    }
    if !meta.is_object() {
        return Err(bad("invalid_meta", "meta must be a JSON object."));
    }
    if let Some(o) = ordinal
        && o < 0
    {
        return Err(bad("invalid_ordinal", "ordinal must be at least 0."));
    }
    Ok(())
}

async fn list_cases(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let cases = store::list_cases(&mut tx, inst.id).await?;
    tx.commit().await?;
    let items: Vec<store::CaseView> = cases.iter().map(|c| c.view()).collect();
    Ok(Json(json!({ "items": items })))
}

async fn create_case(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<CaseIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let tags = input.tags.unwrap_or_default();
    let source = input.source.unwrap_or_else(|| "handwritten".to_owned());
    let gold_provenance = input
        .gold_provenance
        .unwrap_or_else(|| "human_written".to_owned());
    let meta = input.meta.unwrap_or_else(|| json!({}));
    check_case_fields(
        &input.input,
        &tags,
        &source,
        &gold_provenance,
        &meta,
        input.ordinal,
    )?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    if inst.split_locked_at.is_some() {
        return Err(ApiError::Conflict(
            "split_locked",
            "The case set is frozen once the split is locked; draw a new instrument instead."
                .into(),
        ));
    }
    let new = NewCase {
        ordinal: input.ordinal,
        input: input.input,
        expected: input.expected,
        tags,
        source,
        gold_provenance,
        meta,
    };
    let row = store::insert_case(&mut tx, inst.id, &new).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.case.create", "eval_case", row.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("case", row.id.to_string()),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(row.view()))))
}

async fn import_cases(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<ImportIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    if input.cases.is_empty() {
        return Err(bad("empty_import", "cases must contain at least one case."));
    }
    if input.cases.len() > store::MAX_IMPORT_CASES {
        return Err(ApiError::TooLarge(
            "too_many_cases",
            format!(
                "An import carries at most {} cases.",
                store::MAX_IMPORT_CASES
            ),
        ));
    }
    // No pre-allocation from the request length: the Vec grows as the bounded loop above pushes.
    let mut prepared: Vec<NewCase> = Vec::new();
    for case in input.cases {
        let tags = case.tags.unwrap_or_default();
        let source = case.source.unwrap_or_else(|| "handwritten".to_owned());
        let gold_provenance = case
            .gold_provenance
            .unwrap_or_else(|| "human_written".to_owned());
        let meta = case.meta.unwrap_or_else(|| json!({}));
        check_case_fields(
            &case.input,
            &tags,
            &source,
            &gold_provenance,
            &meta,
            case.ordinal,
        )?;
        prepared.push(NewCase {
            ordinal: case.ordinal,
            input: case.input,
            expected: case.expected,
            tags,
            source,
            gold_provenance,
            meta,
        });
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    if inst.split_locked_at.is_some() {
        return Err(ApiError::Conflict(
            "split_locked",
            "The case set is frozen once the split is locked; draw a new instrument instead."
                .into(),
        ));
    }
    let mut views: Vec<store::CaseView> = Vec::new();
    for new in &prepared {
        let row = store::insert_case(&mut tx, inst.id, new).await?;
        views.push(row.view());
    }
    let imported = views.len();
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.case.import", "eval_instrument", inst.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("imported", imported as i64),
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "imported": imported, "items": views })),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportIn {
    cases: Vec<CaseIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CasePatch {
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    expected: Option<Value>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    gold_provenance: Option<String>,
    #[serde(default)]
    meta: Option<Value>,
    #[serde(default)]
    ordinal: Option<i32>,
}

async fn update_case(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, case_id)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<CasePatch>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let case_uuid = id_of(&case_id, store::case_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    if inst.split_locked_at.is_some() {
        return Err(ApiError::Conflict(
            "split_locked",
            "The case set is frozen once the split is locked; draw a new instrument instead."
                .into(),
        ));
    }
    let mut row: CaseRow = store::get_case(&mut tx, inst.id, case_uuid).await?;
    if let Some(value) = input.input {
        row.input = value;
    }
    if let Some(value) = input.expected {
        row.expected = Some(value);
    }
    if let Some(value) = input.tags {
        row.tags = value;
    }
    if let Some(value) = input.source {
        row.source = value;
    }
    if let Some(value) = input.gold_provenance {
        row.gold_provenance = value;
    }
    if let Some(value) = input.meta {
        row.meta = value;
    }
    if let Some(value) = input.ordinal {
        row.ordinal = value;
    }
    check_case_fields(
        &row.input,
        &row.tags,
        &row.source,
        &row.gold_provenance,
        &row.meta,
        Some(row.ordinal),
    )?;
    let saved = store::save_case(&mut tx, &row).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.case.update", "eval_case", saved.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("case", saved.id.to_string()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!(saved.view())))
}

async fn delete_case(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, case_id)): ApiPath<(String, String, String)>,
) -> ApiResult<StatusCode> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let case_uuid = id_of(&case_id, store::case_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    if inst.split_locked_at.is_some() {
        return Err(ApiError::Conflict(
            "split_locked",
            "The case set is frozen once the split is locked; draw a new instrument instead."
                .into(),
        ));
    }
    store::delete_case(&mut tx, inst.id, case_uuid).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.case.delete", "eval_case", case_uuid.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("case", case_uuid.to_string()),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── metrics ──────────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricIn {
    key: String,
    role: String,
    kind: String,
    #[serde(default)]
    better: Option<String>,
    label: String,
    #[serde(default)]
    unit: Option<String>,
    grader_kind: String,
    #[serde(default)]
    grader: Option<Value>,
    #[serde(default)]
    rubric: Option<String>,
    #[serde(default)]
    ordinal: Option<i32>,
}

fn check_metric(row: &MetricRow) -> ApiResult<()> {
    if !matches!(row.role.as_str(), "quality" | "perf") {
        return Err(bad("invalid_role", "role must be quality or perf."));
    }
    if !matches!(row.kind.as_str(), "binary" | "judge" | "float") {
        return Err(bad("invalid_kind", "kind must be binary, judge or float."));
    }
    if !matches!(row.better.as_str(), "higher" | "lower") {
        return Err(bad("invalid_better", "better must be higher or lower."));
    }
    let label = row.label.trim();
    if label.is_empty() || label.chars().count() > 40 {
        return Err(bad("invalid_label", "label must be 1..40 characters."));
    }
    if let Some(unit) = row.unit.as_deref()
        && unit.chars().count() > 20
    {
        return Err(bad("invalid_unit", "unit must be at most 20 characters."));
    }
    if !GRADER_KINDS.contains(&row.grader_kind.as_str()) {
        return Err(bad(
            "invalid_grader_kind",
            format!("grader_kind must be one of {}.", GRADER_KINDS.join(", ")),
        ));
    }
    if row.role == "perf" && row.grader_kind != "none" {
        return Err(bad(
            "perf_ungraded",
            "A perf metric is measured, never graded: grader_kind must be none.",
        ));
    }
    if !row.grader.is_object() {
        return Err(bad("invalid_grader", "grader must be a JSON object."));
    }
    if pg_json_len(&row.grader) > 8192 {
        return Err(bad(
            "invalid_grader",
            "grader must be at most 8192 characters of JSON.",
        ));
    }
    if let Some(service) = row.grader.get("judge_service").and_then(Value::as_str)
        && !JUDGE_SERVICES.contains(&service)
    {
        return Err(bad(
            "invalid_judge_service",
            format!(
                "grader.judge_service must be one of {}.",
                JUDGE_SERVICES.join(", ")
            ),
        ));
    }
    if matches!(
        row.grader_kind.as_str(),
        "rubric" | "pairwise" | "gate_judge"
    ) {
        if matches!(row.grader_kind.as_str(), "rubric" | "pairwise")
            && row
                .rubric
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
        {
            return Err(bad(
                "rubric_required",
                "A rubric or pairwise metric needs its rubric text.",
            ));
        }
        if judge_model_of(&row.grader).is_none() {
            return Err(bad(
                "judge_model_required",
                "A judge metric names its judge model in grader.model (and it must differ from the subject model).",
            ));
        }
    }
    if row.grader_kind == "deterministic" {
        let check = row.grader.get("check").and_then(Value::as_str);
        if !check.is_some_and(|c| CHECKS.contains(&c)) {
            return Err(bad(
                "invalid_grader",
                format!(
                    "A deterministic metric names grader.check as one of {}.",
                    CHECKS.join(", ")
                ),
            ));
        }
    }
    if row.ordinal < 0 {
        return Err(bad("invalid_ordinal", "ordinal must be at least 0."));
    }
    Ok(())
}

async fn list_metrics(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let metrics = store::list_metrics(&mut tx, inst.id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "items": metrics })))
}

async fn create_metric(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<MetricIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    if !metric_key_ok(&input.key) {
        return Err(bad("invalid_key", "key must match ^[a-z][a-z0-9_]{0,63}$."));
    }
    let better = input.better.unwrap_or_else(|| "higher".to_owned());
    let grader = input.grader.unwrap_or_else(|| json!({}));
    let ordinal = input.ordinal.unwrap_or(0);
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let new = MetricRow {
        id: Uuid::nil(),
        instrument_id: inst.id,
        key: input.key,
        role: input.role,
        kind: input.kind,
        better,
        label: input.label.trim().to_owned(),
        unit: input.unit,
        grader_kind: input.grader_kind,
        grader,
        rubric: input.rubric,
        ordinal,
    };
    check_metric(&new)?;
    let row = store::insert_metric(&mut tx, inst.id, &new).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.metric.create", "eval_metric", row.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("metric", row.key.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(row))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricPatch {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    better: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    grader_kind: Option<String>,
    #[serde(default)]
    grader: Option<Value>,
    #[serde(default)]
    rubric: Option<String>,
    #[serde(default)]
    ordinal: Option<i32>,
}

async fn update_metric(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, key)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<MetricPatch>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let mut row = store::get_metric(&mut tx, inst.id, &key).await?;
    if let Some(value) = input.role {
        row.role = value;
    }
    if let Some(value) = input.kind {
        row.kind = value;
    }
    if let Some(value) = input.better {
        row.better = value;
    }
    if let Some(value) = input.label {
        row.label = value.trim().to_owned();
    }
    if let Some(value) = input.unit {
        row.unit = Some(value);
    }
    if let Some(value) = input.grader_kind {
        row.grader_kind = value;
    }
    if let Some(value) = input.grader {
        row.grader = value;
    }
    if let Some(value) = input.rubric {
        row.rubric = Some(value);
    }
    if let Some(value) = input.ordinal {
        row.ordinal = value;
    }
    check_metric(&row)?;
    let saved = store::save_metric(&mut tx, &row).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.metric.update", "eval_metric", saved.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("metric", saved.key.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!(saved)))
}

async fn delete_metric(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, key)): ApiPath<(String, String, String)>,
) -> ApiResult<StatusCode> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    store::delete_metric(&mut tx, inst.id, &key).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.metric.delete", "eval_metric", key.clone())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("metric", key),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── split, versions ──────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SplitIn {
    #[serde(default)]
    seed: Option<String>,
    #[serde(default)]
    train_ratio: Option<f64>,
}

async fn draw_split(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<SplitIn>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let seed = input
        .seed
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agent-eval-split-v1".to_owned());
    check_len("seed", "invalid_seed", &seed, 200)?;
    let ratio = input.train_ratio.unwrap_or(0.5);
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let assignment = store::draw_split_for_instrument(&mut tx, &inst, &seed, ratio).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.split.draw", "eval_instrument", inst.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("split_sha256", assignment.split_sha256.clone()),
    )
    .await?;
    tx.commit().await?;
    let train: usize = assignment.per_tag.iter().map(|t| t.train).sum();
    let test: usize = assignment.per_tag.iter().map(|t| t.test).sum();
    Ok(Json(json!({
        "instrument_id": inst.id,
        "split_sha256": assignment.split_sha256,
        "per_tag": assignment.per_tag,
        "train": train,
        "test": test,
        "total": train + test,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionIn {
    #[serde(default)]
    prices: Option<Value>,
    #[serde(default)]
    environment_pins: Option<Value>,
    #[serde(default)]
    note: Option<String>,
}

async fn list_versions(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let versions = store::list_versions(&mut tx, inst.id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "items": versions })))
}

async fn get_version(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, vid)): ApiPath<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let version_id = id_of(&vid, store::version_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let version = store::get_version(&mut tx, inst.id, version_id).await?;
    tx.commit().await?;
    Ok(Json(json!(version)))
}

async fn create_version(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<VersionIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let prices = input.prices.unwrap_or_else(|| json!({}));
    let env = input.environment_pins.unwrap_or_else(|| json!({}));
    let note = input.note.unwrap_or_default();
    check_len("note", "invalid_note", &note, 4000)?;
    if prices.as_object().is_none() || env.as_object().is_none() {
        return Err(bad(
            "invalid_input",
            "prices and environment_pins must be JSON objects.",
        ));
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let version =
        store::create_version(&mut tx, &inst, &prices, &env, &note, &j.t.caller.sub).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "eval.version.create",
            "eval_version",
            version.id.to_string(),
        )
        .job(&j.job_key)
        .detail("instrument", inst.id.to_string())
        .detail("version", version.id.to_string())
        .detail("digest", version.digest.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(version))))
}

// ── sign-offs ────────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignoffIn {
    gate: String,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    subject_sha256: Option<String>,
    #[serde(default)]
    version_id: Option<Uuid>,
}

async fn list_signoffs(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let rows = store::list_signoffs(&mut tx, inst.id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "items": rows })))
}

async fn request_signoff(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<SignoffIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    if !INSTRUMENT_GATES.contains(&input.gate.as_str()) {
        return Err(bad(
            "invalid_gate",
            format!(
                "gate must be one of {} (climb gates are raised by the climb routes).",
                INSTRUMENT_GATES.join(", ")
            ),
        ));
    }
    let note = input.note.unwrap_or_default();
    check_len("note", "invalid_note", &note, 4000)?;
    if let Some(subject) = input.subject_sha256.as_deref() {
        check_len("subject_sha256", "invalid_subject_sha256", subject, 128)?;
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let version = store::resolve_version(&mut tx, &inst, input.version_id).await?;
    let digest =
        store::current_digest(&mut tx, &inst, &version.prices, &version.environment_pins).await?;
    // Gating pauses sign the instrument as it is now; the two recorded pauses may name their own artifact.
    let artifact = match input.gate.as_str() {
        "eval_inputs" | "eval_grading" => digest,
        _ => input
            .subject_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or(digest),
    };
    let row = store::insert_signoff(
        &mut tx,
        &NewSignoff {
            instrument_id: inst.id,
            version_id: Some(version.id),
            climb_id: None,
            run_id: None,
            gate: &input.gate,
            artifact_sha256: &artifact,
            requested_by: &j.t.caller.sub,
            note: &note,
        },
    )
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.signoff.request", "eval_signoff", row.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("gate", row.gate.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(row))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideIn {
    decision: String,
    #[serde(default)]
    note: Option<String>,
}

async fn decide_signoff(
    JobRequires(j, _): JobRequires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiPath((_job, id, sid)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<DecideIn>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let signoff_id = id_of(&sid, store::signoff_not_found)?;
    let approved = match input.decision.trim() {
        "approve" => true,
        "reject" => false,
        _ => {
            return Err(bad(
                "invalid_decision",
                "decision must be approve or reject.",
            ));
        }
    };
    if let Some(note) = input.note.as_deref() {
        check_len("note", "invalid_note", note, 4000)?;
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let signoff = store::get_signoff(&mut tx, inst.id, signoff_id).await?;
    if signoff.status != "pending" {
        return Err(ApiError::Conflict(
            "already_decided",
            "This sign-off has already been decided.".into(),
        ));
    }
    // An approval recomputes the digest at decision time: editing a case or a metric after the request voids the
    // sign-off instead of leaving it quietly valid. A rejection never asserts the artifact is unchanged — a
    // stale pending sign-off can always be rejected, which is how a void gate is cleared.
    if approved {
        match signoff.gate.as_str() {
            "eval_inputs" | "eval_grading" => {
                let version = match signoff.version_id {
                    Some(version_id) => store::get_version(&mut tx, inst.id, version_id).await.ok(),
                    None => None,
                };
                let Some(version) = version else {
                    return Err(ApiError::Conflict(
                        "signoff_void",
                        "The instrument changed since this sign-off was requested: its version is gone.".into(),
                    ));
                };
                let digest = store::current_digest(
                    &mut tx,
                    &inst,
                    &version.prices,
                    &version.environment_pins,
                )
                .await?;
                if digest != signoff.artifact_sha256 {
                    return Err(ApiError::Conflict(
                        "signoff_void",
                        "The instrument changed since this sign-off was requested; request a new sign-off over the current rows."
                            .into(),
                    ));
                }
            }
            "eval_climb_plan" => {
                let climb_id = signoff.climb_id.ok_or_else(|| {
                    ApiError::Internal(anyhow::anyhow!("a climb plan sign-off without a climb"))
                })?;
                let climb = store::get_climb(&mut tx, inst.id, climb_id).await?;
                let goal_value: Value = climb.goal.clone();
                let digest = store::plan_digest(&PlanDigestInput {
                    goal_doc: &goal_value,
                    stopping: &climb.stopping,
                    plateau_k: climb.plateau_k,
                    max_rounds: climb.max_rounds,
                    delta: climb.delta,
                    reps: climb.reps,
                    off_limits: &climb.off_limits,
                    cost_ceiling_cents: climb.cost_ceiling_cents,
                    version_id: climb.version_id,
                });
                if digest != signoff.artifact_sha256 {
                    return Err(ApiError::Conflict(
                        "signoff_void",
                        "The climb plan changed since this sign-off was requested.".into(),
                    ));
                }
            }
            "eval_climb_round" => {
                let run_id = signoff.run_id.ok_or_else(|| {
                    ApiError::Internal(anyhow::anyhow!("a climb round sign-off without a run"))
                })?;
                let run = store::get_run(&mut tx, inst.id, run_id).await?;
                let change_md = run.change_md.clone().unwrap_or_default();
                let digest = store::round_digest(
                    run.round,
                    &run.variant,
                    &change_md,
                    run.change_patch.as_deref(),
                );
                if digest != signoff.artifact_sha256 {
                    return Err(ApiError::Conflict(
                        "signoff_void",
                        "The climb round changed since this sign-off was requested.".into(),
                    ));
                }
            }
            // The recorded pauses name their own artifact; there is nothing to recompute.
            _ => {}
        }
    }
    let row = store::decide_signoff(
        &mut tx,
        signoff.id,
        approved,
        &j.t.caller.sub,
        input.note.as_deref(),
    )
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.signoff.decide", "eval_signoff", row.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("gate", row.gate.clone())
            .detail("decision", row.status.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!(row)))
}

// ── runs ─────────────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunIn {
    #[serde(default)]
    version_id: Option<Uuid>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    reps: Option<i32>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    cost_ceiling_cents: Option<i32>,
}

fn noise_floor_for(cases: &[CaseRow], reps: i32) -> Option<f64> {
    let test_cases = cases.iter().filter(|c| c.split == "test").count();
    let n = if test_cases > 0 {
        test_cases
    } else {
        cases.len()
    };
    report::noise_floor(n, reps)
}

async fn start_run(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<RunIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let variant = input.variant.unwrap_or_else(|| "baseline".to_owned());
    if !variant_ok(&variant) {
        return Err(bad(
            "invalid_variant",
            "variant must be `baseline` or `v<N>` (no leading zero).",
        ));
    }
    let reps = input.reps.unwrap_or(1);
    if !(1..=20).contains(&reps) {
        return Err(bad("invalid_reps", "reps must be between 1 and 20."));
    }
    let mode = input.mode.unwrap_or_else(|| "full".to_owned());
    if !matches!(mode.as_str(), "pilot" | "full") {
        return Err(bad("invalid_mode", "mode must be pilot or full."));
    }
    if let Some(ceiling) = input.cost_ceiling_cents
        && ceiling <= 0
    {
        return Err(bad(
            "invalid_cost_ceiling",
            "cost_ceiling_cents must be greater than zero.",
        ));
    }
    let job_ref = JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    };
    let mut tx = j.begin(&st.db).await?;
    let ctx = RunCtx {
        st: &st,
        tenant: &j.t,
        job: &job_ref,
        actor: &j.t.caller.sub,
    };
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let version = store::resolve_version(&mut tx, &inst, input.version_id).await?;
    if !subject_wired(&inst.subject_kind) {
        return Err(bad(
            "subject_not_wired",
            format!(
                "subject kind `{}` is not wired in this executor; wired kinds are {}.",
                inst.subject_kind,
                super::WIRED_SUBJECT_KINDS.join(", ")
            ),
        ));
    }
    if input.cost_ceiling_cents.is_some()
        && !version.prices.as_object().is_some_and(|m| !m.is_empty())
    {
        return Err(bad(
            "ceiling_unpriceable",
            "A cents ceiling cannot be enforced: the version prices no tokens.",
        ));
    }
    let readiness = store::readiness(&mut tx, &inst, &version).await?;
    if !readiness.ready() {
        return Err(not_ready(readiness.missing));
    }
    let cases = store::list_cases(&mut tx, inst.id).await?;
    let existing = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM eval_run WHERE instrument_id = $1 AND variant = $2",
    )
    .bind(inst.id)
    .bind(&variant)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(run_id) = existing {
        // Lock the run row before reading its ceiling: a concurrent ceiling change committed while the
        // raise waits is then the previous value the audit records.
        let mut run = store::lock_run(&mut tx, inst.id, run_id).await?;
        if run.version_id != version.id {
            return Err(ApiError::Conflict(
                "variant_taken",
                "That variant already exists on another version of this instrument.".into(),
            ));
        }
        // A partial run is resumable: only a terminal status skips execution.
        if !matches!(run.status.as_str(), "complete" | "void" | "cancelled") {
            // A run its ceiling stopped resumes under a higher one. A climb round keeps the ceiling its plan signed.
            if let Some(ceiling) = input.cost_ceiling_cents
                && run.round == 0
                && run.cost_ceiling_cents != Some(ceiling)
            {
                store::set_run_ceiling(&mut tx, run.id, ceiling).await?;
                let previous = run.cost_ceiling_cents.replace(ceiling);
                audit::record(
                    &mut tx,
                    &j.t.actor(),
                    Event::new("eval.run.start", "eval_run", run.id.to_string())
                        .job(&j.job_key)
                        .detail("instrument", inst.id.to_string())
                        .detail("run", run.id.to_string())
                        .detail("cost_ceiling_cents", ceiling)
                        .detail("previous_cost_ceiling_cents", previous),
                )
                .await?;
            }
            store::execute_run(&mut tx, &ctx, &inst, &version, &run).await?;
        }
        let run = store::get_run(&mut tx, inst.id, run_id).await?;
        tx.commit().await?;
        return Ok((StatusCode::OK, Json(run.view())));
    }
    let noise_floor = noise_floor_for(&cases, reps);
    let environment = json!({
        "subject_kind": inst.subject_kind,
        "model_ref": inst.model_ref,
        "prompt_ref": inst.prompt_ref,
        "entry_point": inst.entry_point,
    });
    let new = NewRun {
        instrument_id: inst.id,
        version_id: version.id,
        variant: &variant,
        round: 0,
        mode: &mode,
        reps,
        case_count: cases.len() as i32,
        summary: json!({ "input_digests": input_digests(&cases) }),
        environment,
        instrument_digest: &version.digest,
        noise_floor,
        cost_ceiling_cents: input.cost_ceiling_cents,
        change_md: None,
        change_patch: None,
        candidate_ref: None,
        created_by: &j.t.caller.sub,
    };
    let (run, created) = store::insert_run(&mut tx, &new).await?;
    if !created && run.version_id != version.id {
        return Err(ApiError::Conflict(
            "variant_taken",
            "That variant already exists on another version of this instrument.".into(),
        ));
    }
    store::execute_run(&mut tx, &ctx, &inst, &version, &run).await?;
    let run = store::get_run(&mut tx, inst.id, run.id).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.run.start", "eval_run", run.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("run", run.id.to_string())
            .detail("variant", run.variant.clone())
            .detail("status", run.status.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(run.view())))
}

async fn list_runs(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let runs = store::list_runs(&mut tx, inst.id).await?;
    tx.commit().await?;
    let items: Vec<Value> = runs.iter().map(|r| r.view()).collect();
    Ok(Json(json!({ "items": items })))
}

async fn get_run(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, run_id)): ApiPath<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let run_uuid = id_of(&run_id, store::run_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let run = store::get_run(&mut tx, inst.id, run_uuid).await?;
    let version = store::get_version(&mut tx, inst.id, run.version_id).await?;
    let report = store::build_run_report(&mut tx, &inst, &version, &run).await?;
    let attempts = store::attempts_of(&mut tx, run.id).await?;
    tx.commit().await?;
    Ok(Json(json!({
        "run": run.view(),
        "report": report,
        "attempts": attempts,
    })))
}

async fn list_results(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, run_id)): ApiPath<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let run_uuid = id_of(&run_id, store::run_not_found)?;
    let can_approve = j.t.effective.has(Role::JobDesigner);
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let run = store::get_run(&mut tx, inst.id, run_uuid).await?;
    let cases = store::list_cases(&mut tx, inst.id).await?;
    let results = store::results_of(&mut tx, run.id).await?;
    tx.commit().await?;
    let case_map: std::collections::HashMap<Uuid, &CaseRow> =
        cases.iter().map(|c| (c.id, c)).collect();
    let mut items = Vec::new();
    let mut held_out_hidden = 0_i64;
    for row in &results {
        let Some(case) = case_map.get(&row.case_id) else {
            continue;
        };
        if case.split == "test" && !can_approve {
            held_out_hidden += 1;
            continue;
        }
        items.push(json!({
            "case_id": row.case_id,
            "rep": row.rep,
            "status": row.status,
            "grade": row.grade,
            "explanation": row.explanation,
            "served_model": row.served_model,
            "usage": row.usage,
            "latency_ms": row.latency_ms,
            "human_score": row.human_score,
            "split": case.split,
            "tag": case.tags.first(),
            "created_at": row.created_at,
        }));
    }
    Ok(Json(json!({
        "run_id": run.id,
        "items": items,
        "held_out_hidden": held_out_hidden,
    })))
}

async fn get_trace(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, run_id, case_id, rep)): ApiPath<(String, String, String, String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let run_uuid = id_of(&run_id, store::run_not_found)?;
    let case_uuid = id_of(&case_id, store::case_not_found)?;
    let rep_no: i32 = rep
        .parse()
        .map_err(|_| ApiError::Missing("not_found", "No trace for that slot.".into()))?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let case = store::get_case(&mut tx, inst.id, case_uuid).await?;
    let run = store::get_run(&mut tx, inst.id, run_uuid).await?;
    if case.split == "test" && !j.t.effective.has(Role::JobDesigner) {
        return Err(missing_role(Role::JobDesigner));
    }
    let trace: Option<store::TraceRow> = sqlx::query_as(
        "SELECT id, run_id, case_id, rep, turns, raw_output, sha256, bytes, created_at \
         FROM eval_trace WHERE run_id = $1 AND case_id = $2 AND rep = $3",
    )
    .bind(run.id)
    .bind(case.id)
    .bind(rep_no)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let trace =
        trace.ok_or_else(|| ApiError::Missing("not_found", "No trace for that slot.".into()))?;
    Ok(Json(json!({
        "trace_id": trace.id,
        "run_id": trace.run_id,
        "case_id": trace.case_id,
        "rep": trace.rep,
        "turns": trace.turns,
        "raw_output": trace.raw_output,
        "sha256": trace.sha256,
        "bytes": trace.bytes,
        "created_at": trace.created_at,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegradeIn {
    #[serde(default)]
    change_md: Option<String>,
}

async fn regrade_run(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, run_id)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<RegradeIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let source_id = id_of(&run_id, store::run_not_found)?;
    if let Some(md) = input.change_md.as_deref() {
        check_len("change_md", "invalid_change_md", md, 8000)?;
    }
    let job_ref = JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    };
    let mut tx = j.begin(&st.db).await?;
    let ctx = RunCtx {
        st: &st,
        tenant: &j.t,
        job: &job_ref,
        actor: &j.t.caller.sub,
    };
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let source = store::get_run(&mut tx, inst.id, source_id).await?;
    if !store::finished(&source.status) {
        return Err(ApiError::Conflict(
            "source_run_open",
            "Only a finished run has stored outputs to re-grade.".into(),
        ));
    }
    let version = store::resolve_version(&mut tx, &inst, None).await?;
    if version.id == source.version_id {
        return Err(ApiError::Conflict(
            "version_unchanged",
            "The current version is the one the source run already used; create the version that carries the grader change first."
                .into(),
        ));
    }
    let cases = store::list_cases(&mut tx, inst.id).await?;
    let by_id: std::collections::HashMap<Uuid, &CaseRow> =
        cases.iter().map(|c| (c.id, c)).collect();
    let source_results = store::results_of(&mut tx, source.id).await?;
    let mut slots: Vec<RegradeSlot> = Vec::new();
    let mut not_regradable: Vec<Value> = Vec::new();
    for row in &source_results {
        match by_id.get(&row.case_id) {
            None => not_regradable.push(json!({
                "case_id": row.case_id,
                "rep": row.rep,
                "reason": "source_case_missing",
            })),
            Some(case) => {
                // The source run recorded each case's input digest; an input that changed since is not regradable.
                let input_changed = source
                    .summary
                    .get("input_digests")
                    .and_then(Value::as_object)
                    .and_then(|map| map.get(&row.case_id.to_string()))
                    .and_then(Value::as_str)
                    .is_some_and(|stored| stored != json_sha256(&case.input));
                if input_changed {
                    not_regradable.push(json!({
                        "case_id": row.case_id,
                        "rep": row.rep,
                        "ordinal": case.ordinal,
                        "reason": "input_changed",
                    }));
                    continue;
                }
                slots.push(RegradeSlot {
                    source_case_id: row.case_id,
                    target_case: CaseRow::clone(case),
                    rep: row.rep,
                });
            }
        }
    }
    if slots.is_empty() {
        return Err(ApiError::Conflict(
            "nothing_to_regrade",
            format!(
                "None of the source run's stored slots can be re-graded ({} skipped).",
                not_regradable.len()
            ),
        ));
    }
    // A repeat resumes the run it made before; only a first call mints a variant.
    let existing_variant: Option<String> = sqlx::query_scalar(
        "SELECT variant FROM eval_run WHERE instrument_id = $1 AND version_id = $2 \
         AND summary->>'regraded_from' = $3 LIMIT 1",
    )
    .bind(inst.id)
    .bind(version.id)
    .bind(source.id.to_string())
    .fetch_optional(&mut *tx)
    .await?;
    let variant = match existing_variant {
        Some(variant) => variant,
        None => format!("v{}", store::next_variant_number(&mut tx, inst.id).await?),
    };
    if !variant_ok(&variant) {
        return Err(ApiError::Conflict(
            "variant_exhausted",
            "The instrument has no variant left.".into(),
        ));
    }
    let case_count = slots
        .iter()
        .map(|s| s.target_case.id)
        .collect::<std::collections::BTreeSet<_>>()
        .len() as i32;
    let summary = json!({
        "regraded_from": source.id,
        "source_version_id": source.version_id,
        "change_md": input.change_md,
        "not_regradable": not_regradable,
        "input_digests": input_digests(&cases),
    });
    let environment = json!({
        "regrade": {"from_run": source.id, "from_version": source.version_id},
        "subject_kind": inst.subject_kind,
        "model_ref": inst.model_ref,
        "prompt_ref": inst.prompt_ref,
    });
    let noise_floor = noise_floor_for(&cases, source.reps);
    let new = NewRun {
        instrument_id: inst.id,
        version_id: version.id,
        variant: &variant,
        round: 0,
        mode: &source.mode,
        reps: source.reps,
        case_count,
        summary,
        environment,
        instrument_digest: &version.digest,
        noise_floor,
        cost_ceiling_cents: None,
        change_md: input.change_md.as_deref(),
        change_patch: None,
        candidate_ref: None,
        created_by: &j.t.caller.sub,
    };
    let (run, created) = store::insert_run(&mut tx, &new).await?;
    store::execute_regrade(&mut tx, &ctx, &inst, &version.prices, &source, &run, &slots).await?;
    let run = store::get_run(&mut tx, inst.id, run.id).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.run.regrade", "eval_run", run.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("source_run", source.id.to_string())
            .detail("run", run.id.to_string())
            .detail("regradable_slots", slots.len() as i64)
            .detail("not_regradable", not_regradable.len() as i64),
    )
    .await?;
    tx.commit().await?;
    let body = json!({
        "run": run.view(),
        "variant": variant,
        "regradable_slots": slots.len(),
        "not_regradable": not_regradable,
    });
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(body)))
}

// ── climbs ───────────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClimbStartIn {
    goal: Value,
    #[serde(default)]
    stopping: Option<String>,
    #[serde(default)]
    plateau_k: Option<i32>,
    #[serde(default)]
    rounds: Option<i32>,
    #[serde(default)]
    reps: Option<i32>,
    delta: f64,
    #[serde(default)]
    off_limits: Option<Vec<String>>,
    #[serde(default)]
    approve_each_round: Option<bool>,
    #[serde(default)]
    cost_ceiling_cents: Option<i32>,
    #[serde(default)]
    version_id: Option<Uuid>,
}

async fn list_climbs(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let climbs = store::list_climbs(&mut tx, inst.id).await?;
    tx.commit().await?;
    let items: Vec<Value> = climbs.iter().map(|c| c.view()).collect();
    Ok(Json(json!({ "items": items })))
}

async fn create_climb(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<ClimbStartIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let version = store::resolve_version(&mut tx, &inst, input.version_id).await?;
    if store::open_climb(&mut tx, inst.id).await?.is_some() {
        return Err(ApiError::Conflict(
            "climb_open",
            "This instrument already has a climb that has not stopped; stop it before starting another."
                .into(),
        ));
    }
    let goal = Goal::parse(&input.goal).map_err(|e| bad("invalid_goal", e.to_string()))?;
    let stopping_raw = input.stopping.unwrap_or_else(|| "plateau".to_owned());
    let plateau_k = input.plateau_k.unwrap_or(3);
    let stopping = Stopping::parse(&stopping_raw, plateau_k, input.rounds)
        .map_err(|e| bad("invalid_stopping", e.to_string()))?;
    let max_rounds = match stopping {
        Stopping::Rounds { max_rounds } => Some(max_rounds),
        _ => None,
    };
    let reps = input.reps.unwrap_or(1);
    if !(1..=20).contains(&reps) {
        return Err(bad("invalid_reps", "reps must be between 1 and 20."));
    }
    if !input.delta.is_finite() || input.delta <= 0.0 {
        return Err(bad(
            "invalid_delta",
            "delta must be a positive finite number.",
        ));
    }
    if let Some(ceiling) = input.cost_ceiling_cents {
        if ceiling < 0 {
            return Err(bad(
                "invalid_cost_ceiling",
                "cost_ceiling_cents cannot be negative.",
            ));
        }
        if !version.prices.as_object().is_some_and(|m| !m.is_empty()) {
            return Err(bad(
                "ceiling_unpriceable",
                "The climb's spend ceiling cannot be enforced: the version prices no tokens, so spend is counted in tokens.",
            ));
        }
    }
    let off_limits = input.off_limits.unwrap_or_default();
    if off_limits.len() > 50
        || off_limits
            .iter()
            .any(|s| s.trim().is_empty() || s.chars().count() > 200)
    {
        return Err(bad(
            "invalid_off_limits",
            "off_limits must be at most 50 non-empty strings of at most 200 characters.",
        ));
    }
    let readiness = store::readiness(&mut tx, &inst, &version).await?;
    if !readiness.ready() {
        return Err(not_ready(readiness.missing));
    }
    let cases = store::list_cases(&mut tx, inst.id).await?;
    let test_cases = cases.iter().filter(|c| c.split == "test").count();
    if test_cases == 0 {
        return Err(not_ready(vec!["test_cases"]));
    }
    if let Err(floor) = delta_above_floor(input.delta, test_cases, reps as u32) {
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "delta_below_noise",
            format!(
                "delta {} sits below the measured noise floor {floor:.4} for {test_cases} held-out cases at {reps} reps.",
                input.delta
            ),
        )
        .with("noise_floor", json!(floor)));
    }
    let metrics = store::list_metrics(&mut tx, inst.id).await?;
    if !goal.is_cost() {
        let Some(target) = metrics.iter().find(|m| m.key == goal.target) else {
            return Err(bad(
                "unknown_metric",
                format!("The version declares no metric `{}`.", goal.target),
            ));
        };
        if target.role != "quality" {
            return Err(bad(
                "invalid_target",
                "The climb's target must be a quality metric.",
            ));
        }
    }
    for hold in &goal.hold {
        if !metrics.iter().any(|m| m.key == hold.metric) {
            return Err(bad(
                "unknown_hold_metric",
                format!("The version declares no hold metric `{}`.", hold.metric),
            ));
        }
    }
    let approve_each_round = input.approve_each_round.unwrap_or(true);
    let goal_doc = json!({
        "target": goal.target,
        "direction": goal.direction.as_str(),
        "hold": goal.hold,
        "lever": goal.lever,
    });
    let climb = store::insert_climb(
        &mut tx,
        &NewClimb {
            instrument_id: inst.id,
            version_id: version.id,
            goal_doc: goal_doc.clone(),
            direction: goal.direction.as_str(),
            reps,
            stopping: &stopping_raw,
            plateau_k,
            max_rounds,
            delta: input.delta,
            off_limits: &off_limits,
            approve_each_round,
            cost_ceiling_cents: input.cost_ceiling_cents,
            created_by: &j.t.caller.sub,
        },
    )
    .await?;
    let artifact = store::plan_digest(&PlanDigestInput {
        goal_doc: &goal_doc,
        stopping: &stopping_raw,
        plateau_k,
        max_rounds,
        delta: input.delta,
        reps,
        off_limits: &off_limits,
        cost_ceiling_cents: input.cost_ceiling_cents,
        version_id: version.id,
    });
    let signoff = store::insert_signoff(
        &mut tx,
        &NewSignoff {
            instrument_id: inst.id,
            version_id: Some(version.id),
            climb_id: Some(climb.id),
            run_id: None,
            gate: CLIMB_PLAN_GATE,
            artifact_sha256: &artifact,
            requested_by: &j.t.caller.sub,
            note: "",
        },
    )
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.climb.create", "eval_climb", climb.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("climb", climb.id.to_string())
            .detail("target", goal.target.clone()),
    )
    .await?;
    tx.commit().await?;
    let mut body = climb.view();
    body["plan_signoff_id"] = json!(signoff.id);
    Ok((StatusCode::CREATED, Json(body)))
}

async fn get_climb(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, cid)): ApiPath<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let climb_uuid = id_of(&cid, store::climb_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let climb = store::get_climb(&mut tx, inst.id, climb_uuid).await?;
    let rounds = store::climb_rounds(&mut tx, inst.id, climb.id).await?;
    tx.commit().await?;
    let mut view = climb.view();
    view["rounds"] = json!(
        rounds
            .iter()
            .map(|r| json!({
                "round": r.round,
                "run_id": r.id,
                "variant": r.variant,
                "status": r.status,
                "summary": r.summary,
                "change_md": r.change_md,
            }))
            .collect::<Vec<_>>()
    );
    Ok(Json(view))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoundIn {
    #[serde(default)]
    round: Option<i32>,
    #[serde(default)]
    change_md: Option<String>,
    #[serde(default)]
    change_patch: Option<String>,
    #[serde(default)]
    candidate_ref: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    prediction: Option<Value>,
    #[serde(default)]
    buckets: Option<Value>,
    #[serde(default)]
    lever: Option<String>,
    #[serde(default)]
    analysis_trace_ids: Option<Vec<Uuid>>,
}

fn climb_goal(climb: &ClimbRow) -> ApiResult<Goal> {
    Goal::parse(&climb.goal)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("stored climb goal is invalid: {e}")))
}

async fn climb_round(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, cid)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<RoundIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let climb_uuid = id_of(&cid, store::climb_not_found)?;
    let job_ref = JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    };
    let mut tx = j.begin(&st.db).await?;
    let ctx = RunCtx {
        st: &st,
        tenant: &j.t,
        job: &job_ref,
        actor: &j.t.caller.sub,
    };
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let climb = store::lock_climb(&mut tx, inst.id, climb_uuid).await?;
    if climb.status == "stopped" {
        return Err(ApiError::Conflict(
            "climb_stopped",
            "The climb is stopped; nothing more can be run.".into(),
        ));
    }
    if climb.status == "plateaued" {
        return Err(ApiError::Conflict(
            "climb_plateaued",
            format!(
                "The climb plateaued ({} consecutive flat rounds); a new target is a new climb.",
                climb.plateau_k
            ),
        ));
    }
    let version = store::get_version(&mut tx, inst.id, climb.version_id).await?;
    // No round before the plan is signed.
    let plan_gate =
        store::latest_climb_signoff(&mut tx, inst.id, climb.id, CLIMB_PLAN_GATE).await?;
    match plan_gate.as_ref().map(|s| s.status.as_str()) {
        Some("approved") => {}
        Some("pending") | None => {
            return Err(ApiError::Conflict(
                "plan_pending",
                "The climb's plan sign-off has not been decided; approving the goal, the will/won't-change \
                 table and the stop condition is what authorises round 1."
                    .into(),
            ));
        }
        Some(other) => {
            return Err(ApiError::Conflict(
                "plan_rejected",
                format!("The plan's sign-off is {other}; a rejected plan cannot be carried out."),
            ));
        }
    }
    let mut goal = climb_goal(&climb)?;

    // A resume is the same action: the round's run already exists and only its execution is missing.
    if let Some(round_no) = input.round {
        let rounds = store::climb_rounds(&mut tx, inst.id, climb.id).await?;
        let Some(run) = rounds.iter().find(|r| r.round == round_no) else {
            return Err(ApiError::Conflict(
                "round_absent",
                format!("Round {round_no} has not been created."),
            ));
        };
        if store::finished(&run.status) {
            return Err(ApiError::Conflict(
                "round_terminal",
                format!(
                    "Round {round_no} already finished ({}) and cannot be resumed.",
                    run.status
                ),
            ));
        }
        if climb.approve_each_round {
            let gate =
                store::latest_run_signoff(&mut tx, inst.id, run.id, CLIMB_ROUND_GATE).await?;
            match gate.as_ref().map(|s| s.status.as_str()) {
                Some("approved") => {}
                Some("rejected") => {
                    return Err(ApiError::Conflict(
                        "round_rejected",
                        format!("Round {round_no}'s sign-off was rejected."),
                    ));
                }
                _ => {
                    return Err(ApiError::Conflict(
                        "awaiting_approval",
                        format!("Round {round_no}'s sign-off has not been decided."),
                    ));
                }
            }
        }
        let run = run.clone();
        store::execute_run(&mut tx, &ctx, &inst, &version, &run).await?;
        let run = store::get_run(&mut tx, inst.id, run.id).await?;
        let state = store::settle_climb(&mut tx, &climb, &goal, &version).await?;
        store::persist_round_decisions(&mut tx, &state.settled).await?;
        let best = store::best_of(&state.settled, &goal);
        let goal_doc = goal_doc_with_lever(&climb.goal, &goal);
        store::advance_climb(
            &mut tx,
            climb.id,
            &goal_doc,
            climb.current_round.max(round_no),
            best.0,
            best.1,
            "running",
        )
        .await?;
        audit::record(
            &mut tx,
            &j.t.actor(),
            Event::new("eval.climb.round", "eval_climb", climb.id.to_string())
                .job(&j.job_key)
                .detail("instrument", inst.id.to_string())
                .detail("round", round_no)
                .detail("resumed", true),
        )
        .await?;
        tx.commit().await?;
        let settled = state.settled.iter().find(|r| r.round == round_no);
        return Ok((
            StatusCode::CREATED,
            Json(json!({
                "climb_id": climb.id,
                "round": round_no,
                "variant": run.variant,
                "run_id": run.id,
                "status": run.status,
                "queued_jobs": 0,
                "awaiting_approval": null,
                "decision": settled.map(|r| r.decision.as_str()),
                "reason": settled.and_then(|r| match r.decision {
                    Decision::Keep => None,
                    Decision::Revert(reason) => Some(reason.as_str().to_owned()),
                }),
            })),
        ));
    }

    // A round is measured against the instrument's complete baseline run of the climb's version.
    let baseline = store::baseline_run(&mut tx, inst.id).await?;
    let baseline_ok = baseline
        .as_ref()
        .is_some_and(|r| r.version_id == climb.version_id && r.status == "complete");
    if !baseline_ok {
        return Err(ApiError::Conflict(
            "baseline_missing",
            "Round 1 is measured against the `baseline` variant, and this instrument has no complete baseline \
             run on the climb's version. Start one with POST …/runs (variant omitted)."
                .into(),
        ));
    }

    let state = store::settle_climb(&mut tx, &climb, &goal, &version).await?;
    store::persist_round_decisions(&mut tx, &state.settled).await?;
    // The cost staircase moves on kept rounds, derived from the settled rows (never incremented in place).
    if goal.is_cost() {
        let kept = state
            .settled
            .iter()
            .filter(|r| r.decision == Decision::Keep)
            .count();
        while goal.lever < kept {
            goal.advance_lever();
        }
    }
    if let Some((round_no, _, status)) = &state.in_flight {
        return Err(ApiError::Conflict(
            "round_in_flight",
            format!("Round {round_no} is still {status}; a round returns to the caller."),
        ));
    }
    let stopping = store::stopping_of(&climb)?;
    if let Some(reason) = stopping_reached(stopping, climb.current_round, state.flat_streak) {
        if reason == climb::StopReason::Plateau {
            let goal_doc = goal_doc_with_lever(&climb.goal, &goal);
            let best = store::best_of(&state.settled, &goal);
            store::advance_climb(
                &mut tx,
                climb.id,
                &goal_doc,
                climb.current_round,
                best.0,
                best.1,
                "plateaued",
            )
            .await?;
            tx.commit().await?;
        }
        return Err(ApiError::Conflict(
            reason.as_str(),
            format!(
                "The climb's stopping condition is met ({}).",
                reason.as_str()
            ),
        ));
    }

    // ── stall triage ────────────────────────────────────────────────────────────────────────────
    let buckets = match input.buckets.as_ref() {
        Some(value) => {
            Some(BucketReport::parse(value).map_err(|e| bad("invalid_buckets", e.to_string()))?)
        }
        None => None,
    };
    if buckets.is_none() {
        if content_round_refused(state.flat_streak) {
            return Err(ApiError::Conflict(
                "content_round_refused",
                format!(
                    "{} consecutive rounds are flat; a further content round is refused — this round must carry `buckets`.",
                    state.flat_streak
                ),
            ));
        }
        if triage_required(state.flat_streak) {
            return Err(bad(
                "buckets_required",
                format!(
                    "{} consecutive rounds are flat: the failure is the grader, the harness, the artifact's structure or variance — carry `buckets` naming which.",
                    state.flat_streak
                ),
            ));
        }
    }

    // ── the hypothesis ──────────────────────────────────────────────────────────────────────────
    let prediction = match (input.prediction.as_ref(), buckets.as_ref()) {
        (Some(value), None) => {
            Some(Prediction::parse(value).map_err(|e| bad("invalid_prediction", e.to_string()))?)
        }
        (None, Some(_)) => None,
        (Some(_), Some(_)) => {
            return Err(bad(
                "invalid_prediction",
                "A round is a hypothesis or a categorisation, never both.",
            ));
        }
        (None, None) => {
            return Err(bad(
                "prediction_required",
                "A content round carries a pre-registered `prediction`.",
            ));
        }
    };
    if let Some(prediction) = &prediction {
        if prediction.metric != goal.target {
            return Err(bad(
                "one_hypothesis",
                format!(
                    "This round predicts `{}` but the climb's target is `{}`.",
                    prediction.metric, goal.target
                ),
            ));
        }
        if prediction.direction != goal.direction {
            return Err(bad(
                "invalid_prediction",
                "The prediction's direction must be the climb's direction.",
            ));
        }
        if prediction.best_case() < climb.delta {
            return Err(ApiError::Conflict(
                "change_below_floor",
                format!(
                    "The prediction's best case {} is below the climb's band {}.",
                    prediction.best_case(),
                    climb.delta
                ),
            ));
        }
    }

    // ── the cost walk's position ────────────────────────────────────────────────────────────────
    if !goal.lever_allows(input.lever.as_deref()) {
        return Err(bad(
            "lever_order",
            format!(
                "This round must be fought at the `{}` lever; skipping a lever makes the saving unattributable.",
                goal.current_lever().unwrap_or("-")
            ),
        ));
    }

    // ── the guardrails ──────────────────────────────────────────────────────────────────────────
    if let Some(patch) = input.change_patch.as_deref()
        && patch.len() > 262_144
    {
        return Err(ApiError::TooLarge(
            "change_patch_too_large",
            "change_patch must be at most 262144 characters.".into(),
        ));
    }
    if let Some(patch) = input.change_patch.as_deref() {
        for prefix in &climb.off_limits {
            if !prefix.is_empty() && patch.contains(prefix.as_str()) {
                return Err(bad(
                    "off_limits",
                    format!(
                        "The patch touches `{prefix}`, which this climb's plan lists as off-limits."
                    ),
                ));
            }
        }
    }
    if let Some(reference) = input.candidate_ref.as_deref() {
        check_len("candidate_ref", "invalid_candidate_ref", reference, 500)?;
    }

    // ── the round-admission ceiling (distinct from the run's hard execution ceiling) ────────────
    if let Some(ceiling) = climb.cost_ceiling_cents {
        let usage = store::climb_usage(&mut tx, inst.id, climb.id).await?;
        let cost = report::price_usage(&usage, &version.prices);
        if cost.unit == "cents" && cost.total >= ceiling as f64 {
            return Err(ApiError::Conflict(
                "round_admission_ceiling",
                format!(
                    "The round-admission threshold is reached — the climb has spent {:.2} cents against its ceiling of {ceiling}.",
                    cost.total
                ),
            ));
        }
    }

    // ── the analyzer never reads the held-out half ──────────────────────────────────────────────
    let trace_ids = input.analysis_trace_ids.clone().unwrap_or_default();
    if !trace_ids.is_empty() {
        let splits = store::trace_splits(&mut tx, inst.id, &trace_ids).await?;
        if splits.iter().any(|(_, split)| split == "test") {
            return Err(bad(
                "test_transcript_in_round",
                "The analysis cites a held-out transcript: a round whose proposal reads the test split is void."
                    .to_string(),
            ));
        }
    }

    // ── create the round's run ──────────────────────────────────────────────────────────────────
    let round_no = climb.current_round + 1;
    let variant = format!("v{}", store::next_variant_number(&mut tx, inst.id).await?);
    if !variant_ok(&variant) {
        return Err(ApiError::Conflict(
            "variant_exhausted",
            "The instrument has no variant left.".into(),
        ));
    }
    let cases = store::list_cases(&mut tx, inst.id).await?;
    if cases.is_empty() {
        return Err(not_ready(vec!["cases"]));
    }
    let change_md = match (&buckets, input.change_md.clone()) {
        (Some(report), extra) => {
            let mut text = report.to_markdown();
            if let Some(extra) = extra {
                text.push('\n');
                text.push_str(&extra);
            }
            text
        }
        (None, Some(change_md)) if !change_md.trim().is_empty() => change_md,
        (None, _) => {
            return Err(bad(
                "change_md_required",
                "A content round says what changed in `change_md`.",
            ));
        }
    };
    check_len("change_md", "invalid_change_md", &change_md, 16_000)?;
    let summary = json!({
        "climb_id": climb.id,
        "change_md": change_md,
        "target": input.target,
        "prediction": input.prediction,
        "buckets": input.buckets,
        "categorisation": buckets.is_some(),
        "lever": input.lever,
        "analysis_trace_ids": trace_ids,
        "input_digests": input_digests(&cases),
    });
    let environment = json!({
        "subject_kind": inst.subject_kind,
        "model_ref": inst.model_ref,
        "prompt_ref": inst.prompt_ref,
    });
    let noise_floor = noise_floor_for(&cases, climb.reps);
    let new = NewRun {
        instrument_id: inst.id,
        version_id: climb.version_id,
        variant: &variant,
        round: round_no,
        mode: "full",
        reps: climb.reps,
        case_count: cases.len() as i32,
        summary,
        environment,
        instrument_digest: &version.digest,
        noise_floor,
        cost_ceiling_cents: climb.cost_ceiling_cents,
        change_md: Some(&change_md),
        change_patch: input.change_patch.as_deref(),
        candidate_ref: input.candidate_ref.as_deref(),
        created_by: &j.t.caller.sub,
    };
    let (run, created) = store::insert_run(&mut tx, &new).await?;
    if !created {
        return Err(ApiError::Internal(anyhow::anyhow!(
            "a fresh climb variant collided with an existing run"
        )));
    }
    let best = store::best_of(&state.settled, &goal);
    let goal_doc = goal_doc_with_lever(&climb.goal, &goal);
    store::advance_climb(
        &mut tx, climb.id, &goal_doc, round_no, best.0, best.1, "running",
    )
    .await?;
    let mut awaiting_approval: Option<Uuid> = None;
    if climb.approve_each_round {
        let artifact = store::round_digest(
            round_no,
            &variant,
            &change_md,
            input.change_patch.as_deref(),
        );
        let signoff = store::insert_signoff(
            &mut tx,
            &NewSignoff {
                instrument_id: inst.id,
                version_id: Some(climb.version_id),
                climb_id: Some(climb.id),
                run_id: Some(run.id),
                gate: CLIMB_ROUND_GATE,
                artifact_sha256: &artifact,
                requested_by: &j.t.caller.sub,
                note: "",
            },
        )
        .await?;
        awaiting_approval = Some(signoff.id);
    } else {
        store::execute_run(&mut tx, &ctx, &inst, &version, &run).await?;
        let state = store::settle_climb(&mut tx, &climb, &goal, &version).await?;
        store::persist_round_decisions(&mut tx, &state.settled).await?;
        let best = store::best_of(&state.settled, &goal);
        store::advance_climb(
            &mut tx, climb.id, &goal_doc, round_no, best.0, best.1, "running",
        )
        .await?;
    }
    let run = store::get_run(&mut tx, inst.id, run.id).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.climb.round", "eval_climb", climb.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("round", round_no)
            .detail("run", run.id.to_string()),
    )
    .await?;
    tx.commit().await?;
    let decision = if awaiting_approval.is_some() {
        None
    } else {
        run.summary
            .get("decision")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let reason = if awaiting_approval.is_some() {
        None
    } else {
        run.summary
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "climb_id": climb.id,
            "round": round_no,
            "variant": variant,
            "run_id": run.id,
            "status": run.status,
            "queued_jobs": 0,
            "awaiting_approval": awaiting_approval,
            "decision": decision,
            "reason": reason,
        })),
    ))
}

fn goal_doc_with_lever(original: &Value, goal: &Goal) -> Value {
    let mut doc = original.clone();
    if let Some(object) = doc.as_object_mut() {
        object.insert("lever".to_owned(), json!(goal.lever));
    }
    doc
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompareIn {
    a_run_id: Uuid,
    b_run_id: Uuid,
    #[serde(default)]
    metric: Option<String>,
    #[serde(default)]
    threshold: Option<f64>,
}

async fn climb_compare(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, cid)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<CompareIn>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let climb_uuid = id_of(&cid, store::climb_not_found)?;
    let threshold = input.threshold.unwrap_or(0.5);
    if !(0.0..=1.0).contains(&threshold) || !threshold.is_finite() {
        return Err(bad("invalid_threshold", "threshold must be inside 0..=1."));
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let _climb = store::get_climb(&mut tx, inst.id, climb_uuid).await?;
    let a = store::get_run(&mut tx, inst.id, input.a_run_id).await?;
    let b = store::get_run(&mut tx, inst.id, input.b_run_id).await?;
    let a_version = store::get_version(&mut tx, inst.id, a.version_id).await?;
    let b_version = store::get_version(&mut tx, inst.id, b.version_id).await?;
    store::ensure_comparable(
        &store::signature(&a, &a_version),
        &store::signature(&b, &b_version),
    )?;
    let metrics = store::list_metrics(&mut tx, inst.id).await?;
    let quality: Vec<&MetricRow> = metrics.iter().filter(|m| m.role == "quality").collect();
    let metric = match input.metric.clone() {
        Some(metric) => {
            if !metrics.iter().any(|m| m.key == metric) {
                return Err(bad(
                    "unknown_metric",
                    format!("The instrument declares no metric `{metric}`."),
                ));
            }
            metric
        }
        None => match quality.as_slice() {
            [only] => only.key.clone(),
            [] => {
                return Err(ApiError::Conflict(
                    "no_metric",
                    "The instrument declares no quality metric to compare.".into(),
                ));
            }
            many => {
                let keys: Vec<&str> = many.iter().map(|m| m.key.as_str()).collect();
                return Err(ApiError::Conflict(
                    "metric_ambiguous",
                    format!(
                        "The instrument declares {} quality metrics ({}); name the one to compare.",
                        keys.len(),
                        keys.join(", ")
                    ),
                ));
            }
        },
    };
    let a_scores = store::case_scores(&mut tx, a.id, &metric).await?;
    let b_scores = store::case_scores(&mut tx, b.id, &metric).await?;
    let mut a_map = std::collections::BTreeMap::new();
    let mut b_map = std::collections::BTreeMap::new();
    for (case, score) in &a_scores {
        a_map.insert(case.to_string(), resolved(*score, threshold));
    }
    for (case, score) in &b_scores {
        b_map.insert(case.to_string(), resolved(*score, threshold));
    }
    let mcnemar = pair_maps(&a_map, &b_map);
    let mut differences = Vec::new();
    for (case, a_score) in &a_scores {
        if let Some(b_score) = b_scores.get(case) {
            differences.push(b_score - a_score);
        }
    }
    let (delta, ci_low, ci_high) = paired_delta_ci(&differences, Z_95);
    let significant = mcnemar.p_value < 0.05 && delta > 0.0;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.climb.compare", "eval_instrument", inst.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("a_run", a.id.to_string())
            .detail("b_run", b.id.to_string()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "comparable": true,
        "metric": metric,
        "threshold": threshold,
        "both": mcnemar.counts.both,
        "neither": mcnemar.counts.neither,
        "a_only": mcnemar.counts.a_only,
        "b_only": mcnemar.counts.b_only,
        "discordant": mcnemar.counts.a_only + mcnemar.counts.b_only,
        "missing_in_one": mcnemar.counts.missing_in_one,
        "p_value": mcnemar.p_value,
        "identical": mcnemar.identical,
        "delta": delta,
        "ci_low": ci_low,
        "ci_high": ci_high,
        "significant": significant,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopIn {
    #[serde(default)]
    reason: Option<String>,
}

async fn climb_stop(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, cid)): ApiPath<(String, String, String)>,
    ApiJson(input): ApiJson<StopIn>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let climb_uuid = id_of(&cid, store::climb_not_found)?;
    let reason = input
        .reason
        .unwrap_or_else(|| "manual".to_owned())
        .trim()
        .to_owned();
    check_len("reason", "invalid_reason", &reason, 1000)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let climb = store::lock_climb(&mut tx, inst.id, climb_uuid).await?;
    if climb.status == "stopped" {
        return Err(ApiError::Conflict(
            "climb_stopped",
            "The climb is already stopped.".into(),
        ));
    }
    let version = store::get_version(&mut tx, inst.id, climb.version_id).await?;
    let goal = climb_goal(&climb)?;
    let state = store::settle_climb(&mut tx, &climb, &goal, &version).await?;
    store::persist_round_decisions(&mut tx, &state.settled).await?;
    let best = store::best_of(&state.settled, &goal);
    let unit = if version.prices.as_object().is_some_and(|m| !m.is_empty()) {
        "cents"
    } else {
        "tokens"
    };
    let narrative = store::climb_narrative(&climb, &goal, &state, best, &reason, unit);
    let goal_doc = goal_doc_with_lever(&climb.goal, &goal);
    store::advance_climb(
        &mut tx,
        climb.id,
        &goal_doc,
        climb.current_round,
        best.0,
        best.1,
        "stopped",
    )
    .await?;
    let stopped = store::stop_climb(&mut tx, climb.id, "stopped", &narrative).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.climb.stop", "eval_climb", climb.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("climb", climb.id.to_string()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(stopped.view()))
}

/// The per-case input digests stored on a run's summary so a regrade can prove the input did not change.
fn input_digests(cases: &[CaseRow]) -> Value {
    let mut map = serde_json::Map::new();
    for case in cases {
        map.insert(case.id.to_string(), json!(json_sha256(&case.input)));
    }
    Value::Object(map)
}

// ── human scoring, export and audits ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HumanIn {
    score: f64,
    #[serde(default)]
    metric: Option<String>,
}

/// `POST …/runs/{run_id}/results/{case_id}/{rep}/human` — a person scores a `pending_label` result for one human
/// metric of the instrument, into the slot's grade map. The slot stays `pending_label` until every human metric has a
/// score, then becomes `ok` (the report then counts it); a slot that is not `pending_label` is 409
/// `not_pending_label`. `human_score` holds the completing score (0315 keeps it NULL on a pending slot).
async fn set_human_score(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, run_id, case_id, rep)): ApiPath<(String, String, String, String, String)>,
    ApiJson(input): ApiJson<HumanIn>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let run_uuid = id_of(&run_id, store::run_not_found)?;
    let case_uuid = id_of(&case_id, store::case_not_found)?;
    let rep_no: i32 = rep
        .parse()
        .map_err(|_| ApiError::Missing("not_found", "No result for that slot.".into()))?;
    if !input.score.is_finite() || !(0.0..=1.0).contains(&input.score) {
        return Err(bad(
            "invalid_score",
            "score must be a number between 0 and 1.",
        ));
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let case = store::get_case(&mut tx, inst.id, case_uuid).await?;
    let run = store::get_run(&mut tx, inst.id, run_uuid).await?;
    let metrics = store::list_metrics(&mut tx, inst.id).await?;
    let humans: Vec<&MetricRow> = metrics
        .iter()
        .filter(|m| m.grader_kind == "human")
        .collect();
    if humans.is_empty() {
        return Err(ApiError::Conflict(
            "no_human_metric",
            "This instrument has no human metric to score.".into(),
        ));
    }
    let metric = match input.metric.as_deref() {
        Some(key) => humans
            .iter()
            .find(|m| m.key == key)
            .copied()
            .ok_or_else(|| {
                bad(
                    "unknown_metric",
                    "metric must name a human metric of this instrument.",
                )
            })?,
        None if humans.len() == 1 => humans[0],
        None => {
            return Err(bad(
                "metric_required",
                "This instrument has more than one human metric; name the metric to score.",
            ));
        }
    };
    let row: Option<(String, Value, Value)> = sqlx::query_as(
        "SELECT status, grade, explanation FROM eval_case_result \
         WHERE run_id = $1 AND case_id = $2 AND rep = $3 FOR UPDATE",
    )
    .bind(run.id)
    .bind(case.id)
    .bind(rep_no)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, grade, explanation)) = row else {
        return Err(ApiError::Missing(
            "result_not_found",
            "No result row for that case and rep.".into(),
        ));
    };
    if status != "pending_label" {
        return Err(ApiError::Conflict(
            "not_pending_label",
            format!(
                "Only a pending_label result can be scored by a person; this slot is {status}."
            ),
        ));
    }
    let mut grade_map = grade.as_object().cloned().unwrap_or_default();
    grade_map.insert(metric.key.clone(), json!(input.score));
    let mut expl_map = explanation.as_object().cloned().unwrap_or_default();
    expl_map.insert(
        metric.key.clone(),
        json!({"human": true, "by": j.t.caller.sub}),
    );
    let all_scored = humans.iter().all(|m| grade_map.contains_key(&m.key));
    let status = if all_scored { "ok" } else { "pending_label" };
    let grade = Value::Object(grade_map);
    let explanation = Value::Object(expl_map);
    sqlx::query(
        "UPDATE eval_case_result SET status = $1, grade = $2, explanation = $3, human_score = $4 \
         WHERE run_id = $5 AND case_id = $6 AND rep = $7 AND status = 'pending_label'",
    )
    .bind(status)
    .bind(&grade)
    .bind(&explanation)
    .bind(all_scored.then_some(input.score))
    .bind(run.id)
    .bind(case.id)
    .bind(rep_no)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "eval.result.human",
            "eval_case_result",
            format!("{}:{}", run.id, case.id),
        )
        .job(&j.job_key)
        .detail("instrument", inst.id.to_string())
        .detail("run", run.id.to_string())
        .detail("metric", metric.key.clone())
        .detail("score", input.score),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "run_id": run.id,
        "case_id": case.id,
        "rep": rep_no,
        "status": status,
        "metric": metric.key,
        "human_score": input.score,
        "grade": grade,
        "explanation": explanation,
    })))
}

/// `GET …/runs/{run_id}/export` — the run, its results and traces as JSONL (`application/x-ndjson`). The
/// write-only answer key is never exported; a non-approver's export omits held-out (`test`-split) results and
/// traces and says how many it hid.
async fn export_run(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, run_id)): ApiPath<(String, String, String)>,
) -> ApiResult<Response> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let run_uuid = id_of(&run_id, store::run_not_found)?;
    let can_approve = j.t.effective.has(Role::JobDesigner);
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let run = store::get_run(&mut tx, inst.id, run_uuid).await?;
    let cases = store::list_cases(&mut tx, inst.id).await?;
    let results = store::results_of(&mut tx, run.id).await?;
    let traces: Vec<store::TraceRow> = sqlx::query_as(
        "SELECT id, run_id, case_id, rep, turns, raw_output, sha256, bytes, created_at \
         FROM eval_trace WHERE run_id = $1 ORDER BY case_id, rep",
    )
    .bind(run.id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let case_map: std::collections::HashMap<Uuid, &CaseRow> =
        cases.iter().map(|c| (c.id, c)).collect();
    let mut hidden = 0_i64;
    let mut lines: Vec<String> = Vec::new();
    for row in &results {
        let Some(case) = case_map.get(&row.case_id) else {
            continue;
        };
        if case.split == "test" && !can_approve {
            hidden += 1;
            continue;
        }
        lines.push(
            json!({
                "type": "result",
                "case_id": row.case_id,
                "rep": row.rep,
                "split": case.split,
                "tags": case.tags,
                "input": case.input,
                "status": row.status,
                "grade": row.grade,
                "explanation": row.explanation,
                "served_model": row.served_model,
                "usage": row.usage,
                "latency_ms": row.latency_ms,
                "judge_usage": row.judge_usage,
                "judge_model": row.judge_model,
                "human_score": row.human_score,
            })
            .to_string(),
        );
    }
    for trace in &traces {
        let Some(case) = case_map.get(&trace.case_id) else {
            continue;
        };
        if case.split == "test" && !can_approve {
            continue;
        }
        lines.push(
            json!({
                "type": "trace",
                "case_id": trace.case_id,
                "rep": trace.rep,
                "turns": trace.turns,
                "raw_output": trace.raw_output,
                "sha256": trace.sha256,
                "bytes": trace.bytes,
            })
            .to_string(),
        );
    }
    let mut all = vec![
        json!({
            "type": "export",
            "format": "eval-run-export-v1",
            "held_out_hidden": hidden,
            "run": run.view(),
        })
        .to_string(),
    ];
    all.extend(lines);
    let body = format!("{}\n", all.join("\n"));
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/x-ndjson; charset=utf-8".to_owned(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"eval-run-{}.jsonl\"", run.id),
            ),
        ],
        body,
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditIn {
    #[serde(default)]
    version_id: Option<Uuid>,
}

/// `POST …/audits` — run the mechanical checklist and grader controls against the version and record the audit
/// and its findings. The audit never edits the instrument.
async fn start_audit(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
    ApiJson(input): ApiJson<AuditIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let version = store::resolve_version(&mut tx, &inst, input.version_id).await?;
    let (audit_row, findings) =
        super::audit::start(&mut tx, &inst, &version, &j.t.caller.sub).await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new("eval.audit.start", "eval_audit", audit_row.id.to_string())
            .job(&j.job_key)
            .detail("instrument", inst.id.to_string())
            .detail("version", version.id.to_string())
            .detail("findings", findings.len() as i64),
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({"audit": audit_row, "findings": findings})),
    ))
}

/// `GET …/audits` — the instrument's audits, newest first.
async fn list_audits(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id)): ApiPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let audits = super::audit::list_audits(&mut tx, inst.id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "items": audits })))
}

/// `GET …/audits/{aid}` — one audit and its findings.
async fn get_audit(
    JobMember(j): JobMember,
    State(st): State<AppState>,
    ApiPath((_job, id, aid)): ApiPath<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let audit_id = id_of(&aid, super::audit::audit_not_found)?;
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let audit = super::audit::get_audit(&mut tx, inst.id, audit_id).await?;
    let findings = super::audit::findings_of(&mut tx, audit.id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "audit": audit, "findings": findings })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingDecideIn {
    decision: String,
    #[serde(default)]
    note: Option<String>,
}

/// `POST …/audits/{aid}/findings/{fid}/decide` — a person accepts or dismisses one open finding.
async fn decide_finding(
    JobRequires(j, _): JobRequires<role::JobDesigner>,
    State(st): State<AppState>,
    ApiPath((_job, id, aid, fid)): ApiPath<(String, String, String, String)>,
    ApiJson(input): ApiJson<FindingDecideIn>,
) -> ApiResult<Json<Value>> {
    let instrument_id = id_of(&id, store::instrument_not_found)?;
    let audit_id = id_of(&aid, super::audit::audit_not_found)?;
    let finding_id = id_of(&fid, super::audit::finding_not_found)?;
    if !matches!(input.decision.as_str(), "accepted" | "dismissed") {
        return Err(bad(
            "invalid_decision",
            "decision must be accepted or dismissed.",
        ));
    }
    let note = input
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if let Some(n) = note {
        check_len("note", "invalid_note", n, 4000)?;
    }
    let mut tx = j.begin(&st.db).await?;
    let inst = store::get_instrument(&mut tx, instrument_id).await?;
    let _audit = super::audit::get_audit(&mut tx, inst.id, audit_id).await?;
    let row = super::audit::decide_finding(
        &mut tx,
        audit_id,
        finding_id,
        &input.decision,
        note,
        &j.t.caller.sub,
    )
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "eval.audit.finding.decide",
            "eval_audit_finding",
            row.id.to_string(),
        )
        .job(&j.job_key)
        .detail("audit", audit_id.to_string())
        .detail("decision", row.decision.clone()),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"finding": row})))
}

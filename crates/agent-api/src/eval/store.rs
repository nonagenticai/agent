//! The evaluation platform's SQL data plane and the inline run/regrade execution engine.
//!
//! Every function runs on a connection already scoped to the tenant and job (`JobCtx::begin` sets
//! `app.current_tenant` + `app.current_job`; the RESTRICTIVE `job_scope` policy and `tenant_isolation` policy on
//! every table enforce them). No function here writes a derived value: the report is built in [`super::report`]
//! from the rows, the digest in [`super::instrument_digest`] from the rows, and spend from `usage_event`.
//!
//! **The subject path is one function**: [`execute_slot`]. It executes the deterministic `scripted` subject
//! (output from `case.input.subject_output` or the input message; deterministic failures through `subject_error` /
//! `fail_attempts` for testing resume and failure accounting), an isolated test turn (`chat_turn`, through B4's
//! probe turn) and a gate-engine replay (`gate_point`). Other subject kinds are refused at run start
//! (`422 subject_not_wired`).

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::climb::{
    self, Decision, Goal, HoldReading, Movement, PriorPattern, RoundOutcome, RunSignature,
    Stopping, comparable,
};
use super::grade;
use super::judge::{self, JudgeRequest};
use super::report::{
    self, AttemptRow, CaseMeta, MetricDef, Report, ReportRun, ResultRow, UsageRow,
};
use super::split::{self, SplitAssignment, SplitCase};
use super::{
    DigestCase, DigestMetric, InstrumentDigest, SIGNAL_GATES, WIRED_SUBJECT_KINDS,
    instrument_digest, json_sha256, sha256_hex,
};
use crate::design::{DesignOf, Env, JobRef, case_design};
use crate::error::{ApiError, ApiResult};
use crate::job_design::gates::engine::{self, EvalInput, UsageBy};
use crate::job_design::types::{EffGateQuestion, GateDecision, GatePoint};
use crate::providers::llm::{self, Use};
use crate::state::AppState;
use crate::tenancy::TenantCtx;
use crate::turn::probe::{self, ProbeOpts};

/// The per-attempt budget of a `chat_turn` case's isolated probe turn (the draft-validation probe budget).
const CHAT_TURN_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// The largest `eval_trace.raw_output` stored (0315 CHECK: 1 MiB).
pub const MAX_TRACE_BYTES: usize = 1_048_576;
/// The most cases a single import may copy.
pub const MAX_IMPORT_CASES: usize = 200;

// ── errors ───────────────────────────────────────────────────────────────────────────────────────

/// 404 `eval_not_found`.
pub fn instrument_not_found() -> ApiError {
    ApiError::Missing(
        "eval_not_found",
        "No eval instrument with that id in this job.".into(),
    )
}

/// 404 `eval_case_not_found`.
pub fn case_not_found() -> ApiError {
    ApiError::Missing(
        "eval_case_not_found",
        "No eval case with that id in this instrument.".into(),
    )
}

/// 404 `eval_metric_not_found`.
pub fn metric_not_found() -> ApiError {
    ApiError::Missing(
        "eval_metric_not_found",
        "No eval metric with that key in this instrument.".into(),
    )
}

/// 404 `eval_version_not_found`.
pub fn version_not_found() -> ApiError {
    ApiError::Missing(
        "eval_version_not_found",
        "No eval version with that id in this instrument.".into(),
    )
}

/// 404 `eval_run_not_found`.
pub fn run_not_found() -> ApiError {
    ApiError::Missing(
        "eval_run_not_found",
        "No eval run with that id in this instrument.".into(),
    )
}

/// 404 `eval_signoff_not_found`.
pub fn signoff_not_found() -> ApiError {
    ApiError::Missing(
        "eval_signoff_not_found",
        "No eval sign-off with that id in this instrument.".into(),
    )
}

/// 404 `eval_climb_not_found`.
pub fn climb_not_found() -> ApiError {
    ApiError::Missing(
        "eval_climb_not_found",
        "No eval climb with that id in this instrument.".into(),
    )
}

/// A unique-constraint refusal (SQLSTATE 23505).
pub fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some("23505"))
}

// ── rows ─────────────────────────────────────────────────────────────────────────────────────────

/// One `eval_instrument` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct InstrumentRow {
    pub id: Uuid,
    pub job_id: Uuid,
    pub name: String,
    pub purpose: String,
    pub subject_kind: String,
    pub entry_point: String,
    pub model_ref: String,
    pub prompt_ref: String,
    pub inputs_schema: Value,
    pub status: String,
    pub current_version_id: Option<Uuid>,
    pub split_sha256: Option<String>,
    pub split_locked_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl InstrumentRow {
    /// The API view (never carries anything write-only — the instrument has none).
    pub fn view(&self) -> Value {
        json!({
            "id": self.id,
            "job_id": self.job_id,
            "name": self.name,
            "purpose": self.purpose,
            "subject_kind": self.subject_kind,
            "entry_point": self.entry_point,
            "model_ref": self.model_ref,
            "prompt_ref": self.prompt_ref,
            "inputs_schema": self.inputs_schema,
            "status": self.status,
            "current_version_id": self.current_version_id,
            "split_sha256": self.split_sha256,
            "split_locked_at": self.split_locked_at,
            "created_by": self.created_by,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

const INSTRUMENT_COLUMNS: &str = "id, job_id, name, purpose, subject_kind, entry_point, model_ref, prompt_ref, \
     inputs_schema, status, current_version_id, split_sha256, split_locked_at, created_by, created_at, updated_at";

/// One `eval_case` row **including the write-only answer key**. Never serialised: every API response uses
/// [`CaseRow::view`], which has no field for `expected`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct CaseRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub ordinal: i32,
    pub input: Value,
    pub expected: Option<Value>,
    pub tags: Vec<String>,
    pub source: String,
    pub gold_provenance: String,
    pub split: String,
    pub meta: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The API view of a case: `expected` is structurally absent (only its presence is reported).
#[derive(Clone, Debug, Serialize)]
pub struct CaseView {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub ordinal: i32,
    pub input: Value,
    pub tags: Vec<String>,
    pub source: String,
    pub gold_provenance: String,
    pub split: String,
    pub meta: Value,
    /// Whether an answer key is stored (its value is write-only and never returned).
    pub expected_present: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl CaseRow {
    /// The API view. Must never gain an `expected` field.
    pub fn view(&self) -> CaseView {
        CaseView {
            id: self.id,
            instrument_id: self.instrument_id,
            ordinal: self.ordinal,
            input: self.input.clone(),
            tags: self.tags.clone(),
            source: self.source.clone(),
            gold_provenance: self.gold_provenance.clone(),
            split: self.split.clone(),
            meta: self.meta.clone(),
            expected_present: self.expected.is_some(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

const CASE_COLUMNS: &str = "id, instrument_id, ordinal, input, expected, tags, source, gold_provenance, split, \
     meta, created_at, updated_at";

/// One `eval_metric` row.
#[derive(Clone, Debug, sqlx::FromRow, Serialize)]
pub struct MetricRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub key: String,
    pub role: String,
    pub kind: String,
    pub better: String,
    pub label: String,
    pub unit: Option<String>,
    pub grader_kind: String,
    pub grader: Value,
    pub rubric: Option<String>,
    pub ordinal: i32,
}

const METRIC_COLUMNS: &str =
    "id, instrument_id, key, role, kind, better, label, unit, grader_kind, grader, rubric, ordinal";

/// One `eval_version` row (immutable once written).
#[derive(Clone, Debug, sqlx::FromRow, Serialize)]
pub struct VersionRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub ordinal: i32,
    pub digest: String,
    pub split_sha256: Option<String>,
    pub split_locked_at: Option<DateTime<Utc>>,
    pub prices: Value,
    pub environment_pins: Value,
    pub note: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

const VERSION_COLUMNS: &str = "id, instrument_id, ordinal, digest, split_sha256, split_locked_at, prices, \
     environment_pins, note, created_by, created_at";

/// One `eval_run` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct RunRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub variant: String,
    pub round: i32,
    pub mode: String,
    pub reps: i32,
    pub case_count: i32,
    pub status: String,
    pub change_md: Option<String>,
    pub change_patch: Option<String>,
    pub candidate_ref: Option<String>,
    pub summary: Value,
    pub narrative_md: Option<String>,
    pub environment: Value,
    pub instrument_digest: Option<String>,
    pub noise_floor: Option<f64>,
    pub cost_ceiling_cents: Option<i32>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

const RUN_COLUMNS: &str = "id, instrument_id, version_id, variant, round, mode, reps, case_count, status, \
     change_md, change_patch, candidate_ref, summary, narrative_md, environment, instrument_digest, noise_floor, \
     cost_ceiling_cents, created_by, created_at, started_at, finished_at, updated_at";

impl RunRow {
    /// The API view.
    pub fn view(&self) -> Value {
        json!({
            "id": self.id,
            "instrument_id": self.instrument_id,
            "version_id": self.version_id,
            "variant": self.variant,
            "round": self.round,
            "mode": self.mode,
            "reps": self.reps,
            "case_count": self.case_count,
            "status": self.status,
            "change_md": self.change_md,
            "change_patch": self.change_patch,
            "candidate_ref": self.candidate_ref,
            "summary": self.summary,
            "narrative_md": self.narrative_md,
            "environment": self.environment,
            "instrument_digest": self.instrument_digest,
            "noise_floor": self.noise_floor,
            "cost_ceiling_cents": self.cost_ceiling_cents,
            "created_by": self.created_by,
            "created_at": self.created_at,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "updated_at": self.updated_at,
        })
    }
}

/// One `eval_case_result` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ResultDbRow {
    pub id: Uuid,
    pub case_id: Uuid,
    pub rep: i32,
    pub status: String,
    pub grade: Value,
    pub explanation: Value,
    pub served_model: String,
    pub usage: Value,
    pub latency_ms: i32,
    pub operation_call_ids: Vec<String>,
    pub gate_evaluation_ids: Vec<i64>,
    pub judge_usage: Option<Value>,
    pub judge_model: Option<String>,
    pub human_score: Option<f64>,
    pub created_at: DateTime<Utc>,
}

const RESULT_COLUMNS: &str = "id, case_id, rep, status, grade, explanation, served_model, usage, latency_ms, \
     operation_call_ids, gate_evaluation_ids, judge_usage, judge_model, human_score, created_at";

/// One `eval_attempt_error` row (append-only).
#[derive(Clone, Debug, sqlx::FromRow, Serialize)]
pub struct AttemptDbRow {
    pub id: Uuid,
    pub case_id: Uuid,
    pub rep: i32,
    pub attempt: i32,
    pub failure_class: String,
    pub message: String,
    pub usage: Option<Value>,
    pub created_at: DateTime<Utc>,
}

/// One `eval_trace` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct TraceRow {
    pub id: Uuid,
    pub run_id: Uuid,
    pub case_id: Uuid,
    pub rep: i32,
    pub turns: Value,
    pub raw_output: String,
    pub sha256: String,
    pub bytes: i32,
    pub created_at: DateTime<Utc>,
}

/// One `eval_signoff` row.
#[derive(Clone, Debug, sqlx::FromRow, Serialize)]
pub struct SignoffRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub version_id: Option<Uuid>,
    pub climb_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub gate: String,
    pub status: String,
    pub artifact_sha256: String,
    pub requested_by: String,
    pub requested_at: DateTime<Utc>,
    pub note: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decision_note: Option<String>,
}

const SIGNOFF_COLUMNS: &str = "id, instrument_id, version_id, climb_id, run_id, gate, status, artifact_sha256, \
     requested_by, requested_at, note, decided_by, decided_at, decision_note";

/// One `eval_climb` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ClimbRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub goal: Value,
    pub direction: String,
    pub reps: i32,
    pub stopping: String,
    pub plateau_k: i32,
    pub max_rounds: Option<i32>,
    pub delta: f64,
    pub off_limits: Vec<String>,
    pub approve_each_round: bool,
    pub cost_ceiling_cents: Option<i32>,
    pub current_round: i32,
    pub best_round: Option<i32>,
    pub best_test_score: Option<f64>,
    pub status: String,
    pub narrative_md: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const CLIMB_COLUMNS: &str = "id, instrument_id, version_id, goal, direction, reps, stopping, plateau_k, max_rounds, \
     delta, off_limits, approve_each_round, cost_ceiling_cents, current_round, best_round, best_test_score, status, \
     narrative_md, created_by, created_at, updated_at";

impl ClimbRow {
    /// The API view (round summaries attached by the route).
    pub fn view(&self) -> Value {
        json!({
            "id": self.id,
            "instrument_id": self.instrument_id,
            "version_id": self.version_id,
            "goal": self.goal,
            "direction": self.direction,
            "reps": self.reps,
            "stopping": self.stopping,
            "plateau_k": self.plateau_k,
            "max_rounds": self.max_rounds,
            "delta": self.delta,
            "off_limits": self.off_limits,
            "approve_each_round": self.approve_each_round,
            "cost_ceiling_cents": self.cost_ceiling_cents,
            "current_round": self.current_round,
            "best_round": self.best_round,
            "best_test_score": self.best_test_score,
            "status": self.status,
            "narrative_md": self.narrative_md,
            "created_by": self.created_by,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

// ── instruments ──────────────────────────────────────────────────────────────────────────────────

/// Create an instrument. **Caller**: the route validated the vocabulary and length bounds.
pub struct NewInstrument<'a> {
    pub name: &'a str,
    pub purpose: &'a str,
    pub subject_kind: &'a str,
    pub entry_point: &'a str,
    pub model_ref: &'a str,
    pub prompt_ref: &'a str,
    pub inputs_schema: &'a Value,
    pub created_by: &'a str,
}

pub async fn insert_instrument(
    c: &mut PgConnection,
    new: &NewInstrument<'_>,
) -> ApiResult<InstrumentRow> {
    let res = sqlx::query_as::<_, InstrumentRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_instrument (name, purpose, subject_kind, entry_point, model_ref, prompt_ref, inputs_schema, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {INSTRUMENT_COLUMNS}"
    )))
    .bind(new.name)
    .bind(new.purpose)
    .bind(new.subject_kind)
    .bind(new.entry_point)
    .bind(new.model_ref)
    .bind(new.prompt_ref)
    .bind(new.inputs_schema)
    .bind(new.created_by)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "eval_exists",
            "An eval instrument with that name already exists in this job.".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Read one instrument of the current job, or 404 `eval_not_found`.
pub async fn get_instrument(c: &mut PgConnection, id: Uuid) -> ApiResult<InstrumentRow> {
    sqlx::query_as::<_, InstrumentRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {INSTRUMENT_COLUMNS} FROM eval_instrument WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(instrument_not_found)
}

/// Every instrument of the current job, oldest first.
pub async fn list_instruments(c: &mut PgConnection) -> ApiResult<Vec<InstrumentRow>> {
    Ok(
        sqlx::query_as::<_, InstrumentRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {INSTRUMENT_COLUMNS} FROM eval_instrument ORDER BY created_at, id"
        )))
        .fetch_all(&mut *c)
        .await?,
    )
}

/// Save the mutable instrument columns (`name`, `purpose`, `status`, `entry_point`, `model_ref`, `prompt_ref`,
/// `inputs_schema`).
pub async fn save_instrument(
    c: &mut PgConnection,
    row: &InstrumentRow,
) -> ApiResult<InstrumentRow> {
    let res = sqlx::query_as::<_, InstrumentRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE eval_instrument SET name = $2, purpose = $3, status = $4, entry_point = $5, model_ref = $6, \
                prompt_ref = $7, inputs_schema = $8, updated_at = now() WHERE id = $1 RETURNING {INSTRUMENT_COLUMNS}"
    )))
    .bind(row.id)
    .bind(&row.name)
    .bind(&row.purpose)
    .bind(&row.status)
    .bind(&row.entry_point)
    .bind(&row.model_ref)
    .bind(&row.prompt_ref)
    .bind(&row.inputs_schema)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "eval_exists",
            "An eval instrument with that name already exists in this job.".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

// ── cases ────────────────────────────────────────────────────────────────────────────────────────

/// Every case of an instrument, ordered by ordinal, id (includes the write-only key; internal use only).
pub async fn list_cases(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Vec<CaseRow>> {
    Ok(sqlx::query_as::<_, CaseRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {CASE_COLUMNS} FROM eval_case WHERE instrument_id = $1 ORDER BY ordinal, id"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// Read one case of an instrument, or 404 `eval_case_not_found`.
pub async fn get_case(
    c: &mut PgConnection,
    instrument_id: Uuid,
    case_id: Uuid,
) -> ApiResult<CaseRow> {
    sqlx::query_as::<_, CaseRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {CASE_COLUMNS} FROM eval_case WHERE instrument_id = $1 AND id = $2"
    )))
    .bind(instrument_id)
    .bind(case_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(case_not_found)
}

/// What a case insert carries.
#[derive(Clone, Debug)]
pub struct NewCase {
    pub ordinal: Option<i32>,
    pub input: Value,
    pub expected: Option<Value>,
    pub tags: Vec<String>,
    pub source: String,
    pub gold_provenance: String,
    pub meta: Value,
}

/// Insert one case; absent ordinal appends at `max(ordinal) + 1` (0 for the first).
pub async fn insert_case(
    c: &mut PgConnection,
    instrument_id: Uuid,
    new: &NewCase,
) -> ApiResult<CaseRow> {
    let ordinal = match new.ordinal {
        Some(ordinal) => ordinal,
        None => {
            sqlx::query_scalar::<_, i32>(
                "SELECT COALESCE(max(ordinal), -1) + 1 FROM eval_case WHERE instrument_id = $1",
            )
            .bind(instrument_id)
            .fetch_one(&mut *c)
            .await?
        }
    };
    let res = sqlx::query_as::<_, CaseRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_case (instrument_id, ordinal, input, expected, tags, source, gold_provenance, meta) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {CASE_COLUMNS}"
    )))
    .bind(instrument_id)
    .bind(ordinal)
    .bind(&new.input)
    .bind(&new.expected)
    .bind(&new.tags)
    .bind(&new.source)
    .bind(&new.gold_provenance)
    .bind(&new.meta)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "ordinal_taken",
            "Another case of this instrument already has that ordinal.".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Save every mutable case column (after the route merged a PATCH).
pub async fn save_case(c: &mut PgConnection, row: &CaseRow) -> ApiResult<CaseRow> {
    let res = sqlx::query_as::<_, CaseRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE eval_case SET ordinal = $2, input = $3, expected = $4, tags = $5, source = $6, \
                gold_provenance = $7, meta = $8, updated_at = now() WHERE id = $1 AND instrument_id = $9 \
         RETURNING {CASE_COLUMNS}"
    )))
    .bind(row.id)
    .bind(row.ordinal)
    .bind(&row.input)
    .bind(&row.expected)
    .bind(&row.tags)
    .bind(&row.source)
    .bind(&row.gold_provenance)
    .bind(&row.meta)
    .bind(row.instrument_id)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "ordinal_taken",
            "Another case of this instrument already has that ordinal.".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Delete one case of an instrument.
pub async fn delete_case(
    c: &mut PgConnection,
    instrument_id: Uuid,
    case_id: Uuid,
) -> ApiResult<()> {
    let done = sqlx::query("DELETE FROM eval_case WHERE instrument_id = $1 AND id = $2")
        .bind(instrument_id)
        .bind(case_id)
        .execute(&mut *c)
        .await?;
    if done.rows_affected() == 0 {
        return Err(case_not_found());
    }
    Ok(())
}

// ── metrics ──────────────────────────────────────────────────────────────────────────────────────

/// Every metric of an instrument, in ordinal order.
pub async fn list_metrics(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Vec<MetricRow>> {
    Ok(sqlx::query_as::<_, MetricRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {METRIC_COLUMNS} FROM eval_metric WHERE instrument_id = $1 ORDER BY ordinal, key"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// Read one metric by key, or 404 `eval_metric_not_found`.
pub async fn get_metric(
    c: &mut PgConnection,
    instrument_id: Uuid,
    key: &str,
) -> ApiResult<MetricRow> {
    sqlx::query_as::<_, MetricRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {METRIC_COLUMNS} FROM eval_metric WHERE instrument_id = $1 AND key = $2"
    )))
    .bind(instrument_id)
    .bind(key)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(metric_not_found)
}

/// Insert one metric.
pub async fn insert_metric(
    c: &mut PgConnection,
    instrument_id: Uuid,
    row: &MetricRow,
) -> ApiResult<MetricRow> {
    let res = sqlx::query_as::<_, MetricRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_metric (instrument_id, key, role, kind, better, label, unit, grader_kind, grader, rubric, ordinal) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING {METRIC_COLUMNS}"
    )))
    .bind(instrument_id)
    .bind(&row.key)
    .bind(&row.role)
    .bind(&row.kind)
    .bind(&row.better)
    .bind(&row.label)
    .bind(&row.unit)
    .bind(&row.grader_kind)
    .bind(&row.grader)
    .bind(&row.rubric)
    .bind(row.ordinal)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "metric_exists",
            "This instrument already has a metric with that key.".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Save every mutable metric column (the key is identity and does not change).
pub async fn save_metric(c: &mut PgConnection, row: &MetricRow) -> ApiResult<MetricRow> {
    let res = sqlx::query_as::<_, MetricRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE eval_metric SET role = $2, kind = $3, better = $4, label = $5, unit = $6, grader_kind = $7, \
                grader = $8, rubric = $9, ordinal = $10, updated_at = now() WHERE id = $1 RETURNING {METRIC_COLUMNS}"
    )))
    .bind(row.id)
    .bind(&row.role)
    .bind(&row.kind)
    .bind(&row.better)
    .bind(&row.label)
    .bind(&row.unit)
    .bind(&row.grader_kind)
    .bind(&row.grader)
    .bind(&row.rubric)
    .bind(row.ordinal)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "metric_exists",
            "This instrument already has a metric with that key.".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Delete one metric by key.
pub async fn delete_metric(c: &mut PgConnection, instrument_id: Uuid, key: &str) -> ApiResult<()> {
    let done = sqlx::query("DELETE FROM eval_metric WHERE instrument_id = $1 AND key = $2")
        .bind(instrument_id)
        .bind(key)
        .execute(&mut *c)
        .await?;
    if done.rows_affected() == 0 {
        return Err(metric_not_found());
    }
    Ok(())
}

// ── versions, digest and split ───────────────────────────────────────────────────────────────────

/// Every version of an instrument, newest ordinal first.
pub async fn list_versions(
    c: &mut PgConnection,
    instrument_id: Uuid,
) -> ApiResult<Vec<VersionRow>> {
    Ok(sqlx::query_as::<_, VersionRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {VERSION_COLUMNS} FROM eval_version WHERE instrument_id = $1 ORDER BY ordinal DESC"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// Read one version of an instrument, or 404 `eval_version_not_found`.
pub async fn get_version(
    c: &mut PgConnection,
    instrument_id: Uuid,
    version_id: Uuid,
) -> ApiResult<VersionRow> {
    sqlx::query_as::<_, VersionRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {VERSION_COLUMNS} FROM eval_version WHERE instrument_id = $1 AND id = $2"
    )))
    .bind(instrument_id)
    .bind(version_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(version_not_found)
}

/// The instrument's version to act on: `version_id` when given (404 when not this instrument's), else its
/// `current_version_id` (409 `no_version` when none exists yet).
pub async fn resolve_version(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    version_id: Option<Uuid>,
) -> ApiResult<VersionRow> {
    match version_id {
        Some(id) => get_version(c, instrument.id, id).await,
        None => {
            let id = instrument.current_version_id.ok_or_else(|| {
                ApiError::Conflict(
                    "no_version",
                    "This eval instrument has no version yet; create one first.".into(),
                )
            })?;
            get_version(c, instrument.id, id).await
        }
    }
}

/// The digest input of an instrument as its rows stand now (cases, metrics, instrument fields, prices, environment
/// pins, and the locked split when there is one).
pub async fn digest_input(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    prices: &Value,
    environment_pins: &Value,
) -> ApiResult<InstrumentDigest> {
    let cases = list_cases(c, instrument.id).await?;
    let metrics = list_metrics(c, instrument.id).await?;
    let split_sha256 = match (&instrument.split_sha256, instrument.split_locked_at) {
        (Some(sha), Some(_)) => Some(sha.clone()),
        _ => None,
    };
    Ok(InstrumentDigest {
        subject_kind: instrument.subject_kind.clone(),
        entry_point: instrument.entry_point.clone(),
        model_ref: instrument.model_ref.clone(),
        prompt_ref: instrument.prompt_ref.clone(),
        inputs_schema: instrument.inputs_schema.clone(),
        cases: cases
            .iter()
            .map(|r| DigestCase {
                id: r.id,
                ordinal: r.ordinal,
                input: r.input.clone(),
                expected: r.expected.clone(),
                tags: r.tags.clone(),
                source: r.source.clone(),
                gold_provenance: r.gold_provenance.clone(),
                split: r.split.clone(),
                meta: r.meta.clone(),
            })
            .collect(),
        metrics: metrics
            .iter()
            .map(|m| DigestMetric {
                key: m.key.clone(),
                role: m.role.clone(),
                kind: m.kind.clone(),
                better: m.better.clone(),
                label: m.label.clone(),
                unit: m.unit.clone(),
                grader_kind: m.grader_kind.clone(),
                grader: m.grader.clone(),
                rubric: m.rubric.clone(),
                ordinal: m.ordinal,
            })
            .collect(),
        prices: prices.clone(),
        environment_pins: environment_pins.clone(),
        split_sha256,
    })
}

/// The instrument digest recomputed from the current rows.
pub async fn current_digest(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    prices: &Value,
    environment_pins: &Value,
) -> ApiResult<String> {
    let input = digest_input(c, instrument, prices, environment_pins).await?;
    Ok(instrument_digest(&input))
}

/// Freeze the current rows into a new immutable version and make it the current one.
pub async fn create_version(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    prices: &Value,
    environment_pins: &Value,
    note: &str,
    created_by: &str,
) -> ApiResult<VersionRow> {
    if prices.as_object().is_none() || environment_pins.as_object().is_none() {
        return Err(ApiError::Unprocessable(
            "invalid_input",
            "prices and environment_pins must be JSON objects.".into(),
        ));
    }
    let digest = current_digest(c, instrument, prices, environment_pins).await?;
    let ordinal: i32 = sqlx::query_scalar(
        "SELECT COALESCE(max(ordinal), 0) + 1 FROM eval_version WHERE instrument_id = $1",
    )
    .bind(instrument.id)
    .fetch_one(&mut *c)
    .await?;
    let (split_sha256, split_locked_at) =
        match (&instrument.split_sha256, instrument.split_locked_at) {
            (Some(sha), Some(at)) => (Some(sha.clone()), Some(at)),
            _ => (None, None),
        };
    let row = sqlx::query_as::<_, VersionRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_version (instrument_id, ordinal, digest, split_sha256, split_locked_at, prices, \
                environment_pins, note, created_by) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING {VERSION_COLUMNS}"
    )))
    .bind(instrument.id)
    .bind(ordinal)
    .bind(&digest)
    .bind(&split_sha256)
    .bind(split_locked_at)
    .bind(prices)
    .bind(environment_pins)
    .bind(note)
    .bind(created_by)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE eval_instrument SET current_version_id = $1, updated_at = now() WHERE id = $2",
    )
    .bind(row.id)
    .bind(instrument.id)
    .execute(&mut *c)
    .await?;
    Ok(row)
}

/// Draw and lock the stratified train/test split over the instrument's cases. A second draw is 409 `split_locked`.
pub async fn draw_split_for_instrument(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    seed: &str,
    train_ratio: f64,
) -> ApiResult<SplitAssignment> {
    if instrument.split_locked_at.is_some() || instrument.split_sha256.is_some() {
        return Err(ApiError::Conflict(
            "split_locked",
            "The split is already locked: it is drawn once and never redrawn.".into(),
        ));
    }
    let cases = list_cases(c, instrument.id).await?;
    let split_cases: Vec<SplitCase<'_>> = cases
        .iter()
        .map(|row| SplitCase {
            id: row.id,
            tags: &row.tags,
        })
        .collect();
    let assignment =
        split::draw_split(&split_cases, train_ratio, seed.as_bytes()).map_err(|e| match e {
            split::SplitError::Ratio => ApiError::Unprocessable(
                "invalid_train_ratio",
                "train_ratio must be a finite number strictly inside (0, 1).".into(),
            ),
            split::SplitError::NoCases => {
                ApiError::Conflict("no_cases", "The instrument has no cases to split.".into())
            }
        })?;
    for (case_id, side) in &assignment.per_case {
        sqlx::query("UPDATE eval_case SET split = $1, updated_at = now() WHERE id = $2")
            .bind(side.as_str())
            .bind(case_id)
            .execute(&mut *c)
            .await?;
    }
    sqlx::query(
        "UPDATE eval_instrument SET split_sha256 = $1, split_locked_at = now(), updated_at = now() WHERE id = $2",
    )
    .bind(&assignment.split_sha256)
    .bind(instrument.id)
    .execute(&mut *c)
    .await?;
    Ok(assignment)
}

/// The state of an instrument against one version: the recomputed digest and every missing readiness item
/// (`version`, `cases`, `metrics`, `split`, `eval_inputs`, `eval_grading`), sorted.
pub struct Readiness {
    pub digest: String,
    pub missing: Vec<&'static str>,
}

impl Readiness {
    /// True when nothing is missing.
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }
}

/// One readiness predicate, recomputed from the rows (there is deliberately no `ready` status).
pub async fn readiness(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    version: &VersionRow,
) -> ApiResult<Readiness> {
    let digest = current_digest(c, instrument, &version.prices, &version.environment_pins).await?;
    let mut missing: Vec<&'static str> = Vec::new();
    if digest != version.digest {
        missing.push("version");
    }
    let case_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM eval_case WHERE instrument_id = $1")
            .bind(instrument.id)
            .fetch_one(&mut *c)
            .await?;
    if case_count == 0 {
        missing.push("cases");
    }
    let metric_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM eval_metric WHERE instrument_id = $1")
            .bind(instrument.id)
            .fetch_one(&mut *c)
            .await?;
    if metric_count == 0 {
        missing.push("metrics");
    }
    let split_ok = instrument.split_locked_at.is_some()
        && instrument.split_sha256.is_some()
        && version.split_locked_at.is_some()
        && version.split_sha256 == instrument.split_sha256;
    if !split_ok {
        missing.push("split");
    }
    for gate in SIGNAL_GATES {
        let approved: Option<String> = sqlx::query_scalar(
            "SELECT artifact_sha256 FROM eval_signoff WHERE instrument_id = $1 AND gate = $2 \
             AND status = 'approved' ORDER BY decided_at DESC NULLS LAST, requested_at DESC, id DESC LIMIT 1",
        )
        .bind(instrument.id)
        .bind(gate)
        .fetch_optional(&mut *c)
        .await?;
        if approved.as_deref() != Some(digest.as_str()) {
            missing.push(gate);
        }
    }
    missing.sort_unstable();
    missing.dedup();
    Ok(Readiness { digest, missing })
}

// ── sign-offs ────────────────────────────────────────────────────────────────────────────────────

/// Every sign-off of an instrument, newest first.
pub async fn list_signoffs(
    c: &mut PgConnection,
    instrument_id: Uuid,
) -> ApiResult<Vec<SignoffRow>> {
    Ok(sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SIGNOFF_COLUMNS} FROM eval_signoff WHERE instrument_id = $1 \
         ORDER BY requested_at DESC, id DESC"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// Read one sign-off of an instrument, or 404 `eval_signoff_not_found`.
pub async fn get_signoff(
    c: &mut PgConnection,
    instrument_id: Uuid,
    id: Uuid,
) -> ApiResult<SignoffRow> {
    sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SIGNOFF_COLUMNS} FROM eval_signoff WHERE instrument_id = $1 AND id = $2"
    )))
    .bind(instrument_id)
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(signoff_not_found)
}

/// What a sign-off request inserts.
pub struct NewSignoff<'a> {
    pub instrument_id: Uuid,
    pub version_id: Option<Uuid>,
    pub climb_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub gate: &'a str,
    pub artifact_sha256: &'a str,
    pub requested_by: &'a str,
    pub note: &'a str,
}

/// Insert a pending sign-off. A second pending sign-off for the same (instrument, gate) is 409 `gate_pending`
/// (the partial unique index `eval_signoff_one_pending`, not a check-then-insert).
pub async fn insert_signoff(c: &mut PgConnection, new: &NewSignoff<'_>) -> ApiResult<SignoffRow> {
    let res = sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_signoff (instrument_id, version_id, climb_id, run_id, gate, artifact_sha256, \
                requested_by, note) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {SIGNOFF_COLUMNS}"
    )))
    .bind(new.instrument_id)
    .bind(new.version_id)
    .bind(new.climb_id)
    .bind(new.run_id)
    .bind(new.gate)
    .bind(new.artifact_sha256)
    .bind(new.requested_by)
    .bind(new.note)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok(row),
        Err(e) if is_unique_violation(&e) => Err(ApiError::Conflict(
            "gate_pending",
            format!(
                "A sign-off for {} is already pending on this eval.",
                new.gate
            ),
        )),
        Err(e) => Err(e.into()),
    }
}

/// The latest sign-off row of one gate (any status).
pub async fn latest_signoff(
    c: &mut PgConnection,
    instrument_id: Uuid,
    gate: &str,
) -> ApiResult<Option<SignoffRow>> {
    Ok(sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SIGNOFF_COLUMNS} FROM eval_signoff WHERE instrument_id = $1 AND gate = $2 \
         ORDER BY requested_at DESC, id DESC LIMIT 1"
    )))
    .bind(instrument_id)
    .bind(gate)
    .fetch_optional(&mut *c)
    .await?)
}

/// The latest approved sign-off of one gate (any digest; the caller checks the digest).
pub async fn latest_approved_signoff(
    c: &mut PgConnection,
    instrument_id: Uuid,
    gate: &str,
) -> ApiResult<Option<SignoffRow>> {
    Ok(sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SIGNOFF_COLUMNS} FROM eval_signoff WHERE instrument_id = $1 AND gate = $2 AND status = 'approved' \
         ORDER BY decided_at DESC NULLS LAST, requested_at DESC, id DESC LIMIT 1"
    )))
    .bind(instrument_id)
    .bind(gate)
    .fetch_optional(&mut *c)
    .await?)
}

/// The latest sign-off of one gate raised for a climb (`eval_climb_plan`).
pub async fn latest_climb_signoff(
    c: &mut PgConnection,
    instrument_id: Uuid,
    climb_id: Uuid,
    gate: &str,
) -> ApiResult<Option<SignoffRow>> {
    Ok(sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SIGNOFF_COLUMNS} FROM eval_signoff WHERE instrument_id = $1 AND climb_id = $2 AND gate = $3 \
         ORDER BY requested_at DESC, id DESC LIMIT 1"
    )))
    .bind(instrument_id)
    .bind(climb_id)
    .bind(gate)
    .fetch_optional(&mut *c)
    .await?)
}

/// The latest sign-off of one gate raised for a climb round run (`eval_climb_round`).
pub async fn latest_run_signoff(
    c: &mut PgConnection,
    instrument_id: Uuid,
    run_id: Uuid,
    gate: &str,
) -> ApiResult<Option<SignoffRow>> {
    Ok(sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {SIGNOFF_COLUMNS} FROM eval_signoff WHERE instrument_id = $1 AND run_id = $2 AND gate = $3 \
         ORDER BY requested_at DESC, id DESC LIMIT 1"
    )))
    .bind(instrument_id)
    .bind(run_id)
    .bind(gate)
    .fetch_optional(&mut *c)
    .await?)
}

/// Record a human decision on a sign-off (status `approved` or `rejected`).
pub async fn decide_signoff(
    c: &mut PgConnection,
    id: Uuid,
    approved: bool,
    decided_by: &str,
    note: Option<&str>,
) -> ApiResult<SignoffRow> {
    let status = if approved { "approved" } else { "rejected" };
    sqlx::query_as::<_, SignoffRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE eval_signoff SET status = $2, decided_by = $3, decided_at = now(), decision_note = $4 \
         WHERE id = $1 RETURNING {SIGNOFF_COLUMNS}"
    )))
    .bind(id)
    .bind(status)
    .bind(decided_by)
    .bind(note)
    .fetch_one(&mut *c)
    .await
    .map_err(Into::into)
}

// ── runs ─────────────────────────────────────────────────────────────────────────────────────────

/// The artifact a climb plan sign-off binds to.
pub struct PlanDigestInput<'a> {
    pub goal_doc: &'a Value,
    pub stopping: &'a str,
    pub plateau_k: i32,
    pub max_rounds: Option<i32>,
    pub delta: f64,
    pub reps: i32,
    pub off_limits: &'a [String],
    pub cost_ceiling_cents: Option<i32>,
    pub version_id: Uuid,
}

/// The digest of a climb's plan document (what `eval_climb_plan` signs).
pub fn plan_digest(i: &PlanDigestInput<'_>) -> String {
    let doc = json!({
        "version_id": i.version_id,
        "goal": i.goal_doc,
        "stopping": i.stopping,
        "plateau_k": i.plateau_k,
        "max_rounds": i.max_rounds,
        "delta": i.delta,
        "reps": i.reps,
        "off_limits": i.off_limits,
        "cost_ceiling_cents": i.cost_ceiling_cents,
    });
    format!("sha256:{}", json_sha256(&doc))
}

/// The digest of one climb round's artifact (what `eval_climb_round` signs).
pub fn round_digest(
    round: i32,
    variant: &str,
    change_md: &str,
    change_patch: Option<&str>,
) -> String {
    let doc = json!({
        "round": round,
        "variant": variant,
        "change_md": change_md,
        "change_patch": change_patch,
    });
    format!("sha256:{}", json_sha256(&doc))
}

/// The next unused `v<N>` variant number for an instrument.
pub async fn next_variant_number(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<i32> {
    let variants: Vec<String> =
        sqlx::query_scalar("SELECT variant FROM eval_run WHERE instrument_id = $1")
            .bind(instrument_id)
            .fetch_all(&mut *c)
            .await?;
    let max = variants
        .iter()
        .filter_map(|v| v.strip_prefix('v'))
        .filter_map(|n| n.parse::<i32>().ok())
        .max()
        .unwrap_or(0);
    Ok(max + 1)
}

/// One `eval_run` of the current instrument by id, or 404 `eval_run_not_found`.
pub async fn get_run(c: &mut PgConnection, instrument_id: Uuid, run_id: Uuid) -> ApiResult<RunRow> {
    sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM eval_run WHERE instrument_id = $1 AND id = $2"
    )))
    .bind(instrument_id)
    .bind(run_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(run_not_found)
}

/// Every run of the current instrument, newest first.
pub async fn list_runs(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Vec<RunRow>> {
    Ok(sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM eval_run WHERE instrument_id = $1 ORDER BY created_at DESC, id DESC"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// The baseline run of an instrument (`variant = 'baseline'`), if any.
pub async fn baseline_run(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Option<RunRow>> {
    Ok(sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM eval_run WHERE instrument_id = $1 AND variant = 'baseline'"
    )))
    .bind(instrument_id)
    .fetch_optional(&mut *c)
    .await?)
}

/// Whether a run status is terminal (`complete`, `partial`, `void`, `cancelled`).
pub fn finished(status: &str) -> bool {
    matches!(status, "complete" | "partial" | "void" | "cancelled")
}

/// What a new run carries.
pub struct NewRun<'a> {
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub variant: &'a str,
    pub round: i32,
    pub mode: &'a str,
    pub reps: i32,
    pub case_count: i32,
    pub summary: Value,
    pub environment: Value,
    pub instrument_digest: &'a str,
    pub noise_floor: Option<f64>,
    pub cost_ceiling_cents: Option<i32>,
    pub change_md: Option<&'a str>,
    pub change_patch: Option<&'a str>,
    pub candidate_ref: Option<&'a str>,
    pub created_by: &'a str,
}

/// Insert a queued run. Returns `(run, created)`; `created = false` means the variant was already taken and the
/// existing run is returned so the caller can resume it (start = resume).
pub async fn insert_run(c: &mut PgConnection, new: &NewRun<'_>) -> ApiResult<(RunRow, bool)> {
    let res = sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_run (instrument_id, version_id, variant, round, mode, reps, case_count, summary, \
                environment, instrument_digest, noise_floor, cost_ceiling_cents, change_md, change_patch, \
                candidate_ref, created_by) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16) RETURNING {RUN_COLUMNS}"
    )))
    .bind(new.instrument_id)
    .bind(new.version_id)
    .bind(new.variant)
    .bind(new.round)
    .bind(new.mode)
    .bind(new.reps)
    .bind(new.case_count)
    .bind(&new.summary)
    .bind(&new.environment)
    .bind(new.instrument_digest)
    .bind(new.noise_floor)
    .bind(new.cost_ceiling_cents)
    .bind(new.change_md)
    .bind(new.change_patch)
    .bind(new.candidate_ref)
    .bind(new.created_by)
    .fetch_one(&mut *c)
    .await;
    match res {
        Ok(row) => Ok((row, true)),
        Err(e) if is_unique_violation(&e) => {
            let existing = sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(format!(
                "SELECT {RUN_COLUMNS} FROM eval_run WHERE instrument_id = $1 AND variant = $2"
            )))
            .bind(new.instrument_id)
            .bind(new.variant)
            .fetch_one(&mut *c)
            .await?;
            Ok((existing, false))
        }
        Err(e) => Err(e.into()),
    }
}

/// The `eval_case_result` rows of a run.
pub async fn results_of(c: &mut PgConnection, run_id: Uuid) -> ApiResult<Vec<ResultDbRow>> {
    Ok(
        sqlx::query_as::<_, ResultDbRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {RESULT_COLUMNS} FROM eval_case_result WHERE run_id = $1 ORDER BY case_id, rep"
        )))
        .bind(run_id)
        .fetch_all(&mut *c)
        .await?,
    )
}

/// The `eval_attempt_error` rows of a run, oldest first.
pub async fn attempts_of(c: &mut PgConnection, run_id: Uuid) -> ApiResult<Vec<AttemptDbRow>> {
    Ok(sqlx::query_as::<_, AttemptDbRow>(
        "SELECT id, case_id, rep, attempt, failure_class, message, usage, created_at \
         FROM eval_attempt_error WHERE run_id = $1 ORDER BY created_at, id",
    )
    .bind(run_id)
    .fetch_all(&mut *c)
    .await?)
}

/// The `usage_event` rows of a run (`source = 'eval'`, `eval_run_id`), as the report's cost model reads them.
pub async fn usage_rows(c: &mut PgConnection, run_id: Uuid) -> ApiResult<Vec<UsageRow>> {
    let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT \"use\", model, tokens_in, tokens_out FROM usage_event \
         WHERE source = 'eval' AND eval_run_id = $1 ORDER BY id",
    )
    .bind(run_id)
    .fetch_all(&mut *c)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(use_, model, tokens_in, tokens_out)| UsageRow {
            use_,
            model,
            tokens_in,
            tokens_out,
        })
        .collect())
}

/// Build one run's derived report from its rows (nothing stored).
pub async fn build_run_report(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    version: &VersionRow,
    run: &RunRow,
) -> ApiResult<Report> {
    let cases = list_cases(c, instrument.id).await?;
    let metrics = list_metrics(c, instrument.id).await?;
    let results = results_of(c, run.id).await?;
    let attempts = attempts_of(c, run.id).await?;
    let usage = usage_rows(c, run.id).await?;
    let case_meta: Vec<CaseMeta> = cases
        .iter()
        .map(|row| CaseMeta {
            case_id: row.id,
            tag: row
                .tags
                .first()
                .cloned()
                .unwrap_or_else(|| "untagged".to_owned()),
            split: row.split.clone(),
        })
        .collect();
    let metric_defs: Vec<MetricDef> = metrics
        .iter()
        .map(|m| MetricDef {
            key: m.key.clone(),
            label: m.label.clone(),
            role: m.role.clone(),
            kind: m.kind.clone(),
            better: m.better.clone(),
            unit: m.unit.clone(),
        })
        .collect();
    let result_rows: Vec<ResultRow> = results
        .iter()
        .map(|r| ResultRow {
            case_id: r.case_id,
            rep: r.rep,
            status: r.status.clone(),
            grade: r.grade.clone(),
        })
        .collect();
    let attempt_rows: Vec<AttemptRow> = attempts
        .iter()
        .map(|a| AttemptRow {
            case_id: a.case_id,
            rep: a.rep,
            failure_class: a.failure_class.clone(),
        })
        .collect();
    let header = ReportRun {
        id: run.id,
        instrument_id: run.instrument_id,
        version_id: run.version_id,
        variant: run.variant.clone(),
        status: run.status.clone(),
        reps: run.reps,
    };
    Ok(report::build_report(
        &header,
        &case_meta,
        &metric_defs,
        &result_rows,
        &attempt_rows,
        &usage,
        &version.prices,
    ))
}

// ── the subject path ─────────────────────────────────────────────────────────────────────────────

/// What the inline executor needs besides the rows: the app state, the caller's tenant context, the job and the
/// acting caller. Built by the routes from `JobRequires<JobDesigner>`.
pub struct RunCtx<'a> {
    pub st: &'a AppState,
    pub tenant: &'a TenantCtx,
    pub job: &'a JobRef,
    pub actor: &'a str,
}

/// One usage ledger row a subject or judge call made (written with `source = 'eval'` and `eval_run_id`).
pub struct MeteredUsage {
    pub use_: &'static str,
    pub provider_id: String,
    pub model: String,
    pub funding: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub calls: i32,
    pub latency_ms: i64,
}

/// A successful subject execution.
pub struct SubjectOk {
    /// The output document the graders read.
    pub output: Value,
    /// The raw text stored in the trace (the regrade input).
    pub raw_output: String,
    /// The trace's turns (roles: system | user | assistant | tool_call | tool_result).
    pub turns: Vec<Value>,
    /// Whether the subject stopped at its token limit.
    pub truncated: bool,
    /// The model that served the subject (empty for the deterministic `scripted` subject).
    pub served_model: String,
    /// The result row's `usage` document.
    pub usage: Value,
    /// The slot's wall latency in milliseconds.
    pub latency_ms: i32,
    /// The `operation_call.id`s the turn recorded (empty for the probe, which records none).
    pub operation_call_ids: Vec<String>,
    /// The `gate_evaluation.id`s the run logged (empty: the eval replay writes no gate log).
    pub gate_evaluation_ids: Vec<i64>,
    /// The `usage_event` row the subject's model calls bill (none for `scripted`).
    pub meter: Option<MeteredUsage>,
}

/// What executing one slot's subject produced.
pub enum SubjectOutcome {
    /// The subject answered.
    Ok(SubjectOk),
    /// The subject failed: a `grader`/`harness`/... attempt, never a result slot.
    Failed {
        /// One of the 0315 `failure_class` values.
        failure_class: &'static str,
        /// What happened (bounded to 2000 chars).
        message: String,
    },
}

impl SubjectOk {
    /// The result columns carried from the subject (not the grader).
    fn meta(&self) -> ResultMeta {
        ResultMeta {
            served_model: self.served_model.clone(),
            usage: self.usage.clone(),
            latency_ms: self.latency_ms,
            operation_call_ids: self.operation_call_ids.clone(),
            gate_evaluation_ids: self.gate_evaluation_ids.clone(),
        }
    }
}

/// What the result row carries about the subject call itself.
struct ResultMeta {
    served_model: String,
    usage: Value,
    latency_ms: i32,
    operation_call_ids: Vec<String>,
    gate_evaluation_ids: Vec<i64>,
}

impl Default for ResultMeta {
    fn default() -> Self {
        ResultMeta {
            served_model: String::new(),
            usage: json!({}),
            latency_ms: 0,
            operation_call_ids: Vec::new(),
            gate_evaluation_ids: Vec::new(),
        }
    }
}

fn failed(failure_class: &'static str, message: impl Into<String>) -> SubjectOutcome {
    SubjectOutcome::Failed {
        failure_class,
        message: bounded(message.into()),
    }
}

fn bounded(text: String) -> String {
    text.chars().take(2000).collect()
}

fn failure_class(raw: &str) -> &'static str {
    match raw {
        "refusal" => "refusal",
        "serving" => "serving",
        "timeout" => "timeout",
        "served_model_mismatch" => "served_model_mismatch",
        "grader" => "grader",
        "gate_error" => "gate_error",
        "tool_error" => "tool_error",
        _ => "harness",
    }
}

/// **The one subject entry point.** Executes one `(case, rep)` slot for `instrument` at 1-based `attempt` and
/// `round` (the run's climb round; 0 outside a climb).
///
/// - `scripted` — the deterministic test fixture:
///   - `case.input.subject_output_by_round[<round>]` (when present for this round) else
///     `case.input.subject_output` (any JSON value) is the answer; absent, the answer is `case.input.message`;
///   - `case.input.subject_error = {failure_class, message}` simulates a permanent subject failure;
///   - `case.input.fail_attempts = n` fails attempts `1..=n` with `harness` (resume succeeds on attempt `n+1`);
///   - `case.input.truncated = true` marks the result `truncated` (counted, never averaged).
/// - `chat_turn` — one isolated test turn through B4's probe turn on the job's test (draft) design, no writes:
///   `case.input.message` is what the customer types; the output carries `reply`/`answer`, `citations`/`cited`,
///   `operation_calls` (would-call / writes / ran), `handover`, `would_call`, `writes`, `ran`.
/// - `gate_point` — a gate-engine replay over the job's effective questions in its test (draft) design:
///   `case.input.point` (or the instrument's `entry_point`) names `P1`/`P2`/`R1`, `case.input.state` (else
///   `case.input.message` as the P1 state string) is the state, optional `target_gate` names the deciding gate
///   the output reports; the output carries `decision`, `gate`, `deciding`, `asked`, `called`, `model`.
///
/// Every other `subject_kind` is refused at run start (`422 subject_not_wired`) and fails here too.
pub async fn execute_slot(
    c: &mut PgConnection,
    ctx: &RunCtx<'_>,
    instrument: &InstrumentRow,
    case: &CaseRow,
    attempt: i32,
    round: i32,
) -> SubjectOutcome {
    match instrument.subject_kind.as_str() {
        "scripted" => scripted_slot(case, attempt, round),
        "chat_turn" => chat_turn_slot(c, ctx, instrument, case).await,
        "gate_point" => gate_point_slot(c, ctx, instrument, case).await,
        other => failed(
            "harness",
            format!("subject kind `{other}` is not wired in this executor"),
        ),
    }
}

/// The built-in deterministic `scripted` subject (see [`execute_slot`]).
fn scripted_slot(case: &CaseRow, attempt: i32, round: i32) -> SubjectOutcome {
    let input = &case.input;
    if let Some(err) = input.get("subject_error").and_then(Value::as_object) {
        let class = failure_class(
            err.get("failure_class")
                .and_then(Value::as_str)
                .unwrap_or("harness"),
        );
        let message = bounded(
            err.get("message")
                .and_then(Value::as_str)
                .unwrap_or("scripted subject failure")
                .to_owned(),
        );
        return SubjectOutcome::Failed {
            failure_class: class,
            message,
        };
    }
    if let Some(fail_attempts) = input.get("fail_attempts").and_then(Value::as_u64)
        && i64::from(attempt) <= fail_attempts as i64
    {
        return SubjectOutcome::Failed {
            failure_class: "harness",
            message: format!("scripted subject: simulated failure on attempt {attempt}"),
        };
    }
    let message = input
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let by_round = input
        .get("subject_output_by_round")
        .and_then(|m| m.get(round.to_string()))
        .cloned();
    let output = by_round
        .or_else(|| input.get("subject_output").cloned())
        .unwrap_or_else(|| json!(message));
    let raw_output = match &output {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let turns = vec![
        json!({"role": "user", "content": message}),
        json!({"role": "assistant", "content": raw_output}),
    ];
    let truncated = input
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    SubjectOutcome::Ok(SubjectOk {
        output,
        raw_output,
        turns,
        truncated,
        served_model: String::new(),
        usage: json!({}),
        latency_ms: 0,
        operation_call_ids: Vec::new(),
        gate_evaluation_ids: Vec::new(),
        meter: None,
    })
}

/// One isolated test turn through B4's probe turn (`crate::turn::probe::probe_turn_with`) on the job's test
/// (draft) design: read-only by default, no conversation, case or operation rows; the only ledger row is the
/// probe's own usage (and this slot's `eval_subject` row).
async fn chat_turn_slot(
    c: &mut PgConnection,
    ctx: &RunCtx<'_>,
    instrument: &InstrumentRow,
    case: &CaseRow,
) -> SubjectOutcome {
    let Some(message) = case.input.get("message").and_then(Value::as_str) else {
        return failed(
            "harness",
            "a chat_turn case input needs a `message` string".to_owned(),
        );
    };
    let design = match case_design(&mut *c, ctx.job, Env::Test).await {
        Ok(d) => d,
        Err(e) => return failed("harness", e.to_string()),
    };
    let opts = ProbeOpts::new(ctx.st).with_budget(CHAT_TURN_BUDGET);
    let started = Instant::now();
    let probe =
        match probe::probe_turn_with(ctx.st, ctx.tenant, ctx.job, design, message, &opts).await {
            Ok(p) => p,
            Err(e) => {
                let class = if e.code() == "unavailable" {
                    "timeout"
                } else {
                    "harness"
                };
                return failed(class, e.to_string());
            }
        };
    let latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    let reply = probe.reply.clone();
    let mut operation_calls = Vec::new();
    for op in &probe.would_call {
        operation_calls.push(json!({"operation": op, "state": "would_call"}));
    }
    for op in &probe.writes {
        operation_calls.push(json!({"operation": op, "state": "ok"}));
    }
    for op in &probe.ran {
        operation_calls.push(json!({"operation": op, "state": "ok"}));
    }
    let output = json!({
        "reply": probe.reply,
        "answer": probe.reply,
        "cited": probe.cited,
        "citations": probe.cited,
        "would_call": probe.would_call,
        "writes": probe.writes,
        "write_unsupported": probe.write_unsupported,
        "ran": probe.ran,
        "operation_calls": operation_calls,
        "handover": probe.handover,
    });
    let raw_output = output.to_string();
    let turns = vec![
        json!({"role": "user", "content": message}),
        json!({"role": "assistant", "content": reply}),
    ];
    let mut served_model = instrument.model_ref.clone();
    let mut meter = None;
    if probe.usage.calls > 0 {
        let of = DesignOf::Draft;
        let resolved = llm::resolve(
            &mut *c,
            ctx.st,
            ctx.tenant.tenant,
            ctx.job,
            Use::Qualify,
            &of,
        )
        .await
        .ok()
        .flatten();
        let (provider_id, model, funding) = match resolved {
            Some(r) => (
                r.provider_id
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| r.service.clone()),
                if r.model.trim().is_empty() {
                    instrument.model_ref.clone()
                } else {
                    r.model.clone()
                },
                r.funding,
            ),
            None => (
                "eval_chat_turn".to_owned(),
                if instrument.model_ref.trim().is_empty() {
                    "unknown".to_owned()
                } else {
                    instrument.model_ref.clone()
                },
                "local_gpu",
            ),
        };
        if !model.trim().is_empty() {
            served_model = model.clone();
        }
        meter = Some(MeteredUsage {
            use_: report::USE_SUBJECT,
            provider_id,
            model: model.trim().to_owned(),
            funding: funding.to_owned(),
            tokens_in: probe.usage.tokens_in,
            tokens_out: probe.usage.tokens_out,
            calls: i32::try_from(probe.usage.calls).unwrap_or(i32::MAX),
            latency_ms: probe.usage.latency_ms,
        });
    }
    SubjectOutcome::Ok(SubjectOk {
        output,
        raw_output,
        turns,
        truncated: false,
        served_model,
        usage: json!({
            "calls": probe.usage.calls,
            "tokens_in": probe.usage.tokens_in,
            "tokens_out": probe.usage.tokens_out,
            "latency_ms": probe.usage.latency_ms,
        }),
        latency_ms,
        operation_call_ids: Vec::new(),
        gate_evaluation_ids: Vec::new(),
        meter,
    })
}

/// A gate-engine replay over the job's effective gate questions in its test (draft) design (no gate log written).
async fn gate_point_slot(
    c: &mut PgConnection,
    ctx: &RunCtx<'_>,
    instrument: &InstrumentRow,
    case: &CaseRow,
) -> SubjectOutcome {
    let point_name = case.input.get("point").and_then(Value::as_str).or_else(|| {
        (!instrument.entry_point.is_empty()).then_some(instrument.entry_point.as_str())
    });
    let point_key = point_name.map(|p| p.trim().to_ascii_uppercase());
    let point = match point_key.as_deref() {
        Some("P1") => GatePoint::P1,
        Some("P2") => GatePoint::P2,
        Some("R1") => GatePoint::R1,
        _ => {
            return failed(
                "harness",
                "a gate_point case needs `point` (P1, P2 or R1) in its input or in the instrument's entry_point",
            );
        }
    };
    let state = match case.input.get("state") {
        Some(v) => v.clone(),
        None => match case.input.get("message").and_then(Value::as_str) {
            Some(m) => json!(m),
            None => {
                return failed(
                    "harness",
                    "a gate_point case needs `state` or `message` in its input",
                );
            }
        },
    };
    let state_text = grade::as_text(&state);
    let of = DesignOf::Draft;
    let parts = match crate::job_design::runtime::read(
        &mut *c,
        ctx.st.design.as_ref(),
        ctx.st.compiler.as_ref(),
        ctx.job,
        &of,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return failed("harness", e.to_string()),
    };
    let questions: Vec<EffGateQuestion> = parts.design.gates.questions().to_vec();
    let started = Instant::now();
    let run = match engine::evaluate(
        ctx.st,
        EvalInput {
            tenant: ctx.tenant.tenant,
            job: ctx.job,
            of: &of,
            questions: &questions,
            point,
            tool: None,
            state,
            response_context: None,
            usage: UsageBy {
                actor: ctx.actor,
                activity: None,
                conversation_id: None,
                case_id: None,
            },
            log: None,
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return failed(
                "gate_error",
                format!("gate evaluation failed: {}", e.code()),
            );
        }
    };
    let latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    let decision = match run.result.decision {
        GateDecision::Allow => "allow",
        GateDecision::Block => "block",
        GateDecision::Handover => "handover",
    };
    let gate = case
        .input
        .get("target_gate")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| run.result.deciding.first().cloned())
        .unwrap_or_default();
    let output = json!({
        "decision": decision,
        "gate": gate,
        "deciding": run.result.deciding,
        "asked": run.asked,
        "called": run.called,
        "model": run.model,
        "latency_ms": run.result.latency_ms,
    });
    let raw_output = output.to_string();
    let turns = vec![
        json!({"role": "user", "content": state_text}),
        json!({"role": "assistant", "content": raw_output}),
    ];
    let served_model = run
        .model
        .clone()
        .unwrap_or_else(|| instrument.model_ref.clone());
    let usage = json!({
        "latency_ms": run.result.latency_ms,
        "tokens_in": run.result.input_tokens,
        "tokens_out": run.result.output_tokens,
    });
    let gate_evaluation_ids = run.evaluation_id.into_iter().collect();
    SubjectOutcome::Ok(SubjectOk {
        output,
        raw_output,
        turns,
        truncated: false,
        served_model,
        usage,
        latency_ms,
        operation_call_ids: Vec::new(),
        gate_evaluation_ids,
        meter: None,
    })
}

/// The JSON document graders read from a stored raw output: parsed JSON when it parses, else a JSON string.
pub fn output_of(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
}

/// One graded slot ready to insert.
struct GradedSlot {
    status: String,
    grade: Value,
    explanation: Value,
    judge_usage: Option<Value>,
    judge_model: Option<String>,
}

enum SlotGrade {
    Graded(GradedSlot),
    Failed {
        failure_class: &'static str,
        message: String,
    },
}

/// The rows and slot metadata one grading pass reads.
struct GradeInput<'a> {
    instrument: &'a InstrumentRow,
    prices: &'a Value,
    case: &'a CaseRow,
    metrics: &'a [MetricRow],
    meta: &'a ResultMeta,
}

/// One perf metric's measured value for a slot (never graded). `source` is `grader.source`, defaulting to the
/// metric key: `latency_ms`, `tokens_in`, `tokens_out`, `tokens`, `calls`, `cents` (priced from the version's
/// prices; absent when the version prices no tokens), `operation_calls`, `gate_evaluations`; anything else reads
/// a numeric field of that name from the output document or the slot usage.
fn perf_value(source: &str, output: &Value, meta: &ResultMeta, prices: &Value) -> Option<f64> {
    let usage_num = |k: &str| meta.usage.get(k).and_then(Value::as_f64);
    match source {
        "latency_ms" => Some(f64::from(meta.latency_ms)),
        "tokens_in" => usage_num("tokens_in"),
        "tokens_out" => usage_num("tokens_out"),
        "tokens" => {
            let tin = usage_num("tokens_in");
            let tout = usage_num("tokens_out");
            (tin.is_some() || tout.is_some()).then(|| tin.unwrap_or(0.0) + tout.unwrap_or(0.0))
        }
        "calls" => usage_num("calls"),
        "cents" => {
            let row = report::UsageRow {
                use_: report::USE_SUBJECT.to_owned(),
                model: meta.served_model.clone(),
                tokens_in: usage_num("tokens_in").unwrap_or(0.0) as i64,
                tokens_out: usage_num("tokens_out").unwrap_or(0.0) as i64,
            };
            let cost = report::price_usage(&[row], prices);
            (cost.unit == "cents").then_some(cost.total)
        }
        "operation_calls" => output
            .get("operation_calls")
            .and_then(Value::as_array)
            .map(|a| a.len() as f64)
            .or_else(|| {
                (!meta.operation_call_ids.is_empty())
                    .then_some(meta.operation_call_ids.len() as f64)
            }),
        "gate_evaluations" => Some(meta.gate_evaluation_ids.len() as f64),
        other => output
            .get(other)
            .and_then(Value::as_f64)
            .or_else(|| usage_num(other)),
    }
}

/// Grade one output against every metric, sharing [`grade::grade_metric`] with the unit tests and the audit
/// controls. A human metric parks the slot at `pending_label`; a judge metric calls the judge service the metric
/// names (`grader.judge_service`) and meters that call (`eval_judge`); a perf metric (`grader_kind = none`) is
/// measured into the grade map from the slot's latency, usage and output (the report's `perf` stats read it) and
/// never graded; a grader error or a failed/malformed judge call is a `grader` failure (never a zero and never a
/// written slot).
async fn grade_output(
    c: &mut PgConnection,
    ctx: &RunCtx<'_>,
    run_id: Uuid,
    input: &GradeInput<'_>,
    output: &Value,
) -> SlotGrade {
    let mut grade_map = serde_json::Map::new();
    let mut expl_map = serde_json::Map::new();
    let mut parked = false;
    let mut judge_calls: i64 = 0;
    let mut judge_tokens_in: i64 = 0;
    let mut judge_tokens_out: i64 = 0;
    let mut judge_latency_ms: i64 = 0;
    let mut judge_model: Option<String> = None;
    for metric in input.metrics {
        match metric.grader_kind.as_str() {
            "none" => {
                let source = metric
                    .grader
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(metric.key.as_str());
                if let Some(v) = perf_value(source, output, input.meta, input.prices) {
                    grade_map.insert(metric.key.clone(), json!(v));
                }
                continue;
            }
            "human" => {
                parked = true;
                continue;
            }
            kind @ ("rubric" | "pairwise" | "gate_judge") => {
                if let Err(e) = grade::check_judge_not_subject(
                    grade::judge_model_of(&metric.grader),
                    &input.instrument.model_ref,
                ) {
                    return SlotGrade::Failed {
                        failure_class: "grader",
                        message: bounded(e.to_string()),
                    };
                }
                let req = JudgeRequest {
                    metric_key: &metric.key,
                    grader_kind: &metric.grader_kind,
                    grader: &metric.grader,
                    rubric: metric.rubric.as_deref(),
                    input: &input.case.input,
                    expected: input.case.expected.as_ref(),
                    output,
                    subject_model: &input.instrument.model_ref,
                };
                let outcome = match judge::invoke(
                    c,
                    ctx.st,
                    ctx.tenant.tenant,
                    ctx.job,
                    Some(ctx.actor),
                    &req,
                )
                .await
                {
                    Ok(o) => o,
                    Err(e) => {
                        return SlotGrade::Failed {
                            failure_class: "grader",
                            message: bounded(e.to_string()),
                        };
                    }
                };
                let meter = MeteredUsage {
                    use_: report::USE_JUDGE,
                    provider_id: outcome.provider_id.clone(),
                    model: outcome.model.clone(),
                    funding: outcome.funding.to_owned(),
                    tokens_in: outcome.usage.tokens_in,
                    tokens_out: outcome.usage.tokens_out,
                    calls: 1,
                    latency_ms: outcome.usage.latency_ms,
                };
                if let Err(e) =
                    insert_usage(c, input.instrument.job_id, run_id, ctx.actor, &meter).await
                {
                    return SlotGrade::Failed {
                        failure_class: "harness",
                        message: bounded(e.to_string()),
                    };
                }
                judge_calls += 1;
                judge_tokens_in += meter.tokens_in;
                judge_tokens_out += meter.tokens_out;
                judge_latency_ms += meter.latency_ms;
                judge_model = Some(outcome.model.clone());
                match grade::grade_metric(
                    &metric.key,
                    kind,
                    &metric.grader,
                    input.case.expected.as_ref(),
                    output,
                    &input.instrument.model_ref,
                    Some(outcome.verdict),
                ) {
                    Ok(Some(g)) => {
                        grade_map.insert(metric.key.clone(), json!(g.score));
                        expl_map.insert(metric.key.clone(), g.detail);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        return SlotGrade::Failed {
                            failure_class: "grader",
                            message: bounded(e.to_string()),
                        };
                    }
                }
            }
            kind => match grade::grade_metric(
                &metric.key,
                kind,
                &metric.grader,
                input.case.expected.as_ref(),
                output,
                &input.instrument.model_ref,
                None,
            ) {
                Ok(Some(g)) => {
                    grade_map.insert(metric.key.clone(), json!(g.score));
                    expl_map.insert(metric.key.clone(), g.detail);
                }
                Ok(None) => {}
                Err(e) => {
                    return SlotGrade::Failed {
                        failure_class: "grader",
                        message: bounded(e.to_string()),
                    };
                }
            },
        }
    }
    let status = if parked { "pending_label" } else { "ok" };
    SlotGrade::Graded(GradedSlot {
        status: status.to_owned(),
        grade: Value::Object(grade_map),
        explanation: Value::Object(expl_map),
        judge_usage: (judge_calls > 0).then(|| {
            json!({
                "calls": judge_calls,
                "tokens_in": judge_tokens_in,
                "tokens_out": judge_tokens_out,
                "latency_ms": judge_latency_ms,
            })
        }),
        judge_model,
    })
}

/// The spend of one run from its usage ledger rows: `(amount, unpriced_rows)` in the version's unit.
pub fn spend_of(usage: &[UsageRow], prices: &Value) -> (f64, i64) {
    let cost = report::price_usage(usage, prices);
    (cost.total, cost.unpriced)
}

async fn insert_attempt(
    c: &mut PgConnection,
    run_id: Uuid,
    case_id: Uuid,
    rep: i32,
    attempt: i32,
    class: &str,
    message: &str,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO eval_attempt_error (run_id, case_id, rep, attempt, failure_class, message) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT ON CONSTRAINT eval_attempt_error_unique DO NOTHING",
    )
    .bind(run_id)
    .bind(case_id)
    .bind(rep)
    .bind(attempt)
    .bind(class)
    .bind(bounded(message.to_owned()))
    .execute(&mut *c)
    .await?;
    Ok(())
}

async fn upsert_trace(
    c: &mut PgConnection,
    run_id: Uuid,
    case_id: Uuid,
    rep: i32,
    subject: &SubjectOk,
) -> ApiResult<()> {
    let bytes = subject.raw_output.len() as i32;
    let sha = sha256_hex(subject.raw_output.as_bytes());
    sqlx::query(
        "INSERT INTO eval_trace (run_id, case_id, rep, turns, raw_output, sha256, bytes) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT ON CONSTRAINT eval_trace_slot DO UPDATE SET \
         turns = EXCLUDED.turns, raw_output = EXCLUDED.raw_output, sha256 = EXCLUDED.sha256, bytes = EXCLUDED.bytes",
    )
    .bind(run_id)
    .bind(case_id)
    .bind(rep)
    .bind(Value::Array(subject.turns.clone()))
    .bind(&subject.raw_output)
    .bind(&sha)
    .bind(bytes)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Write one `usage_event` row for the eval ledger (`source = 'eval'`, `eval_run_id = run_id`). The tenant comes
/// from the connection's scope (`app_current_tenant()`).
async fn insert_usage(
    c: &mut PgConnection,
    job_id: Uuid,
    run_id: Uuid,
    actor: &str,
    m: &MeteredUsage,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO usage_event (job_id, event_key, source, \"use\", actor, provider_id, model, funding, \
                tokens_in, tokens_out, calls, latency_ms, eval_run_id) \
         VALUES ($1, $2, 'eval', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(job_id)
    .bind(Uuid::now_v7())
    .bind(m.use_)
    .bind(actor)
    .bind(&m.provider_id)
    .bind(&m.model)
    .bind(&m.funding)
    .bind(m.tokens_in.max(0))
    .bind(m.tokens_out.max(0))
    .bind(m.calls.max(0))
    .bind(m.latency_ms.max(0))
    .bind(run_id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

async fn insert_result(
    c: &mut PgConnection,
    run_id: Uuid,
    case_id: Uuid,
    rep: i32,
    slot: &GradedSlot,
    meta: &ResultMeta,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO eval_case_result (run_id, case_id, rep, status, grade, explanation, served_model, usage, \
                latency_ms, operation_call_ids, gate_evaluation_ids, judge_usage, judge_model) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         ON CONFLICT ON CONSTRAINT eval_case_result_slot DO NOTHING",
    )
    .bind(run_id)
    .bind(case_id)
    .bind(rep)
    .bind(&slot.status)
    .bind(&slot.grade)
    .bind(&slot.explanation)
    .bind(&meta.served_model)
    .bind(&meta.usage)
    .bind(meta.latency_ms)
    .bind(&meta.operation_call_ids)
    .bind(&meta.gate_evaluation_ids)
    .bind(&slot.judge_usage)
    .bind(&slot.judge_model)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Execute every unfilled `(case, rep)` slot of a run inline (the MVP executor: no worker queue). A slot that
/// already has a result row is skipped (start = resume); a slot whose earlier attempt failed is re-run with the
/// next attempt number and the failed attempt stays in `eval_attempt_error`.
pub async fn execute_run(
    c: &mut PgConnection,
    ctx: &RunCtx<'_>,
    instrument: &InstrumentRow,
    version: &VersionRow,
    run: &RunRow,
) -> ApiResult<()> {
    if !WIRED_SUBJECT_KINDS.contains(&instrument.subject_kind.as_str()) {
        return Err(ApiError::Unprocessable(
            "subject_not_wired",
            format!(
                "subject kind `{}` is not wired in this executor; wired kinds are {}.",
                instrument.subject_kind,
                WIRED_SUBJECT_KINDS.join(", ")
            ),
        ));
    }
    if let Some(ceiling) = run.cost_ceiling_cents {
        let usage = usage_rows(c, run.id).await?;
        let cost = report::price_usage(&usage, &version.prices);
        if cost.unit != "cents" {
            return Err(ApiError::Unprocessable(
                "ceiling_unpriceable",
                "The run has a cents ceiling but the version prices no tokens.".into(),
            ));
        }
        if cost.total >= ceiling as f64 {
            return Err(ApiError::Conflict(
                "cost_ceiling_reached",
                format!(
                    "The run has spent {:.2} cents against its ceiling of {ceiling}; no further execution is admitted.",
                    cost.total
                ),
            ));
        }
    }
    let cases = list_cases(c, instrument.id).await?;
    let metrics = list_metrics(c, instrument.id).await?;
    sqlx::query(
        "UPDATE eval_run SET status = 'running', started_at = COALESCE(started_at, now()), updated_at = now() \
         WHERE id = $1",
    )
    .bind(run.id)
    .execute(&mut *c)
    .await?;
    for rep in 0..run.reps {
        for case in &cases {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM eval_case_result WHERE run_id = $1 AND case_id = $2 AND rep = $3)",
            )
            .bind(run.id)
            .bind(case.id)
            .bind(rep)
            .fetch_one(&mut *c)
            .await?;
            if exists {
                continue;
            }
            let max_attempt: i32 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(attempt), 0) FROM eval_attempt_error WHERE run_id = $1 AND case_id = $2 AND rep = $3",
            )
            .bind(run.id)
            .bind(case.id)
            .bind(rep)
            .fetch_one(&mut *c)
            .await?;
            let attempt = max_attempt + 1;
            match execute_slot(c, ctx, instrument, case, attempt, run.round).await {
                SubjectOutcome::Failed {
                    failure_class,
                    message,
                } => {
                    insert_attempt(c, run.id, case.id, rep, attempt, failure_class, &message)
                        .await?;
                }
                SubjectOutcome::Ok(subject) => {
                    if subject.raw_output.len() > MAX_TRACE_BYTES {
                        insert_attempt(
                            c,
                            run.id,
                            case.id,
                            rep,
                            attempt,
                            "harness",
                            "the trace exceeds the 1 MiB cap",
                        )
                        .await?;
                        continue;
                    }
                    if let Some(meter) = &subject.meter {
                        insert_usage(c, instrument.job_id, run.id, ctx.actor, meter).await?;
                    }
                    let meta = subject.meta();
                    upsert_trace(c, run.id, case.id, rep, &subject).await?;
                    let input = GradeInput {
                        instrument,
                        prices: &version.prices,
                        case,
                        metrics: &metrics,
                        meta: &meta,
                    };
                    match grade_output(c, ctx, run.id, &input, &subject.output).await {
                        SlotGrade::Failed {
                            failure_class,
                            message,
                        } => {
                            insert_attempt(
                                c,
                                run.id,
                                case.id,
                                rep,
                                attempt + 1,
                                failure_class,
                                &message,
                            )
                            .await?;
                        }
                        SlotGrade::Graded(mut slot) => {
                            if subject.truncated && slot.status == "ok" {
                                slot.status = "truncated".to_owned();
                            }
                            insert_result(c, run.id, case.id, rep, &slot, &meta).await?;
                        }
                    }
                }
            }
        }
    }
    let total = (cases.len() as i64) * i64::from(run.reps);
    let filled: i64 = sqlx::query_scalar("SELECT count(*) FROM eval_case_result WHERE run_id = $1")
        .bind(run.id)
        .fetch_one(&mut *c)
        .await?;
    let status = if total > 0 && filled >= total {
        "complete"
    } else {
        "partial"
    };
    sqlx::query(
        "UPDATE eval_run SET status = $1, finished_at = now(), updated_at = now() WHERE id = $2",
    )
    .bind(status)
    .bind(run.id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// One slot carried across a regrade: the source slot's case id (for its trace) and the target case.
pub struct RegradeSlot {
    pub source_case_id: Uuid,
    pub target_case: CaseRow,
    pub rep: i32,
}

/// Re-grade stored outputs (from `eval_trace.raw_output` of `source_run`) under `version`'s current metrics in a
/// new run — **no subject call**. Slots with no stored trace record a `harness` attempt instead of a result.
pub async fn execute_regrade(
    c: &mut PgConnection,
    ctx: &RunCtx<'_>,
    instrument: &InstrumentRow,
    prices: &Value,
    source_run: &RunRow,
    run: &RunRow,
    slots: &[RegradeSlot],
) -> ApiResult<()> {
    let metrics = list_metrics(c, instrument.id).await?;
    sqlx::query(
        "UPDATE eval_run SET status = 'running', started_at = COALESCE(started_at, now()), updated_at = now() \
         WHERE id = $1",
    )
    .bind(run.id)
    .execute(&mut *c)
    .await?;
    for slot in slots {
        let trace: Option<(Value, String, String, i32)> = sqlx::query_as(
            "SELECT turns, raw_output, sha256, bytes FROM eval_trace WHERE run_id = $1 AND case_id = $2 AND rep = $3",
        )
        .bind(source_run.id)
        .bind(slot.source_case_id)
        .bind(slot.rep)
        .fetch_optional(&mut *c)
        .await?;
        let Some((turns, raw_output, sha, bytes)) = trace else {
            insert_attempt(
                c,
                run.id,
                slot.target_case.id,
                slot.rep,
                1,
                "harness",
                "the source slot has no stored trace to regrade",
            )
            .await?;
            continue;
        };
        // Carry the trace to the new run so a later regrade can read it too.
        sqlx::query(
            "INSERT INTO eval_trace (run_id, case_id, rep, turns, raw_output, sha256, bytes) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT ON CONSTRAINT eval_trace_slot DO NOTHING",
        )
        .bind(run.id)
        .bind(slot.target_case.id)
        .bind(slot.rep)
        .bind(&turns)
        .bind(&raw_output)
        .bind(&sha)
        .bind(bytes)
        .execute(&mut *c)
        .await?;
        let source_meta: Option<(String, Value, i32, Vec<String>, Vec<i64>)> = sqlx::query_as(
            "SELECT served_model, usage, latency_ms, operation_call_ids, gate_evaluation_ids \
             FROM eval_case_result WHERE run_id = $1 AND case_id = $2 AND rep = $3",
        )
        .bind(source_run.id)
        .bind(slot.source_case_id)
        .bind(slot.rep)
        .fetch_optional(&mut *c)
        .await?;
        let meta = match source_meta {
            Some((served_model, usage, latency_ms, operation_call_ids, gate_evaluation_ids)) => {
                ResultMeta {
                    served_model,
                    usage,
                    latency_ms,
                    operation_call_ids,
                    gate_evaluation_ids,
                }
            }
            None => ResultMeta::default(),
        };
        let output = output_of(&raw_output);
        let input = GradeInput {
            instrument,
            prices,
            case: &slot.target_case,
            metrics: &metrics,
            meta: &meta,
        };
        match grade_output(c, ctx, run.id, &input, &output).await {
            SlotGrade::Failed {
                failure_class,
                message,
            } => {
                insert_attempt(
                    c,
                    run.id,
                    slot.target_case.id,
                    slot.rep,
                    1,
                    failure_class,
                    &message,
                )
                .await?;
            }
            SlotGrade::Graded(slot_result) => {
                insert_result(
                    c,
                    run.id,
                    slot.target_case.id,
                    slot.rep,
                    &slot_result,
                    &meta,
                )
                .await?;
            }
        }
    }
    let filled: i64 = sqlx::query_scalar("SELECT count(*) FROM eval_case_result WHERE run_id = $1")
        .bind(run.id)
        .fetch_one(&mut *c)
        .await?;
    let status = if !slots.is_empty() && filled >= slots.len() as i64 {
        "complete"
    } else {
        "partial"
    };
    sqlx::query(
        "UPDATE eval_run SET status = $1, finished_at = now(), updated_at = now() WHERE id = $2",
    )
    .bind(status)
    .bind(run.id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

// ── climbs ───────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta() -> ResultMeta {
        ResultMeta {
            served_model: "m1".into(),
            usage: json!({"calls": 1, "tokens_in": 1000, "tokens_out": 500, "latency_ms": 42}),
            latency_ms: 42,
            operation_call_ids: vec!["op-1".into()],
            gate_evaluation_ids: vec![7],
        }
    }

    #[test]
    fn perf_values_read_latency_tokens_cents_and_counts() {
        let m = meta();
        let prices = json!({"m1": {"in_cents_per_1k": 1.0, "out_cents_per_1k": 2.0}});
        let out = json!({"operation_calls": [{"operation": "order.read", "state": "ok"}]});
        assert_eq!(perf_value("latency_ms", &out, &m, &prices), Some(42.0));
        assert_eq!(perf_value("tokens_in", &out, &m, &prices), Some(1000.0));
        assert_eq!(perf_value("tokens_out", &out, &m, &prices), Some(500.0));
        assert_eq!(perf_value("tokens", &out, &m, &prices), Some(1500.0));
        assert_eq!(perf_value("calls", &out, &m, &prices), Some(1.0));
        assert_eq!(perf_value("cents", &out, &m, &prices), Some(2.0));
        assert_eq!(perf_value("cents", &out, &m, &json!({})), None);
        assert_eq!(perf_value("operation_calls", &out, &m, &prices), Some(1.0));
        assert_eq!(perf_value("gate_evaluations", &out, &m, &prices), Some(1.0));
        assert_eq!(
            perf_value("custom", &json!({"custom": 3.5}), &m, &prices),
            Some(3.5)
        );
        assert_eq!(perf_value("missing", &out, &m, &prices), None);
    }
}

/// What a climb start inserts.
pub struct NewClimb<'a> {
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub goal_doc: Value,
    pub direction: &'a str,
    pub reps: i32,
    pub stopping: &'a str,
    pub plateau_k: i32,
    pub max_rounds: Option<i32>,
    pub delta: f64,
    pub off_limits: &'a [String],
    pub approve_each_round: bool,
    pub cost_ceiling_cents: Option<i32>,
    pub created_by: &'a str,
}

/// Insert a planned climb.
pub async fn insert_climb(c: &mut PgConnection, new: &NewClimb<'_>) -> ApiResult<ClimbRow> {
    sqlx::query_as::<_, ClimbRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_climb (instrument_id, version_id, goal, direction, reps, stopping, plateau_k, max_rounds, \
                delta, off_limits, approve_each_round, cost_ceiling_cents, created_by) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING {CLIMB_COLUMNS}"
    )))
    .bind(new.instrument_id)
    .bind(new.version_id)
    .bind(&new.goal_doc)
    .bind(new.direction)
    .bind(new.reps)
    .bind(new.stopping)
    .bind(new.plateau_k)
    .bind(new.max_rounds)
    .bind(new.delta)
    .bind(new.off_limits.to_vec())
    .bind(new.approve_each_round)
    .bind(new.cost_ceiling_cents)
    .bind(new.created_by)
    .fetch_one(&mut *c)
    .await
    .map_err(Into::into)
}

/// Read one climb of an instrument, or 404 `eval_climb_not_found`.
pub async fn get_climb(
    c: &mut PgConnection,
    instrument_id: Uuid,
    climb_id: Uuid,
) -> ApiResult<ClimbRow> {
    sqlx::query_as::<_, ClimbRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIMB_COLUMNS} FROM eval_climb WHERE instrument_id = $1 AND id = $2"
    )))
    .bind(instrument_id)
    .bind(climb_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(climb_not_found)
}

/// Read one climb of an instrument and lock it for the transaction (`FOR UPDATE`).
pub async fn lock_climb(
    c: &mut PgConnection,
    instrument_id: Uuid,
    climb_id: Uuid,
) -> ApiResult<ClimbRow> {
    sqlx::query_as::<_, ClimbRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIMB_COLUMNS} FROM eval_climb WHERE instrument_id = $1 AND id = $2 FOR UPDATE"
    )))
    .bind(instrument_id)
    .bind(climb_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(climb_not_found)
}

/// Every climb of an instrument, newest first.
pub async fn list_climbs(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Vec<ClimbRow>> {
    Ok(sqlx::query_as::<_, ClimbRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIMB_COLUMNS} FROM eval_climb WHERE instrument_id = $1 ORDER BY created_at DESC, id DESC"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// Whether an instrument has a climb that has not stopped (`planned` or `running`).
pub async fn open_climb(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Option<ClimbRow>> {
    Ok(sqlx::query_as::<_, ClimbRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {CLIMB_COLUMNS} FROM eval_climb WHERE instrument_id = $1 AND status IN ('planned', 'running') \
         LIMIT 1"
    )))
    .bind(instrument_id)
    .fetch_optional(&mut *c)
    .await?)
}

/// Update the climb's loop state.
pub async fn advance_climb(
    c: &mut PgConnection,
    climb_id: Uuid,
    goal_doc: &Value,
    current_round: i32,
    best_round: Option<i32>,
    best_test_score: Option<f64>,
    status: &str,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE eval_climb SET goal = $2, current_round = $3, best_round = $4, best_test_score = $5, status = $6, \
                updated_at = now() WHERE id = $1",
    )
    .bind(climb_id)
    .bind(goal_doc)
    .bind(current_round)
    .bind(best_round)
    .bind(best_test_score)
    .bind(status)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Save the climb's final narrative (and status).
pub async fn stop_climb(
    c: &mut PgConnection,
    climb_id: Uuid,
    status: &str,
    narrative_md: &str,
) -> ApiResult<ClimbRow> {
    sqlx::query_as::<_, ClimbRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE eval_climb SET status = $2, narrative_md = $3, updated_at = now() WHERE id = $1 \
         RETURNING {CLIMB_COLUMNS}"
    )))
    .bind(climb_id)
    .bind(status)
    .bind(narrative_md)
    .fetch_one(&mut *c)
    .await
    .map_err(Into::into)
}

/// The round runs of one climb (runs with `round > 0` whose summary names this climb), oldest first.
pub async fn climb_rounds(
    c: &mut PgConnection,
    instrument_id: Uuid,
    climb_id: Uuid,
) -> ApiResult<Vec<RunRow>> {
    let runs = sqlx::query_as::<_, RunRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM eval_run WHERE instrument_id = $1 AND round > 0 ORDER BY round, created_at"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?;
    let want = climb_id.to_string();
    Ok(runs
        .into_iter()
        .filter(|run| {
            run.summary
                .get("climb_id")
                .and_then(Value::as_str)
                .is_some_and(|id| id == want)
        })
        .collect())
}

/// The usage ledger rows of one climb's round runs (for the round-admission ceiling).
pub async fn climb_usage(
    c: &mut PgConnection,
    instrument_id: Uuid,
    climb_id: Uuid,
) -> ApiResult<Vec<UsageRow>> {
    let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT \"use\", model, tokens_in, tokens_out FROM usage_event u \
         WHERE u.source = 'eval' AND u.eval_run_id IN ( \
           SELECT r.id FROM eval_run r WHERE r.instrument_id = $1 AND r.summary->>'climb_id' = $2) \
         ORDER BY u.id",
    )
    .bind(instrument_id)
    .bind(climb_id.to_string())
    .fetch_all(&mut *c)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(use_, model, tokens_in, tokens_out)| UsageRow {
            use_,
            model,
            tokens_in,
            tokens_out,
        })
        .collect())
}

/// The trace split (`train`/`test`/`none`) of each named trace id; unknown ids are absent. Used by the climb round's
/// held-out wall: an analysis citing a `test`-split transcript is refused.
pub async fn trace_splits(
    c: &mut PgConnection,
    instrument_id: Uuid,
    trace_ids: &[Uuid],
) -> ApiResult<Vec<(Uuid, String)>> {
    if trace_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = trace_ids.to_vec();
    Ok(sqlx::query_as(
        "SELECT t.id, c.split FROM eval_trace t JOIN eval_case c ON c.id = t.case_id \
         WHERE c.instrument_id = $1 AND t.id = ANY($2)",
    )
    .bind(instrument_id)
    .bind(&ids)
    .fetch_all(&mut *c)
    .await?)
}

/// One settled round's numbers and decision.
#[derive(Clone, Debug)]
pub struct SettledRound {
    pub round: i32,
    pub run_id: Uuid,
    pub outcome: RoundOutcome,
    pub spend: f64,
    pub unpriced: i64,
    pub base_test: f64,
    pub excluded: usize,
    pub pattern: PriorPattern,
    pub decision: Decision,
}

/// The whole climb loop's state, recomputed from its rows.
pub struct ClimbSettle {
    pub settled: Vec<SettledRound>,
    pub in_flight: Option<(i32, Uuid, String)>,
    pub flat_streak: i32,
    pub spend: f64,
}

struct RunNumbers {
    outcome: RoundOutcome,
    spend: f64,
    unpriced: i64,
    excluded: usize,
}

/// Per-case means for one grade key over a run's `ok` rows, split by the case's split.
fn scores_by_split(
    results: &[ResultDbRow],
    cases: &HashMap<Uuid, &CaseRow>,
    key: &str,
) -> (BTreeMap<Uuid, f64>, BTreeMap<Uuid, f64>) {
    let mut sums: BTreeMap<Uuid, (f64, usize)> = BTreeMap::new();
    for row in results {
        if row.status != "ok" {
            continue;
        }
        if let Some(value) = row.grade.get(key).and_then(Value::as_f64)
            && value.is_finite()
        {
            let entry = sums.entry(row.case_id).or_insert((0.0, 0));
            entry.0 += value;
            entry.1 += 1;
        }
    }
    let mut train = BTreeMap::new();
    let mut test = BTreeMap::new();
    for (case_id, (sum, count)) in sums {
        let mean = sum / count as f64;
        match cases.get(&case_id).map(|c| c.split.as_str()) {
            Some("train") => {
                train.insert(case_id, mean);
            }
            Some("test") => {
                test.insert(case_id, mean);
            }
            _ => {}
        }
    }
    (train, test)
}

fn map_mean(values: impl Iterator<Item = f64>) -> (f64, usize) {
    let values: Vec<f64> = values.collect();
    if values.is_empty() {
        return (0.0, 0);
    }
    (
        values.iter().sum::<f64>() / values.len() as f64,
        values.len(),
    )
}

async fn run_numbers(
    c: &mut PgConnection,
    run: &RunRow,
    round: i32,
    goal: &Goal,
    prices: &Value,
    cases: &HashMap<Uuid, &CaseRow>,
) -> ApiResult<RunNumbers> {
    let results = results_of(c, run.id).await?;
    let usage = usage_rows(c, run.id).await?;
    let (spend, unpriced) = spend_of(&usage, prices);
    let (train, test) = scores_by_split(&results, cases, &goal.target);
    let (train_mean, n_train) = map_mean(train.values().copied());
    let (test_mean, n_test) = map_mean(test.values().copied());
    let mut holds = Vec::new();
    for hold in &goal.hold {
        let (t, x) = scores_by_split(&results, cases, &hold.metric);
        let (value, _) = map_mean(t.values().chain(x.values()).copied());
        holds.push(HoldReading {
            metric: hold.metric.clone(),
            value,
            min: hold.min,
        });
    }
    let excluded = results.iter().filter(|r| r.status != "ok").count();
    let graded_cases: usize = results
        .iter()
        .filter(|r| r.status == "ok")
        .map(|r| r.case_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let cost_cents = Some(if graded_cases == 0 {
        0.0
    } else {
        spend / graded_cases as f64
    });
    Ok(RunNumbers {
        outcome: RoundOutcome {
            round,
            train: train_mean,
            test: test_mean,
            cost_cents,
            n_train,
            n_test,
            holds,
        },
        spend,
        unpriced,
        excluded,
    })
}

/// Recompute every round's decision from the rows and say what is still running.
pub async fn settle_climb(
    c: &mut PgConnection,
    climb: &ClimbRow,
    goal: &Goal,
    version: &VersionRow,
) -> ApiResult<ClimbSettle> {
    let delta = climb.delta;
    let cases = list_cases(c, climb.instrument_id).await?;
    let case_map: HashMap<Uuid, &CaseRow> = cases.iter().map(|row| (row.id, row)).collect();
    let rounds = climb_rounds(c, climb.instrument_id, climb.id).await?;
    let baseline = baseline_run(c, climb.instrument_id).await?;
    let mut base: Option<RoundOutcome> = None;
    let mut base_spend = 0.0_f64;
    if let Some(run) = baseline
        .as_ref()
        .filter(|r| r.version_id == climb.version_id && finished(&r.status))
    {
        let numbers = run_numbers(c, run, 0, goal, &version.prices, &case_map).await?;
        base = Some(numbers.outcome);
        base_spend = numbers.spend;
    }
    let mut settled: Vec<SettledRound> = Vec::new();
    let mut in_flight = None;
    let mut spend = 0.0_f64;
    let mut prior: Option<PriorPattern> = None;
    for row in &rounds {
        let numbers = run_numbers(c, row, row.round, goal, &version.prices, &case_map).await?;
        spend += numbers.spend;
        let categorisation = row
            .summary
            .get("categorisation")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !finished(&row.status) {
            in_flight = Some((row.round, row.id, row.status.clone()));
            break;
        }
        let Some(base_outcome) = base.clone() else {
            in_flight = Some((row.round, row.id, row.status.clone()));
            break;
        };
        let decision = climb::keep_or_revert(
            goal,
            &base_outcome,
            &numbers.outcome,
            base_spend,
            numbers.spend,
            prior,
            delta,
        );
        let pattern = PriorPattern {
            train: goal
                .direction
                .movement(base_outcome.train, numbers.outcome.train, delta),
            test: goal
                .direction
                .movement(base_outcome.test, numbers.outcome.test, delta),
            kept: decision == Decision::Keep,
        };
        prior = Some(pattern);
        base = Some(numbers.outcome.clone());
        base_spend = numbers.spend;
        settled.push(SettledRound {
            round: row.round,
            run_id: row.id,
            outcome: numbers.outcome,
            spend: numbers.spend,
            unpriced: numbers.unpriced,
            base_test: base_outcome.test,
            excluded: numbers.excluded,
            pattern,
            decision,
        });
        // A categorisation round's pattern is not a witness for the next round's one-off rule; it still counts
        // toward the flat streak (its numbers are flat too).
        if categorisation {
            prior = Some(PriorPattern {
                train: Movement::Flat,
                test: Movement::Flat,
                kept: false,
            });
        }
    }
    let mut flat_streak = 0_i32;
    for round in &settled {
        if round.decision.is_flat() {
            flat_streak += 1;
        } else {
            flat_streak = 0;
        }
    }
    Ok(ClimbSettle {
        settled,
        in_flight,
        flat_streak,
        spend,
    })
}

/// The movement spelling stored on a round's summary.
pub fn movement_name(movement: Movement) -> &'static str {
    match movement {
        Movement::Up => "up",
        Movement::Flat => "flat",
        Movement::Down => "down",
    }
}

/// Persist each settled round's decision on its run's `summary` (never trusted on read — recomputed).
pub async fn persist_round_decisions(
    c: &mut PgConnection,
    settled: &[SettledRound],
) -> ApiResult<()> {
    for round in settled {
        let reason = match round.decision {
            Decision::Keep => Value::Null,
            Decision::Revert(r) => json!(r.as_str()),
        };
        let patch = json!({
            "train": round.outcome.train,
            "test": round.outcome.test,
            "n_train": round.outcome.n_train,
            "n_test": round.outcome.n_test,
            "excluded": round.excluded,
            "spend": round.spend,
            "unpriced": round.unpriced,
            "base_test": round.base_test,
            "delta": round.outcome.test - round.base_test,
            "train_movement": movement_name(round.pattern.train),
            "test_movement": movement_name(round.pattern.test),
            "decision": round.decision.as_str(),
            "reason": reason,
        });
        sqlx::query(
            "UPDATE eval_run SET summary = summary || $1::jsonb, updated_at = now() WHERE id = $2",
        )
        .bind(patch)
        .bind(round.run_id)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

/// The winner: the kept round with the best number for this goal (quality: highest held-out; cost: cheapest
/// ledger spend, fully priced rounds beating partially priced ones).
pub fn best_of(settled: &[SettledRound], goal: &Goal) -> (Option<i32>, Option<f64>) {
    let mut best: Option<&SettledRound> = None;
    for round in settled {
        if round.decision != Decision::Keep {
            continue;
        }
        let better = match best {
            None => true,
            Some(current) if goal.is_cost() => match (round.unpriced == 0, current.unpriced == 0) {
                (true, false) => true,
                (false, true) => false,
                _ => round.spend < current.spend,
            },
            Some(current) => round.outcome.test > current.outcome.test,
        };
        if better {
            best = Some(round);
        }
    }
    match best {
        Some(round) => (Some(round.round), Some(round.outcome.test)),
        None => (None, None),
    }
}

/// The climb's final report: status table, What moved / What did not / Why / What to do next, and the named
/// winner. Applying a winning round to the live job is a person's action on the existing draft → cut → apply path;
/// the climb names the winner and never promotes.
pub fn climb_narrative(
    climb: &ClimbRow,
    goal: &Goal,
    state: &ClimbSettle,
    best: (Option<i32>, Option<f64>),
    reason: &str,
    unit: &str,
) -> String {
    let mut out = String::new();
    out.push_str("# Eval climb report\n\n");
    out.push_str(&format!(
        "Target `{}` ({}) · band {} · {} rounds · stopped: {}\n\n",
        goal.target,
        goal.direction.as_str(),
        climb.delta,
        state.settled.len(),
        reason
    ));
    out.push_str("| round | spend | quality | decision | reason |\n|---|---|---|---|---|\n");
    let quality = |outcome: &RoundOutcome| -> String {
        if !outcome.holds.is_empty() {
            return outcome
                .holds
                .iter()
                .map(|h| format!("{} {:.4} (floor {:.4})", h.metric, h.value, h.min))
                .collect::<Vec<_>>()
                .join("; ");
        }
        if goal.is_cost() {
            "—".to_owned()
        } else {
            format!("{} {:.4} held-out", goal.target, outcome.test)
        }
    };
    for round in &state.settled {
        let reason = match round.decision {
            Decision::Keep => "—".to_owned(),
            Decision::Revert(r) => r.as_str().to_owned(),
        };
        out.push_str(&format!(
            "| {} | {:.2} {unit} | {} | {} | {reason} |\n",
            round.round,
            round.spend,
            quality(&round.outcome),
            round.decision.as_str(),
        ));
    }
    out.push_str(&format!(
        "\nTotal spend: {:.2} {unit} — the sum of every round's usage ledger (subject, judge and billed failed calls).\n",
        state.spend
    ));
    out.push_str("\n## What moved\n\n");
    let kept: Vec<&SettledRound> = state
        .settled
        .iter()
        .filter(|r| r.decision == Decision::Keep)
        .collect();
    if kept.is_empty() {
        out.push_str("No round was kept: every change was reverted.\n");
    } else {
        for round in &kept {
            out.push_str(&format!(
                "- round {}: {:.2} {unit}; {}\n",
                round.round,
                round.spend,
                quality(&round.outcome)
            ));
        }
    }
    out.push_str("\n## What did not\n\n");
    let reverted: Vec<&SettledRound> = state
        .settled
        .iter()
        .filter(|r| r.decision != Decision::Keep)
        .collect();
    if reverted.is_empty() {
        out.push_str("Every round was kept.\n");
    } else {
        for round in &reverted {
            let reason = match round.decision {
                Decision::Revert(r) => r.as_str(),
                Decision::Keep => "-",
            };
            out.push_str(&format!("- round {}: reverted ({reason})\n", round.round));
        }
    }
    out.push_str("\n## Why\n\n");
    if state.flat_streak >= 2 {
        out.push_str(&format!(
            "{} consecutive rounds were flat: the failure is not more content. The buckets the triage round \
             named are the material to work from.\n",
            state.flat_streak
        ));
    } else if goal.is_cost() {
        out.push_str(
            "Each decision compared a round's ledger spend with the quality floor the plan registered before \
             round 1.\n",
        );
    } else {
        out.push_str(
            "Each decision was taken on the version's held-out split, which was never redrawn.\n",
        );
    }
    out.push_str("\n## What to do next\n\n");
    match best {
        (Some(round), _) if goal.is_cost() => {
            out.push_str(&format!(
                "**Cheapest kept round: round {round}**. Applying it to the live job is a person's draft → \
                 release cut → apply action; this climb names the winner and never promotes.\n"
            ));
        }
        (Some(round), Some(score)) => out.push_str(&format!(
            "**Winner: round {round}**, held-out {score:.4}. Applying it to the live job is a person's draft → \
             release cut → apply action; this climb names the winner and never promotes.\n"
        )),
        _ => out.push_str("No round beat the baseline, so the baseline stands. Nothing is applied.\n"),
    }
    out
}

/// The run signature for the paired comparison (comparability refusal).
pub fn signature(run: &RunRow, version: &VersionRow) -> RunSignature {
    RunSignature {
        version_id: run.version_id,
        digest: run
            .instrument_digest
            .clone()
            .unwrap_or_else(|| version.digest.clone()),
        split_sha256: version.split_sha256.clone(),
    }
}

/// Refuse two runs that did not measure the same thing: 409 `not_comparable` naming which field differs.
pub fn ensure_comparable(a: &RunSignature, b: &RunSignature) -> ApiResult<()> {
    comparable(a, b).map_err(|why| {
        ApiError::Conflict(
            "not_comparable",
            format!(
                "The two runs are not comparable: they differ by {}.",
                why.as_str()
            ),
        )
        .with("reason", json!(why.as_str()))
    })
}

/// The per-case mean score of a run for one metric key (over its `ok` rows), used by the paired comparison.
pub async fn case_scores(
    c: &mut PgConnection,
    run_id: Uuid,
    metric: &str,
) -> ApiResult<BTreeMap<Uuid, f64>> {
    let results = results_of(c, run_id).await?;
    let mut sums: BTreeMap<Uuid, (f64, usize)> = BTreeMap::new();
    for row in &results {
        if row.status != "ok" {
            continue;
        }
        if let Some(score) = row.grade.get(metric).and_then(Value::as_f64)
            && score.is_finite()
        {
            let entry = sums.entry(row.case_id).or_insert((0.0, 0));
            entry.0 += score;
            entry.1 += 1;
        }
    }
    Ok(sums
        .into_iter()
        .map(|(case, (sum, count))| (case, sum / count as f64))
        .collect())
}

/// The `Stopping` of a climb row.
pub fn stopping_of(climb: &ClimbRow) -> ApiResult<Stopping> {
    Stopping::parse(&climb.stopping, climb.plateau_k, climb.max_rounds)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("stored climb stopping is invalid: {e}")))
}

//! Eval audit (0316): a mechanical checklist and grader controls recorded against one instrument version, with
//! findings a person decides.
//!
//! The audit only reads the instrument's rows — it never edits the instrument, its cases, its metrics or its
//! versions — and records one append-only `eval_audit` row plus one `eval_audit_finding` per failed or warned
//! control/check. The controls run the same pure graders the runner uses ([`super::grade::grade_deterministic`],
//! [`super::grade::check_judge_not_subject`]):
//! - **oracle** — the write-only answer key graded by each deterministic quality metric must score 1.0;
//! - **null** — an empty answer graded by the same graders must never score above 0 (a grader error is recorded as
//!   rejected, never a zero);
//! - **judge_guard** — every judge metric names a judge model that is not the subject model, and the guard refuses
//!   the subject model itself (known-negative control).
//!
//! Checklist: `test_split` (both sides of the locked split exist), `digest_matches` (the version digest still equals
//! the digest recomputed from the current rows, judge prompt hashes folded in), `delta_above_noise_floor` (every
//! climb on this version sets a delta at or above `1/sqrt(n_test · reps)`).

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::grade;
use super::judge;
use super::report;
use super::store::{self, CaseRow, InstrumentRow, MetricRow, VersionRow};
use crate::error::{ApiError, ApiResult};

/// One `eval_audit` row (append-only).
#[derive(Clone, Debug, sqlx::FromRow, Serialize)]
pub struct AuditRow {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub instrument_digest: String,
    pub status: String,
    pub checklist: Value,
    pub controls: Value,
    pub summary: Value,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

const AUDIT_COLUMNS: &str = "id, instrument_id, version_id, instrument_digest, status, checklist, controls, \
     summary, created_by, created_at";

/// One `eval_audit_finding` row.
#[derive(Clone, Debug, sqlx::FromRow, Serialize)]
pub struct FindingRow {
    pub id: Uuid,
    pub audit_id: Uuid,
    pub instrument_id: Uuid,
    pub code: String,
    pub severity: String,
    pub message: String,
    pub detail: Value,
    pub decision: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decision_note: Option<String>,
    pub created_at: DateTime<Utc>,
}

const FINDING_COLUMNS: &str = "id, audit_id, instrument_id, code, severity, message, detail, decision, \
     decided_by, decided_at, decision_note, created_at";

/// One checklist item.
fn item(key: &str, status: &str, detail: Value) -> Value {
    json!({"key": key, "status": status, "detail": detail})
}

/// The oracle and null controls over the deterministic quality graders: `(oracle, null)`.
pub fn grader_controls(cases: &[CaseRow], metrics: &[MetricRow]) -> (Value, Value) {
    let deterministic: Vec<&MetricRow> = metrics
        .iter()
        .filter(|m| m.role == "quality" && m.grader_kind == "deterministic")
        .collect();
    let mut oracle_total = 0_i64;
    let mut oracle_pass = 0_i64;
    let mut oracle_failures: Vec<Value> = Vec::new();
    let mut null_total = 0_i64;
    let mut null_zero = 0_i64;
    let mut null_errors = 0_i64;
    let mut null_above: Vec<Value> = Vec::new();
    for metric in &deterministic {
        for case in cases {
            if let Some(expected) = case.expected.as_ref() {
                oracle_total += 1;
                match grade::grade_deterministic(
                    &metric.key,
                    &metric.grader,
                    case.expected.as_ref(),
                    expected,
                ) {
                    Ok(g) if g.score >= 1.0 => oracle_pass += 1,
                    Ok(g) => oracle_failures.push(json!({
                        "metric": metric.key,
                        "case": case.id,
                        "score": g.score,
                    })),
                    Err(e) => oracle_failures.push(json!({
                        "metric": metric.key,
                        "case": case.id,
                        "error": e.to_string(),
                    })),
                }
            }
            null_total += 1;
            match grade::grade_deterministic(
                &metric.key,
                &metric.grader,
                case.expected.as_ref(),
                &Value::Null,
            ) {
                Ok(g) if g.score <= 0.0 => null_zero += 1,
                Ok(g) => null_above.push(json!({
                    "metric": metric.key,
                    "case": case.id,
                    "score": g.score,
                })),
                Err(_) => null_errors += 1,
            }
        }
    }
    let oracle_status = if oracle_total == 0 {
        "n/a"
    } else if oracle_failures.is_empty() {
        "pass"
    } else {
        "fail"
    };
    let null_status = if null_total == 0 {
        "n/a"
    } else if null_above.is_empty() {
        "pass"
    } else {
        "fail"
    };
    (
        json!({
            "status": oracle_status,
            "evaluated": oracle_total,
            "passed": oracle_pass,
            "failures": oracle_failures,
        }),
        json!({
            "status": null_status,
            "evaluated": null_total,
            "zeroed": null_zero,
            "errors": null_errors,
            "above_zero": null_above,
        }),
    )
}

/// The judge configuration guard and its known-negative control: every judge metric's configured model must differ
/// from the subject model, and the guard must refuse the subject model offered as the judge.
pub fn judge_guard_control(instrument: &InstrumentRow, metrics: &[MetricRow]) -> Value {
    let judges: Vec<&MetricRow> = metrics
        .iter()
        .filter(|m| matches!(m.grader_kind.as_str(), "rubric" | "pairwise" | "gate_judge"))
        .collect();
    let mut failures: Vec<Value> = Vec::new();
    for metric in &judges {
        let configured = grade::judge_model_of(&metric.grader);
        if let Err(e) = grade::check_judge_not_subject(configured, &instrument.model_ref) {
            failures.push(json!({"metric": metric.key, "error": e.to_string()}));
        }
        if !instrument.model_ref.trim().is_empty()
            && !matches!(
                grade::check_judge_not_subject(
                    Some(instrument.model_ref.as_str()),
                    &instrument.model_ref
                ),
                Err(grade::GradingError::JudgeIsSubject { .. })
            )
        {
            failures.push(json!({
                "metric": metric.key,
                "error": "the guard did not refuse the subject model offered as judge",
            }));
        }
    }
    let status = if judges.is_empty() {
        "n/a"
    } else if failures.is_empty() {
        "pass"
    } else {
        "fail"
    };
    json!({"status": status, "checked": judges.len() as i64, "failures": failures})
}

/// The mechanical checklist. `climbs` is `(delta, reps)` of every climb on this version.
pub fn checklist(
    instrument: &InstrumentRow,
    version: &VersionRow,
    cases: &[CaseRow],
    metrics: &[MetricRow],
    current_digest: &str,
    climbs: &[(f64, i32)],
) -> Value {
    let train = cases.iter().filter(|c| c.split == "train").count();
    let test = cases.iter().filter(|c| c.split == "test").count();
    let split_status = if instrument.split_locked_at.is_none() {
        "fail"
    } else if train > 0 && test > 0 {
        "pass"
    } else {
        "fail"
    };
    let split = item(
        "test_split",
        split_status,
        json!({
            "train": train,
            "test": test,
            "locked": instrument.split_locked_at.is_some(),
            "version_split_matches": version.split_sha256.is_some()
                && version.split_sha256 == instrument.split_sha256,
        }),
    );

    let guard = judge_guard_control(instrument, metrics);
    let guard_status = guard["status"].as_str().unwrap_or("n/a").to_owned();
    let guard_item = item("judge_guard", &guard_status, guard);

    let digest = item(
        "digest_matches",
        if current_digest == version.digest {
            "pass"
        } else {
            "fail"
        },
        json!({
            "version_digest": version.digest,
            "current_digest": current_digest,
            "rubric_prompt_sha256": judge::rubric_prompt_sha256(),
            "pairwise_prompt_sha256": judge::pairwise_prompt_sha256(),
        }),
    );

    let mut below: Vec<Value> = Vec::new();
    for (delta, reps) in climbs {
        if let Some(floor) = report::noise_floor(test, *reps)
            && *delta < floor
        {
            below.push(json!({"delta": delta, "reps": reps, "noise_floor": floor}));
        }
    }
    let floor = item(
        "delta_above_noise_floor",
        if climbs.is_empty() {
            "n/a"
        } else if below.is_empty() {
            "pass"
        } else {
            "fail"
        },
        json!({
            "test_cases": test,
            "noise_floor_reps_1": report::noise_floor(test, 1),
            "climbs_checked": climbs.len() as i64,
            "below_floor": below,
        }),
    );

    json!([split, guard_item, digest, floor])
}

/// Run one audit of `instrument` at `version`, record it and its findings, and return both.
pub async fn start(
    c: &mut PgConnection,
    instrument: &InstrumentRow,
    version: &VersionRow,
    created_by: &str,
) -> ApiResult<(AuditRow, Vec<FindingRow>)> {
    let cases = store::list_cases(c, instrument.id).await?;
    let metrics = store::list_metrics(c, instrument.id).await?;
    let current =
        store::current_digest(c, instrument, &version.prices, &version.environment_pins).await?;
    let climbs: Vec<(f64, i32)> = sqlx::query_as(
        "SELECT delta, reps FROM eval_climb WHERE instrument_id = $1 AND version_id = $2 \
         ORDER BY created_at, id",
    )
    .bind(instrument.id)
    .bind(version.id)
    .fetch_all(&mut *c)
    .await?;
    let (oracle, nulls) = grader_controls(&cases, &metrics);
    let guard = judge_guard_control(instrument, &metrics);
    let checklist = checklist(instrument, version, &cases, &metrics, &current, &climbs);
    let controls = json!({"oracle": oracle, "null": nulls, "judge_guard": guard});
    let status_of = |v: &Value| v["status"].as_str().unwrap_or("n/a").to_owned();
    let mut planned: Vec<(String, &'static str, String, Value)> = Vec::new();
    if status_of(&controls["oracle"]) == "fail" {
        planned.push((
            "control_oracle".to_owned(),
            "fail",
            "The oracle control (the answer key graded by a deterministic metric) scored below 1.0."
                .to_owned(),
            json!({ "failures": controls["oracle"]["failures"] }),
        ));
    }
    if status_of(&controls["null"]) == "fail" {
        planned.push((
            "control_null".to_owned(),
            "fail",
            "The null control (an empty answer graded by a deterministic metric) scored above 0."
                .to_owned(),
            json!({ "above_zero": controls["null"]["above_zero"] }),
        ));
    }
    if status_of(&controls["judge_guard"]) == "fail" {
        planned.push((
            "control_judge_guard".to_owned(),
            "fail",
            "A judge metric is misconfigured, or the judge-is-not-the-subject guard did not refuse the subject model offered as judge."
                .to_owned(),
            json!({ "failures": controls["judge_guard"]["failures"] }),
        ));
    }
    for check in checklist.as_array().into_iter().flatten() {
        let key = check["key"].as_str().unwrap_or("check");
        let status = check["status"].as_str().unwrap_or("n/a");
        if matches!(status, "pass" | "n/a") {
            continue;
        }
        let severity = if status == "fail" { "fail" } else { "warn" };
        planned.push((
            key.to_owned(),
            severity,
            format!("Checklist item `{key}` is {status}."),
            check["detail"].clone(),
        ));
    }
    let fail = planned.iter().filter(|f| f.1 == "fail").count() as i64;
    let warn = planned.iter().filter(|f| f.1 == "warn").count() as i64;
    let controls_pass = ["oracle", "null", "judge_guard"]
        .iter()
        .all(|k| matches!(status_of(&controls[*k]).as_str(), "pass" | "n/a"));
    let checklist_pass = checklist
        .as_array()
        .into_iter()
        .flatten()
        .all(|it| matches!(it["status"].as_str(), Some("pass" | "n/a")));
    let summary = json!({
        "controls_pass": controls_pass,
        "checklist_pass": checklist_pass,
        "findings": planned.len() as i64,
        "fail": fail,
        "warn": warn,
    });
    let audit = sqlx::query_as::<_, AuditRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO eval_audit (instrument_id, version_id, instrument_digest, checklist, controls, summary, \
                created_by) VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {AUDIT_COLUMNS}"
    )))
    .bind(instrument.id)
    .bind(version.id)
    .bind(&version.digest)
    .bind(&checklist)
    .bind(&controls)
    .bind(&summary)
    .bind(created_by)
    .fetch_one(&mut *c)
    .await?;
    let mut findings = Vec::with_capacity(planned.len());
    for (code, severity, message, detail) in &planned {
        let row = sqlx::query_as::<_, FindingRow>(sqlx::AssertSqlSafe(format!(
            "INSERT INTO eval_audit_finding (audit_id, instrument_id, code, severity, message, detail) \
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING {FINDING_COLUMNS}"
        )))
        .bind(audit.id)
        .bind(instrument.id)
        .bind(code)
        .bind(*severity)
        .bind(message)
        .bind(detail)
        .fetch_one(&mut *c)
        .await?;
        findings.push(row);
    }
    Ok((audit, findings))
}

/// 404 `eval_audit_not_found`.
pub fn audit_not_found() -> ApiError {
    ApiError::Missing(
        "eval_audit_not_found",
        "No eval audit with that id in this instrument.".into(),
    )
}

/// 404 `eval_finding_not_found`.
pub fn finding_not_found() -> ApiError {
    ApiError::Missing(
        "eval_finding_not_found",
        "No finding with that id in this audit.".into(),
    )
}

/// The audits of an instrument, newest first.
pub async fn list_audits(c: &mut PgConnection, instrument_id: Uuid) -> ApiResult<Vec<AuditRow>> {
    Ok(sqlx::query_as::<_, AuditRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {AUDIT_COLUMNS} FROM eval_audit WHERE instrument_id = $1 \
         ORDER BY created_at DESC, id DESC"
    )))
    .bind(instrument_id)
    .fetch_all(&mut *c)
    .await?)
}

/// One audit of an instrument, else 404 `eval_audit_not_found`.
pub async fn get_audit(
    c: &mut PgConnection,
    instrument_id: Uuid,
    audit_id: Uuid,
) -> ApiResult<AuditRow> {
    sqlx::query_as::<_, AuditRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {AUDIT_COLUMNS} FROM eval_audit WHERE instrument_id = $1 AND id = $2"
    )))
    .bind(instrument_id)
    .bind(audit_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(audit_not_found)
}

/// The findings of an audit, oldest first.
pub async fn findings_of(c: &mut PgConnection, audit_id: Uuid) -> ApiResult<Vec<FindingRow>> {
    Ok(sqlx::query_as::<_, FindingRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {FINDING_COLUMNS} FROM eval_audit_finding WHERE audit_id = $1 ORDER BY created_at, id"
    )))
    .bind(audit_id)
    .fetch_all(&mut *c)
    .await?)
}

/// One finding of an audit, else 404 `eval_finding_not_found`.
pub async fn find_finding(
    c: &mut PgConnection,
    audit_id: Uuid,
    finding_id: Uuid,
) -> ApiResult<FindingRow> {
    sqlx::query_as::<_, FindingRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {FINDING_COLUMNS} FROM eval_audit_finding WHERE audit_id = $1 AND id = $2"
    )))
    .bind(audit_id)
    .bind(finding_id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(finding_not_found)
}

/// Decide one open finding (`accepted` | `dismissed`) as `decided_by`. A decided finding is 409
/// `finding_decided`.
pub async fn decide_finding(
    c: &mut PgConnection,
    audit_id: Uuid,
    finding_id: Uuid,
    decision: &str,
    note: Option<&str>,
    decided_by: &str,
) -> ApiResult<FindingRow> {
    let row = find_finding(c, audit_id, finding_id).await?;
    if row.decision != "open" {
        return Err(ApiError::Conflict(
            "finding_decided",
            format!(
                "Finding {} was already {} and cannot be decided again.",
                row.code, row.decision
            ),
        ));
    }
    sqlx::query(
        "UPDATE eval_audit_finding SET decision = $1, decided_by = $2, decided_at = now(), \
                decision_note = $3 WHERE id = $4 AND decision = 'open'",
    )
    .bind(decision)
    .bind(decided_by)
    .bind(note)
    .bind(finding_id)
    .execute(&mut *c)
    .await?;
    find_finding(c, audit_id, finding_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch() -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_default()
    }

    fn instrument() -> InstrumentRow {
        InstrumentRow {
            id: Uuid::from_u128(1),
            job_id: Uuid::from_u128(2),
            name: "audit".into(),
            purpose: String::new(),
            subject_kind: "scripted".into(),
            entry_point: String::new(),
            model_ref: "subject-m1".into(),
            prompt_ref: String::new(),
            inputs_schema: json!({}),
            status: "draft".into(),
            current_version_id: None,
            split_sha256: Some("a".repeat(64)),
            split_locked_at: Some(epoch()),
            created_by: "u".into(),
            created_at: epoch(),
            updated_at: epoch(),
        }
    }

    fn version(digest: &str) -> VersionRow {
        VersionRow {
            id: Uuid::from_u128(3),
            instrument_id: Uuid::from_u128(1),
            ordinal: 1,
            digest: digest.to_owned(),
            split_sha256: Some("a".repeat(64)),
            split_locked_at: Some(epoch()),
            prices: json!({}),
            environment_pins: json!({}),
            note: String::new(),
            created_by: "u".into(),
            created_at: epoch(),
        }
    }

    fn case(n: u128, split: &str, expected: Option<Value>) -> CaseRow {
        CaseRow {
            id: Uuid::from_u128(n),
            instrument_id: Uuid::from_u128(1),
            ordinal: n as i32,
            input: json!({"message": "q"}),
            expected,
            tags: vec!["solo".into()],
            source: "handwritten".into(),
            gold_provenance: "human_written".into(),
            split: split.into(),
            meta: json!({}),
            created_at: epoch(),
            updated_at: epoch(),
        }
    }

    fn metric(key: &str, grader_kind: &str, grader: Value) -> MetricRow {
        MetricRow {
            id: Uuid::from_u128(10),
            instrument_id: Uuid::from_u128(1),
            key: key.into(),
            role: "quality".into(),
            kind: "binary".into(),
            better: "higher".into(),
            label: key.into(),
            unit: None,
            grader_kind: grader_kind.into(),
            grader,
            rubric: Some("a rubric".into()),
            ordinal: 0,
        }
    }

    #[test]
    fn oracle_scores_one_and_null_scores_zero_or_is_rejected() {
        let cases = vec![
            case(1, "train", Some(json!("yes"))),
            case(2, "test", Some(json!("no"))),
        ];
        let metrics = vec![
            metric("exact", "deterministic", json!({"check": "exact"})),
            metric("leak", "deterministic", json!({"check": "no_leak"})),
        ];
        let (oracle, nulls) = grader_controls(&cases, &metrics);
        assert_eq!(oracle["status"], json!("pass"), "{oracle}");
        assert_eq!(oracle["evaluated"], json!(4));
        assert_eq!(
            nulls["status"],
            json!("fail"),
            "no_leak rewards an empty answer: {nulls}"
        );
        assert_eq!(nulls["above_zero"][0]["metric"], json!("leak"));
        let (_, nulls) = grader_controls(
            &cases,
            &[metric("exact", "deterministic", json!({"check": "exact"}))],
        );
        assert_eq!(nulls["status"], json!("pass"), "{nulls}");
        let (oracle, _) = grader_controls(&cases, &[]);
        assert_eq!(oracle["status"], json!("n/a"), "{oracle}");
    }

    #[test]
    fn the_judge_guard_pass_and_the_known_negative_control() {
        let inst = instrument();
        let ok = metric(
            "q",
            "rubric",
            json!({"model": "judge-m2", "judge_service": "llm_small"}),
        );
        let guard = judge_guard_control(&inst, &[ok]);
        assert_eq!(guard["status"], json!("pass"), "{guard}");
        assert_eq!(guard["checked"], json!(1));
        let bad = metric("q", "rubric", json!({"model": "subject-m1"}));
        let guard = judge_guard_control(&inst, &[bad]);
        assert_eq!(guard["status"], json!("fail"), "{guard}");
        assert_eq!(judge_guard_control(&inst, &[])["status"], json!("n/a"));
    }

    #[test]
    fn checklist_requires_both_split_sides_a_matching_digest_and_a_delta_above_the_floor() {
        let inst = instrument();
        let cases = vec![
            case(1, "train", Some(json!("a"))),
            case(2, "test", Some(json!("b"))),
        ];
        let digest = "sha256:abc";
        let checks = checklist(&inst, &version(digest), &cases, &[], digest, &[(1.0, 1)]);
        let status = |key: &str| {
            checks
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["key"] == json!(key))
                .map(|c| c["status"].as_str().unwrap_or("").to_owned())
                .unwrap_or_default()
        };
        assert_eq!(status("test_split"), "pass");
        assert_eq!(status("digest_matches"), "pass");
        assert_eq!(status("delta_above_noise_floor"), "pass");
        assert_eq!(status("judge_guard"), "n/a");

        let drifted = checklist(
            &inst,
            &version("sha256:other"),
            &cases,
            &[],
            digest,
            &[(0.01, 1)],
        );
        let drifted_status = |key: &str| {
            drifted
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["key"] == json!(key))
                .map(|c| c["status"].as_str().unwrap_or("").to_owned())
                .unwrap_or_default()
        };
        assert_eq!(drifted_status("digest_matches"), "fail");
        assert_eq!(drifted_status("delta_above_noise_floor"), "fail");

        let no_test = vec![case(1, "train", Some(json!("a")))];
        let unlocked = checklist(&inst, &version(digest), &no_test, &[], digest, &[]);
        assert_eq!(unlocked[0]["status"], json!("fail"), "{unlocked}");
        let mut open = instrument();
        open.split_locked_at = None;
        let locked = checklist(&open, &version(digest), &cases, &[], digest, &[]);
        assert_eq!(locked[0]["status"], json!("fail"), "{locked}");
    }
}

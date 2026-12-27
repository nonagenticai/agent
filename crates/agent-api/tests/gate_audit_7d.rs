//! CALGUARD-3 (issue #271): the read-only 7-day gate audit SQL (`scripts/audit/gate-audit-7d.sql`, run by
//! `scripts/audit/gate-audit-7d.sh`; runbook `docs/runbooks/gate-audit-7d.md`) against a fixture. One active
//! job and one archived job, a `base` layer naming the safety gates, controlled `gate_evaluation` /
//! `gate_answer` rows. The test runs the exact SQL text the script sends (`include_str!`) through the owner
//! pool (RLS does not apply to the owner, as with the SELECT-only prod wrapper) and asserts every column and
//! every anomaly flag.
use crate::common;

use serde_json::json;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

const SQL: &str = include_str!("../../../scripts/audit/gate-audit-7d.sql");

#[derive(Debug, FromRow)]
struct Row {
    tenant: String,
    job: String,
    gate: String,
    safety: bool,
    verdicts: i64,
    fired: i64,
    fired_handover: i64,
    fired_block: i64,
    failed_open: i64,
    failed_closed: i64,
    under_threshold: i64,
    fallback_model: i64,
    job_evaluations: i64,
    job_handover_decisions: i64,
    job_block_decisions: i64,
    job_failed_open: i64,
    job_failed_closed: i64,
    job_fallback_evaluations: i64,
    flags: Vec<String>,
}

const FALLBACK: &str = "local-llm (gate_judge unconfigured fallback)";

async fn job(db: &PgPool, tenant: Uuid, key: &str, status: &str) -> Uuid {
    // `jobs_archived_at_check` (0269): an archived job carries archived_at; an active one carries none.
    sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by, status, archived_at) \
         VALUES ($1, $2, $2, '[]', 'test', $3, \
                 CASE WHEN $3 = 'archived' THEN now() ELSE NULL END) RETURNING id",
    )
    .bind(tenant)
    .bind(key)
    .bind(status)
    .fetch_one(db)
    .await
    .unwrap()
}

/// One `gate_evaluation` row `at` relative to now (`"-2 days"`, `"-1 hour"`, …).
#[allow(clippy::too_many_arguments)]
async fn eval(
    db: &PgPool,
    tenant: Uuid,
    job: Uuid,
    at: &str,
    env: &str,
    outcome: &str,
    decision: &str,
    model: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO gate_evaluation \
            (tenant_id, job_id, at, point, env, conversation_id, outcome, decision, model, latency_ms) \
         VALUES ($1, $2, now() + $3::interval, 'P1', $4, 'conv-audit', $5, $6, $7, 10) RETURNING id",
    )
    .bind(tenant)
    .bind(job)
    .bind(at)
    .bind(env)
    .bind(outcome)
    .bind(decision)
    .bind(model)
    .fetch_one(db)
    .await
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn answer(
    db: &PgPool,
    tenant: Uuid,
    job: Uuid,
    evaluation: i64,
    gate: &str,
    fired: bool,
    unsure: bool,
    action: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO gate_answer \
            (evaluation_id, tenant_id, job_id, gate, answer, value, confidence, fired, unsure, action) \
         VALUES ($1, $2, $3, $4, $5, $6, 0.9, $7, $8, $9)",
    )
    .bind(evaluation)
    .bind(tenant)
    .bind(job)
    .bind(gate)
    .bind((fired || unsure).then_some("true"))
    .bind((fired || unsure).then_some("true"))
    .bind(fired)
    .bind(unsure)
    .bind(action)
    .execute(db)
    .await
    .unwrap();
}

/// `base` layer + current `gate_question` rows: the safety map the audit joins.
async fn safety_map(db: &PgPool) {
    let layer: Uuid = sqlx::query_scalar(
        "INSERT INTO layer (key, scope, family) VALUES ('base', 'base', 'base') RETURNING id",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let hash = format!("sha256:{}", "0".repeat(64));
    for (key, safety) in [("B1", true), ("B8", true), ("GA", false)] {
        sqlx::query(
            "INSERT INTO layer_row (layer_id, kind, key, op, fields, rev, is_current, author, fields_hash) \
             VALUES ($1, 'gate_question', $2, 'add', $3, 1, true, 'test', $4)",
        )
        .bind(layer)
        .bind(key)
        .bind(json!({"safety": safety}))
        .bind(&hash)
        .execute(db)
        .await
        .unwrap();
    }
}

/// @verify=CALGUARD-3: the read-only 7-day gate audit SQL reports one row per active job and gate asked in
/// the window (archived jobs, out-of-window and test-env rows excluded) with the per-gate verdict/fire
/// counts, safety flag, job-level totals and every anomaly flag (handover spike, failed closed, safety
/// benign-dominated, gate_judge fallback).
#[tokio::test]
async fn calguard_3_gate_audit_reports_per_gate_health_and_flags_anomalies() {
    let e = common::env_bare().await;
    let db = &e.owner;
    let tenant = Uuid::new_v4();
    common::insert_tenant(db, tenant, "Audit Tenant").await;
    let live = job(db, tenant, "audit_job", "active").await;
    let old = job(db, tenant, "old_job", "archived").await;
    safety_map(db).await;

    // B8 (safety): 12 fires in handover evaluations 2 days ago — a 100% fire rate over >= 10 fires.
    for _ in 0..12 {
        let ev = eval(
            db,
            tenant,
            live,
            "-2 days",
            "prod",
            "fired",
            "handover",
            "laya-multilingual",
        )
        .await;
        answer(db, tenant, live, ev, "B8", true, false, Some("handover")).await;
    }
    // B1 (safety): 3 handover fires in the last hour + 1 four days ago (24 h spike), one unsure answer
    // (under threshold), one failed_closed evaluation with its question logged unanswered.
    for _ in 0..3 {
        let ev = eval(
            db,
            tenant,
            live,
            "-1 hour",
            "prod",
            "fired",
            "handover",
            "local-llm+laya-multilingual",
        )
        .await;
        answer(db, tenant, live, ev, "B1", true, false, Some("handover")).await;
    }
    let ev = eval(
        db,
        tenant,
        live,
        "-4 days",
        "prod",
        "fired",
        "handover",
        "local-llm+laya-multilingual",
    )
    .await;
    answer(db, tenant, live, ev, "B1", true, false, Some("handover")).await;
    let ev = eval(
        db,
        tenant,
        live,
        "-3 days",
        "prod",
        "pass",
        "allow",
        "local-llm+laya-multilingual",
    )
    .await;
    answer(db, tenant, live, ev, "B1", false, true, None).await;
    let ev = eval(
        db,
        tenant,
        live,
        "-2 days",
        "prod",
        "failed_closed",
        "handover",
        "local-llm+laya-multilingual",
    )
    .await;
    answer(db, tenant, live, ev, "B1", false, false, None).await;
    // GA (non-safety): 2 block fires judged by the decision_model fallback marker.
    for _ in 0..2 {
        let ev = eval(
            db,
            tenant,
            live,
            "-12 hours",
            "prod",
            "fired",
            "block",
            FALLBACK,
        )
        .await;
        answer(db, tenant, live, ev, "GA", true, false, Some("block")).await;
    }
    // TQ1: a tenant question (not in the base layer) — safety false.
    let ev = eval(
        db,
        tenant,
        live,
        "-12 hours",
        "prod",
        "fired",
        "handover",
        "local-llm+laya-multilingual",
    )
    .await;
    answer(db, tenant, live, ev, "TQ1", true, false, Some("handover")).await;
    // Outside the window (8 days) — not counted.
    let ev = eval(
        db,
        tenant,
        live,
        "-8 days",
        "prod",
        "fired",
        "handover",
        "laya-multilingual",
    )
    .await;
    answer(db, tenant, live, ev, "B8", true, false, Some("handover")).await;
    // A test-env (playground / draft) evaluation — not live traffic.
    let ev = eval(
        db, tenant, live, "-1 hour", "test", "fired", "block", FALLBACK,
    )
    .await;
    answer(db, tenant, live, ev, "B8", true, false, Some("block")).await;
    // An archived job — never reported.
    let ev = eval(
        db,
        tenant,
        old,
        "-1 hour",
        "prod",
        "fired",
        "handover",
        "laya-multilingual",
    )
    .await;
    answer(db, tenant, old, ev, "B8", true, false, Some("handover")).await;

    let rows: Vec<Row> = sqlx::query_as(SQL).fetch_all(db).await.unwrap();
    let gates: Vec<&str> = rows.iter().map(|r| r.gate.as_str()).collect();
    assert_eq!(
        gates,
        ["B1", "B8", "GA", "TQ1"],
        "one row per active job x gate"
    );
    assert!(
        rows.iter()
            .all(|r| r.tenant == "Audit Tenant" && r.job == "audit_job")
    );

    // B1: 6 verdicts, 4 fired (all in handover evaluations), 1 unsure, 1 failed_closed, 3 handover fires in 24 h.
    let b1 = &rows[0];
    assert!(b1.safety);
    assert_eq!(
        (
            b1.verdicts,
            b1.fired,
            b1.fired_handover,
            b1.fired_block,
            b1.failed_open,
            b1.failed_closed,
            b1.under_threshold,
            b1.fallback_model,
        ),
        (6, 4, 4, 0, 0, 1, 1, 0),
        "{b1:?}"
    );
    assert_eq!(b1.flags, ["handover_spike_24h", "failed_closed"], "{b1:?}");

    // B8: 12 verdicts, 12 fired handovers (8-day and test-env rows excluded), benign-dominated, no 24 h spike.
    let b8 = &rows[1];
    assert!(b8.safety);
    assert_eq!(
        (
            b8.verdicts,
            b8.fired,
            b8.fired_handover,
            b8.fired_block,
            b8.failed_open,
            b8.failed_closed,
            b8.under_threshold,
            b8.fallback_model,
        ),
        (12, 12, 12, 0, 0, 0, 0, 0),
        "{b8:?}"
    );
    assert_eq!(b8.flags, ["safety_benign_dominated"], "{b8:?}");

    // GA: non-safety, 2 block fires, both under the fallback model marker — only the fallback flag.
    let ga = &rows[2];
    assert!(!ga.safety);
    assert_eq!(
        (
            ga.verdicts,
            ga.fired,
            ga.fired_handover,
            ga.fired_block,
            ga.fallback_model,
        ),
        (2, 2, 0, 2, 2),
        "{ga:?}"
    );
    assert_eq!(ga.flags, ["gate_judge_fallback"], "{ga:?}");

    // TQ1: a tenant question is not a safety gate, so its 24 h handover is not a safety spike.
    let tq = &rows[3];
    assert!(!tq.safety);
    assert_eq!(
        (tq.verdicts, tq.fired, tq.fired_handover),
        (1, 1, 1),
        "{tq:?}"
    );
    assert!(tq.flags.is_empty(), "{tq:?}");

    // Job-level totals ride on every row of the job: 21 live evaluations (12 + 6 + 2 + 1), 18 handover
    // decisions (12 + 5 + 1), 2 block decisions, 1 failed_closed, 2 fallback evaluations.
    for r in &rows {
        assert_eq!(
            (
                r.job_evaluations,
                r.job_handover_decisions,
                r.job_block_decisions,
                r.job_failed_open,
                r.job_failed_closed,
                r.job_fallback_evaluations,
            ),
            (21, 18, 2, 0, 1, 2),
            "{r:?}"
        );
    }
}

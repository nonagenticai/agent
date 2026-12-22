//! The tenant overview and home read models (B1 T15, X7): the Integrations panel and the data-plane blocks
//! (spec 06 §4.5–4.6), the attention list and the agents' activity of `web/src/lib/api/types/tenant.ts`.
//!
//! [`attention`] and [`activity`] are the X7 extension points: B2 adds `release_waiting` / `readiness` items, B3
//! `drift`, `ingest_failed`, `llm_provider`, B4 `agent_alert` and the usage / case numbers. B1 lists `licence`,
//! `provision`, `template_newer` and `invite` items, and counts the `ai_agent` audit rows. Every item carries its
//! `owner_role` (a role key, or `automatic` when the platform retries it) and `due_at` (none of the tenant items has one).
use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::audit::read::{AuditRow, ROW_SELECT, event_json};
use crate::error::ApiResult;
use crate::provision::{OutboxRow, ROW_COLUMNS};
use crate::readmodel::jobs;
use crate::readmodel::tenant::TenantRow;
use crate::readmodel::wording;
use crate::state::AppState;

/// (target, panel label), in panel order.
pub const TARGETS: [(&str, &str); 3] = [
    ("licences", "Licences"),
    ("strata_rag", "Knowledge"),
    ("strata_ingest", "Ingest"),
];

fn is_open(status: &str) -> bool {
    matches!(status, "pending" | "in_flight" | "failed" | "dead")
}

/// The Integrations chip of the row that decides it.
fn chip(row: Option<&OutboxRow>) -> &'static str {
    match row.map(|r| r.status.as_str()) {
        Some("pending" | "in_flight") => "pending",
        Some("failed") => "failed",
        Some("dead") => "dead",
        Some("cancelled") => "cancelled",
        _ => "ready",
    }
}

/// `provision_state.drift` as `ProvisionDrift[]` (an array as B3 writes it; anything else is no drift).
fn drift_list(drift: Option<&Value>) -> Value {
    match drift {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    }
}

/// `IntegrationRow[]` and `ProvisionBlock[]` of the scoped tenant. Per target: `current` = the OLDEST open row
/// (FIFO per target; open = pending, in flight, failed, dead), else the newest; `history` = the newest 20. A target
/// blocks data-plane calls until it last succeeded (`provision_state.last_success_at`): its latest live row pending or
/// in flight → 409 `provision_pending`, failed or dead → 503 `provision_failed` (crate::provision::require_provisioned).
pub async fn integrations(conn: &mut PgConnection) -> ApiResult<(Vec<Value>, Vec<Value>)> {
    let rows: Vec<OutboxRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM provision_outbox ORDER BY created_at DESC, id DESC LIMIT 500"
    )))
    .fetch_all(&mut *conn)
    .await?;
    type State = (String, Option<DateTime<Utc>>, Option<Value>);
    let state: Vec<State> =
        sqlx::query_as("SELECT target, last_success_at, drift FROM provision_state")
            .fetch_all(&mut *conn)
            .await?;
    let mut panel = Vec::new();
    let mut pending_targets = Vec::new();
    let mut failed_targets = Vec::new();
    for (target, label) in TARGETS {
        let mine: Vec<&OutboxRow> = rows.iter().filter(|r| r.target == target).collect();
        let current = mine
            .iter()
            .rev()
            .find(|r| is_open(&r.status))
            .or_else(|| mine.first())
            .copied();
        let s = state.iter().find(|(t, _, _)| t == target);
        let last_success = s.and_then(|(_, at, _)| *at);
        if last_success.is_none() {
            let latest = mine
                .iter()
                .find(|r| r.status != "superseded" && r.status != "cancelled");
            match latest.map(|r| r.status.as_str()) {
                Some("pending" | "in_flight") => pending_targets.push(target),
                Some("failed" | "dead") => failed_targets.push(target),
                _ => {}
            }
        }
        panel.push(json!({
            "target": target,
            "label": label,
            "chip": chip(current),
            "current": current.map(|r| r.tenant_json()),
            "history": mine.iter().take(20).map(|r| r.tenant_json()).collect::<Vec<_>>(),
            "last_success_at": last_success,
            "drift": drift_list(s.and_then(|(_, _, d)| d.as_ref())),
        }));
    }
    let mut blocks = Vec::new();
    if !pending_targets.is_empty() {
        blocks
            .push(json!({"code": "provision_pending", "status": 409, "targets": pending_targets}));
    }
    if !failed_targets.is_empty() {
        blocks.push(json!({"code": "provision_failed", "status": 503, "targets": failed_targets}));
    }
    Ok((panel, blocks))
}

/// `TenantOverview.members`: every member row, enabled admins, disabled members, open invites.
pub async fn member_counts(conn: &mut PgConnection) -> ApiResult<Value> {
    let (total, admins, disabled, invited): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), \
                count(*) FILTER (WHERE 'tenant_admin' = ANY (roles) AND disabled_at IS NULL), \
                count(*) FILTER (WHERE disabled_at IS NOT NULL), \
                count(*) FILTER (WHERE disabled_at IS NULL AND invited_at IS NOT NULL) \
           FROM users",
    )
    .fetch_one(conn)
    .await?;
    Ok(json!({"total": total, "admins": admins, "disabled": disabled, "invited": invited}))
}

#[allow(clippy::too_many_arguments)]
fn item(
    id: String,
    kind: &str,
    severity: &str,
    title: &str,
    detail: String,
    href: &str,
    action: &str,
    job: Option<&str>,
    at: Option<DateTime<Utc>>,
    owner_role: &str,
    due_at: Option<DateTime<Utc>>,
) -> Value {
    json!({"code": id.clone(), "id": id, "kind": kind, "severity": severity, "title": title, "detail": detail,
           "href": href, "action": action, "job": job, "at": at,
           "owner_role": owner_role, "due_at": due_at})
}

/// X7 `home::attention` for the scoped tenant: what needs the tenant admin (`AttentionItem[]`), most urgent first.
/// `invite_lifespan_s` is `INVITE_EMAIL_LIFESPAN_SECONDS` (an invite older than it has expired). The documented
/// tenant attention kinds all come from live state: `licence`, `provision`, `drift`, `release_waiting`, `readiness`,
/// `template_newer`, `ingest_failed`, `llm_provider`, `agent_alert` and `invite`.
pub async fn attention(
    conn: &mut PgConnection,
    st: &AppState,
    t: &TenantRow,
    invite_lifespan_s: i64,
) -> ApiResult<Vec<Value>> {
    let mut out = Vec::new();
    if t.licence_id.is_none() && t.status == "active" {
        out.push(item(
            "licence:tenant".into(),
            "licence",
            "action",
            "Tenant licence not issued yet",
            "The licence service has not issued this tenant's licence; it is retried automatically.".into(),
            "/admin",
            "Check status",
            None,
            None,
            "automatic",
            None,
        ));
    }
    // B7 T3b (R1): a re-mint whose old (leaked) licence licences did not confirm revoked. The old id is parked in
    // `licence_revoke_pending` with the re-mint's `license.revoke_failed` row; the item clears once the tick drains it.
    let remint_parked: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT p.id, max(e.at) FROM tenants t \
           CROSS JOIN LATERAL unnest(t.licence_revoke_pending) AS p (id) \
           JOIN audit_event e ON e.tenant_id = t.id AND e.action = 'license.revoke_failed' \
                             AND e.details ->> 'via' = 'reissue' AND e.details ->> 'kind' = 'remint' \
                             AND e.details ->> 'license_id' = p.id \
          WHERE t.id = $1 GROUP BY p.id ORDER BY p.id",
    )
    .bind(t.id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, at) in remint_parked {
        out.push(item(
            format!("licence:remint:{id}"),
            "licence",
            "blocking",
            "Old licence token still valid",
            format!(
                "The licence {id} was re-minted because its token leaked, but the licence service has not confirmed \
                 its revoke yet; it is retried automatically."
            ),
            "/admin",
            "Check status",
            None,
            Some(at),
            "automatic",
            None,
        ));
    }
    let failed: Vec<OutboxRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM provision_outbox WHERE status IN ('failed', 'dead') \
          ORDER BY updated_at DESC, id DESC LIMIT 20"
    )))
    .fetch_all(&mut *conn)
    .await?;
    for r in &failed {
        let reason = r.last_error_code.as_deref().unwrap_or(r.status.as_str());
        let mut it = item(
            format!("provision:{}", r.id),
            "provision",
            if r.status == "dead" {
                "blocking"
            } else {
                "action"
            },
            "A set-up step failed",
            format!(
                "{} for {} stopped ({}).",
                wording::human_key(&r.op),
                wording::human_key(&r.target).to_lowercase(),
                wording::human_key(reason).to_lowercase()
            ),
            "/admin",
            "Retry",
            None,
            Some(r.updated_at),
            "tenant_admin",
            None,
        );
        it["code"] = json!(format!("{} for {} stopped ({reason}).", r.op, r.target));
        out.push(it);
    }
    // B3: a remote slot version moved by another app (provision_state.drift) is never overwritten silently.
    let drifted: Vec<(String, Value)> = sqlx::query_as(
        "SELECT target, drift FROM provision_state WHERE drift IS NOT NULL ORDER BY target",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (target, drift) in drifted {
        let entries = drift_list(Some(&drift));
        let entries = entries.as_array().cloned().unwrap_or_default();
        if entries.is_empty() {
            continue;
        }
        let slots: Vec<String> = entries
            .iter()
            .map(|d| {
                format!(
                    "{} v{} → v{}",
                    d["slot"].as_str().unwrap_or("?"),
                    d["local_version"].as_i64().unwrap_or(0),
                    d["remote_version"].as_i64().unwrap_or(0)
                )
            })
            .collect();
        out.push(item(
            format!("drift:{target}"),
            "drift",
            "action",
            &format!(
                "{} settings changed outside this app",
                wording::human_key(&target)
            ),
            format!("{}: {}.", wording::human_key(&target), slots.join(", ")),
            "/admin",
            "Review the change",
            None,
            None,
            "integrations_manager",
            None,
        ));
    }
    // B3: ingest work that failed recently. A source run carries its job; an upload has no job.
    type IngestFailure = (String, i64, Option<DateTime<Utc>>);
    let failed_runs: Vec<IngestFailure> = sqlx::query_as(
        "SELECT j.key, count(*), max(r.started_at) FROM source_run r \
           JOIN jobs j ON j.tenant_id = r.tenant_id AND j.id = r.job_id \
          WHERE r.status = 'failed' AND r.started_at >= now() - interval '7 days' \
          GROUP BY j.key ORDER BY j.key",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (job_key, count, at) in failed_runs {
        out.push(item(
            format!("ingest_failed:run:{job_key}"),
            "ingest_failed",
            "action",
            &format!("{count} ingest run(s) failed for this job"),
            "A source re-sync failed; open the source runs to see the error and retry.".into(),
            &format!("/admin/jobs/{job_key}/sources"),
            "Open sources",
            Some(job_key.as_str()),
            at,
            "knowledge_manager",
            None,
        ));
    }
    let failed_uploads: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_upload WHERE created_at >= now() - interval '7 days' \
           AND jsonb_path_exists(files, '$[*] ? (@.error != null)')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if failed_uploads > 0 {
        out.push(item(
            "ingest_failed:uploads".into(),
            "ingest_failed",
            "action",
            &format!("{failed_uploads} uploaded file(s) failed to ingest"),
            "Open the ingest jobs to see the error and upload again.".into(),
            "/admin/knowledge/jobs",
            "Open ingest jobs",
            None,
            None,
            "knowledge_manager",
            None,
        ));
    }
    // B3: an LLM binding that cannot serve (a deleted provider, a kind mismatch) or a qualify provider without a key.
    let platform_owned: bool =
        sqlx::query_scalar("SELECT platform_owned FROM tenants WHERE id = $1")
            .bind(t.id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or(false);
    let tenant_jobs = jobs::list(&mut *conn).await?;
    if !platform_owned {
        let missing_key: Option<String> = sqlx::query_scalar(
            "SELECT p.name FROM llm_use_binding b \
               JOIN llm_provider p ON p.tenant_id = b.tenant_id AND p.id = b.provider_id \
              WHERE b.\"use\" = 'qualify' AND p.deleted_at IS NULL AND p.secret_sealed IS NULL \
              LIMIT 1",
        )
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(name) = missing_key {
            out.push(item(
                "llm_provider:qualify_key".into(),
                "llm_provider",
                "blocking",
                "The qualify provider has no key",
                format!(
                    "{name}: store a key, otherwise customer messages are answered as unavailable."
                ),
                "/admin/providers",
                "Store the key",
                None,
                None,
                "integrations_manager",
                None,
            ));
        }
        for j in &tenant_jobs {
            let job_ref = crate::design::JobRef {
                id: j.id,
                key: j.key.clone(),
            };
            let problems =
                crate::providers::llm::live_problems(&mut *conn, &st.design, &job_ref).await?;
            for p in problems {
                out.push(item(
                    format!("llm_provider:{}:{}:{}", j.key, p.use_name, p.code),
                    "llm_provider",
                    "blocking",
                    &format!(
                        "{}: {} provider can't serve",
                        j.label,
                        wording::human_key(p.use_name)
                    ),
                    p.message.clone(),
                    "/admin/providers",
                    "Fix the provider",
                    Some(j.key.as_str()),
                    None,
                    "integrations_manager",
                    None,
                ));
            }
        }
    }
    // B4: open case alerts (an unknown write outcome a person must check before any retry).
    let alert_cases: Vec<(String, i64)> = sqlx::query_as(
        "SELECT j.key, count(*) FROM agent_case c \
           JOIN jobs j ON j.tenant_id = c.tenant_id AND j.id = c.job_id \
          WHERE c.alert IS NOT NULL GROUP BY j.key ORDER BY j.key",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (job_key, count) in alert_cases {
        out.push(item(
            format!("agent_alert:{job_key}"),
            "agent_alert",
            "blocking",
            &format!("{count} case(s) carry an alert"),
            "A person must check the case before anything is sent again.".into(),
            &format!("/admin/jobs/{job_key}/cases"),
            "Open cases",
            Some(job_key.as_str()),
            None,
            "operator",
            None,
        ));
    }
    let lifespan = Duration::seconds(invite_lifespan_s.clamp(0, 10 * 365 * 86_400));
    let invited: Vec<(String, Option<String>, DateTime<Utc>, bool)> = sqlx::query_as(
        "SELECT u.sub, u.display_name, u.invited_at, \
                EXISTS (SELECT 1 FROM audit_event e \
                         WHERE e.action = 'user.invite_email' AND e.status = 'failure' \
                           AND e.resource_id = u.sub AND e.at >= u.invited_at) \
           FROM users u WHERE u.invited_at IS NOT NULL AND u.disabled_at IS NULL ORDER BY u.invited_at",
    )
    .fetch_all(&mut *conn)
    .await?;
    let now = Utc::now();
    for (sub, name, at, email_failed) in invited {
        let expires = at + lifespan;
        let who = name.unwrap_or_else(|| sub.clone());
        if email_failed {
            out.push(item(
                format!("invite:{sub}"),
                "invite",
                "action",
                "Invite email not sent",
                format!("The invite email to {who} could not be sent; invite them again."),
                "/admin/users",
                "Invite again",
                None,
                Some(at),
                "tenant_admin",
                None,
            ));
        } else if expires < now {
            out.push(item(
                format!("invite:{sub}"),
                "invite",
                "action",
                "Invite expired",
                format!("{who} did not accept the invite before it expired."),
                "/admin/users",
                "Invite again",
                None,
                Some(expires),
                "tenant_admin",
                None,
            ));
        }
    }
    for j in &tenant_jobs {
        let extras = jobs::board_extras(&mut *conn, st, j, false).await?;
        let waiting = &extras["approved_waiting"];
        if let Some(id) = waiting["id"].as_str() {
            out.push(item(
                format!("release_waiting:{}:{id}", j.key),
                "release_waiting",
                "action",
                &format!("An approved release is waiting to go live for {}", j.label),
                format!("Release {id} is approved; apply it when readiness passes."),
                &format!("/admin/jobs/{}/release", j.key),
                "Go live",
                Some(j.key.as_str()),
                None,
                "release_manager",
                None,
            ));
        }
        let missing = extras["readiness"]["missing"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !missing.is_empty() {
            let names: Vec<&str> = missing.iter().filter_map(Value::as_str).collect();
            out.push(item(
                format!("readiness:{}", j.key),
                "readiness",
                "action",
                &format!(
                    "{} required setting(s) are missing before {} can go live",
                    missing.len(),
                    j.label
                ),
                names.join(", "),
                &format!("/admin/jobs/{}/readiness", j.key),
                "Open readiness",
                Some(j.key.as_str()),
                None,
                "release_manager",
                None,
            ));
        }
        let newer = jobs::newer(&mut *conn, j).await?;
        if newer.is_empty() {
            continue;
        }
        let requested: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM template_upgrade_request WHERE job_id = $1 AND status = 'open')",
        )
        .bind(j.id)
        .fetch_one(&mut *conn)
        .await?;
        if requested {
            continue;
        }
        let tags: Vec<String> = newer
            .iter()
            .map(|p| format!("{}@v{}", p["layer"].as_str().unwrap_or(""), p["version"]))
            .collect();
        out.push(item(
            format!("template_newer:{}", j.key),
            "template_newer",
            "info",
            "A newer template is tagged",
            format!("{} can move to {}.", j.label, tags.join(", ")),
            "/admin/jobs",
            "Request upgrade",
            Some(j.key.as_str()),
            None,
            "tenant_admin",
            None,
        ));
    }
    let rank = |v: &Value| match v["severity"].as_str() {
        Some("blocking") => 0,
        Some("action") => 1,
        _ => 2,
    };
    out.sort_by_key(rank);
    Ok(out)
}

/// The audit statuses, in display order.
pub const STATUSES: [&str; 5] = ["success", "failure", "denied", "error", "fallback"];

/// X7 `home::activity` for the scoped tenant over the last `days`: conversation usage from the usage rollup and
/// cases from `agent_case`; `outcomes` and `notable` come from the `ai_agent` rows of the audit log.
pub async fn activity(conn: &mut PgConnection, t: &TenantRow, days: i32) -> ApiResult<Value> {
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, count(*) FROM audit_event \
          WHERE actor_type = 'ai_agent' AND at > now() - make_interval(days => $1) GROUP BY status",
    )
    .bind(days)
    .fetch_all(&mut *conn)
    .await?;
    let mut outcomes: BTreeMap<&str, i64> = STATUSES.iter().map(|s| (*s, 0)).collect();
    for (status, n) in &counts {
        if let Some(c) = outcomes.get_mut(status.as_str()) {
            *c = *n;
        }
    }
    let notable: Vec<AuditRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROW_SELECT} WHERE e.actor_type = 'ai_agent' AND e.status <> 'success' \
            AND e.at > now() - make_interval(days => $1) ORDER BY e.id DESC LIMIT 5"
    )))
    .bind(days)
    .fetch_all(&mut *conn)
    .await?;
    let today: NaiveDate = sqlx::query_scalar("SELECT (now() AT TIME ZONE 'UTC')::date")
        .fetch_one(&mut *conn)
        .await?;
    let from = today - Duration::days(i64::from(days.max(1)) - 1);

    #[derive(sqlx::FromRow)]
    struct UsageDay {
        day: NaiveDate,
        turns: i64,
        tokens: i64,
    }
    let usage: Vec<UsageDay> = sqlx::query_as(
        "SELECT day, \
                COALESCE(sum(events) FILTER (WHERE use = 'qualify'), 0)::bigint AS turns, \
                COALESCE(sum(tokens_in + tokens_out), 0)::bigint AS tokens \
           FROM usage_rollup_daily \
          WHERE day BETWEEN $1 AND $2 AND source NOT IN ('generator', 'discovery', 'authoring') \
          GROUP BY day ORDER BY day",
    )
    .bind(from)
    .bind(today)
    .fetch_all(&mut *conn)
    .await?;
    let by_day: BTreeMap<NaiveDate, (i64, i64)> =
        usage.iter().map(|u| (u.day, (u.turns, u.tokens))).collect();
    let turns: i64 = usage.iter().map(|u| u.turns).sum();
    let tokens: i64 = usage.iter().map(|u| u.tokens).sum();
    let daily: Vec<Value> = (0..days.max(1))
        .map(|i| {
            let day = from + Duration::days(i64::from(i));
            let (turns, _) = by_day.get(&day).copied().unwrap_or_default();
            json!({"day": day.to_string(), "turns": turns})
        })
        .collect();

    #[derive(sqlx::FromRow)]
    struct CaseCounts {
        cases: i64,
        contained: i64,
    }
    let cases: CaseCounts = sqlx::query_as(
        "SELECT count(*) AS cases, \
                count(*) FILTER (WHERE status = 'resolved' AND escalation_reason IS NULL) AS contained \
           FROM agent_case \
          WHERE (started_at AT TIME ZONE 'UTC')::date BETWEEN $1 AND $2",
    )
    .bind(from)
    .bind(today)
    .fetch_one(&mut *conn)
    .await?;
    let containment = if cases.cases > 0 {
        Some(cases.contained as f64 / cases.cases as f64)
    } else {
        None
    };
    Ok(json!({
        "from": from.to_string(),
        "to": today.to_string(),
        "turns": turns,
        "tokens": tokens,
        "daily": daily,
        "cases": cases.cases,
        "containment": containment,
        "outcomes": outcomes,
        "notable": notable.iter().map(|r| event_json(r, None)).collect::<Vec<_>>(),
        "attributed": t.licence_id.is_some(),
    }))
}

/// `JobPulse[]` of the scoped tenant: each job's release lane (`current`, `waiting`), the template tags newer than its
/// pins, its readiness and the last 7 days of cases, all from [`jobs::board_extras`] / [`jobs::release_lane`].
/// `on_bus` is the bus fact the caller probed before opening its transaction.
pub async fn pulses(conn: &mut PgConnection, st: &AppState, on_bus: bool) -> ApiResult<Vec<Value>> {
    let mut out = Vec::new();
    for j in jobs::list(&mut *conn).await? {
        let extras = jobs::board_extras(&mut *conn, st, &j, on_bus).await?;
        let (current, waiting) = jobs::release_lane(&mut *conn, j.id).await?;
        out.push(json!({
            "job": jobs::summary(&mut *conn, &j, on_bus).await?,
            "current": current,
            "waiting": waiting,
            "newer": jobs::newer(&mut *conn, &j).await?,
            "readiness": extras["readiness"],
            "cases_7d": extras["cases_7d"],
            "containment_7d": extras["containment_7d"],
        }));
    }
    Ok(out)
}

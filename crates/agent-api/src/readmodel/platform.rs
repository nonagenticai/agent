//! Platform read models (B1 T10, X7): the tenant registry (`PlatformTenantRow`), the portfolio (`TenantPortfolio`)
//! and the footprint (`TenantFootprint`) of `web/src/lib/api/types/platform.ts`.
//!
//! The registry is ONE read across tenants, `agent_platform_tenant_rollup()` (migration 0036) inside
//! `begin_platform`. Portfolio and footprint add per-tenant reads (jobs, owners, audit history) inside
//! `begin_scoped(tenant)`. [`portfolio_extras`] and [`footprint_extras`] are the X7 extension points: B2/B4/B8 fill the
//! release, behind-pins, generator and usage fields, B3/B7 the slots, stores, providers and bundle.
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::error::ApiResult;
use crate::licensing::verdict::Verdict;
use crate::platform::templates::TemplatePin;
use crate::platform_db::begin_platform;
use crate::readmodel::tenant::{TenantRow, tenant_json_with};
use crate::routes::analytics::{self, ratio};
use crate::tenancy::begin_scoped;

/// The provisioning targets, in panel order.
pub const TARGETS: [&str; 3] = ["licences", "strata_rag", "strata_ingest"];

/// One registry row (the rollup).
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct RollupRow {
    #[sqlx(flatten)]
    pub t: TenantRow,
    pub jobs: i64,
    /// Enabled members that accepted their invite.
    pub users_active: i64,
    pub admins: i64,
    pub disabled: i64,
    pub invited: i64,
    /// Outbox rows pending or in flight.
    pub prov_open: i64,
    pub prov_failed: i64,
    pub prov_dead: i64,
    /// The latest outbox row per target: `[{target, status, last_error_code}]`.
    pub provision: Value,
}

/// [`RollupRow::stage`] as a pure decision: an archived tenant is never shown as provisioning, however many
/// offboard-cancelled or failed outbox rows remain.
fn stage_of(status: &str, open: i64, failed: i64, dead: i64) -> &str {
    if status == "archived" {
        return "archived";
    }
    if open + failed + dead > 0 {
        "provisioning"
    } else {
        status
    }
}

impl RollupRow {
    /// The registry badge: the worst outbox state (dead > failed > pending) and how many rows are in it.
    pub fn badge(&self) -> (&'static str, i64) {
        if self.prov_dead > 0 {
            ("dead", self.prov_dead)
        } else if self.prov_failed > 0 {
            ("failed", self.prov_failed)
        } else if self.prov_open > 0 {
            ("pending", self.prov_open)
        } else {
            ("ok", 0)
        }
    }

    /// The lifecycle stage: `archived` is terminal (an offboard cancels provisioning and may leave failed rows
    /// behind, which must not keep the tenant looking like it is provisioning); else `provisioning` while any
    /// outbox row is open, failed or dead, else the tenant status.
    pub fn stage(&self) -> &str {
        stage_of(
            self.t.status.as_str(),
            self.prov_open,
            self.prov_failed,
            self.prov_dead,
        )
    }

    /// `PlatformTenantRow`: the `Tenant` plus counts and the badge.
    pub fn registry_json(&self, plan: &str) -> Value {
        self.registry_json_with(plan, None)
    }

    /// [`registry_json`] with the stored licence verdict's fields when there is one.
    pub fn registry_json_with(&self, plan: &str, stored: Option<&Verdict>) -> Value {
        let mut v = tenant_json_with(&self.t, plan, stored);
        let (badge, count) = self.badge();
        v["jobs"] = json!(self.jobs);
        v["users"] = json!(self.users_active + self.invited);
        v["provisioning"] = json!(badge);
        v["provisioning_count"] = json!(count);
        v
    }

    /// `TenantPortfolio.provision`: per target the latest row's status and error code (null = never queued).
    pub fn provision_json(&self) -> Value {
        let latest = self.provision.as_array().cloned().unwrap_or_default();
        Value::Array(
            TARGETS
                .iter()
                .map(|target| {
                    let row = latest.iter().find(|r| r["target"] == *target);
                    json!({
                        "target": target,
                        "status": row.map_or(Value::Null, |r| r["status"].clone()),
                        "error": row.map_or(Value::Null, |r| r["last_error_code"].clone()),
                    })
                })
                .collect(),
        )
    }

    /// `TenantPortfolio.members`.
    pub fn members_json(&self) -> Value {
        json!({
            "active": self.users_active,
            "admins": self.admins,
            "disabled": self.disabled,
            "invited": self.invited,
        })
    }
}

/// Every tenant's registry row, by name (one platform read).
pub async fn rollup(db: &PgPool) -> ApiResult<Vec<RollupRow>> {
    let mut tx = begin_platform(db).await?;
    let rows = sqlx::query_as::<_, RollupRow>("SELECT * FROM agent_platform_tenant_rollup()")
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows)
}

/// The registry row of `id`, if it exists.
pub async fn rollup_one(db: &PgPool, id: Uuid) -> ApiResult<Option<RollupRow>> {
    Ok(rollup(db).await?.into_iter().find(|r| r.t.id == id))
}

/// X7 `platform::portfolio_extras`: what B2 (release, behind), B4 (cases) and B8 (generator) add to a portfolio job.
/// `on_bus` is the request's one bus PING (`agent_status::bus_up`), the same fact `GET /api/jobs/{job}/status`
/// reports as `on_bus`.
pub async fn portfolio_extras(
    conn: &mut PgConnection,
    job: &mut Map<String, Value>,
    job_id: Uuid,
    pins: &Value,
    bus_up: bool,
) -> ApiResult<()> {
    job.insert("on_bus".into(), json!(bus_up));
    let release: Option<(String, String)> = sqlx::query_as(
        "SELECT r.release_id, r.hash FROM jobs j \
           JOIN job_release r ON r.tenant_id = j.tenant_id AND r.job_id = j.id \
                             AND r.release_id = j.current_release_id \
          WHERE j.id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let release = match release {
        Some((id, hash)) => json!({"id": id, "hash": hash}),
        None => Value::Null,
    };
    let pins: Vec<TemplatePin> = serde_json::from_value(pins.clone()).unwrap_or_default();
    let mut behind = Vec::new();
    for p in &pins {
        let latest: Option<i32> = sqlx::query_scalar(
            "SELECT max(version) FROM job_template_tag \
              WHERE layer = $1 AND status = 'tagged' AND retired_at IS NULL",
        )
        .bind(&p.layer)
        .fetch_one(&mut *conn)
        .await?;
        if let Some(latest) = latest
            && latest > p.version
        {
            behind.push(json!({"layer": &p.layer, "pinned": p.version, "latest": latest}));
        }
    }
    let generator: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT id, status, current_step FROM generator_run \
          WHERE job_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let generator = match generator {
        Some((run, status, step)) => json!({"run": run, "status": status, "step": step}),
        None => Value::Null,
    };
    let window = analytics::window(&mut *conn, 7).await?;
    let outcomes = analytics::outcomes(&mut *conn, job_id, window.from, window.to).await?;
    job.insert("release".into(), release);
    job.insert("behind".into(), Value::Array(behind));
    job.insert("generator".into(), generator);
    job.insert("cases_7d".into(), json!(outcomes.cases));
    job.insert(
        "containment_7d".into(),
        json!(ratio(outcomes.contained, outcomes.cases)),
    );
    Ok(())
}

/// The tenant's 30-day conversation usage (X7, B4): turns and tokens on the same definition as `tenantUsage`.
pub async fn usage_30d(conn: &mut PgConnection) -> ApiResult<Value> {
    let today: chrono::NaiveDate = sqlx::query_scalar("SELECT (now() AT TIME ZONE 'UTC')::date")
        .fetch_one(&mut *conn)
        .await?;
    let from = today - chrono::Duration::days(29);
    type Row = (i64, i64, Option<chrono::NaiveDate>);
    let (turns, tokens, last_day): Row = sqlx::query_as(
        "SELECT COALESCE(sum(events) FILTER (WHERE use = 'qualify'), 0)::bigint AS turns, \
                COALESCE(sum(tokens_in + tokens_out), 0)::bigint AS tokens, \
                max(day) AS last_day \
           FROM usage_rollup_daily \
          WHERE day BETWEEN $1 AND $2 AND source NOT IN ('generator', 'discovery', 'authoring')",
    )
    .bind(from)
    .bind(today)
    .fetch_one(&mut *conn)
    .await?;
    Ok(json!({
        "turns": turns,
        "tokens": tokens,
        "last_day": last_day.map(|d| d.to_string()),
    }))
}

/// What needs a super_admin on this tenant (`TenantAttention[]`).
fn attention(r: &RollupRow, jobs: &[Value]) -> Vec<Value> {
    let href = format!("/platform/tenants/{}", r.t.id);
    let mut out = Vec::new();
    match r.badge() {
        ("dead", n) | ("failed", n) => out.push(json!({
            "kind": "provisioning",
            "severity": "err",
            "text": format!("{n} provisioning step(s) failed; retry them on the tenant"),
            "href": href,
        })),
        ("pending", n) => out.push(json!({
            "kind": "provisioning",
            "severity": "info",
            "text": format!("{n} provisioning step(s) still running"),
            "href": href,
        })),
        _ => {}
    }
    if r.t.status == "active" && r.t.licence_id.is_none() {
        out.push(json!({
            "kind": "licence",
            "severity": "warn",
            "text": "The tenant licence is not issued yet; the provisioning tick retries it",
            "href": href,
        }));
    }
    let behind = jobs
        .iter()
        .filter(|j| j["behind"].as_array().is_some_and(|b| !b.is_empty()))
        .count();
    if behind > 0 {
        out.push(json!({
            "kind": "pins_behind",
            "severity": "info",
            "text": format!("{behind} job(s) pin a template older than the latest tag"),
            "href": href,
        }));
    }
    let generated = jobs
        .iter()
        .filter(|j| {
            matches!(
                j["generator"]["status"].as_str(),
                Some("running" | "blocked")
            )
        })
        .count();
    if generated > 0 {
        out.push(json!({
            "kind": "generator",
            "severity": "info",
            "text": format!("{generated} job(s) have an open generator run"),
            "href": href,
        }));
    }
    let not_live = jobs.iter().filter(|j| j["release"].is_null()).count();
    if not_live > 0 {
        out.push(json!({
            "kind": "not_live",
            "severity": "info",
            "text": format!("{not_live} job(s) have no released version yet"),
            "href": href,
        }));
    }
    out
}

/// `TenantPortfolio` of one registry row: its jobs and owners read under its own tenant scope. `bus_up` is the
/// request's one bus PING.
pub async fn portfolio(db: &PgPool, r: &RollupRow, bus_up: bool) -> ApiResult<Value> {
    let mut tx = begin_scoped(db, r.t.id).await?;
    let jobs = portfolio_jobs(&mut tx, bus_up).await?;
    let usage = usage_30d(&mut tx).await?;
    let owners: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT sub, coalesce(display_name, sub), coalesce(email, '') FROM users \
          WHERE 'tenant_admin' = ANY (roles) AND disabled_at IS NULL ORDER BY sub",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let attention = attention(r, &jobs);
    Ok(json!({
        "tenant_id": r.t.id,
        "stage": r.stage(),
        "provision": r.provision_json(),
        "owners": owners
            .into_iter()
            .map(|(sub, display_name, email)| json!({"sub": sub, "display_name": display_name, "email": email}))
            .collect::<Vec<_>>(),
        "members": r.members_json(),
        "jobs": jobs,
        "usage_30d": usage,
        "attention": attention,
    }))
}

async fn portfolio_jobs(conn: &mut PgConnection, bus_up: bool) -> ApiResult<Vec<Value>> {
    let rows: Vec<(Uuid, String, String, Value)> =
        sqlx::query_as("SELECT id, key, label, pins FROM jobs ORDER BY key")
            .fetch_all(&mut *conn)
            .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, key, label, pins) in rows {
        let mut m = Map::new();
        m.insert("key".into(), json!(key));
        m.insert("label".into(), json!(label));
        portfolio_extras(&mut *conn, &mut m, id, &pins, bus_up).await?;
        out.push(Value::Object(m));
    }
    Ok(out)
}

/// X7 `platform::footprint_extras`: rag/ingest slots, knowledge stores and LLM providers (B3), the licence bundle
/// (B7). Reads the tenant's own tables through `conn` (scoped to that tenant); `bundle_key` is the configured
/// licence bundle (`LICENSE_BUNDLE_KEY`), `None` when no bundle minter is configured.
pub async fn footprint_extras(
    conn: &mut PgConnection,
    tenant: Uuid,
    bundle_key: Option<&str>,
    f: &mut Map<String, Value>,
) -> ApiResult<()> {
    let slots: Vec<Value> = crate::providers::slots::views(&mut *conn, tenant)
        .await?
        .into_iter()
        .map(|s| {
            json!({
                "slot": s["slot"],
                "service": s["service"],
                "label": s["label"],
                "configured": s["configured"],
                "kind": s["kind"],
                "model": s["model"],
                "version": s["version"],
                "drift": !s["drift"].is_null(),
            })
        })
        .collect();
    f.insert("slots".into(), Value::Array(slots));
    f.insert(
        "stores".into(),
        crate::knowledge::stores::footprint(conn).await?,
    );
    let platform_owned: bool =
        sqlx::query_scalar("SELECT platform_owned FROM tenants WHERE id = $1")
            .bind(tenant)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or(false);
    let providers: Vec<Value> = if platform_owned {
        vec![json!({
            "name": crate::providers::llm::INTERNAL_PROVIDER_NAME,
            "token_mode": "internal",
            "test_ok": Value::Null,
        })]
    } else {
        type ProviderRow = (String, Option<Value>);
        let rows: Vec<ProviderRow> = sqlx::query_as(
            "SELECT name, last_test FROM llm_provider WHERE deleted_at IS NULL ORDER BY name",
        )
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|(name, last_test)| {
                let test_ok = last_test
                    .as_ref()
                    .and_then(|t| t.get("ok"))
                    .and_then(Value::as_bool);
                json!({"name": name, "token_mode": "tenant_key", "test_ok": test_ok})
            })
            .collect()
    };
    f.insert("llm_providers".into(), Value::Array(providers));
    let bundle = match bundle_key {
        Some(key) => json!({
            "key": key,
            "apps": crate::tenants::app_licence::ALL
                .iter()
                .map(|a| a.key())
                .collect::<Vec<_>>(),
        }),
        None => Value::Null,
    };
    f.insert("bundle".into(), bundle);
    Ok(())
}

/// The lifecycle actions the footprint history shows.
pub const HISTORY_ACTIONS: &str = r"^(tenant|provision|licence|license|user|job|release)\.";

/// `TenantFootprint` of one registry row: the portfolio, the X7 extras and the newest 50 lifecycle audit rows.
/// `bundle_key` is the configured licence bundle key (`None` when no bundle minter is configured).
pub async fn footprint(
    db: &PgPool,
    r: &RollupRow,
    bus_up: bool,
    bundle_key: Option<&str>,
) -> ApiResult<Value> {
    let portfolio = portfolio(db, r, bus_up).await?;
    let mut tx = begin_scoped(db, r.t.id).await?;
    type Event = (
        chrono::DateTime<chrono::Utc>,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
    );
    let rows: Vec<Event> = sqlx::query_as(
        "SELECT at, actor_id, actor_type, action, resource_id, status, job FROM audit_event \
          WHERE action ~ $1 ORDER BY id DESC LIMIT 50",
    )
    .bind(HISTORY_ACTIONS)
    .fetch_all(&mut *tx)
    .await?;
    let mut f = Map::new();
    footprint_extras(&mut tx, r.t.id, bundle_key, &mut f).await?;
    tx.commit().await?;
    let history: Vec<Value> = rows
        .into_iter()
        .map(
            |(at, actor_id, actor_type, action, resource_id, status, job)| {
                json!({
                    "at": at,
                    "actor_id": actor_id,
                    "actor_type": actor_type,
                    "action": action,
                    "resource_id": resource_id,
                    "ok": status == "success",
                    "job": job,
                })
            },
        )
        .collect();
    f.insert("tenant_id".into(), json!(r.t.id));
    f.insert("portfolio".into(), portfolio);
    f.insert("history".into(), Value::Array(history));
    Ok(Value::Object(f))
}

#[cfg(test)]
mod tests {
    use super::stage_of;

    #[test]
    fn archived_wins_over_leftover_provisioning_rows() {
        assert_eq!(stage_of("archived", 0, 1, 0), "archived");
        assert_eq!(stage_of("archived", 2, 0, 1), "archived");
    }

    #[test]
    fn provisioning_while_rows_remain() {
        assert_eq!(stage_of("active", 1, 0, 0), "provisioning");
        assert_eq!(stage_of("active", 0, 0, 0), "active");
        assert_eq!(stage_of("suspended", 0, 2, 0), "provisioning");
    }
}

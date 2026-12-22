//! Tenant read models (B1 T10, X7): the `Tenant`, `TenantUser`, licence and offboard answers of the UI
//! (`web/src/lib/api/types/{core,platform,tenant}.ts`), read inside a transaction scoped to the tenant.
//!
//! The licence (X7 `tenant::licence`, D77 L8) is derived from the tenant licence (`tenants.licence_id`, L1), the
//! tenant status and the stored `tenant_licence_verdict` row (its `kid`, `plan`, `status` and `platform_owned` win
//! wherever the row exists: licences exist per tenant only, owner 2026-12-14). The sealed token never leaves this
//! module.
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::error::ApiResult;
use crate::identity::tenant_licence_subject;
use crate::licensing::verdict::Verdict;

/// The `tenants` columns every tenant answer reads.
pub const TENANT_COLUMNS: &str = "id, name, status, residency, brand, description, industry, created_at, \
     suspended_at, archived_at, licence_id, support_auto_assign, attachment_quota_bytes, demo";

/// One `tenants` row (no token).
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct TenantRow {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub residency: String,
    pub brand: Option<String>,
    pub description: String,
    pub industry: String,
    pub created_at: DateTime<Utc>,
    pub suspended_at: Option<DateTime<Utc>>,
    pub archived_at: Option<DateTime<Utc>>,
    pub licence_id: Option<String>,
    /// SW-7: the platform flag in front of support auto-assignment (0207). `default`: the registry rollup
    /// (`agent_platform_tenant_rollup`, flattened into `RollupRow`) does not select it and never shows it.
    #[sqlx(default)]
    pub support_auto_assign: bool,
    /// The tenant's own attachment storage quota in bytes (0224); `None` = the platform default
    /// (`ATTACHMENT_QUOTA_BYTES`). Only a super_admin sets it. `default` for the same reason as the flag above.
    #[sqlx(default)]
    pub attachment_quota_bytes: Option<i64>,
    /// 0293: a demo/showcase tenant whose handover queue is not staffed. The `AgentHandoverBreached` gauge
    /// (`crate::bus_admin::count_breached`) skips it. `default`: the registry rollup does not select it.
    #[sqlx(default)]
    pub demo: bool,
}

/// The tenant `id` (the connection must be scoped to it); `None` when it does not exist.
pub async fn read(conn: &mut PgConnection, id: Uuid) -> ApiResult<Option<TenantRow>> {
    Ok(sqlx::query_as::<_, TenantRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {TENANT_COLUMNS} FROM tenants WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await?)
}

/// `LicenceSummary.status`: `none` without a tenant licence, else by tenant status.
pub fn licence_status(t: &TenantRow) -> &'static str {
    match (t.licence_id.is_some(), t.status.as_str()) {
        (false, _) => "none",
        (true, "archived") => "revoked",
        (true, "suspended") => "inactive",
        (true, _) => "active",
    }
}

/// `LicenceSummary` (core.ts) from the stored verdict when there is one, else from the tenant lifecycle. Stored
/// `kid`, `plan`, `status` and `platform_owned` win so every surface agrees with `GET /api/tenants/{id}/licence`.
pub fn summary_with(t: &TenantRow, plan: &str, stored: Option<&Verdict>) -> Value {
    match stored {
        Some(v) => json!({
            "status": v.status.as_str(),
            "plan": v.plan.as_deref().unwrap_or(plan),
            "kid": v.kid.as_deref(),
            "platform_owned": v.platform_owned,
        }),
        None => {
            json!({"status": licence_status(t), "plan": plan, "kid": null, "platform_owned": false})
        }
    }
}

/// `LicenceSummary` (core.ts).
pub fn summary(t: &TenantRow, plan: &str) -> Value {
    summary_with(t, plan, None)
}

/// `Tenant` (core.ts) with the stored verdict's licence summary when there is one.
pub fn tenant_json_with(t: &TenantRow, plan: &str, stored: Option<&Verdict>) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "status": t.status,
        "brand": t.brand,
        "description": t.description,
        "industry": t.industry,
        "created_at": t.created_at,
        "suspended_at": t.suspended_at,
        "archived_at": t.archived_at,
        "licence": summary_with(t, plan, stored),
        "residency": t.residency,
    })
}

/// `Tenant` (core.ts).
pub fn tenant_json(t: &TenantRow, plan: &str) -> Value {
    tenant_json_with(t, plan, None)
}

/// Every tenant's stored licence verdict (`agent_licence_verdicts()`, as `agent_platform`), keyed by tenant.
pub async fn stored_verdicts(db: &PgPool) -> ApiResult<HashMap<Uuid, Verdict>> {
    let mut tx = crate::platform_db::begin_platform(db).await?;
    let rows = crate::licensing::verdict::overview(&mut tx).await?;
    tx.commit().await?;
    Ok(rows.into_iter().map(|v| (v.tenant_id, v)).collect())
}

/// `TenantLicence.introspect_status` from a stored verdict status (`expired` and the rest read as `inactive`).
fn introspect_status(status: &str) -> &'static str {
    match status {
        "active" => "active",
        "revoked" => "revoked",
        _ => "inactive",
    }
}

/// Why the licence is not usable, as a code; `None` when it is. Licences exist per tenant only.
fn reason(t: &TenantRow) -> Option<&'static str> {
    if t.licence_id.is_none() {
        return Some("tenant_licence_pending");
    }
    match t.status.as_str() {
        "archived" => return Some("tenant_archived"),
        "suspended" => return Some("tenant_suspended"),
        _ => {}
    }
    None
}

/// The tenant's licence: `(LicenceSummary, tenant LicenceVerdict, Option<TenantLicence>)` (X7). The connection must
/// be scoped to the tenant; a stored `tenant_licence_verdict` row supplies the verdict fields.
pub async fn licence(
    conn: &mut PgConnection,
    t: &TenantRow,
    plan: &str,
) -> ApiResult<(Value, Value, Value)> {
    let stored = crate::licensing::verdict::read(conn, t.id).await?;
    Ok(licence_parts(t, plan, stored.as_ref()))
}

/// [`licence`] over a stored verdict already read (or `None` when no verdict row exists).
pub fn licence_parts(t: &TenantRow, plan: &str, stored: Option<&Verdict>) -> (Value, Value, Value) {
    let summary = summary_with(t, plan, stored);
    let verdict = match stored {
        Some(v) => json!({
            "status": v.status.as_str(),
            "app": "agent",
            "plan": v.plan.as_deref().unwrap_or(plan),
            "kid": v.kid.as_deref(),
            "licence_id": v.licence_id.as_deref().or(t.licence_id.as_deref()),
            "holder_sub": v
                .licence_id
                .as_ref()
                .or(t.licence_id.as_ref())
                .map(|_| tenant_licence_subject(t.id)),
            "checked_at": v.checked_at,
            "reason": v.reason.as_deref(),
            "platform_owned": v.platform_owned,
        }),
        None => json!({
            "status": licence_status(t),
            "app": "agent",
            "plan": plan,
            "kid": null,
            "licence_id": t.licence_id,
            "holder_sub": t.licence_id.as_ref().map(|_| tenant_licence_subject(t.id)),
            "checked_at": Utc::now(),
            "reason": reason(t),
            "platform_owned": false,
        }),
    };
    (summary, verdict, tenant_licence_with(t, plan, stored))
}

/// `TenantLicence` (platform.ts) of the tenant licence, `null` while none is stored. `subject_id` is the holder
/// (the tenant licence's synthetic subject); `issued_at` is the tenant's creation until B7 records the issue time.
pub fn tenant_licence(t: &TenantRow, plan: &str) -> Value {
    tenant_licence_with(t, plan, None)
}

/// [`tenant_licence`] with the stored verdict's `kid`, `plan` and introspect status when there is one.
pub fn tenant_licence_with(t: &TenantRow, plan: &str, stored: Option<&Verdict>) -> Value {
    let id = stored
        .and_then(|v| v.licence_id.clone())
        .or_else(|| t.licence_id.clone());
    match id {
        None => Value::Null,
        Some(id) => json!({
            "licence_id": id,
            "subject_id": tenant_licence_subject(t.id),
            "holder_sub": tenant_licence_subject(t.id),
            "app": "agent",
            "plan": stored
                .and_then(|v| v.plan.clone())
                .unwrap_or_else(|| plan.to_string()),
            "kid": stored.and_then(|v| v.kid.clone()),
            "introspect_status": stored.map_or_else(
                || match licence_status(t) {
                    "revoked" => "revoked",
                    "inactive" => "inactive",
                    _ => "active",
                },
                |v| introspect_status(&v.status),
            ),
            "issued_at": t.created_at,
        }),
    }
}

/// The platform `LicenceVerdict` (platform.ts) of the tenant licence; `null` while none is stored.
pub fn platform_verdict(t: &TenantRow) -> Value {
    if t.licence_id.is_none() {
        return Value::Null;
    }
    let status = licence_status(t);
    json!({
        "tenant_id": t.id,
        "status": status,
        "checked_at": Utc::now(),
        "reason": reason(t),
        "age_seconds": 0,
        "fails_closed": status != "active",
    })
}

/// The `users` columns a `TenantUser` reads.
pub const USER_COLUMNS: &str =
    "sub, tenant_id, display_name, email, roles, title, disabled_at, invited_at, created_at";

/// One `users` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct UserRow {
    pub sub: String,
    pub tenant_id: Uuid,
    pub display_name: Option<String>,
    pub email: Option<String>,
    /// The role keys held, in §R.1 order (every write stores `RoleSet::keys()`); empty = observer.
    pub roles: Vec<String>,
    pub title: Option<String>,
    pub disabled_at: Option<DateTime<Utc>>,
    pub invited_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// `TenantUser` (core.ts). A missing name reads as the sub, a missing address as empty.
pub fn user_json(u: &UserRow) -> Value {
    json!({
        "sub": u.sub,
        "tenant_id": u.tenant_id,
        "display_name": u.display_name.clone().unwrap_or_else(|| u.sub.clone()),
        "email": u.email.clone().unwrap_or_default(),
        "roles": u.roles,
        "title": u.title,
        "disabled_at": u.disabled_at,
        "invited_at": u.invited_at,
        "created_at": u.created_at,
    })
}

/// Every member of the scoped tenant (disabled and invited included), by name.
pub async fn users(conn: &mut PgConnection) -> ApiResult<Vec<UserRow>> {
    Ok(sqlx::query_as::<_, UserRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM users ORDER BY lower(coalesce(display_name, sub)), sub"
    )))
    .fetch_all(conn)
    .await?)
}

/// One member of the scoped tenant.
pub async fn user(conn: &mut PgConnection, sub: &str) -> ApiResult<Option<UserRow>> {
    Ok(sqlx::query_as::<_, UserRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM users WHERE sub = $1"
    )))
    .bind(sub)
    .fetch_optional(conn)
    .await?)
}

/// The stored `OffboardResult` (platform.ts) of the scoped tenant, `None` before an offboard. `licence_revoked` is read
/// now: true once no revoke is parked (`tenants.licence_revoke_pending`).
pub async fn offboard(conn: &mut PgConnection, tenant: Uuid) -> ApiResult<Option<Value>> {
    type Stored = (DateTime<Utc>, String, i32, Value, Value);
    let row: Option<Stored> = sqlx::query_as(
        "SELECT at, \"by\", users_disabled, outbox, data_retained FROM tenant_offboard WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((at, by, users_disabled, outbox, data_retained)) = row else {
        return Ok(None);
    };
    let revoked: bool = sqlx::query_scalar(
        "SELECT cardinality(t.licence_revoke_pending) = 0 FROM tenants t WHERE t.id = $1",
    )
    .bind(tenant)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(json!({
        "tenant_id": tenant,
        "at": at,
        "by": by,
        "licence_revoked": revoked,
        "archived": true,
        "users_disabled": users_disabled,
        "outbox": outbox.get("rows").cloned().unwrap_or_else(|| json!([])),
        "data_retained": data_retained.get("items").cloned().unwrap_or_else(|| json!([])),
        "complete": false,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: &str, licence: Option<&str>) -> TenantRow {
        TenantRow {
            id: Uuid::nil(),
            name: "T".into(),
            status: status.into(),
            residency: "eu".into(),
            brand: None,
            description: String::new(),
            industry: "unassigned".into(),
            created_at: Utc::now(),
            suspended_at: None,
            archived_at: None,
            licence_id: licence.map(str::to_string),
            support_auto_assign: false,
            attachment_quota_bytes: None,
            demo: false,
        }
    }

    #[test]
    fn licence_status_by_tenant_status() {
        assert_eq!(licence_status(&row("active", None)), "none");
        assert_eq!(licence_status(&row("active", Some("l"))), "active");
        assert_eq!(licence_status(&row("suspended", Some("l"))), "inactive");
        assert_eq!(licence_status(&row("archived", Some("l"))), "revoked");
        assert!(tenant_licence(&row("active", None), "standard").is_null());
        assert!(platform_verdict(&row("active", None)).is_null());
        let v = tenant_licence(&row("active", Some("lic-1")), "standard");
        assert_eq!(v["licence_id"], "lic-1");
        assert!(v.get("token").is_none() && v.get("token_encrypted").is_none());
    }

    #[test]
    fn stored_verdict_fields_win_in_every_licence_summary() {
        let r = row("active", Some("lic-1"));
        let stored = Verdict {
            tenant_id: Uuid::nil(),
            status: "inactive".into(),
            reason: Some("license_unavailable".into()),
            licence_id: Some("lic-1".into()),
            plan: Some("byo".into()),
            kid: Some("k1".into()),
            platform_owned: true,
            checked_at: Utc::now(),
            age_seconds: 4,
        };
        let s = summary_with(&r, "standard", Some(&stored));
        assert_eq!(s["status"], "inactive");
        assert_eq!(s["plan"], "byo");
        assert_eq!(s["kid"], "k1");
        assert_eq!(s["platform_owned"], true);
        let t = tenant_json_with(&r, "standard", Some(&stored));
        assert_eq!(t["licence"], s);
        let (_, verdict, tl) = licence_parts(&r, "standard", Some(&stored));
        assert_eq!(verdict["status"], "inactive");
        assert_eq!(verdict["kid"], "k1");
        assert_eq!(verdict["plan"], "byo");
        assert_eq!(verdict["platform_owned"], true);
        assert_eq!(verdict["reason"], "license_unavailable");
        assert_eq!(tl["kid"], "k1");
        assert_eq!(tl["plan"], "byo");
        assert_eq!(tl["introspect_status"], "inactive");
        // no stored row: the lifecycle fallback is unchanged
        let s = summary_with(&r, "standard", None);
        assert_eq!(s["status"], "active");
        assert_eq!(s["plan"], "standard");
        assert!(s["kid"].is_null());
        assert_eq!(s["platform_owned"], false);
    }
}

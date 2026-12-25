//! Tenant erasure (owner decision 2026-12-01): the explicit, irreversible removal of an ARCHIVED tenant's data
//! and identities. Offboard (lifecycle.rs) stays archive + disable + revoke; this is the separate erasure.
//!
//! Guards, all required: a person super_admin; the tenant id in `TENANT_ERASE_ALLOWLIST` (empty = closed, 403
//! `erase_disabled`); status `archived`; the exact name and id echoed back; the dry-run plan hash, so a plan that
//! changed under the caller is a 409 and never a surprise purge; and never the caller's own home tenant.
//!
//! Order (each step journaled in `tenant_erase`, platform-only, no FK): strata knowledge stores (the tenant's own app
//! licence may be revoked, so a plane that cannot be built records the store ids as a residual rather than failing
//! silently), the Keycloak users only this tenant held, then one SECURITY DEFINER call
//! (`agent_tenant_purge`) that deletes every tenant-scoped row and the tenant. A failed step leaves the tenant in
//! place and the journal `failed`: a retry is idempotent (strata answers `not_found`, Keycloak `delete_user` is
//! false, the purge is a no-op on gone rows).
use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::audit::{self, Actor, PlatformEvent};
use crate::error::{ApiError, ApiJson, ApiPath, ApiResult};
use crate::service_token::UpstreamError;
use crate::state::AppState;
use crate::strata::{self, Service, StrataStoreId};
use crate::tenancy::SuperAdmin;
use crate::tenants::app_licence;

#[derive(Deserialize)]
pub struct TenantPath {
    tenant_id: String,
}

#[derive(Deserialize)]
pub struct EraseBody {
    confirm_name: String,
    confirm_id: String,
    plan_hash: String,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MemberPlan {
    pub sub: String,
    pub email: String,
    /// False when the identity is kept: the actor, a super_admin, or a member of another tenant.
    pub delete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_reason: Option<&'static str>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StorePlan {
    /// The agent store key, or `generation:<key>` for a rebuild root.
    pub store: String,
    pub strata_store_id: Uuid,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ErasePlan {
    pub tenant_id: Uuid,
    pub tenant_name: String,
    pub status: String,
    /// Row counts per table (only the non-zero ones).
    pub tables: Value,
    pub rows: i64,
    /// Conversation artifacts artifact_service would purge (owner decision 2026-12-01: no blob survives).
    pub artifact_rows: i64,
    /// Licence records the licences service would erase (revoked rows included).
    pub licence_rows: i64,
    pub members: Vec<MemberPlan>,
    pub stores: Vec<StorePlan>,
    pub residuals: Vec<String>,
    pub plan_hash: String,
}

fn tenant_of(p: &TenantPath) -> ApiResult<Uuid> {
    Uuid::parse_str(&p.tenant_id)
        .map_err(|_| ApiError::Missing("tenant_not_found", "no such tenant".into()))
}

fn forbidden(code: &'static str, msg: &str) -> ApiError {
    ApiError::Forbidden(code, msg.to_string())
}

/// The dry run (GET) and the read half of the execute: guards, per-table counts, the identities and stores that
/// would be touched, the residuals that remain, and the hash the execute must echo back.
pub async fn build_plan(
    st: &AppState,
    tenant: Uuid,
    caller: &crate::auth::Caller,
) -> ApiResult<ErasePlan> {
    if !st.cfg.tenant_erase_allowlist.contains(&tenant) {
        return Err(forbidden(
            "erase_disabled",
            "tenant erasure is not enabled for this tenant",
        ));
    }
    if caller.home.as_ref().is_some_and(|h| h.tenant == tenant) {
        return Err(forbidden(
            "erase_home_tenant",
            "the caller's own tenant cannot be erased",
        ));
    }
    // The reads run as agent_platform through the 0258 SECURITY DEFINER functions (the role owns no tenant table).
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    let (tenant_name, status): (String, String) = sqlx::query_as::<_, (String, String)>(
        "SELECT name, status FROM agent_platform_tenant_rollup() WHERE id = $1",
    )
    .bind(tenant)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::Missing("tenant_not_found", format!("no tenant {tenant}")))?;
    if status != "archived" {
        return Err(ApiError::Conflict(
            "tenant_not_archived",
            "offboard the tenant first; only an archived tenant can be erased".into(),
        ));
    }
    let tables: Value = sqlx::query_scalar("SELECT agent_tenant_counts($1)")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
    let rows = tables
        .as_object()
        .map(|o| o.values().filter_map(Value::as_i64).sum())
        .unwrap_or(0);
    let members_json: Value = sqlx::query_scalar("SELECT agent_tenant_members($1)")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
    let stores_json: Value = sqlx::query_scalar("SELECT agent_tenant_stores($1)")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    let members: Vec<MemberPlan> = members_json
        .as_array()
        .map(|a| {
            a.iter()
                .map(|m| {
                    let sub = m["sub"].as_str().unwrap_or_default().to_string();
                    let keep_reason = if sub == caller.sub {
                        Some("the actor")
                    } else if m["is_super"].as_bool().unwrap_or(false) {
                        Some("super_admin")
                    } else if m["elsewhere"].as_bool().unwrap_or(false) {
                        Some("member elsewhere")
                    } else {
                        None
                    };
                    MemberPlan {
                        email: m["email"].as_str().unwrap_or_default().to_string(),
                        delete: keep_reason.is_none(),
                        keep_reason,
                        sub,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let store_of = |s: &Value| -> Option<StorePlan> {
        Some(StorePlan {
            store: s["key"].as_str()?.to_string(),
            strata_store_id: Uuid::parse_str(s["strata_store_id"].as_str()?).ok()?,
        })
    };
    let mut plan_stores: Vec<StorePlan> = stores_json["stores"]
        .as_array()
        .map(|a| a.iter().filter_map(store_of).collect::<Vec<StorePlan>>())
        .unwrap_or_default();
    plan_stores.extend(
        stores_json["generations"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|g| {
                        Some(StorePlan {
                            store: format!("generation:{}", g["key"].as_str().unwrap_or("?")),
                            strata_store_id: Uuid::parse_str(g["strata_store_id"].as_str()?)
                                .ok()?,
                        })
                    })
                    .collect::<Vec<StorePlan>>()
            })
            .unwrap_or_default(),
    );
    let unbound = stores_json["unbound"].as_i64().unwrap_or(0);

    // The two other services that keep tenant data. Both are required: a tenant erased in the agent's own
    // database while a service that holds its data is unreachable would be the residual this run removes.
    let artifact_rows = artifacts_plan(st, tenant).await?;
    let radius = st
        .identity
        .licences
        .erase_radius(tenant)
        .await
        .map_err(licences_error)?;
    let licence_rows = radius.licences;

    let mut residuals = Vec::new();
    if unbound > 0 {
        residuals.push(format!(
            "{unbound} knowledge store(s) were never created in strata; nothing to delete there"
        ));
    }
    let plan_hash = hash_plan(
        tenant,
        &tenant_name,
        &tables,
        artifact_rows,
        licence_rows,
        &members,
        &plan_stores,
    );
    Ok(ErasePlan {
        tenant_id: tenant,
        tenant_name,
        status,
        tables,
        rows,
        artifact_rows,
        licence_rows,
        members,
        stores: plan_stores,
        residuals,
        plan_hash,
    })
}

/// `sha256:` over the tenant, its name, the per-table counts, both external radii, the deletable
/// identities and the strata stores.
fn hash_plan(
    tenant: Uuid,
    name: &str,
    tables: &Value,
    artifact_rows: i64,
    licence_rows: i64,
    members: &[MemberPlan],
    stores: &[StorePlan],
) -> String {
    let canonical = json!({
        "tenant": tenant,
        "name": name,
        "tables": tables,
        "artifacts": artifact_rows,
        "licences": licence_rows,
        "members": members.iter().filter(|m| m.delete).map(|m| m.sub.clone()).collect::<Vec<_>>(),
        "stores": stores.iter().map(|s| s.strata_store_id.to_string()).collect::<Vec<_>>(),
    });
    let mut h = Sha256::new();
    h.update(canonical.to_string().as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
}

/// `GET /api/tenants/{id}/erase`: the dry run. Nothing is written except the platform audit row.
pub async fn dry_run(
    SuperAdmin(caller): SuperAdmin,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<TenantPath>,
) -> ApiResult<Json<Value>> {
    let tenant = tenant_of(&p)?;
    let plan = build_plan(&st, tenant, &caller).await?;
    let _ = audit::record_platform_alone(
        &st.db,
        &Actor::person(&caller),
        PlatformEvent::new("tenant.erase_dry_run", plan.tenant_name.clone())
            .tenant(tenant)
            .detail("rows", plan.rows)
            .detail("stores", plan.stores.len() as i64),
    )
    .await;
    Ok(Json(
        serde_json::to_value(plan).map_err(|e| ApiError::Internal(e.into()))?,
    ))
}

/// `POST /api/tenants/{id}/erase`: the guarded execute (or a dry run when `dry_run` is true).
pub async fn execute(
    SuperAdmin(caller): SuperAdmin,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<TenantPath>,
    ApiJson(b): ApiJson<EraseBody>,
) -> ApiResult<Json<Value>> {
    let tenant = tenant_of(&p)?;
    let plan = build_plan(&st, tenant, &caller).await?;
    if b.dry_run {
        return Ok(Json(
            serde_json::to_value(plan).map_err(|e| ApiError::Internal(e.into()))?,
        ));
    }
    if b.confirm_name.trim() != plan.tenant_name.trim() {
        return Err(ApiError::Unprocessable(
            "confirm_name_mismatch",
            "type the tenant's exact name to erase it".into(),
        ));
    }
    if b.confirm_id.trim() != tenant.to_string() {
        return Err(ApiError::Unprocessable(
            "confirm_id_mismatch",
            "echo the tenant id you are erasing".into(),
        ));
    }
    if b.plan_hash != plan.plan_hash {
        return Err(ApiError::Conflict(
            "stale_plan",
            "the tenant changed since the dry run; run it again".into(),
        ));
    }

    let journal = insert_journal(&st, tenant, &plan, &caller).await?;
    // The caller owns the step list so a failure late in the run still journals what was already
    // destroyed: the error alone cannot tell an operator that the artifacts are gone and the
    // Keycloak users are gone, but the tenant rows remain.
    let mut steps = Vec::new();
    match run(&st, tenant, &plan, &caller, &mut steps).await {
        Ok(()) => {
            let steps = Value::Array(steps);
            let body = json!({
                "tenant_id": tenant,
                "tenant_name": plan.tenant_name,
                "journal_id": journal,
                "plan_hash": plan.plan_hash,
                "steps": steps,
            });
            finish_journal(&st, journal, "done", None, body["steps"].clone()).await?;
            let _ = audit::record_platform_alone(
                &st.db,
                &Actor::person(&caller),
                PlatformEvent::new("tenant.erase", plan.tenant_name.clone())
                    .tenant(tenant)
                    .detail("rows", plan.rows)
                    .detail("journal_id", journal.to_string()),
            )
            .await;
            Ok(Json(body))
        }
        Err(e) => {
            finish_journal(
                &st,
                journal,
                "failed",
                Some(&e.to_string()),
                Value::Array(steps),
            )
            .await?;
            let _ = audit::record_platform_alone(
                &st.db,
                &Actor::person(&caller),
                PlatformEvent::new("tenant.erase", plan.tenant_name.clone())
                    .tenant(tenant)
                    .failed("step_failed")
                    .detail("journal_id", journal.to_string())
                    .detail("reason", e.to_string()),
            )
            .await;
            Err(e)
        }
    }
}

/// The external steps, then the purge. Each step's outcome is returned for the journal; an error stops the run
/// before the purge (the tenant and its rows stay; a retry repeats the idempotent steps).
async fn run(
    st: &AppState,
    tenant: Uuid,
    plan: &ErasePlan,
    caller: &crate::auth::Caller,
    steps: &mut Vec<Value>,
) -> ApiResult<()> {
    // 1. The conversation artifacts. The tenant's own stored licence is revoked at offboard, so the purge is
    //    presented with a short-lived bundle token for the `agent` app; the count is the one the plan named.
    let deleted = artifacts_purge(st, tenant, plan.artifact_rows).await?;
    steps.push(json!({"step": "artifacts", "ok": true, "deleted": deleted, "expected": plan.artifact_rows}));

    // 2. The tenant's strata stores. The tenant's own licence may be revoked at offboard; the bundle minter is the
    //    documented app-licence route, so a plane is attempted, and a refusal is recorded, never hidden.
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    let binding = strata::bind_in(st, &mut tx, tenant, Service::Rag).await;
    tx.commit().await?;
    let plane = match binding {
        Ok(b) => b.into_plane(st).await.map(|p| p.with_actor(&caller.sub)),
        Err(e) => Err(e),
    };
    match plane {
        Ok(p) => {
            let mut deleted = 0;
            for s in &plan.stores {
                match crate::strata::rag::delete_store(
                    &st.http,
                    &p,
                    StrataStoreId(s.strata_store_id),
                    true,
                )
                .await
                {
                    Ok(()) => deleted += 1,
                    Err(e) if e.code() == "not_found" => deleted += 1,
                    Err(e) => {
                        return Err(ApiError::BadGateway(
                            "strata_error",
                            format!("knowledge store {} was not deleted: {e}", s.strata_store_id),
                        ));
                    }
                }
            }
            steps.push(json!({"step": "strata_stores", "ok": true, "deleted": deleted}));
        }
        Err(e) => {
            steps.push(json!({
                "step": "strata_stores",
                "ok": false,
                "residual": plan.stores.iter().map(|s| s.strata_store_id).collect::<Vec<_>>(),
                "reason": e.to_string(),
            }));
        }
    }

    // 3. The Keycloak identities only this tenant held.
    let mut deleted = Vec::new();
    let mut kept = Vec::new();
    for m in &plan.members {
        if !m.delete {
            kept.push(json!({"sub": m.sub, "reason": m.keep_reason}));
            continue;
        }
        match st.identity.keycloak.delete_user(&m.sub).await {
            Ok(true) => deleted.push(m.sub.clone()),
            Ok(false) => deleted.push(m.sub.clone()),
            Err(e) => {
                return Err(crate::identity::keycloak_error(&e));
            }
        }
    }
    steps.push(json!({"step": "keycloak_users", "ok": true, "deleted": deleted, "kept": kept}));

    // 3b. The sign-up journal of every approval that provisioned this tenant. Its Keycloak identity is gone (3), so a
    //     pending/failed step can only retry a 404. Terminalise it now: the purge in (5) nulls
    //     `signup_approvals.approved_tenant_id`, after which these steps can no longer be found.
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    let cancelled = crate::signup::provisioning::cancel_steps_for_tenant(
        &mut tx,
        tenant,
        crate::signup::provisioning::CANCELLED_ERASED,
        "the workspace was erased; the identity this step targeted is gone",
    )
    .await?;
    tx.commit().await?;
    steps.push(json!({"step": "signup_steps", "ok": true, "cancelled": cancelled}));

    // 4. The licence records: tokens, licences, grants, bundles and the tenant registry row. The licences erase
    //    refuses a tenant that is not archived AND still holds live licences, while the artifact purge's tenant
    //    token needed a live bundle — so this step, after the artifact purge, revokes the live licences and only
    //    then archives (the radius below is derived after both). The ids come from the service: the agent keeps no
    //    record of the licences licences issued.
    // A dependency licence refuses while a remaining active licence still requires it (409
    // `dependency_still_required`), so revoke in passes: everything revocable now, then re-list and repeat until
    // none remain. A pass that revokes nothing while licences remain is a real refusal, not a retry.
    for _pass in 0..4 {
        let live = st
            .identity
            .licences
            .list_tenant_licences(tenant)
            .await
            .map_err(licences_error)?;
        if live.is_empty() {
            break;
        }
        let mut revoked = 0usize;
        for licence in &live {
            match st.identity.licences.revoke(tenant, licence).await {
                Ok(_) => revoked += 1,
                Err(e) if e.status == Some(409) => {}
                Err(e) => return Err(licences_error(e)),
            }
        }
        if revoked == 0 {
            return Err(ApiError::Conflict(
                "licences_not_quiescent",
                "the licences service still holds licences this tenant cannot revoke".into(),
            ));
        }
    }
    st.identity
        .licences
        .archive_tenant(tenant)
        .await
        .map_err(licences_error)?;
    let radius = st
        .identity
        .licences
        .erase_radius(tenant)
        .await
        .map_err(licences_error)?;
    if radius.licences != plan.licence_rows {
        return Err(ApiError::Conflict(
            "stale_plan",
            "the licence records changed since the dry run; run it again".into(),
        ));
    }
    match radius.plan_hash {
        Some(hash) => {
            // The licences registry name, not the tenant's display name: the service compares
            // `confirm_name` with the slugged name it registered (`erase-proof-2-bd80007f`), and the
            // radius is the only place that name comes back. The local derivation is the fallback for
            // a service version whose radius omits it.
            let registry_name = radius
                .name
                .clone()
                .unwrap_or_else(|| crate::licenses_admin::registry_name(&plan.tenant_name, tenant));
            st.identity
                .licences
                .erase_tenant(tenant, &registry_name, &hash)
                .await
                .map_err(licences_error)?;
            steps.push(json!({"step": "licences", "ok": true, "deleted": plan.licence_rows}));
        }
        None => steps.push(json!({"step": "licences", "ok": true, "already_erased": true})),
    }

    // 5. The database: every tenant-scoped row, then the tenant.
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    sqlx::query("SELECT agent_tenant_purge($1)")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    steps.push(json!({"step": "database", "ok": true, "rows": plan.rows}));

    Ok(())
}

/// The artifact-service bearer for a tenant being erased: a short-lived bundle token for the `agent`
/// app. The tenant's own stored licence is revoked at offboard and cannot be used.
async fn artifacts_bearer(st: &AppState, tenant: Uuid) -> ApiResult<app_licence::AppToken> {
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    let minted = app_licence::token(st, &mut tx, tenant, app_licence::App::Agent).await;
    tx.commit().await?;
    minted?.ok_or_else(|| {
        ApiError::BadGateway(
            "artifacts_credential_unavailable",
            "the artifact service credential for this tenant cannot be minted".into(),
        )
    })
}

/// ⛔ Never `{e}`: reqwest's message carries the request URL; only the KIND of failure is kept.
fn artifacts_error(what: &str, e: &reqwest::Error) -> ApiError {
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "was unreachable"
    } else {
        "failed"
    };
    ApiError::BadGateway(
        "artifacts_error",
        format!("the artifact service {what} {kind}"),
    )
}

/// The artifact purge's dry run: how many artifact rows the tenant still owns.
async fn artifacts_plan(st: &AppState, tenant: Uuid) -> ApiResult<i64> {
    let bearer = artifacts_bearer(st, tenant).await?;
    let url = format!("{}/api/artifact-purge", st.cfg.artifacts.url);
    let resp = st
        .http
        .get(url)
        .bearer_auth(bearer.expose())
        .timeout(st.cfg.artifacts.timeout)
        .send()
        .await
        .map_err(|e| artifacts_error("purge dry run", &e))?;
    if !resp.status().is_success() {
        return Err(ApiError::BadGateway(
            "artifacts_error",
            format!("the artifact purge dry run answered {}", resp.status()),
        ));
    }
    let body: Value = resp.json().await.map_err(|_| {
        ApiError::BadGateway(
            "artifacts_error",
            "the artifact purge dry run answered an unreadable body".into(),
        )
    })?;
    Ok(body["artifacts"].as_i64().unwrap_or(0))
}

/// `expected` is the count the plan named; the service refuses a mismatch with 409.
async fn artifacts_purge(st: &AppState, tenant: Uuid, expected: i64) -> ApiResult<i64> {
    let bearer = artifacts_bearer(st, tenant).await?;
    let url = format!(
        "{}/api/artifact-purge?confirm={expected}",
        st.cfg.artifacts.url
    );
    let resp = st
        .http
        .delete(url)
        .bearer_auth(bearer.expose())
        .timeout(st.cfg.artifacts.timeout)
        .send()
        .await
        .map_err(|e| artifacts_error("purge", &e))?;
    match resp.status().as_u16() {
        200 => {
            let body: Value = resp.json().await.map_err(|_| {
                ApiError::BadGateway(
                    "artifacts_error",
                    "the artifact purge answered an unreadable body".into(),
                )
            })?;
            Ok(body["rows_deleted"].as_i64().unwrap_or(0))
        }
        409 => Err(ApiError::Conflict(
            "stale_plan",
            "the artifact count changed since the dry run; run it again".into(),
        )),
        other => Err(ApiError::BadGateway(
            "artifacts_error",
            format!("the artifact purge answered {other}"),
        )),
    }
}

fn licences_error(e: UpstreamError) -> ApiError {
    match e.status {
        Some(409) => ApiError::Conflict("licences_refused", e.message),
        _ => ApiError::BadGateway("licences_unavailable", e.message),
    }
}

async fn insert_journal(
    st: &AppState,
    tenant: Uuid,
    plan: &ErasePlan,
    caller: &crate::auth::Caller,
) -> ApiResult<Uuid> {
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO tenant_erase (tenant_id, tenant_name, plan_hash, plan, status, actor_sub) \
         VALUES ($1, $2, $3, $4, 'executing', $5) RETURNING id",
    )
    .bind(tenant)
    .bind(&plan.tenant_name)
    .bind(&plan.plan_hash)
    .bind(serde_json::to_value(plan).map_err(|e| ApiError::Internal(e.into()))?)
    .bind(&caller.sub)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn finish_journal(
    st: &AppState,
    id: Uuid,
    status: &str,
    error: Option<&str>,
    steps: Value,
) -> ApiResult<()> {
    let mut tx = crate::platform_db::begin_platform(&st.db).await?;
    if steps.is_null() {
        sqlx::query(
            "UPDATE tenant_erase SET status = $2, error = $3, updated_at = clock_timestamp() \
              WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(error)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE tenant_erase SET status = $2, error = $3, steps = $4, \
                    updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(error)
        .bind(steps)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

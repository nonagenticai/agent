//! The platform ERP management API: generic tenant data for the in-process ERP module (0299).
//!
//! - `POST /api/erp/install` (integrations_manager) — idempotently provisions the tenant's `platform-erp` instance
//!   from the active `platform_erp@1` template (`env = all`, `platform = true`, `status = ok`); audited `erp.install`.
//! - `GET /api/erp/{offerings|parties|orders|deliveries|payments|contracts|documents}[?env=prod|test]` (member) —
//!   `Paged` entries of the tenant's env (default `prod`).
//! - `GET /api/erp/{collection}/{id}[?env=prod|test]` (member) — one entry; 404 `not_found`.
//! - `PUT /api/erp/{collection}/{id}[?env=prod|test]` (integrations_manager) — upsert the entry; 422 `invalid_input`.
//! - `DELETE /api/erp/{collection}/{id}[?env=prod|test]` (integrations_manager) — 204; 404 `not_found`.
//!
//! Every write audits ids and counts only (`erp.entry.upsert` / `erp.entry.delete`; never record values or PII).
//! Rows are confined by RLS and by explicit `tenant_id`/`env` predicates.
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::{
    ContractRow, DeliveryRow, DocumentRow, INSTANCE_ID, OfferingRow, OrderRow, PartyRow,
    PaymentRow, TEMPLATE_KEY, TEMPLATE_VERSION,
};
use crate::audit::{self, Event};
use crate::connectors::instances;
use crate::connectors::model::TemplateStatus;
use crate::error::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult};
use crate::state::AppState;
use crate::tenancy::{Member, Requires, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/erp/install", post(install))
        .route("/api/erp/{collection}", get(list_entries))
        .route(
            "/api/erp/{collection}/{id}",
            get(get_entry).put(put_entry).delete(delete_entry),
        )
}

#[derive(Deserialize)]
struct CollectionPath {
    collection: String,
}

#[derive(Deserialize)]
struct EntryPath {
    collection: String,
    id: String,
}

#[derive(Deserialize, Default)]
struct EnvQuery {
    env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Collection {
    Offerings,
    Parties,
    Orders,
    Deliveries,
    Payments,
    Contracts,
    Documents,
}

impl Collection {
    fn parse(raw: &str) -> ApiResult<Self> {
        match raw {
            "offerings" => Ok(Collection::Offerings),
            "parties" => Ok(Collection::Parties),
            "orders" => Ok(Collection::Orders),
            "deliveries" => Ok(Collection::Deliveries),
            "payments" => Ok(Collection::Payments),
            "contracts" => Ok(Collection::Contracts),
            "documents" => Ok(Collection::Documents),
            other => Err(ApiError::Missing(
                "not_found",
                format!("No ERP collection \u{201c}{other}\u{201d}."),
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Collection::Offerings => "offerings",
            Collection::Parties => "parties",
            Collection::Orders => "orders",
            Collection::Deliveries => "deliveries",
            Collection::Payments => "payments",
            Collection::Contracts => "contracts",
            Collection::Documents => "documents",
        }
    }

    fn id_field(self) -> &'static str {
        match self {
            Collection::Offerings => "offering_id",
            Collection::Parties => "party_id",
            Collection::Orders => "order_id",
            Collection::Deliveries => "delivery_id",
            Collection::Payments => "payment_id",
            Collection::Contracts => "contract_id",
            Collection::Documents => "document_id",
        }
    }
}

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::Unprocessable("invalid_input", msg.into())
}

fn env_of(q: &EnvQuery) -> ApiResult<&'static str> {
    match q.env.as_deref().map(str::trim) {
        None | Some("") | Some("prod") => Ok("prod"),
        Some("test") => Ok("test"),
        Some(_) => Err(invalid("env must be prod or test.")),
    }
}

fn check_id(raw: &str) -> ApiResult<String> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 200 {
        return Err(invalid("The entry id must be 1 to 200 characters."));
    }
    Ok(s.to_owned())
}

fn check_body_id(col: Collection, body: &Map<String, Value>, id: &str) -> ApiResult<()> {
    for key in [col.id_field(), "id"] {
        if let Some(v) = body.get(key) {
            let given = match v {
                Value::String(s) => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                Value::Null => continue,
                _ => return Err(invalid(format!("{key} must be text."))),
            };
            if given != id {
                return Err(invalid(format!("{key} must match the path id.")));
            }
        }
    }
    Ok(())
}

// ---- install ----------------------------------------------------------------------------------------------------

async fn install(
    Requires(t, _): Requires<role::IntegrationsManager>,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let mut tx = t.begin(&st.db).await?;
    let tpl = instances::platform_template(&mut tx, TEMPLATE_KEY, TEMPLATE_VERSION)
        .await?
        .ok_or_else(|| instances::template_not_found(TEMPLATE_KEY, TEMPLATE_VERSION))?;
    if tpl.status != TemplateStatus::Active {
        return Err(ApiError::Conflict(
            "template_not_active",
            format!("{TEMPLATE_KEY}@{TEMPLATE_VERSION} is not active."),
        ));
    }
    if !tpl.platform_connector || tpl.transport != crate::connectors::model::Transport::Platform {
        return Err(ApiError::Conflict(
            "template_not_platform",
            format!(
                "{TEMPLATE_KEY}@{TEMPLATE_VERSION} is not a platform-transport connector template."
            ),
        ));
    }
    if let Some(existing) = instances::one(&mut tx, INSTANCE_ID).await? {
        if !(existing.platform
            && existing.template_scope == "platform"
            && existing.template_key == TEMPLATE_KEY
            && existing.template_version == TEMPLATE_VERSION)
        {
            return Err(ApiError::Conflict(
                "instance_exists",
                format!("A system with id \u{201c}{INSTANCE_ID}\u{201d} already exists."),
            ));
        }
    } else {
        let inserted: Option<String> = sqlx::query_scalar(
            "INSERT INTO connector_instance \
                (tenant_id, id, label, template_scope, template_key, template_version, env, base_url, env_ids, \
                 max_rps, stub, platform, status, created_by) \
             VALUES ($1, $2, $3, 'platform', $4, $5, 'all', '', '{}'::jsonb, NULL, false, true, 'ok', $6) \
             ON CONFLICT (tenant_id, id) DO NOTHING RETURNING id",
        )
        .bind(t.tenant)
        .bind(INSTANCE_ID)
        .bind("Platform ERP")
        .bind(TEMPLATE_KEY)
        .bind(TEMPLATE_VERSION)
        .bind(&t.caller.sub)
        .fetch_optional(&mut *tx)
        .await?;
        if inserted.is_some() {
            audit::record(
                &mut tx,
                &t.actor(),
                Event::new("erp.install", "connector_instance", INSTANCE_ID)
                    .detail("template", TEMPLATE_KEY)
                    .detail("version", TEMPLATE_VERSION)
                    .detail("env", "all"),
            )
            .await?;
        }
    }
    let inst = instances::one(&mut tx, INSTANCE_ID).await?.ok_or_else(|| {
        ApiError::Internal(anyhow::anyhow!(
            "platform-erp instance not visible after install"
        ))
    })?;
    let results = instances::results(&mut tx, Some(INSTANCE_ID)).await?;
    let samples = instances::samples(&mut tx, Some(INSTANCE_ID)).await?;
    let out = instances::instance_json(&inst, tpl.auth_kind, &results, &samples, &[]);
    tx.commit().await?;
    Ok(Json(out))
}

// ---- entry helpers ---------------------------------------------------------------------------------------------

fn text(body: &Map<String, Value>, key: &str) -> ApiResult<String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        Some(_) => Err(invalid(format!("{key} must be text."))),
    }
}

fn text_opt(body: &Map<String, Value>, key: &str) -> ApiResult<Option<String>> {
    let s = text(body, key)?;
    Ok((!s.is_empty()).then_some(s))
}

fn json_opt(body: &Map<String, Value>, key: &str) -> Option<Value> {
    body.get(key).filter(|v| !v.is_null()).cloned()
}

fn address_opt(body: &Map<String, Value>, key: &str) -> ApiResult<Option<Value>> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(_)) | Some(Value::Object(_)) => Ok(body.get(key).cloned()),
        Some(_) => Err(invalid(format!("{key} must be text or an object."))),
    }
}

fn array_or_empty(body: &Map<String, Value>, key: &str) -> ApiResult<Value> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(json!([])),
        Some(v @ Value::Array(_)) => Ok(v.clone()),
        Some(_) => Err(invalid(format!("{key} must be an array."))),
    }
}

fn int_opt(body: &Map<String, Value>, key: &str) -> ApiResult<Option<i32>> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .and_then(|x| i32::try_from(x).ok())
            .map(Some)
            .ok_or_else(|| invalid(format!("{key} must be an integer."))),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i32>()
            .map(Some)
            .map_err(|_| invalid(format!("{key} must be an integer."))),
        Some(_) => Err(invalid(format!("{key} must be an integer."))),
    }
}

fn roles(body: &Map<String, Value>) -> ApiResult<Vec<String>> {
    match body.get("roles") {
        None | Some(Value::Null) => Ok(vec!["customer".to_owned()]),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| match v {
                Value::String(s) if !s.trim().is_empty() && s.chars().count() <= 64 => {
                    Ok(s.trim().to_owned())
                }
                _ => Err(invalid("roles must be an array of non-empty text values.")),
            })
            .collect(),
        Some(_) => Err(invalid("roles must be an array of text values.")),
    }
}

/// Unknown body fields are kept in the row's `extra` object, so a tenant can store vendor-specific attributes
/// without a schema change; core fields always win in the returned JSON.
fn extra_of(col: Collection, body: &Map<String, Value>) -> Value {
    let mut extra = Map::new();
    if let Some(Value::Object(m)) = body.get("extra") {
        for (k, v) in m {
            extra.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in body {
        let known = match col {
            Collection::Offerings => matches!(
                k.as_str(),
                "offering_id"
                    | "id"
                    | "sku"
                    | "name"
                    | "description"
                    | "category"
                    | "brand"
                    | "price"
                    | "availability"
                    | "stock_level"
                    | "warranty_months"
                    | "extra"
            ),
            Collection::Parties => matches!(
                k.as_str(),
                "party_id"
                    | "id"
                    | "name"
                    | "email"
                    | "phone"
                    | "postal_address"
                    | "locale"
                    | "roles"
                    | "extra"
            ),
            Collection::Orders => matches!(
                k.as_str(),
                "order_id"
                    | "id"
                    | "party_id"
                    | "status"
                    | "placed_at"
                    | "delivered_at"
                    | "lines"
                    | "total"
                    | "delivery_type"
                    | "payment_method_ref"
                    | "delivery_address"
                    | "email"
                    | "postcode"
                    | "extra"
            ),
            Collection::Deliveries => matches!(
                k.as_str(),
                "delivery_id"
                    | "id"
                    | "order_id"
                    | "status"
                    | "carrier"
                    | "tracking_ref"
                    | "tracking_url"
                    | "expected_window"
                    | "address"
                    | "events"
                    | "delivered_at"
                    | "redirected_at"
                    | "extra"
            ),
            Collection::Payments => matches!(
                k.as_str(),
                "payment_id"
                    | "id"
                    | "order_id"
                    | "party_id"
                    | "direction"
                    | "amount"
                    | "method_ref"
                    | "status"
                    | "date"
                    | "expected_at"
                    | "refund_reason"
                    | "refund_of"
                    | "email"
                    | "postcode"
                    | "extra"
            ),
            Collection::Contracts => matches!(
                k.as_str(),
                "contract_id"
                    | "id"
                    | "order_id"
                    | "party_id"
                    | "contract_type"
                    | "status"
                    | "terms_version"
                    | "accepted_at"
                    | "url"
                    | "extra"
            ),
            Collection::Documents => matches!(
                k.as_str(),
                "document_id"
                    | "id"
                    | "order_id"
                    | "party_id"
                    | "kind"
                    | "issue_date"
                    | "url"
                    | "extra"
            ),
        };
        if !known && k != "extra" {
            extra.insert(k.clone(), v.clone());
        }
    }
    Value::Object(extra)
}

async fn list_rows(
    conn: &mut PgConnection,
    tenant: uuid::Uuid,
    col: Collection,
    env: &str,
) -> ApiResult<Vec<Value>> {
    Ok(match col {
        Collection::Offerings => {
            let rows = sqlx::query_as::<_, OfferingRow>(
                "SELECT id, sku, name, description, category, brand, price, availability, stock_level, \
                        warranty_months, extra \
                   FROM erp_offering WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(OfferingRow::to_json).collect()
        }
        Collection::Parties => {
            let rows = sqlx::query_as::<_, PartyRow>(
                "SELECT id, name, email, phone, postal_address, locale, roles, extra \
                   FROM erp_party WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(PartyRow::to_json).collect()
        }
        Collection::Orders => {
            let rows = sqlx::query_as::<_, OrderRow>(
                "SELECT id, party_id, status, placed_at, delivered_at, lines, total, delivery_type, \
                        payment_method_ref, delivery_address, email, postcode, extra \
                   FROM erp_order WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(OrderRow::to_json).collect()
        }
        Collection::Deliveries => {
            let rows = sqlx::query_as::<_, DeliveryRow>(
                "SELECT id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, address, \
                        events, delivered_at, redirected_at, extra \
                   FROM erp_delivery WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(DeliveryRow::to_json).collect()
        }
        Collection::Payments => {
            let rows = sqlx::query_as::<_, PaymentRow>(
                "SELECT id, order_id, party_id, direction, amount, method_ref, status, date, expected_at, \
                        refund_reason, refund_of, email, postcode, extra \
                   FROM erp_payment WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(PaymentRow::to_json).collect()
        }
        Collection::Contracts => {
            let rows = sqlx::query_as::<_, ContractRow>(
                "SELECT id, order_id, party_id, contract_type, status, terms_version, accepted_at, url, extra \
                   FROM erp_contract WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(ContractRow::to_json).collect()
        }
        Collection::Documents => {
            let rows = sqlx::query_as::<_, DocumentRow>(
                "SELECT id, order_id, party_id, kind, issue_date, url, extra \
                   FROM erp_document WHERE tenant_id = $1 AND env = $2 ORDER BY id",
            )
            .bind(tenant)
            .bind(env)
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(DocumentRow::to_json).collect()
        }
    })
}

fn row_not_found(col: Collection, id: &str) -> ApiError {
    ApiError::Missing(
        "not_found",
        format!("No {} entry \u{201c}{id}\u{201d}.", col.name()),
    )
}

async fn get_row(
    conn: &mut PgConnection,
    tenant: uuid::Uuid,
    col: Collection,
    env: &str,
    id: &str,
) -> ApiResult<Option<Value>> {
    Ok(match col {
        Collection::Offerings => sqlx::query_as::<_, OfferingRow>(
            "SELECT id, sku, name, description, category, brand, price, availability, stock_level, \
                    warranty_months, extra \
               FROM erp_offering WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
        Collection::Parties => sqlx::query_as::<_, PartyRow>(
            "SELECT id, name, email, phone, postal_address, locale, roles, extra \
               FROM erp_party WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
        Collection::Orders => sqlx::query_as::<_, OrderRow>(
            "SELECT id, party_id, status, placed_at, delivered_at, lines, total, delivery_type, \
                    payment_method_ref, delivery_address, email, postcode, extra \
               FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
        Collection::Deliveries => sqlx::query_as::<_, DeliveryRow>(
            "SELECT id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, address, \
                    events, delivered_at, redirected_at, extra \
               FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
        Collection::Payments => sqlx::query_as::<_, PaymentRow>(
            "SELECT id, order_id, party_id, direction, amount, method_ref, status, date, expected_at, \
                    refund_reason, refund_of, email, postcode, extra \
               FROM erp_payment WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
        Collection::Contracts => sqlx::query_as::<_, ContractRow>(
            "SELECT id, order_id, party_id, contract_type, status, terms_version, accepted_at, url, extra \
               FROM erp_contract WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
        Collection::Documents => sqlx::query_as::<_, DocumentRow>(
            "SELECT id, order_id, party_id, kind, issue_date, url, extra \
               FROM erp_document WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.to_json()),
    })
}

async fn upsert_row(
    conn: &mut PgConnection,
    tenant: uuid::Uuid,
    col: Collection,
    env: &str,
    id: &str,
    body: &Map<String, Value>,
) -> ApiResult<Value> {
    let extra = extra_of(col, body);
    Ok(match col {
        Collection::Offerings => sqlx::query_as::<_, OfferingRow>(
            "INSERT INTO erp_offering \
                (tenant_id, env, id, sku, name, description, category, brand, price, availability, stock_level, \
                 warranty_months, extra) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
             ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                sku = EXCLUDED.sku, name = EXCLUDED.name, description = EXCLUDED.description, \
                category = EXCLUDED.category, brand = EXCLUDED.brand, price = EXCLUDED.price, \
                availability = EXCLUDED.availability, stock_level = EXCLUDED.stock_level, \
                warranty_months = EXCLUDED.warranty_months, extra = EXCLUDED.extra, updated_at = now() \
             RETURNING id, sku, name, description, category, brand, price, availability, stock_level, \
                       warranty_months, extra",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .bind(text(body, "sku")?)
        .bind(text(body, "name")?)
        .bind(text(body, "description")?)
        .bind(text(body, "category")?)
        .bind(text(body, "brand")?)
        .bind(json_opt(body, "price"))
        .bind(text(body, "availability")?)
        .bind(int_opt(body, "stock_level")?)
        .bind(int_opt(body, "warranty_months")?)
        .bind(&extra)
        .fetch_one(&mut *conn)
        .await?
        .to_json(),
        Collection::Parties => sqlx::query_as::<_, PartyRow>(
            "INSERT INTO erp_party \
                (tenant_id, env, id, name, email, phone, postal_address, locale, roles, extra) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                name = EXCLUDED.name, email = EXCLUDED.email, phone = EXCLUDED.phone, \
                postal_address = EXCLUDED.postal_address, locale = EXCLUDED.locale, roles = EXCLUDED.roles, \
                extra = EXCLUDED.extra, updated_at = now() \
             RETURNING id, name, email, phone, postal_address, locale, roles, extra",
        )
        .bind(tenant)
        .bind(env)
        .bind(id)
        .bind(text(body, "name")?)
        .bind(text(body, "email")?)
        .bind(text(body, "phone")?)
        .bind(address_opt(body, "postal_address")?)
        .bind(text(body, "locale")?)
        .bind(roles(body)?)
        .bind(&extra)
        .fetch_one(&mut *conn)
        .await?
        .to_json(),
        Collection::Orders => {
            let status = match text_opt(body, "status")? {
                Some(s) => s,
                None => "processing".to_owned(),
            };
            let delivery_type = match text_opt(body, "delivery_type")? {
                Some(s) => s,
                None => "delivery".to_owned(),
            };
            sqlx::query_as::<_, OrderRow>(
                "INSERT INTO erp_order \
                    (tenant_id, env, id, party_id, status, placed_at, delivered_at, lines, total, delivery_type, \
                     payment_method_ref, delivery_address, email, postcode, extra) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
                 ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                    party_id = EXCLUDED.party_id, status = EXCLUDED.status, placed_at = EXCLUDED.placed_at, \
                    delivered_at = EXCLUDED.delivered_at, lines = EXCLUDED.lines, total = EXCLUDED.total, \
                    delivery_type = EXCLUDED.delivery_type, payment_method_ref = EXCLUDED.payment_method_ref, \
                    delivery_address = EXCLUDED.delivery_address, email = EXCLUDED.email, \
                    postcode = EXCLUDED.postcode, extra = EXCLUDED.extra, updated_at = now() \
                 RETURNING id, party_id, status, placed_at, delivered_at, lines, total, delivery_type, \
                           payment_method_ref, delivery_address, email, postcode, extra",
            )
            .bind(tenant)
            .bind(env)
            .bind(id)
            .bind(text(body, "party_id")?)
            .bind(&status)
            .bind(text(body, "placed_at")?)
            .bind(text_opt(body, "delivered_at")?)
            .bind(array_or_empty(body, "lines")?)
            .bind(json_opt(body, "total"))
            .bind(&delivery_type)
            .bind(text(body, "payment_method_ref")?)
            .bind(address_opt(body, "delivery_address")?)
            .bind(text(body, "email")?)
            .bind(text(body, "postcode")?)
            .bind(&extra)
            .fetch_one(&mut *conn)
            .await?
            .to_json()
        }
        Collection::Deliveries => {
            let status = match text_opt(body, "status")? {
                Some(s) => s,
                None => "created".to_owned(),
            };
            sqlx::query_as::<_, DeliveryRow>(
                "INSERT INTO erp_delivery \
                    (tenant_id, env, id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, \
                     address, events, delivered_at, redirected_at, extra) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
                 ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                    order_id = EXCLUDED.order_id, status = EXCLUDED.status, carrier = EXCLUDED.carrier, \
                    tracking_ref = EXCLUDED.tracking_ref, tracking_url = EXCLUDED.tracking_url, \
                    expected_window = EXCLUDED.expected_window, address = EXCLUDED.address, \
                    events = EXCLUDED.events, delivered_at = EXCLUDED.delivered_at, \
                    redirected_at = EXCLUDED.redirected_at, extra = EXCLUDED.extra, updated_at = now() \
                 RETURNING id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, address, \
                           events, delivered_at, redirected_at, extra",
            )
            .bind(tenant)
            .bind(env)
            .bind(id)
            .bind(text(body, "order_id")?)
            .bind(&status)
            .bind(text(body, "carrier")?)
            .bind(text(body, "tracking_ref")?)
            .bind(text(body, "tracking_url")?)
            .bind(address_opt(body, "expected_window")?)
            .bind(address_opt(body, "address")?)
            .bind(array_or_empty(body, "events")?)
            .bind(text_opt(body, "delivered_at")?)
            .bind(text_opt(body, "redirected_at")?)
            .bind(&extra)
            .fetch_one(&mut *conn)
            .await?
            .to_json()
        }
        Collection::Payments => {
            let direction = match text_opt(body, "direction")? {
                Some(s) => s,
                None => "charge".to_owned(),
            };
            if !matches!(direction.as_str(), "charge" | "refund") {
                return Err(invalid("direction must be charge or refund."));
            }
            let status = match text_opt(body, "status")? {
                Some(s) => s,
                None => "captured".to_owned(),
            };
            sqlx::query_as::<_, PaymentRow>(
                "INSERT INTO erp_payment \
                    (tenant_id, env, id, order_id, party_id, direction, amount, method_ref, status, date, \
                     expected_at, refund_reason, refund_of, email, postcode, extra) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16) \
                 ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                    order_id = EXCLUDED.order_id, party_id = EXCLUDED.party_id, direction = EXCLUDED.direction, \
                    amount = EXCLUDED.amount, method_ref = EXCLUDED.method_ref, status = EXCLUDED.status, \
                    date = EXCLUDED.date, expected_at = EXCLUDED.expected_at, \
                    refund_reason = EXCLUDED.refund_reason, refund_of = EXCLUDED.refund_of, \
                    email = EXCLUDED.email, postcode = EXCLUDED.postcode, extra = EXCLUDED.extra, \
                    updated_at = now() \
                 RETURNING id, order_id, party_id, direction, amount, method_ref, status, date, expected_at, \
                           refund_reason, refund_of, email, postcode, extra",
            )
            .bind(tenant)
            .bind(env)
            .bind(id)
            .bind(text(body, "order_id")?)
            .bind(text(body, "party_id")?)
            .bind(&direction)
            .bind(json_opt(body, "amount"))
            .bind(text(body, "method_ref")?)
            .bind(&status)
            .bind(text(body, "date")?)
            .bind(text_opt(body, "expected_at")?)
            .bind(text(body, "refund_reason")?)
            .bind(text_opt(body, "refund_of")?)
            .bind(text(body, "email")?)
            .bind(text(body, "postcode")?)
            .bind(&extra)
            .fetch_one(&mut *conn)
            .await?
            .to_json()
        }
        Collection::Contracts => {
            let contract_type = match text_opt(body, "contract_type")? {
                Some(s) => s,
                None => "terms".to_owned(),
            };
            let status = match text_opt(body, "status")? {
                Some(s) => s,
                None => "accepted".to_owned(),
            };
            sqlx::query_as::<_, ContractRow>(
                "INSERT INTO erp_contract \
                    (tenant_id, env, id, order_id, party_id, contract_type, status, terms_version, accepted_at, \
                     url, extra) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
                 ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                    order_id = EXCLUDED.order_id, party_id = EXCLUDED.party_id, \
                    contract_type = EXCLUDED.contract_type, status = EXCLUDED.status, \
                    terms_version = EXCLUDED.terms_version, accepted_at = EXCLUDED.accepted_at, \
                    url = EXCLUDED.url, extra = EXCLUDED.extra, updated_at = now() \
                 RETURNING id, order_id, party_id, contract_type, status, terms_version, accepted_at, url, extra",
            )
            .bind(tenant)
            .bind(env)
            .bind(id)
            .bind(text(body, "order_id")?)
            .bind(text(body, "party_id")?)
            .bind(&contract_type)
            .bind(&status)
            .bind(text(body, "terms_version")?)
            .bind(text(body, "accepted_at")?)
            .bind(text(body, "url")?)
            .bind(&extra)
            .fetch_one(&mut *conn)
            .await?
            .to_json()
        }
        Collection::Documents => {
            let kind = match text_opt(body, "kind")? {
                Some(s) => s,
                None => "invoice".to_owned(),
            };
            sqlx::query_as::<_, DocumentRow>(
                "INSERT INTO erp_document \
                    (tenant_id, env, id, order_id, party_id, kind, issue_date, url, extra) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (tenant_id, env, id) DO UPDATE SET \
                    order_id = EXCLUDED.order_id, party_id = EXCLUDED.party_id, kind = EXCLUDED.kind, \
                    issue_date = EXCLUDED.issue_date, url = EXCLUDED.url, extra = EXCLUDED.extra, \
                    updated_at = now() \
                 RETURNING id, order_id, party_id, kind, issue_date, url, extra",
            )
            .bind(tenant)
            .bind(env)
            .bind(id)
            .bind(text(body, "order_id")?)
            .bind(text(body, "party_id")?)
            .bind(&kind)
            .bind(text(body, "issue_date")?)
            .bind(text(body, "url")?)
            .bind(&extra)
            .fetch_one(&mut *conn)
            .await?
            .to_json()
        }
    })
}

async fn delete_row(
    conn: &mut PgConnection,
    tenant: uuid::Uuid,
    col: Collection,
    env: &str,
    id: &str,
) -> ApiResult<bool> {
    let n = match col {
        Collection::Offerings => {
            sqlx::query("DELETE FROM erp_offering WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
        Collection::Parties => {
            sqlx::query("DELETE FROM erp_party WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
        Collection::Orders => {
            sqlx::query("DELETE FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
        Collection::Deliveries => {
            sqlx::query("DELETE FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
        Collection::Payments => {
            sqlx::query("DELETE FROM erp_payment WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
        Collection::Contracts => {
            sqlx::query("DELETE FROM erp_contract WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
        Collection::Documents => {
            sqlx::query("DELETE FROM erp_document WHERE tenant_id = $1 AND env = $2 AND id = $3")
        }
    }
    .bind(tenant)
    .bind(env)
    .bind(id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(n > 0)
}

// ---- handlers ---------------------------------------------------------------------------------------------------

async fn list_entries(
    Member(t): Member,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<CollectionPath>,
    ApiQuery(q): ApiQuery<EnvQuery>,
) -> ApiResult<Json<Value>> {
    let col = Collection::parse(&p.collection)?;
    let env = env_of(&q)?;
    let mut tx = t.begin(&st.db).await?;
    let items = list_rows(&mut tx, t.tenant, col, env).await?;
    tx.commit().await?;
    Ok(Json(crate::page::paged(items, None)))
}

async fn get_entry(
    Member(t): Member,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<EntryPath>,
    ApiQuery(q): ApiQuery<EnvQuery>,
) -> ApiResult<Json<Value>> {
    let col = Collection::parse(&p.collection)?;
    let env = env_of(&q)?;
    let id = check_id(&p.id)?;
    let mut tx = t.begin(&st.db).await?;
    let row = get_row(&mut tx, t.tenant, col, env, &id)
        .await?
        .ok_or_else(|| row_not_found(col, &id))?;
    tx.commit().await?;
    Ok(Json(row))
}

async fn put_entry(
    Requires(t, _): Requires<role::IntegrationsManager>,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<EntryPath>,
    ApiQuery(q): ApiQuery<EnvQuery>,
    ApiJson(raw): ApiJson<Value>,
) -> ApiResult<Json<Value>> {
    let col = Collection::parse(&p.collection)?;
    let env = env_of(&q)?;
    let id = check_id(&p.id)?;
    let body = raw
        .as_object()
        .ok_or_else(|| invalid("The entry body must be a JSON object."))?;
    check_body_id(col, body, &id)?;
    let mut tx = t.begin(&st.db).await?;
    let row = upsert_row(&mut tx, t.tenant, col, env, &id, body).await?;
    audit::record(
        &mut tx,
        &t.actor(),
        Event::new("erp.entry.upsert", "erp_entry", id.clone())
            .detail("collection", col.name())
            .detail("env", env),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row))
}

async fn delete_entry(
    Requires(t, _): Requires<role::IntegrationsManager>,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<EntryPath>,
    ApiQuery(q): ApiQuery<EnvQuery>,
) -> ApiResult<StatusCode> {
    let col = Collection::parse(&p.collection)?;
    let env = env_of(&q)?;
    let id = check_id(&p.id)?;
    let mut tx = t.begin(&st.db).await?;
    if !delete_row(&mut tx, t.tenant, col, env, &id).await? {
        return Err(row_not_found(col, &id));
    }
    audit::record(
        &mut tx,
        &t.actor(),
        Event::new("erp.entry.delete", "erp_entry", id.clone())
            .detail("collection", col.name())
            .detail("env", env),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

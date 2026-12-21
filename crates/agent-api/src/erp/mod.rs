//! Minimal platform ERP module (owner ruling 2026-12-21): tenant-scoped commerce records and the in-process
//! operations a platform connector serves.
//!
//! Records live in eight tables (0297), keyed `(tenant_id, env, id)` and confined by RLS:
//! `erp_party`, `erp_offering`, `erp_order`, `erp_delivery`, `erp_delivery_problem`, `erp_payment`,
//! `erp_contract`, `erp_document`. The tenant management API is `routes.rs`; the runtime's `platform` transport
//! ([`execute`]) reads and writes the same rows in process — no HTTP, no per-tenant code.
//!
//! [`execute`] answers a connector-template operation key (`order.read`, `delivery.read{by_tracking_ref}`, …)
//! with the canonical [`RawResponse`] shape the template's `field_map` expects, or an [`OpError`] with a clear
//! code (`not_found`, `invalid_input`, `invalid_state`, `upstream_unavailable`). Every query is explicitly scoped
//! to the tenant and env as well as by RLS; other tenants' rows are never reachable.
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::connectors::wire::{OpError, RawResponse};
use crate::tenancy;

pub mod routes;

/// The tenant's one platform-managed instance of the ERP template.
pub const INSTANCE_ID: &str = "platform-erp";
/// The platform template that owns the ERP operations.
pub const TEMPLATE_KEY: &str = "platform_erp";
/// Its active version.
pub const TEMPLATE_VERSION: &str = "1";

pub(crate) fn invalid_input(msg: impl Into<String>) -> OpError {
    OpError::new("invalid_input", msg)
}

pub(crate) fn not_found(what: &str) -> OpError {
    OpError::new("not_found", format!("No {what} found."))
}

pub(crate) fn invalid_state(msg: impl Into<String>) -> OpError {
    OpError::new("invalid_state", msg)
}

fn db_error(e: sqlx::Error) -> OpError {
    tracing::warn!(error = %e, "erp query failed");
    OpError::new("upstream_unavailable", "The ERP store is unavailable.")
}

/// `prod` or `test`; anything else is `invalid_input`.
pub fn check_env(env: &str) -> Result<&'static str, OpError> {
    match env.trim() {
        "prod" => Ok("prod"),
        "test" => Ok("test"),
        _ => Err(invalid_input("env must be prod or test.")),
    }
}

/// A required identifier/text input: a non-blank string (numbers are accepted as text), at most 200 chars.
fn required_id(inputs: &Map<String, Value>, name: &str) -> Result<String, OpError> {
    match inputs.get(name) {
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() {
                return Err(invalid_input(format!("{name} is required.")));
            }
            if s.chars().count() > 200 {
                return Err(invalid_input(format!("{name} is too long.")));
            }
            Ok(s.to_owned())
        }
        Some(Value::Number(n)) => Ok(n.to_string()),
        Some(Value::Null) | None => Err(invalid_input(format!("{name} is required."))),
        Some(_) => Err(invalid_input(format!("{name} must be text."))),
    }
}

/// An optional text input: absent, null or blank is `None`; a string/number is the trimmed text.
fn optional_text(inputs: &Map<String, Value>, name: &str) -> Result<Option<String>, OpError> {
    match inputs.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let s = s.trim();
            Ok((!s.is_empty()).then(|| s.to_owned()))
        }
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(invalid_input(format!("{name} must be text."))),
    }
}

/// A required non-blank text input with a length cap (messages, reasons, etc.).
fn required_text(inputs: &Map<String, Value>, name: &str, max: usize) -> Result<String, OpError> {
    match optional_text(inputs, name)? {
        Some(s) if s.chars().count() > max => Err(invalid_input(format!("{name} is too long."))),
        Some(s) => Ok(s),
        None => Err(invalid_input(format!("{name} is required."))),
    }
}

/// An optional address value: a JSON string or object (the storage CHECK allows both).
fn optional_address(inputs: &Map<String, Value>, name: &str) -> Result<Option<Value>, OpError> {
    match inputs.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(_)) | Some(Value::Object(_)) => Ok(inputs.get(name).cloned()),
        Some(_) => Err(invalid_input(format!("{name} must be text or an object."))),
    }
}

/// The number inside an amount (`{"amount": "429.00", "currency": "EUR"}`, `"429.00"` or `429`).
fn amount_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Object(o) => o.get("amount").and_then(amount_number),
        _ => None,
    }
}

/// The ISO currency of an amount object (`EUR` when none is declared).
fn amount_currency(v: Option<&Value>) -> String {
    v.and_then(Value::as_object)
        .and_then(|o| o.get("currency"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "EUR".to_owned())
}

/// A normalized `{amount, currency}` object for a refund amount (an existing object is kept).
fn normalize_amount(v: &Value, currency: &str) -> Value {
    match v {
        Value::Object(o) if o.contains_key("amount") => {
            let mut o = o.clone();
            o.entry("currency".to_owned())
                .or_insert_with(|| Value::String(currency.to_owned()));
            Value::Object(o)
        }
        Value::String(s) => json!({"amount": s.trim(), "currency": currency}),
        Value::Number(n) => json!({"amount": n.to_string(), "currency": currency}),
        other => json!({"amount": other, "currency": currency}),
    }
}

/// The total of `lines` (`{unit_price|price: {amount,currency}|number, quantity|qty}`), or `None` when any line
/// has no readable price (the caller keeps the stored total then).
fn lines_total(lines: &Value, existing: Option<&Value>) -> Option<Value> {
    let rows = lines.as_array()?;
    let currency = amount_currency(existing);
    let mut total = 0.0_f64;
    for line in rows {
        let o = line.as_object()?;
        let price = o
            .get("unit_price")
            .or_else(|| o.get("price"))
            .or_else(|| o.get("total"))
            .and_then(amount_number)?;
        let qty = o
            .get("quantity")
            .or_else(|| o.get("qty"))
            .and_then(amount_number)
            .unwrap_or(1.0);
        if !price.is_finite() || !qty.is_finite() {
            return None;
        }
        total += price * qty;
    }
    Some(json!({"amount": format!("{total:.2}"), "currency": currency}))
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn iso_in_days(days: i64) -> String {
    (Utc::now() + ChronoDuration::days(days)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

// ---- rows and their JSON shapes --------------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct PartyRow {
    pub id: String,
    pub name: String,
    pub email: String,
    pub phone: String,
    pub postal_address: Option<Value>,
    pub locale: String,
    pub roles: Vec<String>,
    pub extra: Value,
}

impl PartyRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("party_id".into(), json!(self.id));
        out.insert("name".into(), json!(self.name));
        out.insert("email".into(), json!(self.email));
        out.insert("phone".into(), json!(self.phone));
        out.insert(
            "postal_address".into(),
            self.postal_address.clone().unwrap_or(Value::Null),
        );
        out.insert("locale".into(), json!(self.locale));
        out.insert("roles".into(), json!(self.roles));
        Value::Object(out)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct OfferingRow {
    pub id: String,
    pub sku: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub brand: String,
    pub price: Option<Value>,
    pub availability: String,
    pub stock_level: Option<i32>,
    pub warranty_months: Option<i32>,
    pub extra: Value,
}

impl OfferingRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("offering_id".into(), json!(self.id));
        out.insert("sku".into(), json!(self.sku));
        out.insert("name".into(), json!(self.name));
        out.insert("description".into(), json!(self.description));
        out.insert("category".into(), json!(self.category));
        out.insert("brand".into(), json!(self.brand));
        out.insert("price".into(), self.price.clone().unwrap_or(Value::Null));
        out.insert("availability".into(), json!(self.availability));
        out.insert(
            "stock_level".into(),
            json!(self.stock_level.map(i64::from).unwrap_or(0)),
        );
        out.insert(
            "warranty_months".into(),
            self.warranty_months
                .map_or(Value::Null, |m| json!(i64::from(m))),
        );
        Value::Object(out)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct OrderRow {
    pub id: String,
    pub party_id: String,
    pub status: String,
    pub placed_at: String,
    pub delivered_at: Option<String>,
    pub lines: Value,
    pub total: Option<Value>,
    pub delivery_type: String,
    pub payment_method_ref: String,
    pub delivery_address: Option<Value>,
    pub email: String,
    pub postcode: String,
    pub extra: Value,
}

impl OrderRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("order_id".into(), json!(self.id));
        out.insert("party_id".into(), json!(self.party_id));
        out.insert("customer_id".into(), json!(self.party_id));
        out.insert("status".into(), json!(self.status));
        out.insert("placed_at".into(), json!(self.placed_at));
        out.insert(
            "delivered_at".into(),
            self.delivered_at.clone().map_or(Value::Null, Value::String),
        );
        out.insert("lines".into(), self.lines.clone());
        out.insert("total".into(), self.total.clone().unwrap_or(Value::Null));
        out.insert("delivery_type".into(), json!(self.delivery_type));
        out.insert("payment_method_ref".into(), json!(self.payment_method_ref));
        out.insert(
            "delivery_address".into(),
            self.delivery_address.clone().unwrap_or(Value::Null),
        );
        out.insert("email".into(), json!(self.email));
        out.insert("postcode".into(), json!(self.postcode));
        out.insert("customer_email".into(), json!(self.email));
        out.insert("delivery_postcode".into(), json!(self.postcode));
        Value::Object(out)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct DeliveryRow {
    pub id: String,
    pub order_id: String,
    pub status: String,
    pub carrier: String,
    pub tracking_ref: String,
    pub tracking_url: String,
    pub expected_window: Option<Value>,
    pub address: Option<Value>,
    pub events: Value,
    pub delivered_at: Option<String>,
    pub redirected_at: Option<String>,
    pub extra: Value,
}

impl DeliveryRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("delivery_id".into(), json!(self.id));
        out.insert("id".into(), json!(self.id));
        out.insert("order_id".into(), json!(self.order_id));
        out.insert("status".into(), json!(self.status));
        out.insert("carrier".into(), json!(self.carrier));
        out.insert("tracking_ref".into(), json!(self.tracking_ref));
        out.insert("tracking".into(), json!(self.tracking_ref));
        out.insert("tracking_url".into(), json!(self.tracking_url));
        out.insert(
            "expected_window".into(),
            self.expected_window.clone().unwrap_or(Value::Null),
        );
        out.insert(
            "eta".into(),
            self.expected_window.clone().unwrap_or(Value::Null),
        );
        out.insert(
            "address".into(),
            self.address.clone().unwrap_or(Value::Null),
        );
        out.insert("events".into(), self.events.clone());
        out.insert(
            "delivered_at".into(),
            self.delivered_at.clone().map_or(Value::Null, Value::String),
        );
        out.insert(
            "redirected_at".into(),
            self.redirected_at
                .clone()
                .map_or(Value::Null, Value::String),
        );
        Value::Object(out)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct PaymentRow {
    pub id: String,
    pub order_id: String,
    pub party_id: String,
    pub direction: String,
    pub amount: Option<Value>,
    pub method_ref: String,
    pub status: String,
    pub date: String,
    pub expected_at: Option<String>,
    pub refund_reason: String,
    pub refund_of: Option<String>,
    pub email: String,
    pub postcode: String,
    pub extra: Value,
}

impl PaymentRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("payment_id".into(), json!(self.id));
        out.insert("order_id".into(), json!(self.order_id));
        out.insert("party_id".into(), json!(self.party_id));
        out.insert("customer_id".into(), json!(self.party_id));
        out.insert("direction".into(), json!(self.direction));
        out.insert("amount".into(), self.amount.clone().unwrap_or(Value::Null));
        out.insert("method_ref".into(), json!(self.method_ref));
        out.insert("status".into(), json!(self.status));
        out.insert("date".into(), json!(self.date));
        out.insert(
            "expected_at".into(),
            self.expected_at.clone().map_or(Value::Null, Value::String),
        );
        out.insert("refund_reason".into(), json!(self.refund_reason));
        out.insert(
            "refund_of".into(),
            self.refund_of.clone().map_or(Value::Null, Value::String),
        );
        out.insert("email".into(), json!(self.email));
        out.insert("postcode".into(), json!(self.postcode));
        out.insert("customer_email".into(), json!(self.email));
        out.insert("delivery_postcode".into(), json!(self.postcode));
        Value::Object(out)
    }

    /// The fixture shape of `payment.list`: the canonical fields flat at the top level and the same rows nested in
    /// `payments` (so both the flat `demo_retail@7` mapping and a nested reader see the data).
    fn raw_row(&self) -> Value {
        self.to_json()
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct ContractRow {
    pub id: String,
    pub order_id: String,
    pub party_id: String,
    pub contract_type: String,
    pub status: String,
    pub terms_version: String,
    pub accepted_at: String,
    pub url: String,
    pub extra: Value,
}

impl ContractRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("contract_id".into(), json!(self.id));
        out.insert("order_id".into(), json!(self.order_id));
        out.insert("party_id".into(), json!(self.party_id));
        out.insert("contract_type".into(), json!(self.contract_type));
        out.insert("status".into(), json!(self.status));
        out.insert("terms_version".into(), json!(self.terms_version));
        out.insert("accepted_at".into(), json!(self.accepted_at));
        out.insert("url".into(), json!(self.url));
        Value::Object(out)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct DocumentRow {
    pub id: String,
    pub order_id: String,
    pub party_id: String,
    pub kind: String,
    pub issue_date: String,
    pub url: String,
    pub extra: Value,
}

impl DocumentRow {
    pub(crate) fn to_json(&self) -> Value {
        let mut out = extra_object(&self.extra);
        out.insert("document_id".into(), json!(self.id));
        out.insert("order_id".into(), json!(self.order_id));
        out.insert("party_id".into(), json!(self.party_id));
        out.insert("kind".into(), json!(self.kind));
        out.insert("issue_date".into(), json!(self.issue_date));
        out.insert("url".into(), json!(self.url));
        Value::Object(out)
    }
}

fn extra_object(extra: &Value) -> Map<String, Value> {
    extra.as_object().cloned().unwrap_or_default()
}

// ---- SQL row selections -----------------------------------------------------------------------------------------

async fn party_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<PartyRow>, OpError> {
    sqlx::query_as::<_, PartyRow>(concat!(
        "SELECT ",
        "id, name, email, phone, postal_address, locale, roles, extra",
        " FROM erp_party WHERE tenant_id = $1 AND env = $2 AND id = $3"
    ))
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

async fn offering_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<OfferingRow>, OpError> {
    sqlx::query_as::<_, OfferingRow>(concat!(
        "SELECT ",
        "id, sku, name, description, category, brand, price, availability, stock_level, warranty_months, extra",
        " FROM erp_offering WHERE tenant_id = $1 AND env = $2 AND id = $3"
    ))
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

async fn order_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<OrderRow>, OpError> {
    sqlx::query_as::<_, OrderRow>(
        "SELECT id, party_id, status, placed_at, delivered_at, lines, total, delivery_type, \
                payment_method_ref, delivery_address, email, postcode, extra \
           FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

async fn delivery_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<DeliveryRow>, OpError> {
    sqlx::query_as::<_, DeliveryRow>(
        "SELECT id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, address, events, \
                delivered_at, redirected_at, extra \
           FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND id = $3 FOR UPDATE",
    )
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

async fn payment_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<PaymentRow>, OpError> {
    sqlx::query_as::<_, PaymentRow>(
        "SELECT id, order_id, party_id, direction, amount, method_ref, status, date, expected_at, \
                refund_reason, refund_of, email, postcode, extra \
           FROM erp_payment WHERE tenant_id = $1 AND env = $2 AND id = $3 FOR UPDATE",
    )
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

async fn contract_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<ContractRow>, OpError> {
    sqlx::query_as::<_, ContractRow>(
        "SELECT id, order_id, party_id, contract_type, status, terms_version, accepted_at, url, extra \
           FROM erp_contract WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

async fn document_by_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    id: &str,
) -> Result<Option<DocumentRow>, OpError> {
    sqlx::query_as::<_, DocumentRow>(
        "SELECT id, order_id, party_id, kind, issue_date, url, extra \
           FROM erp_document WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)
}

/// Fill a payment's party id/email/postcode from its order and party when the payment row does not carry them.
async fn hydrate_payment(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    p: &mut PaymentRow,
) -> Result<(), OpError> {
    if p.party_id.is_empty() && !p.order_id.is_empty() {
        let party: Option<String> = sqlx::query_scalar(
            "SELECT party_id FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(&p.order_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_error)?
        .flatten();
        if let Some(party) = party {
            p.party_id = party;
        }
    }
    if (p.email.is_empty() || p.postcode.is_empty()) && !p.party_id.is_empty() {
        if let Some(party) = party_by_id(conn, tenant, env, &p.party_id).await? {
            if p.email.is_empty() {
                p.email = party.email;
            }
            if p.postcode.is_empty() {
                p.postcode = party
                    .postal_address
                    .as_ref()
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("postcode"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }
    }
    Ok(())
}

/// Fill an order's email/postcode from its party when the order snapshot has none.
async fn hydrate_order(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    o: &mut OrderRow,
) -> Result<(), OpError> {
    if (o.email.is_empty() || o.postcode.is_empty()) && !o.party_id.is_empty() {
        if let Some(party) = party_by_id(conn, tenant, env, &o.party_id).await? {
            if o.email.is_empty() {
                o.email = party.email;
            }
            if o.postcode.is_empty() {
                o.postcode = party
                    .postal_address
                    .as_ref()
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("postcode"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }
    }
    Ok(())
}

// ---- the operation dispatch ------------------------------------------------------------------------------------

/// Run one platform ERP operation for `tenant` and `env` (`prod` | `test`).
///
/// The operation key is `object.verb` or `object.verb{variant}` (the template's canonical op key); `inputs` are
/// the canonical inputs the runtime passed. Returns the raw response body the template's `field_map` maps.
pub async fn execute(
    db: &PgPool,
    tenant: Uuid,
    env: &str,
    op: &str,
    inputs: &Map<String, Value>,
) -> Result<RawResponse, OpError> {
    let env = check_env(env)?;
    let mut tx = tenancy::begin_scoped(db, tenant).await.map_err(|e| {
        OpError::new(
            "upstream_unavailable",
            format!("The ERP store is unavailable ({}).", e.code()),
        )
    })?;
    let body = dispatch(&mut tx, tenant, env, op, inputs).await?;
    tx.commit()
        .await
        .map_err(|e| db_error(sqlx::Error::from(e)))?;
    Ok(RawResponse {
        status: 200,
        body,
        retry_after_secs: None,
    })
}

async fn dispatch(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    op: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    match op {
        "order.list" => order_list(conn, tenant, env, inputs).await,
        "order.read" => order_read(conn, tenant, env, inputs).await,
        "order.cancel" => order_cancel(conn, tenant, env, inputs).await,
        "order.modify" => order_modify(conn, tenant, env, inputs).await,
        "delivery.read" => delivery_read(conn, tenant, env, inputs).await,
        "delivery.read{by_tracking_ref}" => {
            delivery_read_by_tracking_ref(conn, tenant, env, inputs).await
        }
        "delivery.redirect" | "delivery.redirect{to_pickup_point}" => {
            delivery_redirect(conn, tenant, env, inputs).await
        }
        "delivery.report_problem" => delivery_report_problem(conn, tenant, env, inputs).await,
        "offering.list" => offering_list(conn, tenant, env, inputs).await,
        "offering.read" => offering_read(conn, tenant, env, inputs).await,
        "party.list" => party_list(conn, tenant, env, inputs).await,
        "party.read" => party_read(conn, tenant, env, inputs).await,
        "payment.list" => payment_list(conn, tenant, env, inputs).await,
        "payment.refund" => payment_refund(conn, tenant, env, inputs).await,
        "contract.read" => contract_read(conn, tenant, env, inputs).await,
        "contract.read{tc}" => contract_read_tc(conn, tenant, env, inputs).await,
        "document.read" => document_read(conn, tenant, env, inputs).await,
        "document.read{invoice}" => document_read_invoice(conn, tenant, env, inputs).await,
        other => Err(OpError::new(
            "connector_misconfigured",
            format!("The platform ERP does not implement {other}."),
        )),
    }
}

// ---- orders ----------------------------------------------------------------------------------------------------

async fn order_list(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let party_id = required_id(inputs, "party_id")?;
    let rows = sqlx::query_as::<_, OrderRow>(
        "SELECT id, party_id, status, placed_at, delivered_at, lines, total, delivery_type, \
                payment_method_ref, delivery_address, email, postcode, extra \
           FROM erp_order WHERE tenant_id = $1 AND env = $2 AND party_id = $3 \
          ORDER BY placed_at DESC, id DESC",
    )
    .bind(tenant)
    .bind(env)
    .bind(&party_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_error)?;
    let orders: Vec<Value> = rows
        .iter()
        .map(|o| {
            let mut v = json!({
                "order_id": o.id,
                "status": o.status,
                "placed_at": o.placed_at,
                "total": o.total.clone().unwrap_or(Value::Null),
                "items": o.lines.clone(),
            });
            if let Some(obj) = v.as_object_mut() {
                for (k, x) in extra_object(&o.extra) {
                    obj.entry(k).or_insert(x);
                }
            }
            v
        })
        .collect();
    Ok(json!({"orders": orders}))
}

async fn order_read(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let order_id = required_id(inputs, "order_id")?;
    let mut row = order_by_id(conn, tenant, env, &order_id)
        .await?
        .ok_or_else(|| not_found("order"))?;
    hydrate_order(conn, tenant, env, &mut row).await?;
    Ok(row.to_json())
}

async fn order_cancel(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let order_id = required_id(inputs, "order_id")?;
    let _reason = optional_text(inputs, "reason")?;
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3 FOR UPDATE",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?;
    let previous_status = status.ok_or_else(|| not_found("order"))?;
    if matches!(
        previous_status.as_str(),
        "cancelled" | "canceled" | "returned" | "delivered" | "completed" | "refunded"
    ) {
        return Err(invalid_state(format!(
            "This order cannot be cancelled in status {previous_status}."
        )));
    }
    let refund_expected: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM erp_payment \
          WHERE tenant_id = $1 AND env = $2 AND order_id = $3 AND direction = 'charge' \
            AND status IN ('captured', 'succeeded', 'settled', 'refunded'))",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "UPDATE erp_order SET status = 'cancelled', updated_at = now() \
          WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(json!({
        "order_id": order_id,
        "previous_status": previous_status,
        "status": "cancelled",
        "refund_expected": refund_expected,
    }))
}

async fn order_modify(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let order_id = required_id(inputs, "order_id")?;
    let mut row = order_by_id(conn, tenant, env, &order_id)
        .await?
        .ok_or_else(|| not_found("order"))?;
    if matches!(
        row.status.as_str(),
        "cancelled" | "canceled" | "returned" | "delivered" | "completed" | "refunded"
    ) {
        return Err(invalid_state(format!(
            "This order cannot be modified in status {}.",
            row.status
        )));
    }
    let mut lines = row.lines.clone();
    let lines_given = inputs.get("lines").is_some_and(|v| !v.is_null());
    if lines_given {
        let v = inputs.get("lines").cloned().unwrap_or(Value::Null);
        if !v.is_array() {
            return Err(invalid_input("lines must be an array."));
        }
        lines = v;
    }
    let address_given = inputs.get("delivery_address").is_some_and(|v| !v.is_null());
    let delivery_address = optional_address(inputs, "delivery_address")?;
    let total = if lines_given {
        lines_total(&lines, row.total.as_ref()).or(row.total.clone())
    } else {
        row.total.clone()
    };
    sqlx::query(
        "UPDATE erp_order \
            SET lines = $4, total = $5, delivery_address = CASE WHEN $6 THEN $7::jsonb ELSE delivery_address END, \
                updated_at = now() \
          WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .bind(&lines)
    .bind(&total)
    .bind(address_given)
    .bind(&delivery_address)
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    row.lines = lines;
    row.total = total;
    if address_given {
        row.delivery_address = delivery_address;
    }
    Ok(json!({
        "order_id": row.id,
        "status": row.status,
        "lines": row.lines,
        "total": row.total.unwrap_or(Value::Null),
        "delivery_address": row.delivery_address.unwrap_or(Value::Null),
    }))
}

// ---- deliveries ------------------------------------------------------------------------------------------------

fn delivery_response(row: &DeliveryRow) -> Value {
    let item = row.to_json();
    json!({"items": [item]})
}

async fn delivery_read(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let order_id = required_id(inputs, "order_id")?;
    let row = sqlx::query_as::<_, DeliveryRow>(
        "SELECT id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, address, events, \
                delivered_at, redirected_at, extra \
           FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND order_id = $3 \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?
    .ok_or_else(|| not_found("delivery"))?;
    Ok(delivery_response(&row))
}

async fn delivery_read_by_tracking_ref(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let tracking_ref = required_id(inputs, "tracking_ref")?;
    let row = sqlx::query_as::<_, DeliveryRow>(
        "SELECT id, order_id, status, carrier, tracking_ref, tracking_url, expected_window, address, events, \
                delivered_at, redirected_at, extra \
           FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND tracking_ref = $3 \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(env)
    .bind(&tracking_ref)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?
    .ok_or_else(|| not_found("delivery"))?;
    Ok(delivery_response(&row))
}

async fn delivery_redirect(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let delivery_id = required_id(inputs, "delivery_id")?;
    let address = optional_address(inputs, "address")?
        .ok_or_else(|| invalid_input("address is required."))?;
    let mut row = delivery_by_id(conn, tenant, env, &delivery_id)
        .await?
        .ok_or_else(|| not_found("delivery"))?;
    if matches!(
        row.status.as_str(),
        "delivered" | "cancelled" | "canceled" | "returned" | "completed"
    ) {
        return Err(invalid_state(format!(
            "This parcel cannot be redirected in status {}.",
            row.status
        )));
    }
    let now = now_iso();
    sqlx::query(
        "UPDATE erp_delivery SET address = $4::jsonb, redirected_at = $5, updated_at = now() \
          WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(&delivery_id)
    .bind(&address)
    .bind(&now)
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    row.address = Some(address);
    row.redirected_at = Some(now);
    Ok(json!({
        "delivery_id": row.id,
        "id": row.id,
        "order_id": row.order_id,
        "status": row.status,
        "address": row.address.unwrap_or(Value::Null),
    }))
}

async fn delivery_report_problem(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let delivery_id_in = optional_text(inputs, "delivery_id")?;
    let order_id_in = optional_text(inputs, "order_id")?;
    if delivery_id_in.is_none() && order_id_in.is_none() {
        return Err(invalid_input("delivery_id or order_id is required."));
    }
    let problem = required_text(inputs, "problem", 4000)?;
    let photo_ref = optional_text(inputs, "photo_ref")?.unwrap_or_default();
    let (delivery_id, order_id) = if let Some(did) = delivery_id_in {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT id, order_id FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(env)
        .bind(&did)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_error)?;
        let (id, order_id) = row.ok_or_else(|| not_found("delivery"))?;
        (id, order_id)
    } else {
        let order_id = order_id_in.unwrap_or_default();
        let order_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3)",
        )
        .bind(tenant)
        .bind(env)
        .bind(&order_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(db_error)?;
        let delivery: Option<String> = sqlx::query_scalar(
            "SELECT id FROM erp_delivery WHERE tenant_id = $1 AND env = $2 AND order_id = $3 \
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(tenant)
        .bind(env)
        .bind(&order_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_error)?;
        if delivery.is_none() && !order_exists {
            return Err(not_found("delivery or order"));
        }
        (delivery.unwrap_or_default(), order_id)
    };
    let next: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(CASE WHEN id ~ '[0-9]+$' THEN substring(id FROM '[0-9]+$')::int END), 0) + 1 \
           FROM erp_delivery_problem WHERE tenant_id = $1 AND env = $2 AND id LIKE 'PRB-%'",
    )
    .bind(tenant)
    .bind(env)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_error)?;
    let id = format!("PRB-{next:04}");
    sqlx::query(
        "INSERT INTO erp_delivery_problem \
            (tenant_id, env, id, delivery_id, order_id, problem, photo_ref, status) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'reported')",
    )
    .bind(tenant)
    .bind(env)
    .bind(&id)
    .bind(&delivery_id)
    .bind(&order_id)
    .bind(&problem)
    .bind(&photo_ref)
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(json!({
        "id": id,
        "case_id": id,
        "status": "reported",
        "order_id": order_id,
        "delivery_id": delivery_id,
        "problem": problem,
        "photo_ref": photo_ref,
    }))
}

// ---- catalogue (offerings) -------------------------------------------------------------------------------------

async fn offering_list(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let query = optional_text(inputs, "query")?;
    let category = optional_text(inputs, "category")?;
    let rows = sqlx::query_as::<_, OfferingRow>(
        "SELECT id, sku, name, description, category, brand, price, availability, stock_level, warranty_months, extra \
           FROM erp_offering WHERE tenant_id = $1 AND env = $2 \
            AND ($3::text IS NULL OR lower(category) = lower($3)) \
            AND ($4::text IS NULL OR position(lower($4) IN lower(name || ' ' || description || ' ' || sku || ' ' || id || ' ' || category || ' ' || brand)) > 0) \
          ORDER BY id",
    )
    .bind(tenant)
    .bind(env)
    .bind(category.as_deref())
    .bind(query.as_deref())
    .fetch_all(&mut *conn)
    .await
    .map_err(db_error)?;
    let offerings: Vec<Value> = rows.iter().map(OfferingRow::to_json).collect();
    Ok(json!({"offerings": offerings}))
}

async fn offering_read(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let offering_id = required_id(inputs, "offering_id")?;
    let row = offering_by_id(conn, tenant, env, &offering_id)
        .await?
        .ok_or_else(|| not_found("offering"))?;
    Ok(row.to_json())
}

// ---- parties ---------------------------------------------------------------------------------------------------

async fn party_list(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let email = optional_text(inputs, "email")?;
    let phone = optional_text(inputs, "phone")?;
    let order_id = optional_text(inputs, "order_id")?;
    let order_party = match order_id.as_deref() {
        Some(oid) => {
            let party: Option<String> = sqlx::query_scalar(
                "SELECT party_id FROM erp_order WHERE tenant_id = $1 AND env = $2 AND id = $3",
            )
            .bind(tenant)
            .bind(env)
            .bind(oid)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_error)?
            .flatten()
            .filter(|p| !p.is_empty());
            match party {
                Some(p) => Some(p),
                None => return Ok(json!({"customers": []})),
            }
        }
        None => None,
    };
    let rows = sqlx::query_as::<_, PartyRow>(
        "SELECT id, name, email, phone, postal_address, locale, roles, extra \
           FROM erp_party WHERE tenant_id = $1 AND env = $2 \
            AND ($3::text IS NULL OR lower(email) = lower($3)) \
            AND ($4::text IS NULL OR phone = $4) \
            AND ($5::text IS NULL OR id = $5) \
          ORDER BY id",
    )
    .bind(tenant)
    .bind(env)
    .bind(email.as_deref())
    .bind(phone.as_deref())
    .bind(order_party.as_deref())
    .fetch_all(&mut *conn)
    .await
    .map_err(db_error)?;
    let customers: Vec<Value> = rows.iter().map(PartyRow::to_json).collect();
    Ok(json!({"customers": customers}))
}

async fn party_read(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let party_id = required_id(inputs, "party_id")?;
    let row = party_by_id(conn, tenant, env, &party_id)
        .await?
        .ok_or_else(|| not_found("party"))?;
    Ok(row.to_json())
}

// ---- payments --------------------------------------------------------------------------------------------------

async fn active_payments(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    payment_id: Option<&str>,
    order_id: Option<&str>,
    party_id: Option<&str>,
) -> Result<Vec<PaymentRow>, OpError> {
    let rows = sqlx::query_as::<_, PaymentRow>(
        "SELECT id, order_id, party_id, direction, amount, method_ref, status, date, expected_at, \
                refund_reason, refund_of, email, postcode, extra \
           FROM erp_payment WHERE tenant_id = $1 AND env = $2 \
            AND ($3::text IS NULL OR id = $3 OR refund_of = $3) \
            AND ($4::text IS NULL OR order_id = $4) \
            AND ($5::text IS NULL OR party_id = $5) \
          ORDER BY date DESC, created_at DESC, id DESC",
    )
    .bind(tenant)
    .bind(env)
    .bind(payment_id)
    .bind(order_id)
    .bind(party_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_error)?;
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        hydrate_payment(conn, tenant, env, &mut row).await?;
        out.push(row);
    }
    Ok(out)
}

async fn payment_list(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let payment_id = optional_text(inputs, "payment_id")?;
    let order_id = optional_text(inputs, "order_id")?;
    let party_id = optional_text(inputs, "party_id")?;
    let rows = active_payments(
        conn,
        tenant,
        env,
        payment_id.as_deref(),
        order_id.as_deref(),
        party_id.as_deref(),
    )
    .await?;
    let payments: Vec<Value> = rows.iter().map(PaymentRow::raw_row).collect();
    let mut body = Map::new();
    if let Some(first) = rows.first() {
        // Flat canonical fields (the `demo_retail@7` mapping) answer the newest/refund row; `payments` carries
        // every row for nested readers.
        if let Some(obj) = first.raw_row().as_object() {
            for (k, v) in obj {
                body.insert(k.clone(), v.clone());
            }
        }
    }
    body.insert("payments".into(), Value::Array(payments));
    Ok(Value::Object(body))
}

async fn payment_refund(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let payment_id = required_id(inputs, "payment_id")?;
    let mut original = payment_by_id(conn, tenant, env, &payment_id)
        .await?
        .ok_or_else(|| not_found("payment"))?;
    if original.direction != "charge" {
        return Err(invalid_state("Only a charge can be refunded."));
    }
    if !matches!(
        original.status.as_str(),
        "captured" | "succeeded" | "settled"
    ) {
        return Err(invalid_state(format!(
            "This payment cannot be refunded in status {}.",
            original.status
        )));
    }
    let currency = amount_currency(original.amount.as_ref());
    let refund_amount = match inputs.get("amount").filter(|v| !v.is_null()) {
        Some(v) => {
            let n = amount_number(v).ok_or_else(|| invalid_input("amount must be a number."))?;
            if !n.is_finite() || n <= 0.0 {
                return Err(invalid_input("amount must be positive."));
            }
            if let Some(orig) = original.amount.as_ref().and_then(amount_number)
                && n > orig + 1e-9
            {
                return Err(invalid_input("amount exceeds the payment amount."));
            }
            normalize_amount(v, &currency)
        }
        None => {
            let orig = original
                .amount
                .clone()
                .ok_or_else(|| invalid_input("amount is required."))?;
            normalize_amount(&orig, &currency)
        }
    };
    let refund_reason = optional_text(inputs, "refund_reason")?.unwrap_or_default();
    let next: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(CASE WHEN id ~ '[0-9]+$' THEN substring(id FROM '[0-9]+$')::int END), 0) + 1 \
           FROM erp_payment WHERE tenant_id = $1 AND env = $2 AND id LIKE 'REF-%'",
    )
    .bind(tenant)
    .bind(env)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_error)?;
    let refund_id = format!("REF-{next:04}");
    let date = now_iso();
    let expected_at = iso_in_days(3);
    hydrate_payment(conn, tenant, env, &mut original).await?;
    sqlx::query(
        "UPDATE erp_payment SET status = 'refunded', updated_at = now() \
          WHERE tenant_id = $1 AND env = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(env)
    .bind(&payment_id)
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "INSERT INTO erp_payment \
            (tenant_id, env, id, order_id, party_id, direction, amount, method_ref, status, date, expected_at, \
             refund_reason, refund_of, email, postcode) \
         VALUES ($1, $2, $3, $4, $5, 'refund', $6, $7, 'pending', $8, $9, $10, $11, $12, $13)",
    )
    .bind(tenant)
    .bind(env)
    .bind(&refund_id)
    .bind(&original.order_id)
    .bind(&original.party_id)
    .bind(&refund_amount)
    .bind(&original.method_ref)
    .bind(&date)
    .bind(&expected_at)
    .bind(&refund_reason)
    .bind(&payment_id)
    .bind(&original.email)
    .bind(&original.postcode)
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(json!({
        "payment_id": refund_id,
        "id": refund_id,
        "order_id": original.order_id,
        "direction": "refund",
        "status": "pending",
        "amount": refund_amount,
        "expected_at": expected_at,
        "refund_of": payment_id,
    }))
}

// ---- contracts and documents -----------------------------------------------------------------------------------

async fn contract_read(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let contract_id = required_id(inputs, "contract_id")?;
    let row = contract_by_id(conn, tenant, env, &contract_id)
        .await?
        .ok_or_else(|| not_found("contract"))?;
    Ok(row.to_json())
}

async fn contract_read_tc(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let order_id = required_id(inputs, "order_id")?;
    let row = sqlx::query_as::<_, ContractRow>(
        "SELECT id, order_id, party_id, contract_type, status, terms_version, accepted_at, url, extra \
           FROM erp_contract WHERE tenant_id = $1 AND env = $2 AND order_id = $3 \
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?
    .ok_or_else(|| not_found("contract"))?;
    Ok(row.to_json())
}

async fn document_read(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let document_id = required_id(inputs, "document_id")?;
    let row = document_by_id(conn, tenant, env, &document_id)
        .await?
        .ok_or_else(|| not_found("document"))?;
    Ok(row.to_json())
}

async fn document_read_invoice(
    conn: &mut PgConnection,
    tenant: Uuid,
    env: &str,
    inputs: &Map<String, Value>,
) -> Result<Value, OpError> {
    let order_id = required_id(inputs, "order_id")?;
    let row = sqlx::query_as::<_, DocumentRow>(
        "SELECT id, order_id, party_id, kind, issue_date, url, extra \
           FROM erp_document WHERE tenant_id = $1 AND env = $2 AND order_id = $3 AND kind = 'invoice' \
          ORDER BY issue_date DESC, id DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(env)
    .bind(&order_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_error)?
    .ok_or_else(|| not_found("invoice"))?;
    Ok(row.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn env_is_prod_or_test() {
        assert_eq!(check_env("prod").unwrap(), "prod");
        assert_eq!(check_env(" test ").unwrap(), "test");
        assert_eq!(check_env("all").unwrap_err().code, "invalid_input");
        assert_eq!(check_env("").unwrap_err().code, "invalid_input");
    }

    #[test]
    fn required_and_optional_inputs_validate() {
        let i = map(json!({"order_id": " ORD-1 ", "reason": " late ", "n": 42, "blank": "  "}));
        assert_eq!(required_id(&i, "order_id").unwrap(), "ORD-1");
        assert_eq!(required_id(&i, "n").unwrap(), "42");
        assert_eq!(
            optional_text(&i, "reason").unwrap().as_deref(),
            Some("late")
        );
        assert_eq!(optional_text(&i, "blank").unwrap(), None);
        assert_eq!(optional_text(&i, "missing").unwrap(), None);
        assert_eq!(
            required_id(&i, "missing").unwrap_err().code,
            "invalid_input"
        );
        assert_eq!(
            required_id(&map(json!({"order_id": ["x"]})), "order_id")
                .unwrap_err()
                .code,
            "invalid_input"
        );
        assert_eq!(
            required_text(&map(json!({"problem": " "})), "problem", 100)
                .unwrap_err()
                .code,
            "invalid_input"
        );
    }

    #[test]
    fn address_accepts_text_or_object_only() {
        assert!(
            optional_address(&map(json!({"address": "14 Brook St"})), "address")
                .unwrap()
                .is_some()
        );
        assert!(
            optional_address(
                &map(json!({"address": {"line1": "14 Brook St"}})),
                "address"
            )
            .unwrap()
            .is_some()
        );
        assert!(optional_address(&map(json!({"address": 12})), "address").is_err());
    }

    #[test]
    fn amounts_and_totals_behave() {
        let amt = json!({"amount": "429.00", "currency": "EUR"});
        assert_eq!(amount_number(&amt), Some(429.0));
        assert_eq!(amount_currency(Some(&amt)), "EUR");
        assert_eq!(amount_number(&json!("19.99")), Some(19.99));
        assert_eq!(amount_number(&json!(7)), Some(7.0));
        assert_eq!(amount_currency(None), "EUR");
        assert_eq!(
            normalize_amount(&json!("10.00"), "GBP"),
            json!({"amount": "10.00", "currency": "GBP"})
        );
        let lines = json!([
            {"name": "Rug", "quantity": 2, "unit_price": {"amount": "10.50", "currency": "EUR"}},
            {"name": "Mug", "qty": 1, "price": "4.00"}
        ]);
        assert_eq!(
            lines_total(&lines, Some(&amt)),
            Some(json!({"amount": "25.00", "currency": "EUR"}))
        );
        assert_eq!(lines_total(&json!([{"name": "x"}]), Some(&amt)), None);
    }

    #[test]
    fn row_shapes_carry_the_canonical_fields() {
        let p = PartyRow {
            id: "C-1".into(),
            name: "Ada".into(),
            email: "ada@example.test".into(),
            phone: "".into(),
            postal_address: Some(json!({"postcode": "W1K 4HR"})),
            locale: "en".into(),
            roles: vec!["customer".into()],
            extra: json!({"tier": "gold"}),
        }
        .to_json();
        assert_eq!(p["party_id"], "C-1");
        assert_eq!(p["roles"], json!(["customer"]));
        assert_eq!(p["tier"], "gold");

        let o = OrderRow {
            id: "ORD-1".into(),
            party_id: "C-1".into(),
            status: "delivered".into(),
            placed_at: "2026-10-02T09:14:00Z".into(),
            delivered_at: Some("2026-10-07T13:40:00Z".into()),
            lines: json!([]),
            total: Some(json!({"amount": "1.00", "currency": "EUR"})),
            delivery_type: "delivery".into(),
            payment_method_ref: "Visa".into(),
            delivery_address: None,
            email: "ada@example.test".into(),
            postcode: "W1K 4HR".into(),
            extra: json!({}),
        }
        .to_json();
        for f in [
            "order_id",
            "status",
            "lines",
            "total",
            "delivery_type",
            "payment_method_ref",
            "party_id",
            "email",
            "postcode",
            "placed_at",
            "delivered_at",
        ] {
            assert!(o.get(f).is_some(), "{f} in order shape: {o}");
        }

        let d = DeliveryRow {
            id: "SHP-1".into(),
            order_id: "ORD-1".into(),
            status: "delayed".into(),
            carrier: "PostNL".into(),
            tracking_ref: "3S-1".into(),
            tracking_url: "".into(),
            expected_window: Some(json!("2026-10-20T17:00:00Z")),
            address: Some(json!("14 Brook Street")),
            events: json!([{"at": "2026-10-17T08:10:00Z", "description": "received"}]),
            delivered_at: None,
            redirected_at: None,
            extra: json!({}),
        }
        .to_json();
        assert_eq!(d["tracking"], "3S-1");
        assert_eq!(d["eta"], "2026-10-20T17:00:00Z");
        assert_eq!(d["address"], "14 Brook Street");
    }
}

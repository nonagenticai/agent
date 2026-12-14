//! UCP checkout (shopping/checkout, REST binding) for the free ebook — port of chat-bridge
//! `src/ucp/checkout.ts` adapted to the `agent` service.
//!
//! A checkout holds ONE line item, quantity 1, naming one edition (`common-practice-epub-<lang>`),
//! and needs `buyer.email`. Anything else is answered with the checkout in status `incomplete` and
//! a message saying why, never by silently changing what the platform asked for.
//!
//! Complete Checkout creates the order: atomically it claims the checkout
//! (`complete_in_progress`), inserts exactly ONE row into `ucp_orders` (unique per checkout) and
//! marks the checkout `completed` with the order id/label/permalink. A second Complete is 409
//! `checkout_completed` and writes no row; an idempotent replay returns the stored answer and
//! writes nothing at all. (chat-bridge filed the same request with book-fulfillment and escalated
//! to Telegram; those integrations do not exist in this service, so the order row is the record
//! and the response says plainly that no email has been sent.)
//!
//! PAYMENT — every total here is 0, payment_handlers is empty: Complete accepts `{}`, an absent
//! `payment`, or a payment carrying instruments (ignored, and the response says so). No credential
//! is ever stored or forwarded.

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use super::UcpConfig;
use super::catalog::{CURRENCY, EBOOK_LANGS, ebook_language_name, item_title, variant_id};
use super::profile::PlatformProfile;
use crate::site_channel::{RATE_WINDOW_SECONDS, random_id};
use crate::state::AppState;
use crate::tap::{TapOutcome, TapResult, earns_rate_tier};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LineIn {
    pub id: String,
    pub item_id: String,
    pub quantity: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Buyer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
}

impl Buyer {
    pub fn email(&self) -> Option<&str> {
        self.email.as_deref()
    }
}

/// The request context after negotiation and the signature check.
#[derive(Clone)]
pub struct Ctx {
    pub ip_hash: String,
    pub raw_ip: String,
    pub user_agent: Option<String>,
    pub cf_country: Option<String>,
    pub headers: HeaderMap,
    pub profile: PlatformProfile,
    pub capabilities: Map<String, Value>,
    pub tap: TapResult,
}

/// An operation outcome. `retryable`: a transient answer that tells the platform to retry soon —
/// never stored against an `Idempotency-Key`, like a 429 or a 5xx.
#[derive(Clone, Debug)]
pub struct UcpResult {
    pub status: u16,
    pub body: Value,
    pub headers: Vec<(String, String)>,
    pub retryable: bool,
}

impl UcpResult {
    pub fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            headers: Vec::new(),
            retryable: false,
        }
    }

    pub fn with_header(mut self, name: &str, value: String) -> Self {
        self.headers.push((name.to_string(), value));
        self
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }
}

#[derive(Clone, Debug)]
pub struct CheckoutRow {
    pub id: String,
    pub ip_hash: String,
    pub agent_profile: String,
    pub client_label: String,
    pub line_items: Vec<LineIn>,
    pub buyer: Option<Buyer>,
    pub buyer_email: Option<String>,
    pub status: String,
    pub messages: Option<Vec<Value>>,
    pub order_id: Option<String>,
    pub order_label: Option<String>,
    pub order_permalink: Option<String>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct BadRequest(pub String);

const MAX_LINES: usize = 10;

impl BadRequest {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

fn bad_request_result(msg: impl Into<String>) -> UcpResult {
    let content: String = msg.into();
    UcpResult::new(400, json!({"code": "invalid_request", "content": content}))
}

fn continue_url(cfg: &UcpConfig) -> String {
    format!("{}/book/request", cfg.site_public_url)
}

fn site(cfg: &UcpConfig) -> &str {
    &cfg.site_public_url
}

/// The variant ids that can be checked out right now (the operator's published list), for messages.
fn available_ids(cfg: &UcpConfig) -> String {
    cfg.available_langs
        .iter()
        .map(|l| variant_id(l))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Which editions the operator publishes. There is no live book-fulfillment readiness feed in this
/// service yet; `UCP_AVAILABLE_LANGS` (default: all eight) is the explicit published list.
pub fn is_edition_ready(cfg: &UcpConfig, lang: &str) -> bool {
    cfg.available_langs.iter().any(|l| l == lang)
}

fn line_lang(item_id: &str) -> Option<&'static str> {
    EBOOK_LANGS
        .iter()
        .copied()
        .find(|l| variant_id(l) == item_id)
}

fn valid_email(raw: &str) -> bool {
    let forbidden = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '@' | '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';' | ':'
            )
    };
    let mut parts = raw.split('@');
    let Some(local) = parts.next() else {
        return false;
    };
    let Some(domain) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if local.chars().any(forbidden) || domain.chars().any(forbidden) {
        return false;
    }
    let Some((before, after)) = domain.rsplit_once('.') else {
        return false;
    };
    !before.is_empty() && !after.is_empty()
}

// ── Request parsing ─────────────────────────────────────────────────────────────────────────────

fn parse_lines(body: &Map<String, Value>, keep_ids: bool) -> Result<Vec<LineIn>, BadRequest> {
    let raw = body.get("line_items");
    let Some(array) = raw.and_then(Value::as_array) else {
        return Err(BadRequest::new(
            "line_items is required: one line item naming an edition",
        ));
    };
    if array.is_empty() {
        return Err(BadRequest::new(
            "line_items is required: one line item naming an edition",
        ));
    }
    if array.len() > MAX_LINES {
        return Err(BadRequest::new(format!("at most {MAX_LINES} line_items")));
    }
    let mut out = Vec::with_capacity(array.len());
    for (i, l) in array.iter().enumerate() {
        let Some(li) = l.as_object() else {
            return Err(BadRequest::new(format!(
                "line_items[{i}].item.id is required"
            )));
        };
        let item_id = li
            .get("item")
            .and_then(Value::as_object)
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.chars().count() <= 200);
        let Some(item_id) = item_id else {
            return Err(BadRequest::new(format!(
                "line_items[{i}].item.id is required"
            )));
        };
        let quantity = li
            .get("quantity")
            .and_then(Value::as_i64)
            .filter(|q| *q >= 1);
        let Some(quantity) = quantity else {
            return Err(BadRequest::new(format!(
                "line_items[{i}].quantity must be an integer >= 1"
            )));
        };
        let keep = if keep_ids {
            li.get("id").and_then(Value::as_str).filter(|id| {
                !id.is_empty()
                    && id.len() <= 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            })
        } else {
            None
        };
        let id = match keep {
            Some(id) => id.to_string(),
            None => format!("li_{}", i + 1),
        };
        out.push(LineIn {
            id,
            item_id: item_id.to_string(),
            quantity,
        });
    }
    Ok(out)
}

fn parse_buyer(body: &Map<String, Value>) -> Result<Option<Buyer>, BadRequest> {
    let Some(b) = body.get("buyer") else {
        return Ok(None);
    };
    if b.is_null() {
        return Ok(None);
    }
    let Some(obj) = b.as_object() else {
        return Err(BadRequest::new("buyer must be an object"));
    };
    let field = |key: &str| -> Option<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(254).collect())
    };
    Ok(Some(Buyer {
        first_name: field("first_name"),
        last_name: field("last_name"),
        email: field("email"),
        phone_number: field("phone_number"),
    }))
}

fn unavailable_msg(cfg: &UcpConfig, lang: &str, i: usize) -> Value {
    json!({
        "type": "error",
        "code": "item_unavailable",
        "severity": "recoverable",
        "path": format!("$.line_items[{i}].item.id"),
        "content": format!(
            "The {} edition is planned and not published yet, so it cannot be checked out. Available now: {}. For another edition, use {}.",
            ebook_language_name(lang),
            available_ids(cfg),
            continue_url(cfg),
        ),
    })
}

fn evaluate(cfg: &UcpConfig, lines: &[LineIn], buyer: Option<&Buyer>) -> Vec<Value> {
    let mut errs = Vec::new();
    if lines.len() > 1 {
        errs.push(json!({
            "type": "error",
            "code": "one_edition_per_checkout",
            "severity": "recoverable",
            "path": "$.line_items",
            "content": "One edition per checkout: each edition is its own order, because this service records one order per request. Keep one line item, and start another checkout for another edition.",
        }));
    }
    for (i, l) in lines.iter().enumerate() {
        match line_lang(&l.item_id) {
            None => errs.push(json!({
                "type": "error",
                "code": "not_found",
                "severity": "recoverable",
                "path": format!("$.line_items[{i}].item.id"),
                "content": format!(
                    "Item not found: {}. Available now: {}.",
                    l.item_id.chars().take(80).collect::<String>(),
                    available_ids(cfg),
                ),
            })),
            Some(lang) if !is_edition_ready(cfg, lang) => errs.push(unavailable_msg(cfg, lang, i)),
            Some(_) => {}
        }
        if l.quantity != 1 {
            errs.push(json!({
                "type": "error",
                "code": "quantity_not_allowed",
                "severity": "recoverable",
                "path": format!("$.line_items[{i}].quantity"),
                "content": "Quantity must be 1: this service records one order per request.",
            }));
        }
    }
    match buyer.and_then(Buyer::email) {
        None => errs.push(json!({
            "type": "error",
            "code": "missing",
            "severity": "recoverable",
            "path": "$.buyer.email",
            "content": "buyer.email is required: the free order is recorded for this address.",
        })),
        Some(email) if email.chars().count() > 254 || !valid_email(email) => errs.push(json!({
            "type": "error",
            "code": "invalid_email",
            "severity": "recoverable",
            "path": "$.buyer.email",
            "content": "buyer.email is not a valid email address.",
        })),
        Some(_) => {}
    }
    errs
}

// ── Rendering ───────────────────────────────────────────────────────────────────────────────────

fn zero_totals() -> Value {
    json!([
        {"type": "subtotal", "display_text": "Subtotal", "amount": 0},
        {"type": "total", "display_text": "Total", "amount": 0},
    ])
}

fn effective_status(row: &CheckoutRow) -> &str {
    if row.status != "completed" && row.status != "canceled" && row.expires_at < Utc::now() {
        "canceled"
    } else {
        &row.status
    }
}

pub fn ucp_meta(cfg: &UcpConfig, capabilities: &Map<String, Value>) -> Value {
    json!({
        "version": cfg.version,
        "status": "success",
        "capabilities": capabilities,
        "payment_handlers": {},
    })
}

pub fn error_response(
    cfg: &UcpConfig,
    code: &str,
    content: &str,
    severity: &str,
    with_continue: bool,
) -> Value {
    let mut body = json!({
        "ucp": {"version": cfg.version, "status": "error"},
        "messages": [{"type": "error", "code": code, "content": content, "severity": severity}],
    });
    if with_continue {
        body["continue_url"] = json!(continue_url(cfg));
    }
    body
}

fn render(
    cfg: &UcpConfig,
    row: &CheckoutRow,
    capabilities: &Map<String, Value>,
    extra: &[Value],
) -> Value {
    let status = effective_status(row);
    let terminal = status == "completed" || status == "canceled";
    let live = !terminal && status != "complete_in_progress";
    let mut messages: Vec<Value> = Vec::new();
    if live {
        messages.extend(evaluate(cfg, &row.line_items, row.buyer.as_ref()));
    }
    if let Some(extra_messages) = &row.messages {
        messages.extend(extra_messages.iter().cloned());
    }
    messages.extend(extra.iter().cloned());
    if live {
        let email = row
            .buyer
            .as_ref()
            .and_then(Buyer::email)
            .unwrap_or("buyer.email");
        messages.push(json!({
            "type": "info",
            "code": "what_you_get",
            "content": format!(
                "Free, no payment is taken. Completing this checkout records the order for {email}. This service has no ebook-delivery integration yet, so it does not send a download email; the order row is the record."
            ),
        }));
    }
    let line_items: Vec<Value> = row
        .line_items
        .iter()
        .map(|l| {
            let title = line_lang(&l.item_id)
                .map(item_title)
                .unwrap_or_else(|| "Not in the catalogue".to_string());
            json!({
                "id": l.id,
                "item": {"id": l.item_id, "title": title, "price": 0},
                "quantity": l.quantity,
                "totals": zero_totals(),
            })
        })
        .collect();
    let mut body = json!({
        "ucp": ucp_meta(cfg, capabilities),
        "id": row.id,
        "status": status,
        "currency": CURRENCY,
        "line_items": line_items,
        "totals": zero_totals(),
        "links": [
            {"type": "book_request", "url": continue_url(cfg), "title": "Free ebook order: what this service records"},
            {"type": "privacy_policy", "url": format!("{}/privacy", site(cfg)), "title": "Privacy"},
            {"type": "terms_of_service", "url": format!("{}/terms", site(cfg)), "title": "Terms"},
        ],
        "messages": messages,
        "expires_at": crate::conversations::iso(row.expires_at),
        "payment": {"instruments": []},
    });
    if let Some(buyer) = &row.buyer {
        body["buyer"] = serde_json::to_value(buyer).unwrap_or_else(|_| json!({}));
    }
    if !terminal {
        body["continue_url"] = json!(continue_url(cfg));
    }
    if status == "completed"
        && let Some(order_id) = &row.order_id
    {
        body["order"] = json!({
            "id": order_id,
            "label": row.order_label.clone().unwrap_or_else(|| "Common Practice ebook".to_string()),
            "permalink_url": row
                .order_permalink
                .clone()
                .unwrap_or_else(|| format!("{}/book/thanks", site(cfg))),
        });
    }
    body
}

// ── Store ───────────────────────────────────────────────────────────────────────────────────────

fn row_from(row: &PgRow) -> Result<CheckoutRow, sqlx::Error> {
    let line_items_val: Value = row.try_get("line_items")?;
    let line_items: Vec<LineIn> = serde_json::from_value(line_items_val).unwrap_or_default();
    let buyer_val: Option<Value> = row.try_get("buyer")?;
    let buyer = buyer_val.and_then(|v| serde_json::from_value::<Buyer>(v).ok());
    let messages_val: Option<Value> = row.try_get("messages")?;
    let messages = messages_val.and_then(|v| serde_json::from_value::<Vec<Value>>(v).ok());
    Ok(CheckoutRow {
        id: row.try_get("id")?,
        ip_hash: row.try_get("ip_hash")?,
        agent_profile: row.try_get("agent_profile")?,
        client_label: row.try_get("client_label")?,
        line_items,
        buyer,
        buyer_email: row.try_get("buyer_email")?,
        status: row.try_get("status")?,
        messages,
        order_id: row.try_get("order_id")?,
        order_label: row.try_get("order_label")?,
        order_permalink: row.try_get("order_permalink")?,
        expires_at: row.try_get("expires_at")?,
    })
}

fn valid_checkout_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("chk_") else {
        return false;
    };
    (10..=64).contains(&rest.len())
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Scoped by the checkout id and the platform profile only — NOT the network: platforms complete
/// from rotating egress addresses. The id is the capability (`chk_` + 144 bits of randomness).
async fn load(pool: &PgPool, ctx: &Ctx, id: &str) -> Result<Option<CheckoutRow>, sqlx::Error> {
    if !valid_checkout_id(id) {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT id, ip_hash, agent_profile, client_label, line_items, buyer, buyer_email, \
                status, messages, order_id, order_label, order_permalink, expires_at \
           FROM ucp_checkouts \
          WHERE id = $1 AND agent_profile = $2",
    )
    .bind(id)
    .bind(&ctx.profile.url)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(row_from).transpose()
}

fn not_found(cfg: &UcpConfig) -> UcpResult {
    UcpResult::new(
        404,
        error_response(
            cfg,
            "not_found",
            "Checkout session not found.",
            "unrecoverable",
            false,
        ),
    )
}

fn not_modifiable(cfg: &UcpConfig, status: &str) -> UcpResult {
    let (code, content) = if status == "completed" {
        (
            "checkout_completed",
            "This checkout is already completed; GET it for the order.",
        )
    } else if status == "canceled" {
        (
            "checkout_canceled",
            "This checkout is canceled or expired; start a new checkout.",
        )
    } else {
        (
            "complete_in_progress",
            "This checkout is being completed right now; GET it in a moment.",
        )
    };
    let mut out = UcpResult::new(
        409,
        error_response(cfg, code, content, "unrecoverable", false),
    );
    if status == "complete_in_progress" {
        out.retryable = true;
    }
    out
}

const SIGNED_BY: [(&str, &str); 3] = [
    ("chatgpt.com", "ChatGPT agent (OpenAI)"),
    (
        "http-message-signatures-example.research.cloudflare.com",
        "Cloudflare test signer",
    ),
    ("nonagentic.ai", "Non-Agentic TAP test agent"),
];

/// The name George sees. A TAP-verified signer is named from its key directory; otherwise the
/// profile's `name` is whatever the platform wrote about itself, shown AS a claim next to the host
/// the profile was actually fetched from.
pub fn agent_label(ctx: &Ctx) -> String {
    if ctx.tap.result == TapOutcome::Verified {
        let host = ctx.tap.host.as_deref();
        if let Some(host) = host
            && let Some((_, label)) = SIGNED_BY.iter().find(|(h, _)| *h == host)
        {
            return (*label).to_string();
        }
        return host.unwrap_or("signed agent").to_string();
    }
    let host = reqwest::Url::parse(&ctx.profile.url).ok().and_then(|u| {
        let host = u.host_str()?.to_ascii_lowercase();
        Some(match u.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        })
    });
    if let Some(name) = &ctx.profile.name {
        return format!(
            "{name} (self-declared, profile {})",
            host.as_deref().unwrap_or("unknown host")
        );
    }
    host.unwrap_or_else(|| "UCP platform".to_string())
}

fn tier(st: &AppState, ctx: &Ctx, limit: i64) -> i64 {
    if earns_rate_tier(st, &ctx.tap) {
        (limit as f64 * (st.cfg.tap.rate_multiplier.max(1) as f64)).floor() as i64
    } else {
        limit
    }
}

fn rate_limited(st: &AppState, prefix: &str, ip_hash: &str, what: &str) -> UcpResult {
    let s = st.ucp.limiter.retry_after(prefix, ip_hash);
    UcpResult::new(
        429,
        json!({"code": "rate_limited", "content": format!("Too many {what} from this network; retry in {s}s.")}),
    )
    .with_header("retry-after", s.to_string())
}

// ── Operations ──────────────────────────────────────────────────────────────────────────────────

pub async fn create_checkout(
    st: &AppState,
    ctx: &Ctx,
    body: &Map<String, Value>,
) -> Result<UcpResult, anyhow::Error> {
    let cfg = &st.cfg.ucp;
    let lines = match parse_lines(body, false) {
        Ok(v) => v,
        Err(e) => return Ok(bad_request_result(e.0)),
    };
    let buyer = match parse_buyer(body) {
        Ok(v) => v,
        Err(e) => return Ok(bad_request_result(e.0)),
    };
    if lines.iter().all(|l| line_lang(&l.item_id).is_none()) {
        let first = lines[0].item_id.chars().take(80).collect::<String>();
        return Ok(UcpResult::new(
            200,
            error_response(
                cfg,
                "not_found",
                &format!(
                    "Item not found: {first}. Available now: {}.",
                    available_ids(cfg)
                ),
                "unrecoverable",
                true,
            ),
        ));
    }
    if lines.iter().all(|l| {
        line_lang(&l.item_id)
            .map(|lang| !is_edition_ready(cfg, lang))
            .unwrap_or(true)
    }) {
        let first_lang = lines
            .iter()
            .find_map(|l| line_lang(&l.item_id))
            .unwrap_or("en");
        let idx = lines
            .iter()
            .position(|l| line_lang(&l.item_id) == Some(first_lang))
            .unwrap_or(0);
        let msg = unavailable_msg(cfg, first_lang, idx);
        let content = msg["content"].as_str().unwrap_or("").to_string();
        return Ok(UcpResult::new(
            200,
            error_response(cfg, "item_unavailable", &content, "unrecoverable", true),
        ));
    }
    if !st.ucp.limiter.allow(
        "ucp-checkout",
        &ctx.ip_hash,
        tier(st, ctx, cfg.checkouts_per_ip),
        RATE_WINDOW_SECONDS,
    ) {
        return Ok(rate_limited(
            st,
            "ucp-checkout",
            &ctx.ip_hash,
            "new checkouts",
        ));
    }

    // The column is capped at 200 characters; a hostile platform name plus a long host can exceed it.
    let label: String = agent_label(ctx).chars().take(200).collect();
    let id = format!("chk_{}", random_id(18));
    let status = if evaluate(cfg, &lines, buyer.as_ref()).is_empty() {
        "ready_for_complete"
    } else {
        "incomplete"
    };
    let line_val = serde_json::to_value(&lines)?;
    let buyer_val = buyer
        .as_ref()
        .map(|b| serde_json::to_value(b))
        .transpose()?;
    let buyer_email = buyer.as_ref().and_then(Buyer::email).map(str::to_string);
    let row = sqlx::query(
        "INSERT INTO ucp_checkouts \
            (id, ip_hash, agent_profile, client_label, line_items, buyer, buyer_email, status, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now() + (($9::bigint)::double precision * interval '1 second')) \
         RETURNING id, ip_hash, agent_profile, client_label, line_items, buyer, buyer_email, \
                   status, messages, order_id, order_label, order_permalink, expires_at",
    )
    .bind(&id)
    .bind(&ctx.ip_hash)
    .bind(&ctx.profile.url)
    .bind(&label)
    .bind(&line_val)
    .bind(&buyer_val)
    .bind(&buyer_email)
    .bind(status)
    .bind(cfg.checkout_ttl_seconds)
    .fetch_one(&st.db)
    .await?;
    let row = row_from(&row)?;
    tracing::info!(checkout = %row.id, status = %row.status, "ucp_create");
    Ok(UcpResult::new(
        201,
        render(cfg, &row, &ctx.capabilities, &[]),
    ))
}

pub async fn get_checkout(st: &AppState, ctx: &Ctx, id: &str) -> Result<UcpResult, anyhow::Error> {
    let cfg = &st.cfg.ucp;
    let row = load(&st.db, ctx, id).await?;
    Ok(match row {
        Some(row) => UcpResult::new(200, render(cfg, &row, &ctx.capabilities, &[])),
        None => not_found(cfg),
    })
}

pub async fn update_checkout(
    st: &AppState,
    ctx: &Ctx,
    id: &str,
    body: &Map<String, Value>,
) -> Result<UcpResult, anyhow::Error> {
    let cfg = &st.cfg.ucp;
    let Some(row) = load(&st.db, ctx, id).await? else {
        return Ok(not_found(cfg));
    };
    let st_eff = effective_status(&row).to_string();
    if matches!(
        st_eff.as_str(),
        "completed" | "canceled" | "complete_in_progress"
    ) {
        return Ok(not_modifiable(cfg, &st_eff));
    }
    let lines = match parse_lines(body, true) {
        Ok(v) => v,
        Err(e) => return Ok(bad_request_result(e.0)),
    };
    let buyer = match parse_buyer(body) {
        Ok(v) => v,
        Err(e) => return Ok(bad_request_result(e.0)),
    };
    let status = if evaluate(cfg, &lines, buyer.as_ref()).is_empty() {
        "ready_for_complete"
    } else {
        "incomplete"
    };
    let line_val = serde_json::to_value(&lines)?;
    let buyer_val = buyer
        .as_ref()
        .map(|b| serde_json::to_value(b))
        .transpose()?;
    let buyer_email = buyer.as_ref().and_then(Buyer::email).map(str::to_string);
    let updated = sqlx::query(
        "UPDATE ucp_checkouts \
            SET line_items = $2, buyer = $3, buyer_email = $4, status = $5, messages = NULL, updated_at = now() \
          WHERE id = $1 AND status NOT IN ('completed', 'canceled', 'complete_in_progress') \
          RETURNING id, ip_hash, agent_profile, client_label, line_items, buyer, buyer_email, \
                    status, messages, order_id, order_label, order_permalink, expires_at",
    )
    .bind(&row.id)
    .bind(&line_val)
    .bind(&buyer_val)
    .bind(&buyer_email)
    .bind(status)
    .fetch_optional(&st.db)
    .await?;
    let Some(updated) = updated else {
        let current = load(&st.db, ctx, id)
            .await?
            .map(|r| effective_status(&r).to_string())
            .unwrap_or_else(|| "canceled".to_string());
        return Ok(not_modifiable(cfg, &current));
    };
    let updated = row_from(&updated)?;
    Ok(UcpResult::new(
        200,
        render(cfg, &updated, &ctx.capabilities, &[]),
    ))
}

pub async fn cancel_checkout(
    st: &AppState,
    ctx: &Ctx,
    id: &str,
) -> Result<UcpResult, anyhow::Error> {
    let cfg = &st.cfg.ucp;
    let Some(row) = load(&st.db, ctx, id).await? else {
        return Ok(not_found(cfg));
    };
    let st_eff = effective_status(&row).to_string();
    if matches!(
        st_eff.as_str(),
        "completed" | "canceled" | "complete_in_progress"
    ) {
        return Ok(not_modifiable(cfg, &st_eff));
    }
    let updated = sqlx::query(
        "UPDATE ucp_checkouts SET status = 'canceled', messages = NULL, updated_at = now() \
          WHERE id = $1 AND status NOT IN ('completed', 'canceled', 'complete_in_progress') \
          RETURNING id, ip_hash, agent_profile, client_label, line_items, buyer, buyer_email, \
                    status, messages, order_id, order_label, order_permalink, expires_at",
    )
    .bind(&row.id)
    .fetch_optional(&st.db)
    .await?;
    let Some(updated) = updated else {
        let current = load(&st.db, ctx, id)
            .await?
            .map(|r| effective_status(&r).to_string())
            .unwrap_or_else(|| "canceled".to_string());
        return Ok(not_modifiable(cfg, &current));
    };
    let updated = row_from(&updated)?;
    tracing::info!(checkout = %updated.id, "ucp_cancel");
    Ok(UcpResult::new(
        200,
        render(cfg, &updated, &ctx.capabilities, &[]),
    ))
}

pub async fn complete_checkout(
    st: &AppState,
    ctx: &Ctx,
    id: &str,
    body: &Map<String, Value>,
) -> Result<UcpResult, anyhow::Error> {
    let cfg = &st.cfg.ucp;
    let Some(row) = load(&st.db, ctx, id).await? else {
        return Ok(not_found(cfg));
    };
    let st_eff = effective_status(&row).to_string();
    if matches!(
        st_eff.as_str(),
        "completed" | "canceled" | "complete_in_progress"
    ) {
        if st_eff == "canceled" && row.status != "canceled" {
            sqlx::query("UPDATE ucp_checkouts SET status = 'canceled' WHERE id = $1")
                .bind(&row.id)
                .execute(&st.db)
                .await?;
        }
        return Ok(not_modifiable(cfg, &st_eff));
    }
    let payment = body.get("payment");
    if let Some(payment) = payment
        && (payment.is_null() || !payment.is_object())
    {
        return Ok(bad_request_result(
            "payment must be an object ({} for this free order)",
        ));
    }
    let mut extra: Vec<Value> = Vec::new();
    if let Some(instruments) = payment
        .and_then(|p| p.get("instruments"))
        .and_then(Value::as_array)
        && !instruments.is_empty()
    {
        extra.push(json!({
            "type": "info",
            "code": "payment_not_taken",
            "content": "Every item is free: no payment is taken, and the payment instruments sent were ignored and not stored.",
        }));
    }
    if !evaluate(cfg, &row.line_items, row.buyer.as_ref()).is_empty() {
        let mut incomplete = row.clone();
        incomplete.status = "incomplete".to_string();
        return Ok(UcpResult::new(
            200,
            render(cfg, &incomplete, &ctx.capabilities, &extra),
        ));
    }
    if !st.ucp.limiter.allow(
        "ucp-complete",
        &ctx.ip_hash,
        tier(st, ctx, cfg.completions_per_ip),
        RATE_WINDOW_SECONDS,
    ) {
        return Ok(rate_limited(
            st,
            "ucp-complete",
            &ctx.ip_hash,
            "completions",
        ));
    }

    let Some(lang) = row.line_items.first().and_then(|l| line_lang(&l.item_id)) else {
        return Ok(bad_request_result("line_items names no edition"));
    };
    let Some(email) = row
        .buyer
        .as_ref()
        .and_then(Buyer::email)
        .map(str::to_string)
    else {
        return Ok(bad_request_result("buyer.email is required"));
    };

    // Claim + order + completion are one transaction: exactly one Complete proceeds, and a
    // completed zero-price checkout writes exactly one ucp_orders row.
    let mut tx = st.db.begin().await?;
    let claimed = sqlx::query(
        "UPDATE ucp_checkouts SET status = 'complete_in_progress', updated_at = now() \
          WHERE id = $1 AND status IN ('ready_for_complete', 'requires_escalation', 'incomplete') \
            AND expires_at > now() \
          RETURNING id",
    )
    .bind(&row.id)
    .fetch_optional(&mut *tx)
    .await?;
    if claimed.is_none() {
        tx.rollback().await?;
        let current = load(&st.db, ctx, id)
            .await?
            .map(|r| effective_status(&r).to_string())
            .unwrap_or_else(|| "canceled".to_string());
        return Ok(not_modifiable(cfg, &current));
    }

    let order_id = format!("ord_{}", random_id(12));
    let label = format!("Common Practice — {} EPUB", ebook_language_name(lang));
    let permalink = format!("{}/book/thanks", site(cfg));
    let edition = format!("the {} edition", ebook_language_name(lang));
    let messages = vec![json!({
        "type": "info",
        "code": "order_recorded",
        "content": format!(
            "The free order for {edition} was recorded for {email}. No download email is sent by this service yet; order.permalink_url is a status page, not the download."
        ),
    })];
    sqlx::query(
        "INSERT INTO ucp_orders \
            (order_id, checkout_id, email, language, label, amount, currency, status) \
         VALUES ($1, $2, $3, $4, $5, 0, 'EUR', 'placed')",
    )
    .bind(&order_id)
    .bind(&row.id)
    .bind(&email)
    .bind(lang)
    .bind(&label)
    .execute(&mut *tx)
    .await?;
    let messages_val = Value::Array(messages);
    let done = sqlx::query(
        "UPDATE ucp_checkouts \
            SET status = 'completed', messages = $2, order_id = $3, order_label = $4, \
                order_permalink = $5, updated_at = now() \
          WHERE id = $1 \
          RETURNING id, ip_hash, agent_profile, client_label, line_items, buyer, buyer_email, \
                    status, messages, order_id, order_label, order_permalink, expires_at",
    )
    .bind(&row.id)
    .bind(&messages_val)
    .bind(&order_id)
    .bind(&label)
    .bind(&permalink)
    .fetch_one(&mut *tx)
    .await?;
    let done = row_from(&done)?;
    tx.commit().await?;
    tracing::info!(
        checkout = %done.id,
        order = %order_id,
        ebook = "ordered",
        link = "none",
        "ucp_complete"
    );
    Ok(UcpResult::new(
        200,
        render(cfg, &done, &ctx.capabilities, &extra),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_validation_matches_the_books_anchored_shape() {
        assert!(valid_email("reader@example.org"));
        assert!(!valid_email("reader@example"));
        assert!(!valid_email("a b@example.org"));
        assert!(!valid_email("a@@example.org"));
        assert!(!valid_email("@example.org"));
        assert!(!valid_email("a@.org"));
    }

    fn test_cfg() -> UcpConfig {
        UcpConfig::from_lookup(&|_: &str| None::<String>, "https://nonagentic.ai").unwrap()
    }

    #[test]
    fn zero_price_line_items_and_buyer_parse_and_evaluate() {
        let cfg = test_cfg();
        let body = json!({
            "line_items": [{"item": {"id": "common-practice-epub-nl"}, "quantity": 1}],
            "buyer": {"email": "reader@example.org"}
        });
        let obj = body.as_object().unwrap();
        let lines = parse_lines(obj, false).unwrap();
        let buyer = parse_buyer(obj).unwrap();
        assert!(evaluate(&cfg, &lines, buyer.as_ref()).is_empty());
        let missing_email = json!({
            "line_items": [{"item": {"id": "common-practice-epub-nl"}, "quantity": 1}]
        });
        let obj = missing_email.as_object().unwrap();
        let errs = evaluate(
            &test_cfg(),
            &parse_lines(obj, false).unwrap(),
            parse_buyer(obj).unwrap().as_ref(),
        );
        assert_eq!(errs[0]["code"], "missing");
        assert_eq!(errs[0]["path"], "$.buyer.email");
    }

    #[test]
    fn two_editions_and_quantity_two_are_refused_recoverably() {
        let body = json!({
            "line_items": [
                {"item": {"id": "common-practice-epub-en"}, "quantity": 1},
                {"item": {"id": "common-practice-epub-nl"}, "quantity": 2}
            ],
            "buyer": {"email": "reader@example.org"}
        });
        let obj = body.as_object().unwrap();
        let errs = evaluate(
            &test_cfg(),
            &parse_lines(obj, false).unwrap(),
            parse_buyer(obj).unwrap().as_ref(),
        );
        let codes: Vec<_> = errs.iter().map(|m| m["code"].as_str().unwrap()).collect();
        assert!(codes.contains(&"one_edition_per_checkout"));
        assert!(codes.contains(&"quantity_not_allowed"));
    }

    #[test]
    fn the_agent_label_is_a_claim_when_unsigned_and_the_signer_when_verified() {
        let profile = PlatformProfile {
            url: "https://shop-agent.example/ucp/profile.json".into(),
            version: "2026-08-25".into(),
            capabilities: Default::default(),
            name: Some("ChatGPT".into()),
        };
        let mut ctx = Ctx {
            ip_hash: "h".into(),
            raw_ip: "127.0.0.1".into(),
            user_agent: None,
            cf_country: None,
            headers: HeaderMap::new(),
            profile: profile.clone(),
            capabilities: Default::default(),
            tap: TapResult::absent(),
        };
        assert_eq!(
            agent_label(&ctx),
            "ChatGPT (self-declared, profile shop-agent.example)"
        );
        ctx.profile.name = None;
        assert_eq!(agent_label(&ctx), "shop-agent.example");
        ctx.profile = profile;
        ctx.tap = TapResult {
            result: TapOutcome::Verified,
            agent: Some("https://chatgpt.com".into()),
            host: Some("chatgpt.com".into()),
            tag: Some("web-bot-auth".into()),
            keyid: Some("k".into()),
            directory_signed: Some(false),
            reason: None,
        };
        assert_eq!(agent_label(&ctx), "ChatGPT agent (OpenAI)");
    }
}

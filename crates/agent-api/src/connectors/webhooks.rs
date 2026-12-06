//! Connector outbound webhooks (0263/0264): a tenant subscribes a URL to a job's case events and receives signed
//! Standard Webhooks (standardwebhooks.com) deliveries.
//!
//! - Subscriptions are job-scoped (`/api/jobs/{job}/connector-webhooks`, integrations_manager): create, list
//!   (active and inactive), update and delete. The signing secret is write-only: sealed under the tenant DEK with
//!   AAD `tenant ‖ "connector_webhook" ‖ subscription uuid` ([`subscription_aad`], custody::seal_fields); responses
//!   never carry it or its fingerprint — only the length, on create.
//! - The URL goes through [`check_callback_url`] on create and update (https, public addresses, no credentials,
//!   at most `MAX_URL` characters); a refusal is 422 `invalid_url` with its reason.
//! - Delivery rows are `provision_outbox` rows with `op = "connector_webhook"`, inserted by the 0264 trigger on
//!   `case_event` for every ACTIVE subscription whose `events` carries the event kind or `*`; `target` is the
//!   subscription id. The outbox drainer gives the lease, retry, backoff and dead-letter for free, so
//!   [`ConnectorWebhook`] is only the attempt.
//! - One attempt opens the subscription in a tenant-scoped transaction, shapes
//!   `{"id": "whk_<outbox id>", "type": <event>, "created": <row created_at>, "data": <payload>}`, signs it with
//!   [`signature`], re-checks the URL with [`check_callback_url`], and POSTs with a 10 s timeout, no redirects and
//!   the connection pinned to the addresses the guard checked. 2xx is delivered; a network error, timeout, 5xx or
//!   429 is retried; any other 4xx gives up (the drainer's classification, [`crate::provision::classify`]).
//! - A queued delivery still drains after its subscription is set inactive (0263: a hook turned off must not lose
//!   the deliveries already promised); a deleted subscription is `subscription_not_found` (give up). A payload
//!   without a subscription id fails closed, never panics.
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use futures_util::future::BoxFuture;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::audit::{self, Event};
use crate::connectors::custody;
use crate::error::{ApiError, ApiJson, ApiPath, ApiResult};
use crate::interaction::webhook::{
    ID_HEADER, SIGNATURE_HEADER, TIMESTAMP_HEADER, check_callback_url, signature,
};
use crate::page::paged;
use crate::provision::{OutboxRow, SendResult, Sender};
use crate::state::AppState;
use crate::tenancy::{JobRequires, begin_scoped, role};

/// The outbox op of one delivery attempt (0264's trigger queues it).
pub const OP: &str = "connector_webhook";
/// The bound on one delivery attempt.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// The bound on the receiver's answer kept for diagnosis. Measured 2026-12-03: 215 deliveries
/// failed http_405 and `last_error` held the literal string `HTTP 405`, because this sender never
/// read the response body — the endpoint, the method it rejected and the receiver's own words were
/// all lost when the subscription was deleted minutes later.
pub const EXCERPT_MAX: usize = 512;
/// What the receiver sees as the User-Agent.
pub const AGENT: &str = "agent-connector-webhooks/1";
/// The give-up code of a payload the sender cannot honour.
pub const INVALID_PAYLOAD: &str = "connector_webhook_invalid_payload";
/// The longest secret accepted (characters, before base64 decoding).
pub const MAX_SECRET: usize = 512;
/// The subscription table's `events` array must not be empty; this bounds the UI's list too.
pub const MAX_EVENTS: usize = 32;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/jobs/{job}/connector-webhooks", get(list).post(create))
        .route(
            "/api/jobs/{job}/connector-webhooks/{id}",
            axum::routing::patch(update).delete(remove),
        )
}

// ---- the sealed secret ---------------------------------------------------------------------------------------------

/// The AAD of the subscription's secret: `tenant ‖ "connector_webhook" ‖ subscription uuid` (fixed length first and
/// last, like custody::binding_aad).
pub fn subscription_aad(tenant: Uuid, id: Uuid) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + 17 + 16);
    out.extend_from_slice(tenant.as_bytes());
    out.extend_from_slice(b"connector_webhook");
    out.extend_from_slice(id.as_bytes());
    out
}

/// The sealed object: `{"secret": "<base64 of the raw signing bytes>"}` (custody seals JSON objects).
fn sealed_secret(secret: &[u8]) -> Map<String, Value> {
    Map::from_iter([(
        "secret".to_owned(),
        Value::String(base64::engine::general_purpose::STANDARD.encode(secret)),
    )])
}

fn opened_secret(fields: &Map<String, Value>) -> Option<Vec<u8>> {
    let text = fields.get("secret")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// The raw bytes to sign with. A Standard Webhooks presentation (`whsec_<base64>`) is decoded; anything else is
/// taken as its UTF-8 bytes, so the value a receiver reads in `webhook-signature`'s documentation is what it holds.
fn secret_bytes(raw: &str) -> Result<Vec<u8>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("secret must not be empty".into());
    }
    if raw.chars().count() > MAX_SECRET {
        return Err(format!("secret is longer than {MAX_SECRET} characters"));
    }
    if let Some(b64) = raw.strip_prefix("whsec_") {
        return base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|_| "a whsec_ secret is whsec_ followed by base64 text".to_string());
    }
    Ok(raw.as_bytes().to_vec())
}

// ---- the routes ----------------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct IdPath {
    id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSubscription {
    label: String,
    url: String,
    /// Default `["*"]`: every event kind of the job.
    #[serde(default)]
    events: Option<Vec<String>>,
    secret: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchSubscription {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    events: Option<Vec<String>>,
    #[serde(default)]
    active: Option<bool>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct SubscriptionRow {
    id: Uuid,
    label: String,
    url: String,
    events: Vec<String>,
    active: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
}

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::Unprocessable("invalid_input", msg.into())
}

fn not_found() -> ApiError {
    ApiError::Missing(
        "connector_webhook_not_found",
        "no such connector webhook subscription".into(),
    )
}

fn subscription_json(r: &SubscriptionRow) -> Value {
    json!({
        "id": r.id,
        "label": r.label,
        "url": r.url,
        "events": r.events,
        "active": r.active,
        "created_at": r.created_at,
        "updated_at": r.updated_at,
    })
}

fn checked_label(raw: &str) -> ApiResult<String> {
    let label = raw.trim();
    if label.is_empty() || label.chars().count() > 200 {
        return Err(invalid("label is 1\u{2013}200 characters of text."));
    }
    Ok(label.to_owned())
}

fn checked_events(events: Vec<String>) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for event in events {
        let event = event.trim();
        if event.is_empty() {
            return Err(invalid("an event kind is not empty text."));
        }
        if !out.iter().any(|known| known == event) {
            out.push(event.to_owned());
        }
    }
    if out.is_empty() {
        return Err(invalid(
            "events needs at least one kind (\"*\" for every event).",
        ));
    }
    if out.len() > MAX_EVENTS {
        return Err(invalid(format!(
            "events has at most {MAX_EVENTS} kinds (\"*\" covers them all)."
        )));
    }
    Ok(out)
}

/// The SSRF guard on the subscription URL; the refusal's reason is the 422's detail.
async fn checked_url(raw: &str) -> ApiResult<String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(invalid("url is required."));
    }
    check_callback_url(url, false).await.map_err(|why| {
        ApiError::Unprocessable(
            "invalid_url",
            format!("The webhook URL cannot be used: {why}."),
        )
    })?;
    Ok(url.to_owned())
}

async fn require(c: &mut sqlx::PgConnection, id: Uuid) -> ApiResult<SubscriptionRow> {
    sqlx::query_as::<_, SubscriptionRow>(
        "SELECT id, label, url, events, active, created_at, updated_at \
           FROM connector_webhook_subscription WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(not_found)
}

/// `GET /api/jobs/{job}/connector-webhooks` → `Paged<ConnectorWebhookSubscription>`: active first, then newest.
async fn list(
    JobRequires(j, _): JobRequires<role::IntegrationsManager>,
    State(st): State<AppState>,
) -> ApiResult<Json<Value>> {
    let mut tx = j.begin(&st.db).await?;
    let rows: Vec<SubscriptionRow> = sqlx::query_as(
        "SELECT id, label, url, events, active, created_at, updated_at \
           FROM connector_webhook_subscription ORDER BY active DESC, created_at DESC, id",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(paged(
        rows.iter().map(subscription_json).collect(),
        None,
    )))
}

/// `POST /api/jobs/{job}/connector-webhooks` `{label, url, events?, secret}` → 201. The secret never comes back;
/// the 201 carries only its byte length (`secret_length`) as the mask.
async fn create(
    JobRequires(j, _): JobRequires<role::IntegrationsManager>,
    State(st): State<AppState>,
    ApiJson(v): ApiJson<NewSubscription>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let label = checked_label(&v.label)?;
    let url = checked_url(&v.url).await?;
    let events = checked_events(v.events.unwrap_or_else(|| vec!["*".to_owned()]))?;
    let secret = match secret_bytes(&v.secret) {
        Ok(secret) => secret,
        Err(why) => return Err(invalid(why)),
    };
    let id = Uuid::now_v7();
    let mut tx = j.begin(&st.db).await?;
    let blob = custody::seal_fields(
        &mut tx,
        st.tenant_keyring.as_deref(),
        j.t.tenant,
        &subscription_aad(j.t.tenant, id),
        &sealed_secret(&secret),
    )
    .await?;
    sqlx::query(
        "INSERT INTO connector_webhook_subscription \
                (id, tenant_id, job_id, label, url, events, secret_ciphertext, secret_nonce, \
                 secret_dek_version, secret_fingerprint, active, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, true, $11)",
    )
    .bind(id)
    .bind(j.t.tenant)
    .bind(j.job_id)
    .bind(&label)
    .bind(&url)
    .bind(&events)
    .bind(blob.ciphertext.clone())
    .bind(blob.nonce.clone())
    .bind(blob.dek_version)
    .bind(&blob.fingerprint)
    .bind(&j.t.caller.sub)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "connector.webhook.create",
            "connector_webhook_subscription",
            id.to_string(),
        )
        .job(&j.job_key)
        .detail("label", label.clone())
        .detail("events", events.len())
        .detail("mask_length", secret.len()),
    )
    .await?;
    let row = require(&mut tx, id).await?;
    tx.commit().await?;
    let mut out = subscription_json(&row);
    out["secret_length"] = json!(secret.len());
    Ok((StatusCode::CREATED, Json(out)))
}

/// `PATCH /api/jobs/{job}/connector-webhooks/{id}` `{label?, url?, events?, active?}` → the subscription. An empty
/// patch changes nothing (and writes no audit row).
async fn update(
    JobRequires(j, _): JobRequires<role::IntegrationsManager>,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<IdPath>,
    ApiJson(v): ApiJson<PatchSubscription>,
) -> ApiResult<Json<Value>> {
    // Validate (and DNS-check the URL) before the row lock: no network lookup inside the transaction.
    let label = match &v.label {
        Some(raw) => Some(checked_label(raw)?),
        None => None,
    };
    let url = match &v.url {
        Some(raw) => Some(checked_url(raw).await?),
        None => None,
    };
    let events = match &v.events {
        Some(raw) => Some(checked_events(raw.clone())?),
        None => None,
    };
    let mut tx = j.begin(&st.db).await?;
    let row = require(&mut tx, p.id).await?;
    let mut fields: Vec<&str> = Vec::new();
    if label.is_some() {
        fields.push("label");
    }
    if url.is_some() {
        fields.push("url");
    }
    if events.is_some() {
        fields.push("events");
    }
    if v.active.is_some() {
        fields.push("active");
    }
    if fields.is_empty() {
        let out = subscription_json(&row);
        tx.commit().await?;
        return Ok(Json(out));
    }
    let label = label.unwrap_or(row.label.clone());
    let url = url.unwrap_or(row.url.clone());
    let events = events.unwrap_or(row.events.clone());
    let active = v.active.unwrap_or(row.active);
    sqlx::query(
        "UPDATE connector_webhook_subscription \
            SET label = $2, url = $3, events = $4, active = $5, updated_at = now() \
          WHERE id = $1",
    )
    .bind(p.id)
    .bind(&label)
    .bind(&url)
    .bind(&events)
    .bind(active)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "connector.webhook.update",
            "connector_webhook_subscription",
            p.id.to_string(),
        )
        .job(&j.job_key)
        .detail("fields", json!(fields))
        .detail("active", active),
    )
    .await?;
    let row = require(&mut tx, p.id).await?;
    tx.commit().await?;
    Ok(Json(subscription_json(&row)))
}

/// `DELETE /api/jobs/{job}/connector-webhooks/{id}`. Deliveries already queued for it give up
/// (`subscription_not_found`): a delete is a hard off, unlike `active: false`.
async fn remove(
    JobRequires(j, _): JobRequires<role::IntegrationsManager>,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<IdPath>,
) -> ApiResult<Json<Value>> {
    let mut tx = j.begin(&st.db).await?;
    let label: Option<String> = sqlx::query_scalar(
        "DELETE FROM connector_webhook_subscription WHERE id = $1 RETURNING label",
    )
    .bind(p.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(label) = label else {
        return Err(not_found());
    };
    audit::record(
        &mut tx,
        &j.t.actor(),
        Event::new(
            "connector.webhook.delete",
            "connector_webhook_subscription",
            p.id.to_string(),
        )
        .job(&j.job_key)
        .detail("label", label),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"deleted": true, "id": p.id})))
}

// ---- the sender ----------------------------------------------------------------------------------------------------

/// The `connector_webhook` outbox sender (0264 queues one row per matching subscription and event).
pub struct ConnectorWebhook;

impl Sender for ConnectorWebhook {
    fn op(&self) -> &'static str {
        OP
    }

    fn send<'a>(&'a self, st: &'a AppState, row: &'a OutboxRow) -> BoxFuture<'a, SendResult> {
        Box::pin(send(st, row))
    }
}

/// The subscription id of a delivery payload; `None` for a payload the trigger cannot have written (`Fail`, never a
/// panic and never a retry storm).
fn subscription_id(payload: &Value) -> Option<Uuid> {
    payload
        .get("subscription_id")?
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// `whk_` + the outbox row id: the `webhook-id` header, stable across every attempt of the row.
fn delivery_id(row: Uuid) -> String {
    format!("whk_{row}")
}

/// The Standard Webhooks body: `{"id": ..., "type": <event>, "created": <row created_at>, "data": <payload>}`.
fn delivery_body(id: &str, event: &str, created: i64, payload: &Value) -> Value {
    json!({"id": id, "type": event, "created": created, "data": payload})
}

/// An HTTP answer for the drainer's classifier: 2xx delivered, 429 / 5xx retried, any other status given up.
///
/// Test-only since 2026-12-06: the production path goes through [`http_result_with_answer`], which
/// adds the endpoint and a bounded body excerpt. The classifier is what these cases pin.
#[cfg(test)]
fn http_result(status: u16, retry_after: Option<u64>) -> SendResult {
    SendResult::Http {
        status,
        code: None,
        retry_after,
        body: json!({"status": status}),
    }
}

/// The answer, made diagnosable after the fact.
///
/// `SendResult::Http`'s `body` is what the drainer's `error_text` turns into `last_error`, and it
/// used to be only `{"status": 405}` — the receiver's own words were never read, and the
/// subscription URL was gone once the tenant deleted it. Measured 2026-12-03: 215 failed
/// `connector_webhook` rows, every one of them `HTTP 405`, none diagnosable.
///
/// Gains, both bounded and non-secret:
///   * `endpoint` — `POST scheme://host[:port]/path` with the **query string dropped**, because a
///     tenant may put a token there and this column is plaintext.
///   * `body` — at most [`EXCERPT_MAX`] bytes of a NON-2xx answer, so the next 405 says what the
///     endpoint refused instead of only its status code.
async fn http_result_with_answer(
    status: u16,
    retry_after: Option<u64>,
    url: &str,
    response: reqwest::Response,
) -> SendResult {
    let mut body = json!({"status": status});
    if let Some(endpoint) = redacted_endpoint(url) {
        body["endpoint"] = json!(format!("POST {endpoint}"));
    }
    if !(200..=299).contains(&status)
        && let Ok(bytes) = response.bytes().await
    {
        let kept = &bytes[..bytes.len().min(EXCERPT_MAX)];
        let text = String::from_utf8_lossy(kept).trim().to_owned();
        if !text.is_empty() {
            body["body"] = json!(text);
        }
    }
    SendResult::Http {
        status,
        code: None,
        retry_after,
        body,
    }
}

/// `scheme://host[:port]/path` — no query, no userinfo, no fragment. `None` when the URL does not
/// parse (it cannot: the SSRF guard parsed it before the send).
fn redacted_endpoint(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let path = parsed.path();
    Some(match parsed.port() {
        Some(port) => format!("{}://{host}:{port}{path}", parsed.scheme()),
        None => format!("{}://{host}{path}", parsed.scheme()),
    })
}

/// What one attempt needs from the subscription row. `events` and `active` are read for the log: the event may have
/// been removed from `events` and the subscription switched off since the delivery was queued, but it was promised
/// then and is still delivered.
struct Subscription {
    url: String,
    events: Vec<String>,
    active: bool,
    secret: Vec<u8>,
}

/// The subscription row as the delivery query returns it, secret still sealed.
#[derive(sqlx::FromRow)]
struct SubscriptionSecretRow {
    url: String,
    events: Vec<String>,
    active: bool,
    secret_ciphertext: Vec<u8>,
    secret_nonce: Vec<u8>,
    secret_dek_version: i32,
}

/// The subscription, with the secret opened under the tenant DEK. `None` = it was deleted (give up);
/// `Err` = the drainer should act on the result as it is.
async fn subscription(
    st: &AppState,
    tenant: Uuid,
    id: Uuid,
) -> Result<Option<Subscription>, SendResult> {
    let unavailable = || SendResult::Transport("the database is unavailable".into());
    let mut tx = begin_scoped(&st.db, tenant)
        .await
        .map_err(|_| unavailable())?;
    let row: Option<SubscriptionSecretRow> = sqlx::query_as(
        "SELECT url, events, active, secret_ciphertext, secret_nonce, secret_dek_version \
           FROM connector_webhook_subscription WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let out = match row {
        None => Ok(None),
        Some(SubscriptionSecretRow {
            url,
            events,
            active,
            secret_ciphertext: ciphertext,
            secret_nonce: nonce,
            secret_dek_version: dek_version,
        }) => {
            let fields = custody::open_fields(
                &mut tx,
                st.tenant_keyring.as_deref(),
                tenant,
                &subscription_aad(tenant, id),
                &ciphertext,
                &nonce,
                dek_version,
            )
            .await
            .map_err(|_| SendResult::Fail("secret_unreadable"))?;
            match opened_secret(&fields) {
                Some(secret) => Ok(Some(Subscription {
                    url,
                    events,
                    active,
                    secret,
                })),
                None => Err(SendResult::Fail("secret_unreadable")),
            }
        }
    };
    if tx.commit().await.is_err() {
        return Err(unavailable());
    }
    out
}

async fn send(st: &AppState, row: &OutboxRow) -> SendResult {
    let Some(subscription_id) = subscription_id(&row.payload) else {
        return SendResult::Fail(INVALID_PAYLOAD);
    };
    let Some(event) = row.payload.get("event").and_then(Value::as_str) else {
        return SendResult::Fail(INVALID_PAYLOAD);
    };
    let sub = match subscription(st, row.tenant_id, subscription_id).await {
        Ok(Some(sub)) => sub,
        Ok(None) => return SendResult::Fail("subscription_not_found"),
        Err(result) => return result,
    };
    if !sub.active {
        tracing::info!(
            delivery = %row.id,
            subscription = %subscription_id,
            "connector_webhook_delivery_after_deactivation"
        );
    }
    if !sub
        .events
        .iter()
        .any(|known| known == event || known == "*")
    {
        tracing::info!(
            delivery = %row.id,
            subscription = %subscription_id,
            "connector_webhook_delivery_for_removed_event"
        );
    }
    let id = delivery_id(row.id);
    let body = delivery_body(&id, event, row.created_at.timestamp(), &row.payload).to_string();
    // SSRF guard before every attempt; a URL that is not public https again is a give-up (no retry storm).
    let (host, addrs) = match check_callback_url(&sub.url, false).await {
        Ok(checked) => checked,
        Err(why) => {
            tracing::info!(delivery = %row.id, reason = %why, "connector_webhook_url_refused");
            return SendResult::Fail("url_refused");
        }
    };
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(ATTEMPT_TIMEOUT)
        .no_proxy()
        .resolve_to_addrs(&host, &addrs)
        .build()
    {
        Ok(client) => client,
        Err(_) => return SendResult::Fail("http_client_unavailable"),
    };
    let ts = chrono::Utc::now().timestamp();
    let sent = client
        .post(&sub.url)
        .header(ID_HEADER, id.as_str())
        .header(TIMESTAMP_HEADER, ts.to_string())
        .header(SIGNATURE_HEADER, signature(&sub.secret, &id, ts, &body))
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, AGENT)
        .body(body)
        .send()
        .await;
    match sent {
        Err(e) if e.is_timeout() => SendResult::Transport("timeout".into()),
        Err(_) => SendResult::Transport("network error".into()),
        Ok(r) => {
            let retry_after = r
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse().ok());
            http_result_with_answer(r.status().as_u16(), retry_after, &sub.url, r).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provision::{Verdict, classify};

    /// The Standard Webhooks vector of this sender: the shaped body and the `webhook-signature` value for a fixed
    /// secret, delivery id, timestamp and payload (computed once with `signature` itself, not a second signer).
    #[test]
    fn the_delivery_body_and_signature_are_standard_webhooks() {
        let payload = json!({
            "subscription_id": "11111111-1111-4111-8111-111111111111",
            "event": "reply",
            "event_id": 42,
            "job_id": "22222222-2222-4222-8222-222222222222",
            "case_id": "CS-7",
            "body": {"text": "hello"},
        });
        let id = "whk_0192a0b0-0000-7000-8000-000000000000";
        let body = delivery_body(id, "reply", 1735689600, &payload).to_string();
        assert_eq!(
            body,
            r#"{"created":1735689600,"data":{"body":{"text":"hello"},"case_id":"CS-7","event":"reply","event_id":42,"job_id":"22222222-2222-4222-8222-222222222222","subscription_id":"11111111-1111-4111-8111-111111111111"},"id":"whk_0192a0b0-0000-7000-8000-000000000000","type":"reply"}"#
        );
        let secret = b"0123456789abcdef0123456789abcdef";
        assert_eq!(
            signature(secret, id, 1735689600, &body),
            "v1,wU3Zzv8nVSLEq4ufs7bnTnA4bD0aIB8eQjnatyrqlxA=" // gitleaks:allow (test vector)
        );
        // the delivery id is the outbox row's, stable across every attempt
        assert_eq!(
            delivery_id(Uuid::parse_str("0192a0b0-0000-7000-8000-000000000000").unwrap()),
            id
        );
    }

    /// The endpoint is recorded WITHOUT its query string: a tenant may carry a token there and
    /// `provision_outbox.last_error` is plaintext. The port is kept because it distinguishes two
    /// subscriptions on one host.
    #[test]
    fn the_recorded_endpoint_drops_the_query() {
        assert_eq!(
            redacted_endpoint("https://helpdesk.example.com/hooks/abc?token=sekrit").as_deref(),
            Some("https://helpdesk.example.com/hooks/abc")
        );
        assert_eq!(
            redacted_endpoint("https://helpdesk.example.com:8443/hooks/abc#frag").as_deref(),
            Some("https://helpdesk.example.com:8443/hooks/abc")
        );
        assert_eq!(
            redacted_endpoint("http://10.1.2.3/live").as_deref(),
            Some("http://10.1.2.3/live")
        );
        assert_eq!(redacted_endpoint("not a url"), None);
    }

    #[test]
    fn status_classification_is_the_drainers() {
        let verdict = |result: SendResult| classify(&result, 0, 12, 0);
        assert!(matches!(
            verdict(http_result(200, None)),
            Verdict::Succeeded(_)
        ));
        assert!(matches!(
            verdict(http_result(500, None)),
            Verdict::Retry { .. }
        ));
        assert!(matches!(
            verdict(http_result(429, Some(3))),
            Verdict::Retry { .. }
        ));
        assert!(matches!(
            verdict(http_result(400, None)),
            Verdict::FailFast(_)
        ));
        assert!(matches!(
            verdict(SendResult::Transport("timeout".into())),
            Verdict::Retry { .. }
        ));
    }

    #[test]
    fn a_payload_without_a_subscription_id_gives_up() {
        for payload in [
            json!({}),
            json!(null),
            json!([]),
            json!({"subscription_id": 7}),
            json!({"subscription_id": "not a uuid"}),
        ] {
            assert_eq!(subscription_id(&payload), None, "{payload}");
        }
        assert!(matches!(
            classify(&SendResult::Fail(INVALID_PAYLOAD), 0, 12, 0),
            Verdict::FailFast(_)
        ));
    }

    #[test]
    fn a_whsec_presentation_is_decoded_and_a_raw_secret_is_its_bytes() {
        let raw = b"0123456789abcdef0123456789abcdef";
        let presented = format!(
            "whsec_{}",
            base64::engine::general_purpose::STANDARD.encode(raw)
        );
        assert_eq!(secret_bytes(&presented).unwrap(), raw.to_vec());
        assert_eq!(
            secret_bytes("plain-secret").unwrap(),
            b"plain-secret".to_vec()
        );
        assert!(secret_bytes("  ").is_err());
        assert!(secret_bytes("whsec_%%%").is_err());
    }
}

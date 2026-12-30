//! The customer side of a web chat conversation's later messages (B7): a staff reply, a handover notice or a CSAT
//! ask the edge accepted (`POST /internal/deliver`) is published here, on the job's fan-out (crate::sse_hub: Redis
//! Pub/Sub when `REDIS_URL` is set, so every agent-api replica sees it; else this process's hub), and agent-edge's
//! customer stream reads it back through
//!
//! ```text
//! GET /api/internal/channel/webchat/conversations/{conversation_id}/events?tenant=&job_id=&binding_id=   (EdgeKey)
//!     SSE `message` {id, kind, text, name?} (SSE id = `id`), opened by an `open` comment, keep-alive 15 s
//! ```
//!
//! so any edge replica serves any customer: the edge holds no fan-out of its own (and has no Redis). The binding is
//! checked like the history read (an enabled, verified web chat customer binding of that tenant and job) and the
//! conversation must have arrived on it, else 404 `binding_not_found` / `conversation_not_found`. Frames are lossy
//! like every Pub/Sub frame: the message is stored first and the widget re-reads the history on every (re)connect.
//! The stream ends when the Redis link drops or the subscriber lags; the edge then ends the customer's stream and
//! the browser reconnects. These frames (event `webchat`) never reach the staff feeds. Text is customer data: never
//! logged. Only what the edge accepted is published here, so a staff note (SW T3, never delivered) never is; the
//! staff feeds' `message` frames (notes included) are not `webchat` frames and never reach this stream.
//!
//! Bounds: at most [`MAX_STREAMS`] streams per process ([`STREAM_SLOTS`]; a full process answers 503 `unavailable`
//! with `Retry-After`), and a stream holds no database connection: the binding and conversation are checked once,
//! up front, and the connection goes back to the pool before the first frame. The edge caps streams per
//! conversation (crate::channels::webchat).
use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::edge_link::DeliverKind;
use super::internal::{self, EdgeKey};
use super::store;
use crate::attachments::AttachmentRef;
use crate::channels::connector::{Outbound, outbound_text};
use crate::channels::webchat::CHANNEL;
use crate::error::{ApiError, ApiPath, ApiQuery, ApiResult};
use crate::interaction::{ConversationRef, Scope};
use crate::runtime::{Env, Scope as BusScope};
use crate::sse_hub;
use crate::state::AppState;

/// The hub event of a web chat delivery (in crate::sse_hub::CHAT_EVENTS; kept off the staff feeds).
pub const EVENT: &str = "webchat";
/// The hub event of the sign-in prompt (B4 visitor gate): the customer stream sends it as SSE `sign_in`
/// `{"url": <sign_in_url>|null}`. Kept off the staff feeds like [`EVENT`].
pub const SIGN_IN_EVENT: &str = "webchat_sign_in";
const KEEPALIVE: Duration = Duration::from_secs(15);
/// Open web chat streams per agent-api process.
pub const MAX_STREAMS: usize = 1000;
/// The most stored deliveries one stream open replays after its `Last-Event-ID`.
const REPLAY_LIMIT: i64 = 200;
/// The `Retry-After` of a full process.
const FULL_RETRY_S: u64 = 5;
/// One permit per open stream, held by the stream until it ends.
pub static STREAM_SLOTS: Semaphore = Semaphore::const_new(MAX_STREAMS);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/internal/channel/webchat/conversations/{conversation_id}/events",
            get(events),
        )
        .route(
            "/api/internal/channel/webchat/conversations/{conversation_id}/surfaces",
            get(surfaces),
        )
}

/// `GET …/surfaces` (edge → core): the conversation's stored A2UI surfaces, oldest first, so the customer stream can
/// replay them before any text and an inbound action can be validated against them. Same edge key and binding check
/// as the stream.
async fn surfaces(
    _k: EdgeKey,
    State(st): State<AppState>,
    ApiPath(conversation_id): ApiPath<String>,
    ApiQuery(q): ApiQuery<StreamQuery>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    internal::checked_binding(
        &st,
        q.binding_id,
        CHANNEL,
        "customer",
        q.tenant,
        q.job_id,
        None,
    )
    .await?;
    if !on_binding(&st, &q, &conversation_id).await? {
        return Err(ApiError::Missing(
            "conversation_not_found",
            "No such conversation on this binding.".into(),
        ));
    }
    let rows = super::surface::load(&st, q.tenant, q.job_id, &conversation_id).await?;
    let surfaces: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|row| json!({"surfaceId": row.surface_id, "operations": row.operations}))
        .collect();
    Ok(axum::Json(json!({"surfaces": surfaces})))
}

/// The customer-facing kind of a delivery, as the widget reads it.
fn wire_kind(kind: DeliverKind) -> &'static str {
    match kind {
        DeliverKind::Text => "text",
        DeliverKind::HandoverNotice => "handover_notice",
        DeliverKind::CsatRequest => "csat_request",
    }
}

/// After the edge accepted `kind`/`text` for `cref` (its `external_id`, the event id): publish it to the
/// conversation's customer stream when `cref` is a web chat. A no-op for any other channel. The text is what the
/// edge's connectors send for the same message (crate::channels::connector::outbound_text), so a handover notice
/// reads the same on every channel. `name` is a staff reply's customer-facing author name
/// (crate::conversations::staff::customer_facing_name); a blank one is dropped.
#[allow(clippy::too_many_arguments)]
pub async fn published(
    st: &AppState,
    s: &Scope,
    conversation_id: &str,
    cref: &ConversationRef,
    kind: DeliverKind,
    text: &str,
    name: Option<&str>,
    external_id: &str,
    eta_minutes: Option<u32>,
    retry_after_s: Option<u64>,
) {
    published_with_attachments(
        st,
        s,
        conversation_id,
        cref,
        kind,
        text,
        name,
        external_id,
        &[],
        eta_minutes,
        retry_after_s,
    )
    .await;
}

/// [`published`] for a staff reply that carries files (SW-9): the frame gains `attachments` (refs only; the widget
/// fetches the bytes through the edge). A reply of only files (no text) is still published. `retry_after_s`, when
/// present on a directly delivered answer (e.g. `answer_sweeper` → `staff::notify_customer`), rides the customer
/// frame so the widget backs off for the requested interval. The synchronous webchat turn reply is returned by the
/// edge's HTTP JSON/header (core-linked) or in-process JSON/header/SSE `done` frame instead; it does not publish a
/// customer SSE frame.
#[allow(clippy::too_many_arguments)]
pub async fn published_with_attachments(
    st: &AppState,
    s: &Scope,
    conversation_id: &str,
    cref: &ConversationRef,
    kind: DeliverKind,
    text: &str,
    name: Option<&str>,
    external_id: &str,
    attachments: &[AttachmentRef],
    eta_minutes: Option<u32>,
    retry_after_s: Option<u64>,
) {
    if cref.channel != CHANNEL {
        return;
    }
    let msg = match kind {
        DeliverKind::Text => Outbound::Text(text.to_string()),
        DeliverKind::HandoverNotice => Outbound::HandoverNotice {
            text: text.to_string(),
            eta_minutes,
        },
        DeliverKind::CsatRequest => Outbound::CsatRequest {
            text: text.to_string(),
        },
    };
    let text = outbound_text(&msg).unwrap_or_default();
    if text.is_empty() && attachments.is_empty() {
        return;
    }
    let id = if external_id.is_empty() {
        format!("m_{}", Uuid::now_v7().simple())
    } else {
        external_id.to_string()
    };
    let scope = match BusScope::new(s.tenant, s.job_key.clone(), Env::Prod) {
        Ok(scope) => scope,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "webchat_stream_scope_invalid");
            return;
        }
    };
    let mut data = json!({"id": id, "kind": wire_kind(kind), "text": text});
    if let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) {
        data["name"] = json!(n);
    }
    if !attachments.is_empty() {
        data["attachments"] = json!(attachments);
    }
    if let Some(eta) = eta_minutes {
        data["eta_minutes"] = json!(eta);
    }
    if let Some(s) = retry_after_s {
        data["retry_after_s"] = json!(s);
    }
    sse_hub::publish(st, &scope, s.job_id, conversation_id, EVENT, data).await;
}

/// Publish one A2UI 1.0 surface on a web chat conversation's customer stream: `{id, kind:"surface", text:"",
/// surface:[…]}`. `payload` is the frame's envelope list; [`super::surface::apply`] reduces it against the stored
/// base through the A2UI accumulator (create replaces, patches append, delete removes), stores the resulting
/// cumulative envelopes first, and only then publishes the cumulative snapshot. A state failure is logged and
/// returned as `Err`: the frame is never published if it could not be stored (a reconnect could not replay it and an
/// inbound action could not be validated). The text is empty by design: the surface is data, never model-generated
/// HTML.
pub async fn published_surface(
    st: &AppState,
    s: &Scope,
    conversation_id: &str,
    channel: &str,
    surface_id: &str,
    payload: &serde_json::Value,
    external_id: &str,
) -> Result<(), String> {
    if channel != CHANNEL || surface_id.is_empty() {
        return Ok(());
    }
    let Some(operations) = payload.as_array() else {
        return Ok(());
    };
    // Persist first: a reconnect replays from this row, and an inbound action is validated against it.
    let to_publish = match super::surface::apply(
        st,
        s.tenant,
        s.job_id,
        conversation_id,
        surface_id,
        operations,
    )
    .await
    {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return Ok(()),
        Err(e) => {
            tracing::warn!(error = %e, "webchat_surface_store_failed");
            return Err(e.to_string());
        }
    };
    let scope = match BusScope::new(s.tenant, s.job_key.clone(), Env::Prod) {
        Ok(scope) => scope,
        Err(e) => {
            let error = format!("{e:#}");
            tracing::warn!(error = %error, "webchat_surface_scope_invalid");
            return Err(error);
        }
    };
    let data = surface_frame(external_id, &to_publish);
    sse_hub::publish(st, &scope, s.job_id, conversation_id, EVENT, data).await;
    Ok(())
}

/// Publish one A2UI surface on the staff test chat's conversation stream (`routes::chat`, conversation channel
/// `staff`): the same `{id, kind:"surface", text:"", surface:[…]}` frame shape as the customer stream, sent as the
/// conversation feed's `message` event with a stable id (`srf_<surfaceId>`) so re-showing a template updates the
/// same surface. Stored first through the accumulator, like [`published_surface`], so an inbound card action is
/// validated against the stored cumulative surface and a frame is not published when storing it fails.
pub async fn published_staff_surface(
    st: &AppState,
    s: &Scope,
    conversation_id: &str,
    surface_id: &str,
    payload: &serde_json::Value,
    external_id: &str,
) -> Result<(), String> {
    if surface_id.is_empty() {
        return Ok(());
    }
    let Some(operations) = payload.as_array() else {
        return Ok(());
    };
    let to_publish = match super::surface::apply(
        st,
        s.tenant,
        s.job_id,
        conversation_id,
        surface_id,
        operations,
    )
    .await
    {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return Ok(()),
        Err(e) => {
            tracing::warn!(error = %e, "webchat_surface_store_failed");
            return Err(e.to_string());
        }
    };
    let id = if external_id.is_empty() {
        format!("srf_{surface_id}")
    } else {
        external_id.to_string()
    };
    let mut data = surface_frame(&id, &to_publish);
    data["conversation_id"] = json!(conversation_id);
    data["at_ms"] = json!(super::now_ms());
    super::staff::publish(st, s, conversation_id, "message", data).await;
    Ok(())
}

/// The stream frame of one surface. Pure, so the wire shape is tested without a hub.
pub fn surface_frame(external_id: &str, payload: &serde_json::Value) -> serde_json::Value {
    let id = if external_id.is_empty() {
        format!("m_{}", Uuid::now_v7().simple())
    } else {
        external_id.to_string()
    };
    json!({"id": id, "kind": "surface", "text": "", "surface": payload})
}

/// The binding's `settings.identity.sign_in_url` when it is a plain http(s) URL, else `None`.
pub fn clean_sign_in_url(settings: &serde_json::Value) -> Option<String> {
    let u = settings.pointer("/identity/sign_in_url")?.as_str()?.trim();
    let ok = u.len() <= 2048
        && (u.starts_with("https://") || u.starts_with("http://"))
        && !u.chars().any(|c| c.is_control() || c.is_whitespace());
    ok.then(|| u.to_string())
}

#[derive(Deserialize)]
struct StreamQuery {
    tenant: Uuid,
    job_id: Uuid,
    binding_id: Uuid,
}

/// The conversation arrived on the query's binding (as the history read checks). Its own transaction, committed
/// before it returns: no stream holds a database connection.
async fn on_binding(st: &AppState, q: &StreamQuery, conversation_id: &str) -> ApiResult<bool> {
    let mut tx = store::begin_job(&st.db, q.tenant, q.job_id).await?;
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_conversation_refs \
                         WHERE conversation_id = $1 AND side = 'customer' AND route->>'binding_id' = $2)",
    )
    .bind(conversation_id)
    .bind(q.binding_id.to_string())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

/// `GET /api/internal/channel/webchat/conversations/{conversation_id}/events` (see the module doc).
async fn events(
    _k: EdgeKey,
    State(st): State<AppState>,
    headers: HeaderMap,
    ApiPath(conversation_id): ApiPath<String>,
    ApiQuery(q): ApiQuery<StreamQuery>,
) -> ApiResult<Response> {
    // first, so a full process costs no database round trip
    let Ok(slot) = STREAM_SLOTS.try_acquire() else {
        return Err(ApiError::Unavailable(
            "unavailable",
            "Too many open web chat streams; try again shortly.".into(),
            Some(FULL_RETRY_S),
        ));
    };
    let job_key = internal::checked_binding(
        &st,
        q.binding_id,
        CHANNEL,
        "customer",
        q.tenant,
        q.job_id,
        None,
    )
    .await?;
    if !on_binding(&st, &q, &conversation_id).await? {
        return Err(ApiError::Missing(
            "conversation_not_found",
            "No such conversation on this binding.".into(),
        ));
    }
    // the hub first, then the replay and the bridge: nothing published meanwhile is missed
    let rx = st.events.subscribe();
    // A reconnect carries the last frame it saw (`msg/<message_id>`): replay the deliveries stored after it before
    // the live fan-out, which is lossy. The connection is taken for the replay only, never held by the stream.
    let last = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let replayed = match last {
        None => Vec::new(),
        Some(last) => {
            let mut tx = store::begin_job(&st.db, q.tenant, q.job_id).await?;
            let rows = match last
                .strip_prefix("msg/")
                .and_then(|id| Uuid::parse_str(id).ok())
            {
                Some(after) => {
                    store::delivered_after(&mut tx, &conversation_id, after, REPLAY_LIMIT).await?
                }
                // The last frame was a surface: its id is not a message cursor. Replay the newest deliveries;
                // the page dedupes what it already rendered by the frame id it saw.
                None => store::recent_delivered(&mut tx, &conversation_id, REPLAY_LIMIT).await?,
            };
            tx.commit().await?;
            rows.into_iter()
                .map(|m| {
                    let id = format!("msg/{}", m.message_id);
                    Event::default()
                        .event("message")
                        .id(id.clone())
                        .data(json!({"id": id, "kind": "text", "text": m.text}).to_string())
                })
                .collect::<Vec<_>>()
        }
    };
    let replayed = stream::iter(replayed);
    let up = sse_hub::upstream_for(&st, q.tenant, q.job_id, &job_key).await;
    let frames = sse_hub::frames(
        rx,
        up,
        q.tenant,
        q.job_id,
        Some(conversation_id),
        Vec::new(),
    )
    .filter(|f| std::future::ready(f.event == EVENT || f.event == SIGN_IN_EVENT));
    let open = stream::once(std::future::ready(Event::default().comment("open")));
    // the slot is the stream's: it is freed when the stream ends or the edge goes away
    let events = open.chain(replayed).chain(frames.map(move |f| {
        let _slot = &slot;
        if f.event == SIGN_IN_EVENT {
            return Event::default()
                .event("sign_in")
                .data(json!({"url": f.data["url"]}).to_string());
        }
        let id = f.data["id"]
            .as_str()
            .filter(|i| !i.chars().any(char::is_control))
            .unwrap_or_default()
            .to_string();
        Event::default()
            .event("message")
            .id(id)
            .data(f.data.to_string())
    }));
    let mut r = Sse::new(events.map(Ok::<_, Infallible>))
        .keep_alive(KeepAlive::new().interval(KEEPALIVE))
        .into_response();
    r.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_kinds_are_the_widgets() {
        assert_eq!(wire_kind(DeliverKind::Text), "text");
        assert_eq!(wire_kind(DeliverKind::HandoverNotice), "handover_notice");
        assert_eq!(wire_kind(DeliverKind::CsatRequest), "csat_request");
        assert!(sse_hub::CHAT_EVENTS.contains(&EVENT));
        assert!(sse_hub::CHAT_EVENTS.contains(&SIGN_IN_EVENT));
    }

    #[test]
    fn a_surface_frame_is_data_with_empty_text() {
        let payload = json!([{"createSurface": {"surfaceId": "card", "components": []}}]);
        let frame = surface_frame("m_7", &payload);
        assert_eq!(frame["id"], "m_7");
        assert_eq!(frame["kind"], "surface");
        assert_eq!(frame["text"], "");
        assert_eq!(frame["surface"], payload);
        // an absent id is minted, never empty (axum refuses an empty SSE id it cannot address)
        let minted = surface_frame("", &payload);
        assert!(
            minted["id"]
                .as_str()
                .is_some_and(|i| i.starts_with("m_") && i.len() > 4)
        );
    }

    #[test]
    fn sign_in_url_is_a_plain_http_url_or_none() {
        let of = |u: serde_json::Value| clean_sign_in_url(&json!({"identity": {"sign_in_url": u}}));
        assert_eq!(
            of(json!("https://shop.example/login")).as_deref(),
            Some("https://shop.example/login")
        );
        assert_eq!(of(json!("javascript:alert(1)")), None);
        assert_eq!(of(json!("https://a.example/x y")), None);
        assert_eq!(of(json!(5)), None);
        assert_eq!(clean_sign_in_url(&json!({})), None);
    }
}

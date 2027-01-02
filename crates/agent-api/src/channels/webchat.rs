//! The phase-A customer web chat on the public edge (`chat.nonagentic.ai`, plan B11; B9 T4–T8 later). Stateless:
//! the widget keeps the conversation in the visitor's browser (sessionStorage) and sends its recent turns with each
//! message, so this module stores nothing but in-process rate-limit buckets. B9 adds sessions, Party and CSAT behind
//! the same widget and URLs.
//!
//! ```text
//! POST    /api/webchat/sessions   {widget_key, turnstile_token?} → 201 {session_token, expires_at, display,
//!                                 csat_enabled} (B13); 428 turnstile_required {site_key} | 403 turnstile_failed (B14)
//! OPTIONS /api/webchat/sessions   CORS preflight
//! POST    /api/webchat/messages   {widget_key, visitor_id, message_id, messages:[{role,text}], stream?}
//!                                 → {text} | SSE delta…done; `message_id` (required, `[A-Za-z0-9_-]{8,64}`) is the
//!                                 retry dedupe key — a retried request with the same id is not appended, answered
//!                                 or metered again (R-03)
//!                                 (`Authorization: Bearer <session_token>`; required on a core binding, B13)
//! OPTIONS /api/webchat/messages   CORS preflight (exact allow-listed origins, no cookies)
//! GET     /webchat/widget.js      the embeddable widget's stable URL: 302 to the versioned file
//! GET     /webchat/widget/<version>.js  the widget bytes, `immutable` (the version is their sha256)
//! GET     /webchat/demo?key=wk_…  a page embedding the widget for one configured key (the owner's live test);
//!                                 `#assertion=<jwt>` in its fragment (an admin test as a known customer, minted by
//!                                 core's `…/channel-bindings/{id}/test-session`) is handed to the widget by demo.js
//! GET     /webchat/demo.js        the demo page's tiny bridge (same origin, so the strict CSP needs no inline script)
//! ```
//!
//! Env: `WEBCHAT_BINDINGS` (widget key → job, crate::channels::bindings), `WEBCHAT_ALLOWED_ORIGINS` (comma list of
//! `https://host[:port]` or `http://localhost[:port]`), optional `WEBCHAT_PUBLIC_URL` (the edge's own origin, default
//! [`DEFAULT_PUBLIC_URL`], always allowed so the demo page works). Unconfigured → every route here is 404
//! `web_chat_not_configured`.
//!
//! Customer text is data: it never reaches a log line or a metric label. A client IP lives only as a salted sha256
//! key of the in-memory limiter.
//!
//! B12, with the core seam configured (crate::channels::core): the message route sends only the last message to
//! agent-api's `inbound` and answers JSON `{status, text, conversation_id, token}`; with `stream: true` it opens an
//! SSE stream at once (`: connected`, keep-alive 15 s), so a slow turn (up to core's 180 s reply wait) stays under
//! Cloudflare's 125 s proxy read timeout (HTTP 524), then writes one `delta` with the answer text and a `done` frame
//! carrying the same public fields (status, kind, conversation_id, token, citations, retry_after_s) — or one `error`
//! `{code}` frame. The first answer issues the conversation id (`wc_` + the first 32 hex of sha256(session id), B13;
//! `wc_` + uuid v7 without a session) and a token (`<core conversation id>.<HMAC>`, key derived from
//! `EDGE_INTERNAL_KEY` for purpose `webchat`) that the widget keeps in sessionStorage and sends back. Later messages
//! (staff replies, notices, CSAT) arrive on
//!
//! ```text
//! GET /api/webchat/conversations/{id}/events[?last_event_id=]    SSE `: connected`, then `message`
//!                                                                {id, kind, text, name?}; keep-alive 15 s
//! GET /api/webchat/conversations/{id}/messages[?after_ms=]       the stored history (reconnect), from core
//! ```
//!
//! Every conversation route takes the conversation token in `X-Webchat-Token` and the session as the Bearer.
//!
//! The stream is agent-api's (crate::conversations::webchat_stream): after the token check the edge proxies
//! `GET /api/internal/channel/webchat/conversations/{core id}/events` and re-emits only well-formed `message`
//! events, so any edge replica serves any customer (the edge keeps no fan-out and has no Redis). `/internal/deliver`
//! of a web chat only accepts the message and names its id; agent-api publishes it. Core unreachable → a 200 stream
//! that asks the browser to retry in 5 s and ends; core silent for [`UPSTREAM_IDLE`] (it sends a keep-alive every
//! 15 s) or its stream ended → the stream ends and the browser reconnects (the history read covers any gap; a
//! reconnect's `Last-Event-ID` header or `last_event_id` query parameter asks core to replay the deliveries stored
//! after it). An upstream chunk that would exceed the unparsed-buffer cap is a truncated answer: one `error`
//! `{code: "upstream_overflow"}` event, then the same end and reconnect. At most
//! [`MAX_STREAMS_PER_CONVERSATION`] streams per conversation per replica (headroom for two tabs, a reload and the
//! brief overlap while a closed stream is released); one more is 429 `rate_limited` with `Retry-After`, before core
//! is asked. The widget reads `Retry-After` and backs off exponentially (webchat_stream_client.js), never
//! tight-looping. An env (`WEBCHAT_BINDINGS`) key has no core conversation and so no stream. Web chat bindings may
//! also come from core (`settings.allowed_origins`).
//!
//! B13 sessions: on a core binding the session route asks agent-api (`POST /api/internal/channel/webchat/sessions`
//! with the origin and an `ip_hash`), which stores the session and its durable limits in Postgres; the token is
//! `<session_id>.<base64url secret>` and every message carries it as a Bearer, with party `wc:<session_id>`.
//! agent-api's 401/403/429/503 pass through 1:1 (429 with `Retry-After`). An env (`WEBCHAT_BINDINGS`) key gets a
//! stateless edge-signed token of the same shape (per-process key: a restart invalidates it and the widget opens a
//! new session) and keeps the in-process limits only. The in-process limits stay the first line on both paths.
//! `ip_hash` = hex `sha256(salt ‖ ip)`, salt `WEBCHAT_IP_HASH_SALT`, else derived from `EDGE_INTERNAL_KEY`.
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::convert::Infallible;
use std::hash::Hash;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, RawQuery, State};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request};
use axum::http::header::{
    ACCEPT_LANGUAGE, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
    AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY,
    CONTENT_TYPE, LOCATION, ORIGIN, REFERRER_POLICY, RETRY_AFTER, USER_AGENT, VARY,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use base64::Engine;
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::bindings;
use super::connector::{ChannelKind, ConversationRef, Outbound, Side, outbound_text};
use super::core::{
    AttachmentUploadError, CoreError, CoreLink, HistoryScope, InboundReq, InboundResp, InternalKey,
    SeamError, WebChatSessionCheckReq, WebChatSessionReq, WebChatSessionResp,
    WebChatSessionStateReq, WireParty,
};
use super::edge::{EdgeState, not_available_code};
use crate::attachments::AttachmentRef;
use crate::error::ApiError;
use crate::interaction::a2ui;
use crate::interaction::collect;
use crate::interaction::model::{
    BackendError, BackendEvent, InteractionRequest, Message, Party, Role, Scope,
};

/// The interaction channel of every web chat request.
pub const CHANNEL: &str = "web_chat";
/// The edge's public origin when `WEBCHAT_PUBLIC_URL` is unset.
pub const DEFAULT_PUBLIC_URL: &str = "https://chat.nonagentic.ai";
/// The request header that carries the conversation token.
pub const TOKEN_HEADER: &str = "x-webchat-token";
/// A message body above this is 413 before parsing.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// The most recent messages forwarded per request; older ones are dropped.
pub const MAX_HISTORY: usize = 20;
/// D100 defaults: per client IP 30 messages / 10 min and 10 new visitor ids / hour; per widget key 300 / min.
pub const IP_MESSAGES: (u32, Duration) = (30, Duration::from_secs(10 * 60));
pub const IP_NEW_VISITORS: (u32, Duration) = (10, Duration::from_secs(60 * 60));
pub const WIDGET_MESSAGES: (u32, Duration) = (300, Duration::from_secs(60));
/// Limiter keys kept per bucket map; beyond it idle buckets are dropped, and if that is not enough the map restarts
/// (fail open: a flood of distinct keys must not lock out every new visitor; the widget bucket still bounds cost).
pub const MAX_LIMITER_KEYS: usize = 100_000;

const WIDGET_JS: &str = concat!(
    include_str!("webchat_markdown.js"),
    "\n",
    include_str!("webchat_stream_client.js"),
    "\n",
    include_str!("webchat_surface.js"),
    "\n",
    include_str!("webchat_widget.js")
);
/// Replaced in [`WIDGET_JS`] by the configured public URL (the widget's API base when its own `src` is unreadable).
const PUBLIC_URL_PLACEHOLDER: &str = "__WEBCHAT_PUBLIC_URL__";
/// The demo page's CSP; Cloudflare's challenge origin is allowed for a binding with Turnstile on (B14 §2).
const DEMO_CSP: &str = "default-src 'self'; script-src 'self' https://challenges.cloudflare.com; \
     frame-src https://challenges.cloudflare.com; connect-src 'self'; img-src 'self' blob:; style-src 'self' 'unsafe-inline'";

#[derive(Clone, Debug)]
pub struct WebChatConfig {
    /// Widget key (`wk_` + 24 × `[a-z2-7]`) → the job it answers as.
    pub bindings: BTreeMap<String, Scope>,
    /// Exact origins allowed to call the API (lowercase, no trailing slash).
    pub allowed_origins: BTreeSet<String>,
    /// The edge's own origin (no trailing slash); implicitly allowed.
    pub public_url: String,
}

/// `(config, missing names)`. Off (None) unless `WEBCHAT_BINDINGS` (≥ 1 binding) and `WEBCHAT_ALLOWED_ORIGINS` are
/// both set; a set but malformed value fails the boot by name, never echoing the value.
pub fn config_from(
    trimmed: &impl Fn(&str) -> Option<String>,
) -> Result<(Option<WebChatConfig>, Vec<&'static str>)> {
    let public_url = match trimmed("WEBCHAT_PUBLIC_URL") {
        None => DEFAULT_PUBLIC_URL.to_string(),
        Some(v) => normalize_origin(&v).ok_or_else(|| {
            anyhow!("WEBCHAT_PUBLIC_URL must be an origin like https://chat.example.com (no path)")
        })?,
    };
    let raw_bindings = trimmed("WEBCHAT_BINDINGS");
    let bindings = bindings::parse("WEBCHAT_BINDINGS", raw_bindings.as_deref())?;
    if raw_bindings.is_some() && bindings.is_empty() {
        anyhow::bail!("WEBCHAT_BINDINGS must bind at least one widget key");
    }
    if !bindings.keys().all(|k| valid_widget_key(k)) {
        anyhow::bail!(
            "WEBCHAT_BINDINGS: every external_id must be a widget key: wk_ followed by 24 characters of [a-z2-7]"
        );
    }
    let allowed_origins = match trimmed("WEBCHAT_ALLOWED_ORIGINS") {
        None => None,
        Some(raw) => {
            let mut set = BTreeSet::new();
            for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                let o = normalize_origin(entry).ok_or_else(|| {
                    anyhow!(
                        "WEBCHAT_ALLOWED_ORIGINS: every entry must be an exact origin, https://host[:port] or \
                         http://localhost[:port]"
                    )
                })?;
                set.insert(o);
            }
            if set.is_empty() {
                anyhow::bail!("WEBCHAT_ALLOWED_ORIGINS must name at least one origin");
            }
            Some(set)
        }
    };
    let mut missing = Vec::new();
    if bindings.is_empty() {
        missing.push("WEBCHAT_BINDINGS");
    }
    let Some(allowed_origins) = allowed_origins else {
        missing.push("WEBCHAT_ALLOWED_ORIGINS");
        return Ok((None, missing));
    };
    if !missing.is_empty() {
        return Ok((None, missing));
    }
    Ok((
        Some(WebChatConfig {
            bindings,
            allowed_origins,
            public_url,
        }),
        missing,
    ))
}

/// `wk_` + 24 characters of `[a-z2-7]` (base32, lowercase).
pub fn valid_widget_key(k: &str) -> bool {
    k.strip_prefix("wk_")
        .is_some_and(|r| r.len() == 24 && r.bytes().all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7')))
}

/// `^[A-Za-z0-9_-]{8,64}$`.
pub fn valid_visitor_id(v: &str) -> bool {
    (8..=64).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// R-03: the message id is required and well-shaped. Core keys its retry dedupe on it
/// (`conversations::internal`, `turn`), so a missing or defaulted id would let a retried HTTP request append,
/// answer and meter the same message twice.
fn valid_message_id(m: Option<&str>) -> bool {
    m.is_some_and(valid_visitor_id)
}

/// The origin in its canonical form (lowercase, no trailing slash), or None unless it is `https://host[:port]` or
/// `http://localhost[:port]`.
pub fn normalize_origin(raw: &str) -> Option<String> {
    let o = raw.trim().to_ascii_lowercase();
    let o = o.strip_suffix('/').unwrap_or(&o).to_string();
    let (rest, https) = match o.strip_prefix("https://") {
        Some(r) => (r, true),
        None => (o.strip_prefix("http://")?, false),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if let Some(p) = port {
        let ok = !p.is_empty()
            && p.len() <= 5
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65_535).contains(&n));
        if !ok {
            return None;
        }
    }
    let host_ok = if https {
        valid_host(host)
    } else {
        host == "localhost"
    };
    host_ok.then_some(o)
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The token key's purpose (crate::channels::core::InternalKey::derive).
pub const TOKEN_PURPOSE: &str = "webchat";
/// The purpose the `ip_hash` salt is derived for when `WEBCHAT_IP_HASH_SALT` is unset.
pub const IP_HASH_PURPOSE: &str = "webchat-ip-hash";
/// How long an env-binding session claims to live (stateless: reported to the widget, not enforced).
pub const ENV_SESSION_TTL_HOURS: i64 = 24;
/// The longest accepted session token.
const MAX_SESSION_TOKEN: usize = 256;

/// The session id of a `<session_id>.<base64url secret>` token (`[A-Za-z0-9_-]{8,64}` before the first `.`), or
/// None when the token is not of that shape.
pub fn session_id_of(token: &str) -> Option<&str> {
    if token.len() > MAX_SESSION_TOKEN {
        return None;
    }
    let (id, secret) = token.split_once('.')?;
    let secret_ok = !secret.is_empty()
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    (valid_visitor_id(id) && secret_ok).then_some(id)
}

/// `Authorization: Bearer <token>`.
fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}
/// SSE keep-alive comment interval.
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// The longest agent-api's stream may stay silent (three of its keep-alives) before the edge ends the customer's.
pub const UPSTREAM_IDLE: Duration = Duration::from_secs(45);
/// The `retry` an unreachable core's stream asks of the browser.
pub const UPSTREAM_RETRY: Duration = Duration::from_secs(5);
/// Unparsed bytes of agent-api's stream above this end it (one event is a few KiB).
const UPSTREAM_MAX_BUFFER: usize = 256 * 1024;
/// Concurrent customer streams of one conversation on one edge replica. A reload, a second tab and the brief overlap
/// while a closed SSE connection is being released all count at once, so 2 refused ordinary reloads; 8 keeps the
/// per-conversation DoS guard while leaving room for normal browsing.
pub const MAX_STREAMS_PER_CONVERSATION: usize = 8;
/// The longest `Last-Event-ID` cursor relayed to core.
const MAX_LAST_EVENT_ID: usize = 256;
/// The `Retry-After` of a stream refused for that cap.
const STREAM_RETRY_S: u64 = 5;
/// A staff display name on an SSE event is cut to this many characters.
const MAX_NAME_CHARS: usize = 80;
/// The first SSE frame, sent the moment the stream opens: proxies (Cloudflare, istio) and hyper hold the response
/// head until a body chunk exists, so without it the stream only "connects" with the first keep-alive.
pub const SSE_OPEN_COMMENT: &str = "connected";

/// `wc_` + a uuid v7 (32 lowercase hex characters).
pub fn new_conversation_id() -> String {
    format!("wc_{}", Uuid::now_v7().simple())
}

/// The conversation id of a session's messages sent without a conversation token: `wc_` + the first 32 hex
/// characters of `sha256(session id)`. A first message resent before the widget holds its token (its answer failed or
/// was lost), or two first messages at once, so land in the session's one conversation instead of minting new ones.
pub fn session_conversation_id(session_id: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, session_id.as_bytes());
    format!("wc_{}", &hex::encode(d.as_ref())[..32])
}

pub fn valid_conversation_id(s: &str) -> bool {
    s.strip_prefix("wc_")
        .is_some_and(|r| r.len() == 32 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn token_mac(key: &InternalKey, conversation_id: &str, core_id: &str) -> ring::hmac::Tag {
    ring::hmac::sign(
        &key.derive(TOKEN_PURPOSE),
        format!("wc|{conversation_id}|{core_id}").as_bytes(),
    )
}

/// `<core conversation id>.<base64url HMAC>`: binds the web chat id to agent-api's conversation.
pub fn issue_token(key: &InternalKey, conversation_id: &str, core_id: &str) -> String {
    let mac = token_mac(key, conversation_id, core_id);
    format!(
        "{core_id}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.as_ref())
    )
}

/// The core conversation id a valid token names; `None` for any mismatch (constant-time).
pub fn verify_token(key: &InternalKey, conversation_id: &str, token: &str) -> Option<String> {
    let (core_id, mac) = token.rsplit_once('.')?;
    let mac = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(mac)
        .ok()?;
    ring::hmac::verify(
        &key.derive(TOKEN_PURPOSE),
        format!("wc|{conversation_id}|{core_id}").as_bytes(),
        &mac,
    )
    .ok()?;
    (!core_id.is_empty()).then(|| core_id.to_string())
}

/// One message pushed to a web chat conversation's SSE stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HubEvent {
    pub id: String,
    /// `text` | `handover_notice` | `csat_request` | `surface`.
    pub kind: &'static str,
    pub text: String,
    /// The staff member's display name on a staff reply (never an email or a sub); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// SW-9: the files of a staff reply (refs only; the widget fetches the bytes through the edge).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    /// A2UI 1.0: the surface's cumulative envelopes on a `surface` frame. Absent on every other kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<serde_json::Value>,
    /// A customer-facing `Retry-After` hint in seconds, when the delivery carried one (e.g. a throttled answer the
    /// sweeper delivered after its accept). The widget backs off and disables send for the interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
}

/// The id of a message the edge accepted for a web chat (`/internal/deliver`): `m_` + a uuid v7.
pub fn new_event_id() -> String {
    format!("m_{}", Uuid::now_v7().simple())
}

/// The `data` of one SSE event block of agent-api's stream as a [`HubEvent`]; `None` for a comment, a keep-alive or
/// anything malformed (dropped, never forwarded).
pub fn upstream_event(block: &str) -> Option<HubEvent> {
    let data: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    if data.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&data.join("\n")).ok()?;
    let kind = match v["kind"].as_str()? {
        "text" => "text",
        "handover_notice" => "handover_notice",
        "csat_request" => "csat_request",
        // A2UI 1.0: the surface's cumulative envelopes. A frame above the cap is dropped, never forwarded as a
        // truncated card (a widget cannot apply half a surface).
        "surface" => match v.get("surface") {
            Some(s) if s.is_array() && s.to_string().len() <= MAX_SURFACE_BYTES => "surface",
            _ => return None,
        },
        _ => return None,
    };
    // a staff reply of only files has no text
    let attachments: Vec<AttachmentRef> = v["attachments"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| serde_json::from_value::<AttachmentRef>(x.clone()).ok())
                .filter(|r| ALLOWED_MEDIA.contains(&r.media_type.as_str()))
                .take(MAX_REFS_PER_EVENT)
                .collect()
        })
        .unwrap_or_default();
    let surface = (kind == "surface")
        .then(|| v["surface"].clone())
        .filter(serde_json::Value::is_array);
    let text = match v["text"].as_str().filter(|t| !t.is_empty()) {
        Some(t) => t,
        None if !attachments.is_empty() || surface.is_some() => "",
        None => return None,
    };
    let retry_after_s = v["retry_after_s"]
        .as_u64()
        .filter(|s| *s > 0)
        .map(|s| s.min(300));
    Some(HubEvent {
        // an SSE id never carries a control character (axum refuses one)
        id: v["id"]
            .as_str()
            .filter(|i| !i.chars().any(char::is_control))
            .unwrap_or_default()
            .to_string(),
        kind,
        text: text.to_string(),
        name: v["name"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| n.chars().take(MAX_NAME_CHARS).collect()),
        attachments,
        surface,
        retry_after_s,
    })
}

/// The largest A2UI envelope list relayed on a surface frame (a card's cumulative operations, not its media).
const MAX_SURFACE_BYTES: usize = 64 * 1024;

/// The media types an attachment may have on the wire (core's re-encoded images and safe PDFs).
const ALLOWED_MEDIA: [&str; 4] = ["image/jpeg", "image/png", "image/webp", "application/pdf"];
/// Refs relayed per stream event (a staff reply carries at most 5).
const MAX_REFS_PER_EVENT: usize = 5;
/// An attachment upload body above this is refused before it is buffered (core caps the file at 10 MiB).
pub const MAX_UPLOAD_BYTES: usize = 11 * 1024 * 1024;
/// Attachments one customer message carries.
pub const MAX_MESSAGE_ATTACHMENTS: usize = 3;

/// The longest sign-in URL relayed to the widget.
const MAX_SIGN_IN_URL: usize = 2048;

/// B7: `Some(url)` when `block` is agent-api's `sign_in` event (SSE event name `sign_in`, or a `kind` of `sign_in`),
/// `url` being the binding's sign-in URL when it sent a well-formed plain http(s) one (never a `javascript:` link).
/// `None` for any other block.
pub fn upstream_sign_in(block: &str) -> Option<Option<String>> {
    let named = block
        .lines()
        .filter_map(|l| l.strip_prefix("event:"))
        .any(|e| e.trim() == "sign_in");
    let data: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    let v: serde_json::Value = serde_json::from_str(&data.join("\n")).unwrap_or_default();
    if !named && v["kind"].as_str() != Some("sign_in") {
        return None;
    }
    Some(
        v["url"]
            .as_str()
            .map(str::trim)
            .filter(|u| {
                u.len() <= MAX_SIGN_IN_URL
                    && (u.starts_with("https://") || u.starts_with("http://"))
                    && !u.chars().any(|c| c.is_control() || c.is_whitespace())
            })
            .map(str::to_string),
    )
}

/// The next complete event block (up to a blank line) of `buf`, removed from it.
fn next_block(buf: &mut Vec<u8>) -> Option<String> {
    let at = buf.windows(2).position(|w| w == b"\n\n")?;
    let block: Vec<u8> = buf.drain(..at + 2).collect();
    Some(String::from_utf8_lossy(&block[..at]).into_owned())
}

/// The configured web chat: its bindings, the CORS allow-list and the in-process limiters.
pub struct WebChat {
    cfg: WebChatConfig,
    /// The allow-list plus the edge's own origin.
    origins: BTreeSet<String>,
    widget_js: Bytes,
    /// The short hash of the SERVED bytes (`widget_js` after the public URL is substituted): the
    /// version in `/webchat/widget/<version>.js`. Per instance, because the bytes carry the URL.
    widget_version: String,
    /// Per-process salt for the IP keys (a bare sha256 of an IPv4 address is trivially reversed).
    salt: [u8; 16],
    /// `WEBCHAT_IP_HASH_SALT` (stable across restarts, so agent-api's durable per-IP limits hold).
    ip_hash_salt: Option<Vec<u8>>,
    /// Per-process key of the env-binding session tokens.
    session_key: ring::hmac::Key,
    limits: Mutex<Limits>,
    /// Open customer streams per conversation id ([`StreamSlot`]).
    streams: Mutex<HashMap<String, usize>>,
}

/// One open customer stream of a conversation; dropping it frees the slot.
pub struct StreamSlot {
    wc: Arc<WebChat>,
    conversation_id: String,
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut m = self.wc.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.conversation_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.conversation_id);
            }
        }
    }
}

impl WebChat {
    /// A stream slot of `conversation_id`, or `None` while it already has [`MAX_STREAMS_PER_CONVERSATION`].
    pub fn open_stream(self: &Arc<Self>, conversation_id: &str) -> Option<StreamSlot> {
        let mut m = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(conversation_id.to_string()).or_insert(0);
        if *n >= MAX_STREAMS_PER_CONVERSATION {
            return None;
        }
        *n += 1;
        Some(StreamSlot {
            wc: self.clone(),
            conversation_id: conversation_id.to_string(),
        })
    }

    pub fn new(cfg: WebChatConfig) -> Self {
        let mut origins = cfg.allowed_origins.clone();
        origins.insert(cfg.public_url.clone());
        let widget_js = Bytes::from(WIDGET_JS.replace(PUBLIC_URL_PLACEHOLDER, &cfg.public_url));
        let widget_version = widget_version_of(&widget_js);
        Self {
            cfg,
            origins,
            widget_js,
            widget_version,
            salt: uuid::Uuid::new_v4().into_bytes(),
            ip_hash_salt: std::env::var("WEBCHAT_IP_HASH_SALT")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(String::into_bytes),
            session_key: {
                let mut k = [0u8; 32];
                k[..16].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
                k[16..].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
                ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &k)
            },
            limits: Mutex::new(Limits::default()),
            streams: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &WebChatConfig {
        &self.cfg
    }

    /// The embed snippet for one widget key.
    pub fn snippet(&self, widget_key: &str) -> String {
        format!(
            r#"<script src="{}/webchat/widget.js" data-widget="{widget_key}" async></script>"#,
            self.cfg.public_url
        )
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        self.origins.contains(origin)
    }

    fn ip_key(&self, ip: &str) -> [u8; 32] {
        let mut c = ring::digest::Context::new(&ring::digest::SHA256);
        c.update(&self.salt);
        c.update(ip.as_bytes());
        let mut k = [0u8; 32];
        k.copy_from_slice(c.finish().as_ref());
        k
    }

    /// Hex `sha256(salt ‖ ip)` for agent-api: salt `WEBCHAT_IP_HASH_SALT`, else derived from the internal key, else
    /// (no core link) the per-process salt.
    pub fn ip_hash(&self, core: Option<&CoreLink>, ip: &str) -> String {
        let derived;
        let salt: &[u8] = match (&self.ip_hash_salt, core) {
            (Some(s), _) => s.as_slice(),
            (None, Some(c)) => {
                derived = ring::hmac::sign(&c.key.derive(IP_HASH_PURPOSE), b"salt");
                derived.as_ref()
            }
            (None, None) => &self.salt[..],
        };
        let mut c = ring::digest::Context::new(&ring::digest::SHA256);
        c.update(salt);
        c.update(ip.as_bytes());
        hex::encode(c.finish().as_ref())
    }

    fn session_mac(&self, widget_key: &str, session_id: &str) -> ring::hmac::Tag {
        ring::hmac::sign(
            &self.session_key,
            format!("wcs|{widget_key}|{session_id}").as_bytes(),
        )
    }

    /// An env-binding session: `(session id, "<session id>.<base64url HMAC>")`.
    pub fn issue_session(&self, widget_key: &str) -> (String, String) {
        let id = Uuid::new_v4().simple().to_string();
        let mac = self.session_mac(widget_key, &id);
        let token = format!(
            "{id}.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.as_ref())
        );
        (id, token)
    }

    /// The session id of a token this process issued for `widget_key`; None otherwise (constant-time).
    pub fn verify_session(&self, widget_key: &str, token: &str) -> Option<String> {
        let id = session_id_of(token)?;
        let (_, mac) = token.split_once('.')?;
        let mac = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(mac)
            .ok()?;
        ring::hmac::verify(
            &self.session_key,
            format!("wcs|{widget_key}|{id}").as_bytes(),
            &mac,
        )
        .ok()?;
        Some(id.to_string())
    }

    /// One new session from this IP (the in-process first line; agent-api holds the durable count on core).
    fn admit_session(&self, ip: &str) -> Result<(), u64> {
        self.check_session(ip)?;
        self.take_session(ip);
        Ok(())
    }

    /// Whether this IP may open a session now, taking nothing: the pre-filter before a core round-trip whose answer
    /// (428 `turnstile_required`, 403) must not cost the visitor a session.
    fn check_session(&self, ip: &str) -> Result<(), u64> {
        let ip = self.ip_key(ip);
        let mut l = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        l.ip_visitors.check(&ip, Instant::now())
    }

    /// Charge this IP one session (after core issued it). Concurrent creates that all passed [`Self::check_session`]
    /// may drive the bucket below zero, which only lengthens the wait.
    fn take_session(&self, ip: &str) {
        let ip = self.ip_key(ip);
        let mut l = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        l.ip_visitors.take(&ip);
    }

    /// Take one message from every bucket that applies, or none and the seconds to wait. `visitor` None = the
    /// message carries a session, whose creation already took the new-visitor token.
    fn admit(&self, ip: &str, widget_key: &str, visitor: Option<&str>) -> Result<(), u64> {
        let ip = self.ip_key(ip);
        let now = Instant::now();
        let mut l = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        let widget = widget_key.to_string();
        let seen_key = (ip, visitor.unwrap_or_default().to_string());
        let new_visitor = visitor.is_some()
            && !l
                .seen
                .get(&seen_key)
                .is_some_and(|t| now.duration_since(*t) < IP_NEW_VISITORS.1);
        let mut wait = 0u64;
        for w in [
            l.ip_messages.check(&ip, now).err(),
            l.widget_messages.check(&widget, now).err(),
            if new_visitor {
                l.ip_visitors.check(&ip, now).err()
            } else {
                None
            },
        ]
        .into_iter()
        .flatten()
        {
            wait = wait.max(w);
        }
        if wait > 0 {
            return Err(wait);
        }
        l.ip_messages.take(&ip);
        l.widget_messages.take(&widget);
        if new_visitor {
            l.ip_visitors.take(&ip);
            if l.seen.len() >= MAX_LIMITER_KEYS && !l.seen.contains_key(&seen_key) {
                l.seen
                    .retain(|_, t| now.duration_since(*t) < IP_NEW_VISITORS.1);
                if l.seen.len() >= MAX_LIMITER_KEYS {
                    l.seen.clear();
                }
            }
        }
        if visitor.is_some() {
            l.seen.insert(seen_key, now);
        }
        Ok(())
    }
}

struct Limits {
    ip_messages: Buckets<[u8; 32]>,
    ip_visitors: Buckets<[u8; 32]>,
    widget_messages: Buckets<String>,
    /// (ip key, visitor id) → last seen: a visitor seen within the hour is not new.
    seen: HashMap<([u8; 32], String), Instant>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ip_messages: Buckets::new(IP_MESSAGES),
            ip_visitors: Buckets::new(IP_NEW_VISITORS),
            widget_messages: Buckets::new(WIDGET_MESSAGES),
            seen: HashMap::new(),
        }
    }
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Token buckets: `capacity` tokens, refilled continuously over `window`.
struct Buckets<K> {
    capacity: f64,
    window: Duration,
    map: HashMap<K, Bucket>,
}

impl<K: Hash + Eq + Clone> Buckets<K> {
    fn new((capacity, window): (u32, Duration)) -> Self {
        Self {
            capacity: f64::from(capacity),
            window,
            map: HashMap::new(),
        }
    }

    /// Refill the key's bucket; `Err(seconds)` when it holds less than one token.
    fn check(&mut self, k: &K, now: Instant) -> Result<(), u64> {
        if self.map.len() >= MAX_LIMITER_KEYS && !self.map.contains_key(k) {
            let window = self.window;
            self.map.retain(|_, b| now.duration_since(b.last) < window);
            if self.map.len() >= MAX_LIMITER_KEYS {
                self.map.clear();
            }
        }
        let (capacity, per_sec) = (self.capacity, self.capacity / self.window.as_secs_f64());
        let b = self.map.entry(k.clone()).or_insert(Bucket {
            tokens: capacity,
            last: now,
        });
        b.tokens = (b.tokens + now.duration_since(b.last).as_secs_f64() * per_sec).min(capacity);
        b.last = now;
        if b.tokens >= 1.0 {
            Ok(())
        } else {
            Err(((1.0 - b.tokens) / per_sec).ceil().max(1.0) as u64)
        }
    }

    fn take(&mut self, k: &K) {
        if let Some(b) = self.map.get_mut(k) {
            b.tokens -= 1.0;
        }
    }
}

/// The web chat routes (merged into the edge router before its state is attached).
pub fn routes() -> Router<EdgeState> {
    Router::new()
        .route("/api/webchat/sessions", post(sessions).options(preflight))
        .route("/api/webchat/messages", post(messages).options(preflight))
        .route(
            "/api/webchat/attachments",
            post(upload_attachment)
                .options(preflight)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route(
            "/api/webchat/conversations/{id}/attachments/{att}",
            get(fetch_attachment).options(preflight),
        )
        .route(
            "/api/webchat/conversations/{id}/events",
            get(events).options(preflight),
        )
        .route(
            "/api/webchat/conversations/{id}/agui",
            post(agui).options(preflight),
        )
        .route(
            "/api/webchat/conversations/{id}/messages",
            get(history).options(preflight),
        )
        .route("/webchat/widget.js", get(widget_js))
        .route("/webchat/widget/{file}", get(widget_js_versioned))
        .route("/webchat/demo", get(demo))
        .route("/webchat/demo.js", get(demo_js))
}

fn error(status: StatusCode, code: &'static str) -> Response {
    if status != StatusCode::NOT_FOUND {
        metrics::counter!("agent_edge_webchat_refused_total", "code" => code).increment(1);
    }
    (status, Json(json!({"error": {"code": code}}))).into_response()
}

fn not_configured() -> Response {
    error(StatusCode::NOT_FOUND, "web_chat_not_configured")
}

/// The request's `Origin` when it is allowed on this edge at all: the env allow-list (plus the edge's own origin), or
/// any core web chat binding's `settings.allowed_origins`. This is the pre-body gate only (the preflight has no body
/// naming a binding, and an upload names one in its multipart body); a data response is admitted by
/// [`allowed_origin_for`] for the binding it actually serves.
fn allowed_origin(st: &EdgeState, wc: &WebChat, headers: &HeaderMap) -> Option<HeaderValue> {
    let o = headers.get(ORIGIN)?;
    let s = o.to_str().ok()?;
    let ok = wc.origin_allowed(s)
        || st
            .bindings
            .of_kind(ChannelKind::WebChat, Side::Customer)
            .iter()
            .any(|b| b.allowed_origins().iter().any(|a| a == s));
    ok.then(|| o.clone())
}

/// The request's `Origin` when it is allowed for the binding being served (S-03): the env allow-list (plus the edge's
/// own origin) or that binding's own `settings.allowed_origins`. An empty list admits only the hosted test page (the
/// edge's own origin), never another tenant's allow-listed site.
fn allowed_origin_for(
    wc: &WebChat,
    headers: &HeaderMap,
    binding: &bindings::Binding,
) -> Option<HeaderValue> {
    let o = headers.get(ORIGIN)?;
    let s = o.to_str().ok()?;
    (wc.origin_allowed(s) || binding.allowed_origins().iter().any(|a| a == s)).then(|| o.clone())
}

fn with_cors(mut r: Response, origin: HeaderValue) -> Response {
    let h = r.headers_mut();
    h.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.append(VARY, HeaderValue::from_static("Origin"));
    h.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Retry-After"),
    );
    r
}

async fn preflight(State(st): State<EdgeState>, headers: HeaderMap) -> Response {
    let Some(wc) = st.webchat.as_deref() else {
        return not_configured();
    };
    let Some(origin) = allowed_origin(&st, wc, &headers) else {
        return error(StatusCode::FORBIDDEN, "origin_not_allowed");
    };
    let mut r = StatusCode::NO_CONTENT.into_response();
    let h = r.headers_mut();
    h.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.append(VARY, HeaderValue::from_static("Origin"));
    h.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    h.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type, authorization, x-webchat-token"),
    );
    h.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    r
}

fn rate_limited(wait: u64) -> Response {
    let mut r = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    r.headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from(wait.max(1)));
    r
}

/// agent-api's web chat refusals, 1:1 (B13 §3): 401 `widget_unknown` | `session_invalid`, 403 `origin_not_allowed` |
/// `session_blocked`, 429 `rate_limited` (+ `Retry-After`), 503 `unavailable`. None for anything else (the caller's
/// own mapping: an unknown 401/403 code is a seam fault, not the visitor's).
fn seam_refusal(status: u16, code: &str, retry_after_s: Option<u64>) -> Option<Response> {
    match (status, code) {
        (401, "widget_unknown") => Some(error(StatusCode::UNAUTHORIZED, "widget_unknown")),
        (401, "session_invalid") => Some(error(StatusCode::UNAUTHORIZED, "session_invalid")),
        // B7: a refused customer assertion, passed on unchanged (the widget asks its host once more, then goes anonymous)
        (401, "assertion_invalid") => Some(error(StatusCode::UNAUTHORIZED, "assertion_invalid")),
        (401, "assertion_replayed") => Some(error(StatusCode::UNAUTHORIZED, "assertion_replayed")),
        (403, "origin_not_allowed") => Some(error(StatusCode::FORBIDDEN, "origin_not_allowed")),
        (403, "session_blocked") => Some(error(StatusCode::FORBIDDEN, "session_blocked")),
        // SW-9: a file id that is not the conversation's own unsent upload, or too many of them
        (404, "not_found") => Some(error(StatusCode::NOT_FOUND, "not_found")),
        (422, "invalid_attachments" | "too_many_attachments") => Some(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_attachments",
        )),
        (413, "attachment_quota") => Some(error(StatusCode::PAYLOAD_TOO_LARGE, "attachment_quota")),
        (413, _) => Some(error(StatusCode::PAYLOAD_TOO_LARGE, "too_large")),
        (429, _) => Some(rate_limited(retry_after_s.unwrap_or(60))),
        (503, _) => Some(error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")),
        _ => None,
    }
}

/// The longest `turnstile_token` relayed (Cloudflare's are about 2 KiB).
const MAX_TURNSTILE_TOKEN: usize = 4096;

/// agent-api's Turnstile answers on session create (B14 §2), 1:1: 428 `turnstile_required {site_key}` (the widget
/// renders the challenge with that key and retries) and 403 `turnstile_failed`.
fn turnstile_refusal(status: u16, code: &str, site_key: Option<&str>) -> Option<Response> {
    match (status, code) {
        (428, "turnstile_required") => {
            metrics::counter!("agent_edge_webchat_refused_total", "code" => "turnstile_required")
                .increment(1);
            Some(
                (
                    StatusCode::PRECONDITION_REQUIRED,
                    Json(json!({"error": {"code": "turnstile_required", "site_key": site_key}})),
                )
                    .into_response(),
            )
        }
        (403, "turnstile_failed") => Some(error(StatusCode::FORBIDDEN, "turnstile_failed")),
        _ => None,
    }
}

#[derive(Deserialize)]
struct SessionBody {
    widget_key: String,
    /// B14 §2: the token of a solved Turnstile challenge, after a 428 `turnstile_required`.
    #[serde(default)]
    turnstile_token: Option<String>,
    /// B7: the token of a session the widget kept across a reload. The widget never stores the customer's name,
    /// so a resume asks for the session's own state instead of re-minting an assertion. Nothing is consumed.
    #[serde(default)]
    session: Option<String>,
    /// B7: the tenant's signed customer assertion (a JWT), verified by core only. Never logged, never stored here.
    #[serde(default)]
    customer_assertion: Option<String>,
    /// The page the widget opened on; core validates it against the admitted origin and stores attribution.
    #[serde(default)]
    page_url: Option<String>,
    /// The browser's `document.referrer`; core validates it and stores it as attribution.
    #[serde(default)]
    referrer: Option<String>,
    /// The visitor's requested reply locale; core validates it against the job's served languages.
    #[serde(default)]
    locale: Option<String>,
}

/// The browser's `Accept-Language` header, bounded and control-free: the locale fallback on session creation and
/// on message / AG-UI requests whose session has no stored locale yet.
fn accept_language(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(ACCEPT_LANGUAGE)?.to_str().ok()?.trim();
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(512).collect();
    (!clean.is_empty()).then_some(clean)
}

/// The browser's `User-Agent` header, bounded and control-free: the handover card's device line.
fn user_agent(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(USER_AGENT)?.to_str().ok()?.trim();
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(512).collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

/// `CF-IPCountry` (set by Cloudflare), bounded: a country hint shown beside the card's geo line.
fn cf_country(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("cf-ipcountry")?.to_str().ok()?.trim();
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(8).collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

/// The longest `customer_assertion` relayed (core's `webchat_identity::MAX_ASSERTION_BYTES`).
const MAX_ASSERTION_BYTES: usize = 2048;

/// `POST /api/webchat/sessions {widget_key, turnstile_token?, customer_assertion?}` → 201 `{session_token, expires_at, display,
/// csat_enabled, identified, greeting_name?, sign_in_url?}`; 428 `turnstile_required {site_key}` / 403
/// `turnstile_failed` on a binding with Turnstile on; 401 `assertion_invalid` | `assertion_replayed` from core.
async fn sessions(
    State(st): State<EdgeState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(wc) = st.webchat.clone() else {
        return not_configured();
    };
    let Some(admitted) = allowed_origin(&st, &wc, &headers) else {
        return error(StatusCode::FORBIDDEN, "origin_not_allowed");
    };
    let mut origin = Some(admitted);
    let peer = peer.map(|Extension(ConnectInfo(a))| a);
    // the body names the binding; `handle_session` clears `origin` when it does not allow this Origin (S-03)
    let r = handle_session(&st, &wc, peer, &headers, body, &mut origin).await;
    no_store(cors_opt(r, origin))
}

/// The widget's view of a session: the creation response and the resume response share it byte for byte, so a
/// reloaded widget sees exactly what it saw when the session opened (never the token's secret again: the widget
/// already holds it).
fn session_json(s: &WebChatSessionResp) -> serde_json::Value {
    json!({"session_token": s.session_token, "expires_at": s.expires_at,
           "display": s.display, "csat_enabled": s.csat_enabled, "attachments": s.attachments_enabled,
           "identified": s.identified, "greeting_name": s.greeting_name, "sign_in_url": s.sign_in_url,
           "locale": s.locale})
}

async fn handle_session(
    st: &EdgeState,
    wc: &WebChat,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    body: Body,
    origin: &mut Option<HeaderValue>,
) -> Response {
    let Ok(raw) = axum::body::to_bytes(body, 8 * 1024).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    };
    let Ok(b) = serde_json::from_slice::<SessionBody>(&raw) else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let turnstile_token = b.turnstile_token.as_deref().map(str::trim);
    if turnstile_token.is_some_and(|t| t.is_empty() || t.len() > MAX_TURNSTILE_TOKEN) {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    }
    let assertion = b.customer_assertion.as_deref();
    if assertion.is_some_and(|a| a.is_empty() || a.len() > MAX_ASSERTION_BYTES) {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    }
    let origin_str = headers
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let accept_language = accept_language(headers);
    let ip = client_ip(headers, peer);
    if wc.cfg.bindings.contains_key(&b.widget_key) {
        // an env binding has no per-binding allow-list: only the edge's own list applies (S-03)
        if !wc.origin_allowed(&origin_str) {
            *origin = None;
            return error(StatusCode::FORBIDDEN, "origin_not_allowed");
        }
        // an env binding has no core to verify with: an assertion is never honoured, so it is refused like a bad one
        if assertion.is_some() {
            return error(StatusCode::UNAUTHORIZED, "assertion_invalid");
        }
        if let Err(wait) = wc.admit_session(&ip) {
            return rate_limited(wait);
        }
        let (_, token) = wc.issue_session(&b.widget_key);
        let expires_at =
            (chrono::Utc::now() + chrono::TimeDelta::hours(ENV_SESSION_TTL_HOURS)).to_rfc3339();
        let locale = crate::knowledge::kinds::resolve_locale(
            b.locale.as_deref(),
            accept_language.as_deref(),
            &[],
        );
        metrics::counter!("agent_edge_webchat_sessions_total", "source" => "env").increment(1);
        return (
            StatusCode::CREATED,
            Json(
                json!({"session_token": token, "expires_at": expires_at, "display": {},
                "csat_enabled": false, "identified": false, "locale": locale}),
            ),
        )
            .into_response();
    }
    // a binding created since the last periodic pull: one rate-limited pull right away, not a 404 for up to 60 s
    let found = match st.core.as_deref() {
        Some(core) if valid_widget_key(&b.widget_key) => {
            st.bindings
                .find_or_refresh(ChannelKind::WebChat, Side::Customer, &b.widget_key, core)
                .await
        }
        _ => st
            .bindings
            .find(ChannelKind::WebChat, Side::Customer, &b.widget_key),
    };
    let Some(bd) = found else {
        return error(StatusCode::NOT_FOUND, "widget_not_found");
    };
    let (Some(binding_id), Some(core)) = (bd.id, st.core.as_deref()) else {
        return error(StatusCode::NOT_FOUND, "widget_not_found");
    };
    match allowed_origin_for(wc, headers, &bd) {
        Some(o) => *origin = Some(o),
        None => {
            *origin = None;
            return error(StatusCode::FORBIDDEN, "origin_not_allowed");
        }
    }
    // A resume: the widget kept its token across a reload and asks for the session's own state, so an identified
    // visitor keeps the name greeting without the browser storing the name. The token is the credential: no
    // assertion, no Turnstile, and no new session (nothing is taken from the creation budget; the flood check
    // still applies).
    if let Some(token) = b
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if session_id_of(token).is_none() {
            return error(StatusCode::BAD_REQUEST, "invalid_body");
        }
        if let Err(wait) = wc.check_session(&ip) {
            return rate_limited(wait);
        }
        let req = WebChatSessionStateReq {
            tenant: bd.scope.tenant,
            job_id: bd.scope.job_id,
            binding_id,
            session_token: token.to_string(),
        };
        return match core.webchat_session_state(&req).await {
            Ok(s) => {
                metrics::counter!("agent_edge_webchat_sessions_total", "source" => "resume")
                    .increment(1);
                (StatusCode::OK, Json(session_json(&s))).into_response()
            }
            Err(SeamError::Refused {
                status,
                code,
                retry_after_s,
                ..
            }) => seam_refusal(status, &code, retry_after_s).unwrap_or_else(|| {
                tracing::warn!(channel = CHANNEL, status, code = %code, "webchat_session_state_failed");
                error(StatusCode::BAD_GATEWAY, "upstream_error")
            }),
            Err(SeamError::Unavailable(r)) => {
                tracing::warn!(channel = CHANNEL, reason = %r, "webchat_session_state_failed");
                error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
            }
        };
    }
    // A pure check here (flood pre-filter); the token is taken only once core issued the session, so a 428
    // `turnstile_required` round-trip and its retry cost one session, not two.
    if let Err(wait) = wc.check_session(&ip) {
        return rate_limited(wait);
    }
    let req = WebChatSessionReq {
        binding_id,
        widget_key: b.widget_key.clone(),
        origin: origin_str,
        ip_hash: wc.ip_hash(Some(core), &ip),
        turnstile_token: turnstile_token.map(str::to_string),
        // siteverify's `remoteip`, and stored on the session for the handover card's visitor intel; the hash is
        // what the limits key on
        client_ip: (ip != "unknown").then(|| ip.clone()),
        user_agent: user_agent(headers),
        cf_country: cf_country(headers),
        customer_assertion: assertion.map(str::to_string),
        page_url: b
            .page_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 1000)
            .map(str::to_string),
        referrer: b
            .referrer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 1000)
            .map(str::to_string),
        locale: b
            .locale
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 32)
            .map(str::to_string),
        accept_language: accept_language.clone(),
    };
    match core.webchat_session(&req).await {
        Ok(s) if session_id_of(&s.session_token) == Some(s.session_id.as_str()) => {
            wc.take_session(&ip);
            metrics::counter!("agent_edge_webchat_sessions_total", "source" => "core").increment(1);
            (StatusCode::CREATED, Json(session_json(&s))).into_response()
        }
        Ok(_) => {
            tracing::warn!(channel = CHANNEL, "webchat_session_token_shape");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        }
        Err(SeamError::Refused {
            status,
            code,
            retry_after_s,
            site_key,
        }) => turnstile_refusal(status, &code, site_key.as_deref())
            .or_else(|| seam_refusal(status, &code, retry_after_s))
            .unwrap_or_else(|| {
                tracing::warn!(channel = CHANNEL, status, code = %code, "webchat_session_failed");
                error(StatusCode::BAD_GATEWAY, "upstream_error")
            }),
        Err(SeamError::Unavailable(r)) => {
            tracing::warn!(channel = CHANNEL, reason = %r, "webchat_session_failed");
            error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    }
}

#[derive(Deserialize)]
struct WireBody {
    widget_key: String,
    visitor_id: String,
    messages: Vec<WireMessage>,
    #[serde(default)]
    stream: bool,
    /// B12: the conversation id + token the first core answer issued.
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    token: Option<String>,
    /// B12: the widget's id for this message (`[A-Za-z0-9_-]{8,64}`), agent-api's retry dedupe key. Required
    /// (R-03): absent or malformed → 422 `invalid_message_id`, never defaulted, or a retry is a second message.
    #[serde(default)]
    message_id: Option<String>,
    /// SW-9: ids of the customer's uploaded files this message carries (at most [`MAX_MESSAGE_ATTACHMENTS`]).
    #[serde(default)]
    attachments: Vec<Uuid>,
    /// Web presence: an A2UI card action (`{surfaceId, name, sourceComponentId?, context?}`). Absent on a plain
    /// text turn; present but malformed is a refusal, never a text turn that looks like a click happened.
    #[serde(default)]
    action: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct WireMessage {
    role: String,
    text: String,
}

/// The peers allowed to set `CF-Connecting-IP`: loopback, RFC1918, link-local, IPv6 unique-local, and
/// the 100.64/10 shared range (the cluster, tailnet and cloudflared path). A public peer is a client
/// talking to the edge directly, so its header is a claim, not an observation.
fn trusted_proxy(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// `CF-Connecting-IP` (set by Cloudflare, which overwrites a client's own) when the socket peer is a
/// trusted proxy, else the socket peer itself. The header is parsed as an IP and never trusted from a
/// public peer: otherwise one client can pose as many and slip the per-IP limits. `X-Forwarded-For` is
/// ignored for the same reason.
pub(crate) fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    // `to_canonical`: a peer seen as ::ffff:10.0.0.1 is the IPv4 address for trust and for the key.
    let Some(peer) = peer.map(|a| a.ip().to_canonical()) else {
        return "unknown".to_string();
    };
    if trusted_proxy(peer)
        && let Some(ip) = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
    {
        return ip.to_canonical().to_string();
    }
    peer.to_string()
}

async fn messages(
    State(st): State<EdgeState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(wc) = st.webchat.clone() else {
        return not_configured();
    };
    let Some(admitted) = allowed_origin(&st, &wc, &headers) else {
        return error(StatusCode::FORBIDDEN, "origin_not_allowed");
    };
    let mut origin = Some(admitted);
    let peer = peer.map(|Extension(ConnectInfo(a))| a);
    // the body names the binding; `handle_message` clears `origin` when it does not allow this Origin (S-03)
    let r = handle_message(&st, &wc, peer, &headers, body, &mut origin).await;
    no_store(cors_opt(r, origin))
}

async fn handle_message(
    st: &EdgeState,
    wc: &WebChat,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    body: Body,
    origin: &mut Option<HeaderValue>,
) -> Response {
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > MAX_BODY_BYTES) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    }
    let Ok(raw) = axum::body::to_bytes(body, MAX_BODY_BYTES).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    };
    let Ok(b) = serde_json::from_slice::<WireBody>(&raw) else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let (scope, binding_id) = match wc.cfg.bindings.get(&b.widget_key) {
        Some(s) => {
            // an env binding has no per-binding allow-list: only the edge's own list applies (S-03)
            if !wc.origin_allowed(
                headers
                    .get(ORIGIN)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default(),
            ) {
                *origin = None;
                return error(StatusCode::FORBIDDEN, "origin_not_allowed");
            }
            (s.clone(), None)
        }
        None => {
            let Some(bd) = st
                .bindings
                .find(ChannelKind::WebChat, Side::Customer, &b.widget_key)
            else {
                return error(StatusCode::NOT_FOUND, "widget_not_found");
            };
            match allowed_origin_for(wc, headers, &bd) {
                Some(o) => *origin = Some(o),
                None => {
                    *origin = None;
                    return error(StatusCode::FORBIDDEN, "origin_not_allowed");
                }
            }
            (bd.scope, bd.id)
        }
    };
    let scope = &scope;
    if !valid_visitor_id(&b.visitor_id) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_visitor_id");
    }
    // R-03: required, never defaulted — core dedupes a retried request on this id, so generating one per request
    // would append, answer and meter a retry a second time.
    if !valid_message_id(b.message_id.as_deref()) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_message_id");
    }
    // B13: `(session id, token)`. A core binding requires a session (agent-api checks it); an env key accepts its
    // own edge-signed token, or none (a widget cached from before sessions).
    let presented = bearer(headers);
    let session = match (binding_id, presented) {
        (Some(_), Some(t)) => match session_id_of(&t).map(str::to_string) {
            Some(id) => Some((id, t)),
            None => return error(StatusCode::UNAUTHORIZED, "session_invalid"),
        },
        (Some(_), None) => return error(StatusCode::UNAUTHORIZED, "session_invalid"),
        (None, Some(t)) => match wc.verify_session(&b.widget_key, &t) {
            Some(id) => Some((id, t)),
            None => return error(StatusCode::UNAUTHORIZED, "session_invalid"),
        },
        (None, None) => None,
    };
    let ip = client_ip(headers, peer);
    let visitor = session.is_none().then_some(b.visitor_id.as_str());
    if let Err(wait) = wc.admit(&ip, &b.widget_key, visitor) {
        return rate_limited(wait);
    }
    let party_id = match &session {
        Some((id, _)) => format!("wc:{id}"),
        None => format!("wc:{}", b.visitor_id),
    };
    if b.attachments.len() > MAX_MESSAGE_ATTACHMENTS
        || (!b.attachments.is_empty() && st.core.is_none())
    {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_attachments");
    }
    // A card click is a turn of its own: the visitor posts the surface action with no typed text, and the
    // action's typed context becomes the turn's text below. Any other empty turn is still refused.
    let has_action = b.action.as_ref().is_some_and(|v| !v.is_null());
    let last_ok = b
        .messages
        .last()
        .is_some_and(|m| m.role == "user" && !m.text.trim().is_empty())
        || has_action;
    if !last_ok {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_messages");
    }
    if let Some(core) = st.core.as_ref() {
        let wire = WireSession {
            session_id: session.as_ref().map(|s| s.0.clone()),
            party_id,
            token: session.map(|s| s.1),
            ip_hash: wc.ip_hash(Some(&**core), &ip),
        };
        let accept_language = accept_language(headers);
        return core_message(core, &b, scope, binding_id, wire, accept_language).await;
    }
    // R-03: the message id is this route's retry dedupe key. In the in-process (no-core) path a retried POST must
    // return the accepted outcome without running (and metering) the turn a second time.
    let dedupe_key = format!(
        "{}:{}",
        b.widget_key,
        b.message_id.as_deref().unwrap_or_default()
    );
    if !st.dedupe.first_time(ChannelKind::WebChat, &dedupe_key) {
        if let Some(outcome) = st.dedupe.recall(ChannelKind::WebChat, &dedupe_key) {
            return Json(outcome).into_response();
        }
        return Json(json!({"status": "duplicate", "text": null})).into_response();
    }
    let mut input = Vec::with_capacity(b.messages.len());
    for m in b.messages {
        let role = match m.role.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => {
                st.dedupe.forget(ChannelKind::WebChat, &dedupe_key);
                return error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_messages");
            }
        };
        if !m.text.trim().is_empty() {
            input.push(Message::text(role, m.text));
        }
    }
    let excess = input.len().saturating_sub(MAX_HISTORY);
    input.drain(..excess);
    let mut req = InteractionRequest::new(scope, input);
    req.channel = CHANNEL.into();
    req.party = Some(Party::customer(party_id, None));
    // Over the input bound with history: drop the oldest turns until it fits (the last message alone may still be
    // 413).
    loop {
        match req.validate() {
            Ok(()) => break,
            Err(ApiError::TooLarge(..)) if req.input.len() > 1 => {
                req.input.remove(0);
            }
            Err(e) => {
                st.dedupe.forget(ChannelKind::WebChat, &dedupe_key);
                return e.into_response();
            }
        }
    }
    metrics::counter!("agent_edge_messages_total", "channel" => CHANNEL).increment(1);
    let events = st.backend.respond(req);
    if b.stream {
        return stream_answer_recorded(
            events,
            st.answer_deadline,
            Some(StreamRecord {
                dedupe: st.dedupe.clone(),
                key: dedupe_key,
                completed: false,
            }),
        );
    }
    match tokio::time::timeout(st.answer_deadline, collect(events)).await {
        Ok(Ok(r)) => {
            let citations = r
                .grounding
                .as_ref()
                .map(|g| public_citations(&g.sources))
                .unwrap_or_default();
            let mut body = json!({ "text": r.text });
            if !citations.is_empty() {
                body["citations"] = json!(citations);
            }
            if let Some(s) = r.retry_after_s {
                body["retry_after_s"] = json!(s);
            }
            st.dedupe
                .remember(ChannelKind::WebChat, &dedupe_key, body.clone());
            let mut resp = Json(body).into_response();
            if let Some(s) = r.retry_after_s {
                resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(s));
            }
            resp
        }
        Ok(Err(e)) => {
            st.dedupe.forget(ChannelKind::WebChat, &dedupe_key);
            let code = public_code(&e);
            tracing::warn!(channel = CHANNEL, code, error = %e, "channel_answer_failed");
            let (status, _) = ApiError::from(e).status_and_code();
            error(status, code)
        }
        Err(_) => {
            st.dedupe.forget(ChannelKind::WebChat, &dedupe_key);
            tracing::warn!(channel = CHANNEL, "channel_answer_timeout");
            error(StatusCode::GATEWAY_TIMEOUT, "timeout")
        }
    }
}

/// What the edge vouches for on a core web chat message (B13).
struct WireSession {
    /// The session id (core bindings always carry one).
    session_id: Option<String>,
    /// `wc:<session id>` (or `wc:<visitor id>` without a session).
    party_id: String,
    token: Option<String>,
    ip_hash: String,
}

/// Validate a card action against the surfaces THIS conversation stored. `Err` is the refusal to send: a
#[allow(clippy::result_large_err)] // the refusal is an axum Response; boxing it buys nothing at this call depth
/// present-but-wrong action never degrades into a text turn that looks like a click happened.
async fn checked_action(
    core: &CoreLink,
    raw: &serde_json::Value,
    conversation_id: &str,
    scope: HistoryScope,
) -> Result<a2ui::SurfaceAction, Response> {
    let parsed = match a2ui::parse_action(Some(raw)) {
        Ok(Some(action)) => action,
        Ok(None) => return Err(error(StatusCode::BAD_REQUEST, "a2ui_action_malformed")),
        Err(e) => return Err(error(StatusCode::BAD_REQUEST, e.code())),
    };
    let stored = match core.webchat_surfaces(conversation_id, scope).await {
        Ok(r) => r,
        // A conversation core does not hold cannot own the card either: the same refusal as an unknown surface.
        Err(CoreError::Code(c)) if c == "conversation_not_found" => {
            return Err(error(StatusCode::BAD_REQUEST, "unknown_surface_action"));
        }
        Err(_) => return Err(error(StatusCode::BAD_GATEWAY, "upstream_error")),
    };
    let Some(surface) = stored
        .surfaces
        .iter()
        .find(|s| s.surface_id == parsed.surface_id)
    else {
        return Err(error(StatusCode::BAD_REQUEST, "unknown_surface_action"));
    };
    if let Err(e) = a2ui::validate_action(&parsed, &surface.operations) {
        return Err(error(StatusCode::BAD_REQUEST, e.code()));
    }
    Ok(parsed)
}

/// One core web chat turn (B12 `/inbound`), shared by the JSON message route and the AG-UI run.
struct TurnReq<'a> {
    binding_id: Uuid,
    external_id: &'a str,
    scope: &'a Scope,
    conversation_id: &'a str,
    message_id: String,
    text: String,
    wire: WireSession,
    attachments: Vec<Uuid>,
    /// The request's `Accept-Language` header, the locale fallback when the session has none stored.
    accept_language: Option<String>,
}

/// What core said about a turn: `status` for the JSON route, the customer-facing `text`, the widget's special
/// `kind`, and core's own conversation id (the anchor of the conversation token).
struct TurnDone {
    status: &'static str,
    text: Option<String>,
    kind: Option<&'static str>,
    conversation_id: Option<String>,
    /// Core's citations for the answer, in core's shape (filtered by `public_citations` at the edge).
    citations: Vec<serde_json::Value>,
    /// Core's `Retry-After` seconds for a throttled turn, when the answer carried one.
    retry_after_s: Option<u64>,
}

/// A failed core turn: the edge's response for the JSON route, and the public error code the AG-UI route streams
/// in its terminal `RUN_ERROR` event.
struct TurnError {
    response: Response,
    code: String,
}

impl TurnError {
    fn new(response: Response, code: impl Into<String>) -> Self {
        Self {
            response,
            code: code.into(),
        }
    }
}

/// Run one turn through core; `Err` carries the edge's response and its public code.
#[allow(clippy::result_large_err)] // as checked_action: the error is the response to send
async fn core_turn(core: &CoreLink, t: TurnReq<'_>) -> Result<TurnDone, TurnError> {
    let req = InboundReq {
        binding_id: t.binding_id,
        kind: CHANNEL.into(),
        external_id: t.external_id.to_string(),
        tenant: t.scope.tenant,
        job_id: t.scope.job_id,
        job_key: t.scope.job_key.clone(),
        conversation: ConversationRef {
            channel: CHANNEL.into(),
            id: t.conversation_id.to_string(),
            route: BTreeMap::from([("widget_key".to_string(), t.external_id.to_string())]),
        },
        message_id: t.message_id,
        party: WireParty {
            id: t.wire.party_id,
            name: None,
            verified: false,
        },
        text: t.text,
        session_token: t.wire.token,
        ip_hash: Some(t.wire.ip_hash),
        accept_only: false,
        attachments: t.attachments,
        accept_language: t.accept_language,
    };
    let mut kind: Option<&'static str> = None;
    let mut retry_after_s: Option<u64> = None;
    let (status, text, conversation_id, citations) = match core.webchat_inbound(&req).await {
        Ok(InboundResp::Answered {
            conversation_id,
            text,
            citations,
            retry_after_s: retry,
            ..
        }) => {
            retry_after_s = retry;
            ("answered", Some(text), Some(conversation_id), citations)
        }
        Ok(InboundResp::Queued {
            conversation_id,
            notice,
            eta_minutes,
            text,
            ..
        }) => (
            "queued",
            notice
                .then(|| outbound_text(&Outbound::HandoverNotice { text, eta_minutes }))
                .flatten(),
            Some(conversation_id),
            Vec::new(),
        ),
        // B13: these carry the conversation too, so the widget gets its token on every answer (a first message
        // resent after a lost answer comes back `duplicate`: with the token it opens its stream and reloads history)
        Ok(InboundResp::CsatRecorded {
            text,
            conversation_id,
        }) => ("csat_recorded", Some(text), conversation_id, Vec::new()),
        // SW-6: the rating prompt; `kind` tells the widget to show its rating buttons
        Ok(InboundResp::CsatRequest {
            text,
            conversation_id,
        }) => {
            kind = Some("csat_request");
            ("csat_request", Some(text), conversation_id, Vec::new())
        }
        Ok(InboundResp::Duplicate { conversation_id }) => {
            ("duplicate", None, conversation_id, Vec::new())
        }
        // only an `accept_only` call (R6) is answered `accepted`; web chat never sends one
        Ok(InboundResp::Accepted {
            conversation_id, ..
        }) => ("accepted", None, Some(conversation_id), Vec::new()),
        Err(SeamError::Refused { code, .. }) if not_available_code(&code) => {
            return Err(TurnError::new(
                error(StatusCode::SERVICE_UNAVAILABLE, "not_available"),
                "not_available",
            ));
        }
        Err(SeamError::Refused {
            status,
            code,
            retry_after_s,
            ..
        }) => {
            if let Some(r) = seam_refusal(status, &code, retry_after_s) {
                return Err(TurnError::new(r, code));
            }
            tracing::warn!(channel = CHANNEL, status, code = %code, "channel_core_failed");
            return Err(TurnError::new(
                error(StatusCode::BAD_GATEWAY, "upstream_error"),
                "upstream_error",
            ));
        }
        Err(SeamError::Unavailable(r)) if r == "timeout" => {
            tracing::warn!(channel = CHANNEL, "channel_answer_timeout");
            return Err(TurnError::new(
                error(StatusCode::GATEWAY_TIMEOUT, "timeout"),
                "timeout",
            ));
        }
        Err(e) => {
            tracing::warn!(channel = CHANNEL, error = %e, "channel_core_failed");
            return Err(TurnError::new(
                error(StatusCode::BAD_GATEWAY, "upstream_error"),
                "upstream_error",
            ));
        }
    };
    // R-03: a retried message (`duplicate`) did not run a turn again and is not counted as a new message.
    if status != "duplicate" {
        metrics::counter!("agent_edge_messages_total", "channel" => CHANNEL).increment(1);
    }
    Ok(TurnDone {
        status,
        text,
        kind,
        conversation_id,
        citations,
        retry_after_s,
    })
}

/// B12: the last message through agent-api's `inbound`; JSON `{status, text, conversation_id, token}`, or with
/// `stream: true` the same public fields on an SSE stream that opens before core answers (see [`core_sse`]).
async fn core_message(
    core: &Arc<CoreLink>,
    b: &WireBody,
    scope: &Scope,
    binding_id: Option<Uuid>,
    wire: WireSession,
    accept_language: Option<String>,
) -> Response {
    // agent-api accepts web chat only on a known binding (an env widget key has none)
    let Some(binding_id) = binding_id else {
        return error(StatusCode::NOT_FOUND, "widget_not_found");
    };
    let presented = match (&b.conversation_id, &b.token) {
        (Some(c), Some(t)) => {
            let core_id = valid_conversation_id(c)
                .then(|| verify_token(&core.key, c, t))
                .flatten();
            // the token names the binding it was issued on: it is valid on that widget only
            let Some(core_id) = core_id.filter(|id| {
                id.rsplit_once('~').map(|(_, b)| b) == Some(binding_id.to_string().as_str())
            }) else {
                return error(StatusCode::FORBIDDEN, "invalid_token");
            };
            Some((c.clone(), core_id, t.clone()))
        }
        _ => None,
    };
    // no conversation token yet: the session's own id (a resent first message reuses it), else a fresh one
    let conversation_id = match (&presented, &wire.session_id) {
        (Some(p), _) => p.0.clone(),
        (None, Some(sid)) => session_conversation_id(sid),
        (None, None) => new_conversation_id(),
    };
    // validated in `handle_message` (R-03); there is no fallback id, or a retry would be a second message
    let Some(message_id) = b
        .message_id
        .clone()
        .filter(|m| valid_message_id(Some(m.as_str())))
    else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_message_id");
    };
    let mut text = b
        .messages
        .last()
        .map(|m| m.text.clone())
        .unwrap_or_default();
    // Web presence: a rendered card's action is validated against the surface THIS conversation stored, then carried
    // into the turn as data (never model-authored markup). A present-but-wrong action is refused; it never degrades
    // into a text turn that looks like a click happened.
    // The store is keyed by agent-api's conversation id; the widget's own id is the `<core id>~<binding>` half of the
    // presented token. Without a token no surface can exist yet.
    let action_conversation: &str = presented
        .as_ref()
        .and_then(|p| p.1.rsplit_once('~').map(|(core, _)| core))
        .unwrap_or(conversation_id.as_str());
    if let Some(raw) = b.action.as_ref().filter(|v| !v.is_null()) {
        let action = match checked_action(
            core,
            raw,
            action_conversation,
            HistoryScope {
                tenant: scope.tenant,
                job_id: scope.job_id,
                binding_id,
            },
        )
        .await
        {
            Ok(action) => action,
            Err(r) => return r,
        };
        text = a2ui::action_prompt(&action);
    }
    let presented_core = presented.as_ref().map(|p| p.1.clone());
    let presented_token = presented.map(|p| p.2);
    if b.stream {
        // A stream is HTTP 200 once its first frame is written, so a session refusal must come before it opens:
        // the same 401 `session_invalid` / 403 `session_blocked` / 503 the JSON route gets from `inbound`.
        // A core binding always carries the session Bearer (`wire.token`).
        if let Some(token) = wire.token.as_deref()
            && let Err(r) =
                stream_session_gate(core, scope, binding_id, token, presented_core.as_deref()).await
        {
            return r;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let core_for_turn = Arc::clone(core);
        let widget_key = b.widget_key.clone();
        let scope_for_turn = scope.clone();
        let wire_conversation_id = conversation_id.clone();
        let attachments = b.attachments.clone();
        tokio::spawn(async move {
            let done = core_turn(
                &core_for_turn,
                TurnReq {
                    binding_id,
                    external_id: &widget_key,
                    scope: &scope_for_turn,
                    conversation_id: &wire_conversation_id,
                    message_id,
                    text,
                    wire,
                    attachments,
                    accept_language,
                },
            )
            .await;
            let _ = tx.send(done);
        });
        return core_sse(
            Arc::clone(core),
            rx,
            binding_id,
            conversation_id,
            presented_token,
            KEEP_ALIVE,
        );
    }
    let done = match core_turn(
        core,
        TurnReq {
            binding_id,
            external_id: &b.widget_key,
            scope,
            conversation_id: &conversation_id,
            message_id,
            text,
            wire,
            attachments: b.attachments.clone(),
            accept_language,
        },
    )
    .await
    {
        Ok(done) => done,
        Err(e) => return e.response,
    };
    let token = match done.conversation_id {
        Some(id) => Some(issue_token(
            &core.key,
            &conversation_id,
            &format!("{id}~{binding_id}"),
        )),
        None => presented_token,
    };
    let conversation_id = token.as_ref().map(|_| conversation_id);
    let mut resp = Json(answer_body(
        done.status,
        done.text,
        done.kind,
        conversation_id,
        token,
        done.citations,
        done.retry_after_s,
    ))
    .into_response();
    if let Some(s) = done.retry_after_s {
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(s));
    }
    no_store(resp)
}

/// The session admission check a streaming core message runs before its stream opens: `inbound` answers the JSON
/// route's 401 `session_invalid` / 403 `session_blocked` / 503 only after it has checked the session, and a stream
/// already carries 200. `presented` is the conversation token's `<core conversation id>~<binding>` when the widget
/// sent one (checked against that conversation with the session-check route); on a first message the session-state
/// route checks the session itself. Read-only: nothing is consumed or slid. `Err` is the response to send.
#[allow(clippy::result_large_err)] // as checked_action: the error is the response to send
async fn stream_session_gate(
    core: &CoreLink,
    scope: &Scope,
    binding_id: Uuid,
    session_token: &str,
    presented: Option<&str>,
) -> Result<(), Response> {
    let check = match presented.and_then(|c| c.rsplit_once('~').map(|(conv, _)| conv.to_string())) {
        Some(core_conversation) => core
            .webchat_session_check(&WebChatSessionCheckReq {
                tenant: scope.tenant,
                job_id: scope.job_id,
                binding_id,
                conversation_id: core_conversation,
                session_token: session_token.to_string(),
            })
            .await
            .map(|_| ()),
        None => core
            .webchat_session_state(&WebChatSessionStateReq {
                tenant: scope.tenant,
                job_id: scope.job_id,
                binding_id,
                session_token: session_token.to_string(),
            })
            .await
            .map(|_| ()),
    };
    match check {
        Ok(()) => Ok(()),
        Err(SeamError::Refused {
            status,
            code,
            retry_after_s,
            ..
        }) => Err(seam_refusal(status, &code, retry_after_s).unwrap_or_else(|| {
            tracing::warn!(channel = CHANNEL, status, code = %code, "webchat_session_gate_failed");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        })),
        Err(SeamError::Unavailable(reason)) => {
            tracing::warn!(channel = CHANNEL, reason = %reason, "webchat_session_gate_failed");
            Err(error(StatusCode::SERVICE_UNAVAILABLE, "unavailable"))
        }
    }
}

/// The completion of a spawned core turn, delivered to its SSE stream.
type CoreTurnRx = tokio::sync::oneshot::Receiver<Result<TurnDone, TurnError>>;

/// The state of a core turn's SSE stream: the open comment, the one turn's completion, then its frames (one
/// `delta` and one `done`, or one `error`).
enum CoreStream {
    Opening(CoreTurnRx),
    Waiting(CoreTurnRx),
    Frames(VecDeque<Event>),
}

/// SSE for a core-backed message: `: connected` immediately (so the response head reaches Cloudflare and the
/// browser before the turn finishes), `: ` keep-alives every `keep_alive` while core runs the turn (axum's
/// keep-alive timer fires while the inner stream is pending), then the turn's `delta`/`done` frames — or one
/// `error` frame with the public code. The deadline bounds the turn inside core (`INBOUND_TIMEOUT`), well inside
/// the 300 s gateway route timeout; the keep-alive is what keeps Cloudflare's 125 s proxy read timeout from
/// answering 524 on a slow answer.
fn core_sse(
    core: Arc<CoreLink>,
    rx: CoreTurnRx,
    binding_id: Uuid,
    conversation_id: String,
    presented_token: Option<String>,
    keep_alive: Duration,
) -> Response {
    let frames = stream::unfold(CoreStream::Opening(rx), move |state| {
        let core = Arc::clone(&core);
        let conversation_id = conversation_id.clone();
        let presented_token = presented_token.clone();
        async move {
            match state {
                CoreStream::Opening(rx) => Some((
                    Event::default().comment(SSE_OPEN_COMMENT),
                    CoreStream::Waiting(rx),
                )),
                CoreStream::Waiting(rx) => {
                    let outcome = match rx.await {
                        Ok(outcome) => outcome,
                        Err(_) => Err(TurnError::new(
                            error(StatusCode::BAD_GATEWAY, "upstream_error"),
                            "upstream_error",
                        )),
                    };
                    let events = core_done_events(
                        outcome,
                        &core.key,
                        binding_id,
                        &conversation_id,
                        presented_token,
                    );
                    let mut queue: VecDeque<Event> = events.into();
                    queue.pop_front().map(|e| (e, CoreStream::Frames(queue)))
                }
                CoreStream::Frames(mut queue) => {
                    queue.pop_front().map(|e| (e, CoreStream::Frames(queue)))
                }
            }
        }
    });
    let mut r = Sse::new(frames.map(Ok::<_, Infallible>))
        .keep_alive(KeepAlive::new().interval(keep_alive))
        .into_response();
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store"),
    );
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

/// The SSE frames of one finished core turn: the answer text as one `delta` (when there is text), then one `done`
/// frame with the JSON answer's public fields (status, kind, conversation_id, token, public citations,
/// retry_after_s) — or one `error` frame carrying the public code and any `retry_after_s`. The `done` frame's
/// `conversation_id` and `token` are what the widget stores to open the conversation's stream and address later
/// messages.
fn core_done_events(
    outcome: Result<TurnDone, TurnError>,
    key: &InternalKey,
    binding_id: Uuid,
    conversation_id: &str,
    presented_token: Option<String>,
) -> Vec<Event> {
    let done = match outcome {
        Ok(done) => done,
        Err(e) => {
            let mut payload = serde_json::Map::new();
            payload.insert("code".into(), json!(e.code));
            if let Some(s) = e
                .response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                payload.insert("retry_after_s".into(), json!(s));
            }
            return vec![
                Event::default()
                    .event("error")
                    .data(serde_json::Value::Object(payload).to_string()),
            ];
        }
    };
    let token = match done.conversation_id {
        Some(id) => Some(issue_token(
            key,
            conversation_id,
            &format!("{id}~{binding_id}"),
        )),
        None => presented_token,
    };
    let conversation_id = token.as_ref().map(|_| conversation_id.to_string());
    let mut events = Vec::new();
    if let Some(text) = done.text.filter(|t| !t.is_empty()) {
        events.push(
            Event::default()
                .event("delta")
                .data(json!({"text": text}).to_string()),
        );
    }
    let mut payload = serde_json::Map::new();
    payload.insert("status".into(), json!(done.status));
    if let Some(kind) = done.kind {
        payload.insert("kind".into(), json!(kind));
    }
    if let Some(id) = conversation_id {
        payload.insert("conversation_id".into(), json!(id));
    }
    if let Some(t) = token {
        payload.insert("token".into(), json!(t));
    }
    let citations = public_citations(&done.citations);
    if !citations.is_empty() {
        payload.insert("citations".into(), json!(citations));
    }
    if let Some(s) = done.retry_after_s {
        payload.insert("retry_after_s".into(), json!(s));
    }
    events.push(
        Event::default()
            .event("done")
            .data(serde_json::Value::Object(payload).to_string()),
    );
    events
}

/// One AG-UI message: the standard RunAgentInput shape (`{id?, role, content}` where `content` is a string or an
/// array of parts with `text`) and the legacy `{role, text}` shape this platform shipped first.
#[derive(Deserialize)]
struct AguiMessage {
    role: String,
    #[serde(default)]
    #[allow(dead_code)]
    id: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
}

impl AguiMessage {
    /// The message's text: the legacy `text` when present, else `content` (a string, or the `text` parts of an
    /// array joined by newlines).
    fn text(&self) -> String {
        if let Some(t) = self
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return t.to_string();
        }
        match self.content.as_ref() {
            Some(serde_json::Value::String(s)) => s.trim().to_string(),
            Some(serde_json::Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| {
                    p.get("text")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| p.get("content").and_then(serde_json::Value::as_str))
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string(),
            Some(serde_json::Value::Object(o)) => o
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            _ => String::new(),
        }
    }
}

/// Standard AG-UI `RunAgentInput`, plus the legacy `a2uiAction` extension and an optional attachment id list.
/// `state`, `tools`, `context` and `forwardedProps` are accepted (and `state` echoed in `STATE_SNAPSHOT`).
#[derive(Deserialize)]
struct AguiBody {
    #[serde(rename = "threadId")]
    thread_id: String,
    #[serde(rename = "runId", default)]
    run_id: Option<String>,
    #[serde(default)]
    messages: Vec<AguiMessage>,
    #[serde(default)]
    state: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    tools: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    context: Option<serde_json::Value>,
    #[serde(rename = "forwardedProps", default)]
    forwarded_props: Option<serde_json::Value>,
    /// The card's click, validated against this conversation's stored surfaces before the turn opens.
    #[serde(rename = "a2uiAction", default)]
    action: Option<serde_json::Value>,
    /// Optional customer attachment ids carried by this run (same rule as `/messages`).
    #[serde(default)]
    attachments: Vec<Uuid>,
}

/// The core message id of one AG-UI run, deterministic from its `runId` (a retry with the same run is the same
/// message, never a second turn): `agui-<runId>` when it fits the message-id grammar, else a hash prefix.
fn agui_message_id(run: &str) -> String {
    let raw = format!("agui-{run}");
    if valid_message_id(Some(&raw)) {
        return raw;
    }
    let d = ring::digest::digest(&ring::digest::SHA256, run.as_bytes());
    format!("agui-{}", &hex::encode(d.as_ref())[..32])
}

/// The conversation's stored A2UI surfaces in the AG-UI route's shape (`surfaceId`, `operations`).
async fn load_agui_surfaces(
    core: &CoreLink,
    conversation_id: &str,
    scope: HistoryScope,
) -> Result<Vec<serde_json::Value>, CoreError> {
    Ok(core
        .webchat_surfaces(conversation_id, scope)
        .await?
        .surfaces
        .iter()
        .map(|s| json!({"surfaceId": s.surface_id, "operations": s.operations}))
        .collect())
}

fn agui_sse(events: Vec<serde_json::Value>) -> Response {
    let frames = stream::iter(
        events
            .into_iter()
            .map(|e| Ok::<_, Infallible>(Event::default().data(e.to_string()))),
    );
    let mut r = Sse::new(frames)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response();
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

/// The longest AG-UI run body relayed (a run carries the thread's recent messages).
const MAX_AGUI_BYTES: usize = 64 * 1024;

/// `POST /api/webchat/conversations/{id}/agui`: one AG-UI 1.0 run over the same turn pipeline. The response is an
/// SSE stream whose `data:` frames are AG-UI events (the event type lives in the JSON, as the protocol says). The
/// thread is this conversation; a run for another thread is refused before any turn opens.
async fn agui(
    State(st): State<EdgeState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (core_id, origin) = match conversation_access(&st, &headers, &id, query.as_deref()) {
        Ok(a) => a,
        Err((status, code)) => return error(status, code),
    };
    let Some(core) = st.core.as_deref() else {
        return not_configured();
    };
    let Some((core_conv, scope)) = core_scope(&st, &core_id) else {
        return cors_opt(error(StatusCode::NOT_FOUND, "widget_not_found"), origin);
    };
    if let Err(r) = session_proof(core, &headers, query.as_deref(), &scope, &core_conv).await {
        return cors_opt(r, origin);
    }
    let Ok(raw) = axum::body::to_bytes(body, MAX_AGUI_BYTES).await else {
        return cors_opt(
            error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            origin,
        );
    };
    let Ok(b) = serde_json::from_slice::<AguiBody>(&raw) else {
        return cors_opt(error(StatusCode::BAD_REQUEST, "invalid_json"), origin);
    };
    // The conversation token already names this conversation. A threadId that disagrees would run a turn against a
    // conversation the caller does not hold the token for.
    if b.thread_id.is_empty() || b.thread_id != id {
        return cors_opt(error(StatusCode::BAD_REQUEST, "thread_mismatch"), origin);
    }
    let session = bearer(&headers)
        .or_else(|| raw_param(query.as_deref(), "session"))
        .unwrap_or_default();
    let Some(sid) = session_id_of(&session) else {
        return cors_opt(error(StatusCode::UNAUTHORIZED, "session_invalid"), origin);
    };
    let mut text = b
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(AguiMessage::text)
        .unwrap_or_default();
    let action_raw = b.action.as_ref().filter(|v| !v.is_null()).or_else(|| {
        b.forwarded_props
            .as_ref()
            .and_then(|p| p.get("a2uiAction"))
            .filter(|v| !v.is_null())
    });
    if let Some(raw) = action_raw {
        let action = match checked_action(core, raw, &core_conv, scope).await {
            Ok(a) => a,
            Err(r) => return cors_opt(r, origin),
        };
        text = a2ui::action_prompt(&action);
    }
    if text.is_empty() {
        return cors_opt(error(StatusCode::BAD_REQUEST, "empty_message"), origin);
    }
    // Stored surfaces replay before any text, so a reload paints the cards without waiting for a turn.
    let surfaces_before = load_agui_surfaces(core, &core_conv, scope)
        .await
        .unwrap_or_default();
    let Some(binding) = token_binding(&st, &core_id) else {
        return cors_opt(error(StatusCode::NOT_FOUND, "widget_not_found"), origin);
    };
    let ip = client_ip(&headers, peer.map(|Extension(ConnectInfo(a))| a));
    let wire = WireSession {
        session_id: Some(sid.to_string()),
        party_id: format!("wc:{sid}"),
        token: Some(session),
        ip_hash: st
            .webchat
            .as_ref()
            .map(|wc| wc.ip_hash(Some(core), &ip))
            .unwrap_or_default(),
    };
    let run = b
        .run_id
        .clone()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(crate::interaction::agui::new_run_id);
    let accept_language = accept_language(&headers);
    let done = match core_turn(
        core,
        TurnReq {
            binding_id: scope.binding_id,
            external_id: &binding.external_id,
            scope: &binding.scope,
            conversation_id: &core_conv,
            message_id: agui_message_id(&run),
            text,
            wire,
            attachments: b.attachments.clone(),
            accept_language,
        },
    )
    .await
    {
        Ok(done) => done,
        Err(e) => {
            tracing::warn!(channel = CHANNEL, code = %e.code, "agui_turn_failed");
            let out = crate::interaction::agui::RunOutput {
                error: Some(e.code.as_str()),
                // the public `wc_…` conversation id the caller already holds — never core's internal id
                conversation_id: Some(id.as_str()),
                surfaces_before: &surfaces_before,
                state: b.state.clone(),
                ..Default::default()
            };
            let events = crate::interaction::agui::events(&id, &run, &out);
            return cors_opt(agui_sse(events), origin);
        }
    };
    // A surface shown during the run: reload the stored surfaces and let the event builder emit the new/changed
    // ones after the answer's text; a read failure keeps the pre-turn snapshots only.
    let surfaces_after = load_agui_surfaces(core, &core_conv, scope)
        .await
        .unwrap_or_else(|_| surfaces_before.clone());
    let citations = public_citations(&done.citations);
    // the reply's attachment references when core can list them (no internal message count goes on the wire)
    let history = core.history(&core_conv, scope, None).await.ok();
    let attachments: Vec<serde_json::Value> = history
        .as_ref()
        .and_then(|h| {
            h.messages
                .iter()
                .rev()
                .filter(|m| m.role == "agent" && !m.attachments.is_empty())
                .find_map(|m| serde_json::to_value(&m.attachments).ok())
        })
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let out = crate::interaction::agui::RunOutput {
        answer: done.text.as_deref(),
        error: None,
        // the public `wc_…` conversation id the caller already holds — never core's internal id
        conversation_id: Some(id.as_str()),
        surfaces_before: &surfaces_before,
        surfaces_after: &surfaces_after,
        citations: &citations,
        attachments: &attachments,
        state: b.state.clone(),
        status: Some(done.status),
        // no internal cursor (message count) on the public surface
        cursor: None,
    };
    let events = crate::interaction::agui::events(&id, &run, &out);
    cors_opt(agui_sse(events), origin)
}

/// The edge's JSON answer on a core-linked web chat: status, text, kind and conversation token, plus the
/// answer's citations in the visitor's shape (title and `provenance.source_url` only) when it named a document.
fn answer_body(
    status: &str,
    text: Option<String>,
    kind: Option<&str>,
    conversation_id: Option<String>,
    token: Option<String>,
    citations: Vec<serde_json::Value>,
    retry_after_s: Option<u64>,
) -> serde_json::Value {
    let mut body = json!({"status": status, "text": text, "kind": kind, "conversation_id": conversation_id, "token": token});
    let citations = public_citations(&citations);
    if !citations.is_empty() {
        body["citations"] = json!(citations);
    }
    if let Some(s) = retry_after_s {
        body["retry_after_s"] = json!(s);
    }
    body
}

/// One query parameter, percent-decoded: tokens are base64url + `.`/`~` + an id, `after_ms` digits. A browser
/// that re-encodes an existing query (URLSearchParams turns `~` into `%7E`) still names the same token.
fn raw_param(q: Option<&str>, name: &str) -> Option<String> {
    q?.split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

/// The SSE cursor a reconnect carries: the native EventSource's `Last-Event-ID` header, or the widget's
/// `last_event_id` query parameter (fetch cannot send the header without a CORS preflight). Only a short,
/// control-free cursor is relayed.
fn last_event_id(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    let clean = |v: &str| {
        let v = v.trim();
        (!v.is_empty() && v.len() <= MAX_LAST_EVENT_ID && !v.chars().any(char::is_control))
            .then(|| v.to_string())
    };
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(clean)
        .or_else(|| raw_param(query, "last_event_id").as_deref().and_then(clean))
}

/// `%XX` sequences decoded as UTF-8 (lossy). `+` is left as is: no web chat token or number uses it and form
/// encoding is not this query's grammar.
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(hi), Some(lo)) = (hex_val(b[i + 1]), hex_val(b[i + 2]))
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// The conversation's core id when the web chat is on with a core link, the id is well formed and the token
/// verifies; otherwise the error answer. The `Origin` must be allowed for the binding the token names (S-03): another
/// tenant's allow-listed site is not a CORS origin for this conversation, and a foreign one is 403.
/// The token is the [`TOKEN_HEADER`] header; when it is present, `?token=` is not read.
fn conversation_access(
    st: &EdgeState,
    headers: &HeaderMap,
    id: &str,
    query: Option<&str>,
) -> Result<(String, Option<HeaderValue>), (StatusCode, &'static str)> {
    let (Some(wc), Some(core)) = (st.webchat.as_deref(), st.core.as_deref()) else {
        return Err((StatusCode::NOT_FOUND, "web_chat_not_configured"));
    };
    let token = match headers.get(TOKEN_HEADER) {
        Some(v) => v.to_str().ok().map(str::to_string),
        // Still accepted: the homepage's agui-client.js and already open tabs send the query form.
        None => raw_param(query, "token"),
    };
    let core_id = token
        .filter(|_| valid_conversation_id(id))
        .and_then(|t| verify_token(&core.key, id, &t));
    let Some(core_id) = core_id else {
        return Err((StatusCode::FORBIDDEN, "invalid_token"));
    };
    // the token carries `<core conversation id>~<binding id>`: that binding, not any binding, owns the allow-list
    let Some(binding) = token_binding(st, &core_id) else {
        return Err((StatusCode::NOT_FOUND, "widget_not_found"));
    };
    let origin = match headers.get(ORIGIN) {
        None => None,
        Some(_) => match allowed_origin_for(wc, headers, &binding) {
            Some(o) => Some(o),
            None => return Err((StatusCode::FORBIDDEN, "origin_not_allowed")),
        },
    };
    Ok((core_id, origin))
}

fn cors_opt(r: Response, origin: Option<HeaderValue>) -> Response {
    match origin {
        Some(o) => with_cors(r, o),
        None => r,
    }
}

/// Visitor JSON responses carry private conversation data (and, on the message answer, the conversation token):
/// never let a cache store them (EDGE-03). An existing `Cache-Control` (SSE, AG-UI, attachments) is kept as set.
fn no_store(mut r: Response) -> Response {
    if !r.headers().contains_key(CACHE_CONTROL) {
        r.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    r
}

/// The edge binding a verified conversation token's id names (`<core conversation id>~<binding id>`); `None` when
/// the binding is no longer known.
fn token_binding(st: &EdgeState, token_core_id: &str) -> Option<bindings::Binding> {
    token_core_id
        .rsplit_once('~')
        .and_then(|(_, b)| Uuid::parse_str(b).ok())
        .and_then(|b| st.bindings.by_id(b))
}

/// The core conversation id and binding scope a verified token carries (`<core conversation id>~<binding id>`);
/// `None` when its binding is no longer known.
fn core_scope(st: &EdgeState, core_id: &str) -> Option<(String, HistoryScope)> {
    let (c, _) = core_id.rsplit_once('~')?;
    let b = token_binding(st, core_id)?;
    Some((
        c.to_string(),
        HistoryScope {
            tenant: b.scope.tenant,
            job_id: b.scope.job_id,
            binding_id: b.id?,
        },
    ))
}

/// Whether the admin currently allows customer files on the binding a conversation token (`<core id>~<binding id>`)
/// names, from the edge's binding cache. An unknown binding answers true: the history route refuses it anyway, and the
/// upload route is the authority on files.
fn customer_files_on(st: &EdgeState, token_core_id: &str) -> bool {
    token_binding(st, token_core_id)
        .map(|b| {
            crate::conversations::attachment_settings::Switches::of("web_chat", &b.settings)
                .customer
        })
        .unwrap_or(true)
}

/// A conversation token must not outlive its session: the stream and history also prove the SESSION. The session
/// token is the Bearer, or `?session=` from a client that still sends the query form; core checks it is known on
/// this binding, unexpired, not blocked and, for an identified session, inside `session_hours`. `Err` is the
/// answer to send.
#[allow(clippy::result_large_err)]
async fn session_proof(
    core: &CoreLink,
    headers: &HeaderMap,
    query: Option<&str>,
    scope: &HistoryScope,
    conversation_id: &str,
) -> Result<(), Response> {
    let token = bearer(headers)
        .or_else(|| raw_param(query, "session"))
        .filter(|t| session_id_of(t).is_some());
    let Some(session_token) = token else {
        return Err(error(StatusCode::UNAUTHORIZED, "session_invalid"));
    };
    let req = WebChatSessionCheckReq {
        tenant: scope.tenant,
        job_id: scope.job_id,
        binding_id: scope.binding_id,
        conversation_id: conversation_id.to_string(),
        session_token,
    };
    match core.webchat_session_check(&req).await {
        Ok(_) => Ok(()),
        Err(SeamError::Refused {
            status,
            code,
            retry_after_s,
            ..
        }) => Err(seam_refusal(status, &code, retry_after_s).unwrap_or_else(|| {
            tracing::warn!(channel = CHANNEL, status, code = %code, "webchat_session_check_failed");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        })),
        Err(SeamError::Unavailable(r)) => {
            tracing::warn!(channel = CHANNEL, reason = %r, "webchat_session_check_failed");
            Err(error(StatusCode::SERVICE_UNAVAILABLE, "unavailable"))
        }
    }
}

/// `POST /api/webchat/attachments`: multipart `file`, `conversation` (the id) and `token` (the conversation token),
/// session token as `Authorization: Bearer`. A body over [`MAX_UPLOAD_BYTES`] is refused from its `Content-Length`
/// before a byte is read, and the body stream is capped at the same size. Core validates and stores the file
/// (crate::conversations::webchat_attachments): 201 `{id, media_type, display_name, byte_size, width?, height?}`;
/// 422 `attachment_refused {reason}`, 413 `attachment_quota` | `too_large`, 429, 401 `session_invalid`, 403.
async fn upload_attachment(State(st): State<EdgeState>, req: Request) -> Response {
    let Some(wc) = st.webchat.as_deref() else {
        return not_configured();
    };
    let headers = req.headers().clone();
    let Some(admitted) = allowed_origin(&st, wc, &headers) else {
        return error(StatusCode::FORBIDDEN, "origin_not_allowed");
    };
    let mut origin = Some(admitted);
    // the multipart body names the conversation, and so the binding; `handle_upload` narrows `origin` to it (S-03)
    let r = handle_upload(&st, &headers, req, &mut origin).await;
    cors_opt(r, origin)
}

async fn handle_upload(
    st: &EdgeState,
    headers: &HeaderMap,
    req: Request,
    origin: &mut Option<HeaderValue>,
) -> Response {
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > MAX_UPLOAD_BYTES) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    }
    let Ok(mut mp) = Multipart::from_request(req, &()).await else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let (mut conversation, mut token, mut file) = (None, None, None);
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
            }
            Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_body"),
        };
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" if file.is_none() => {
                let fname = field.file_name().unwrap_or_default().to_string();
                match field.bytes().await {
                    Ok(b) => file = Some((fname, b.to_vec())),
                    Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
                    }
                    Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_body"),
                }
            }
            "conversation" | "token" => match field.text().await {
                Ok(t) if t.len() <= 512 => {
                    if name == "token" {
                        token = Some(t);
                    } else {
                        conversation = Some(t);
                    }
                }
                _ => return error(StatusCode::BAD_REQUEST, "invalid_body"),
            },
            _ => {}
        }
    }
    let (Some(conversation), Some(token), Some((fname, bytes))) = (conversation, token, file)
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    if token.contains(['&', '#', ' ']) {
        return error(StatusCode::FORBIDDEN, "invalid_token");
    }
    let (core_id, admitted) =
        match conversation_access(st, headers, &conversation, Some(&format!("token={token}"))) {
            Ok(a) => a,
            Err((status, code)) => {
                *origin = None;
                return error(status, code);
            }
        };
    // the binding the token names admitted this Origin; `conversation_access` refused it otherwise (S-03)
    *origin = admitted;
    let Some(core) = st.core.as_deref() else {
        return not_configured();
    };
    let Some((core_id, scope)) = core_scope(st, &core_id) else {
        return error(StatusCode::NOT_FOUND, "widget_not_found");
    };
    if let Err(r) = session_proof(core, headers, None, &scope, &core_id).await {
        return r;
    }
    let Some(session_token) = bearer(headers) else {
        return error(StatusCode::UNAUTHORIZED, "session_invalid");
    };
    match core
        .webchat_attachment_upload(scope, &core_id, &session_token, bytes, &fname)
        .await
    {
        Ok(r) => (StatusCode::CREATED, Json(r)).into_response(),
        Err(AttachmentUploadError::Refused { reason }) => {
            metrics::counter!("agent_edge_webchat_refused_total", "code" => "attachment_refused")
                .increment(1);
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": {"code": "attachment_refused", "reason": reason}})),
            )
                .into_response()
        }
        Err(AttachmentUploadError::Seam(SeamError::Refused {
            status,
            code,
            retry_after_s,
            ..
        })) => seam_refusal(status, &code, retry_after_s).unwrap_or_else(|| {
            tracing::warn!(channel = CHANNEL, status, code = %code, "webchat_attachment_upload_failed");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        }),
        Err(AttachmentUploadError::Seam(SeamError::Unavailable(r))) => {
            tracing::warn!(channel = CHANNEL, reason = %r, "webchat_attachment_upload_failed");
            error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    }
}

/// `GET /api/webchat/conversations/{id}/attachments/{att}`: the file's bytes, proxied from core, for the
/// holder of the conversation token AND the session (`Authorization: Bearer <session token>`). Always
/// `nosniff`, `private, no-store` and a sandboxing CSP; inline only for images, a PDF is a download.
async fn fetch_attachment(
    State(st): State<EdgeState>,
    Path((id, att)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let (core_id, origin) = match conversation_access(&st, &headers, &id, query.as_deref()) {
        Ok(a) => a,
        Err((status, code)) => return error(status, code),
    };
    let Some(core) = st.core.as_deref() else {
        return not_configured();
    };
    let Ok(att) = Uuid::parse_str(&att) else {
        return cors_opt(error(StatusCode::NOT_FOUND, "not_found"), origin);
    };
    let Some((core_id, scope)) = core_scope(&st, &core_id) else {
        return cors_opt(error(StatusCode::NOT_FOUND, "widget_not_found"), origin);
    };
    if let Err(r) = session_proof(core, &headers, query.as_deref(), &scope, &core_id).await {
        return cors_opt(r, origin);
    }
    let r = match core.webchat_attachment_fetch(scope, &core_id, att).await {
        Ok((media_type, name, bytes)) if ALLOWED_MEDIA.contains(&media_type.as_str()) => {
            attachment_response(&media_type, &name, bytes)
        }
        Ok(_) => {
            tracing::warn!(channel = CHANNEL, "webchat_attachment_media_type_refused");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        }
        Err(SeamError::Refused { status: 404, .. }) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(SeamError::Refused {
            status,
            code,
            retry_after_s,
            ..
        }) => seam_refusal(status, &code, retry_after_s).unwrap_or_else(|| {
            tracing::warn!(channel = CHANNEL, status, code = %code, "webchat_attachment_fetch_failed");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        }),
        Err(SeamError::Unavailable(r)) => {
            tracing::warn!(channel = CHANNEL, reason = %r, "webchat_attachment_fetch_failed");
            error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    };
    cors_opt(r, origin)
}

/// The bytes of an attachment with the headers every one carries (design §2).
fn attachment_response(media_type: &str, name: &str, bytes: Vec<u8>) -> Response {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    let disposition = if media_type == "application/pdf" {
        format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
    } else {
        "inline".to_string()
    };
    let mut r = (StatusCode::OK, bytes).into_response();
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(media_type) {
        h.insert(CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(CONTENT_DISPOSITION, v);
    }
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    r
}

/// `GET /api/webchat/conversations/{id}/events`: SSE `message` events for later messages, proxied from
/// agent-api's stream of the conversation (see the module doc).
async fn events(
    State(st): State<EdgeState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let (core_id, origin) = match conversation_access(&st, &headers, &id, query.as_deref()) {
        Ok(a) => a,
        Err((status, code)) => return error(status, code),
    };
    let Some(core) = st.core.as_deref() else {
        return not_configured();
    };
    let Some((core_id, scope)) = core_scope(&st, &core_id) else {
        return cors_opt(error(StatusCode::NOT_FOUND, "widget_not_found"), origin);
    };
    if let Err(r) = session_proof(core, &headers, query.as_deref(), &scope, &core_id).await {
        // core unreachable: the same answer as an unreachable stream below, a 200 that asks the browser to retry
        if r.status() == StatusCode::SERVICE_UNAVAILABLE {
            let retry = stream::once(std::future::ready(Ok::<_, Infallible>(
                Event::default().retry(UPSTREAM_RETRY),
            )));
            return cors_opt(Sse::new(retry).into_response(), origin);
        }
        return cors_opt(r, origin);
    }
    let Some(slot) = st.webchat.as_ref().and_then(|wc| wc.open_stream(&id)) else {
        return cors_opt(rate_limited(STREAM_RETRY_S), origin);
    };
    let open = stream::once(std::future::ready(
        Event::default().comment(SSE_OPEN_COMMENT),
    ));
    // Web presence: replay the conversation's stored surfaces before the live frames. The live fan-out is lossy, so a
    // card the visitor already saw comes back on reconnect, ahead of any new text. A refused read is not a failed
    // stream: live frames still arrive.
    let replay: Vec<Event> = match core.webchat_surfaces(&core_id, scope).await {
        Ok(r) => r
            .surfaces
            .into_iter()
            .filter(|s| !s.operations.is_empty())
            .filter(|s| {
                serde_json::Value::Array(s.operations.clone())
                    .to_string()
                    .len()
                    <= MAX_SURFACE_BYTES
            })
            .map(|s| {
                let id = format!("srf_{}", s.surface_id);
                Event::default().event("message").data(
                    json!({"id": id, "kind": "surface", "text": "", "surface": s.operations})
                        .to_string(),
                )
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let replay = stream::iter(replay);
    // The browser sends the last frame id it saw (header from EventSource, query from the fetch client): core replays
    // the deliveries stored after it.
    let last_event_id = last_event_id(&headers, query.as_deref());
    let frames = match core
        .webchat_events(&core_id, scope, last_event_id.as_deref())
        .await
    {
        Ok(resp) => stream::unfold(Some((resp, Vec::new())), |state| async move {
            let (mut resp, mut buf) = state?;
            loop {
                if let Some(block) = next_block(&mut buf) {
                    // B7: the agent asks an unidentified visitor to sign in (a structured event, not a message)
                    if let Some(url) = upstream_sign_in(&block) {
                        let e = Event::default()
                            .event("sign_in")
                            .data(json!({ "url": url }).to_string());
                        return Some((e, Some((resp, buf))));
                    }
                    let Some(ev) = upstream_event(&block) else {
                        continue;
                    };
                    let e = Event::default()
                        .event("message")
                        .id(ev.id.clone())
                        .data(json!(ev).to_string());
                    return Some((e, Some((resp, buf))));
                }
                match tokio::time::timeout(UPSTREAM_IDLE, resp.chunk()).await {
                    Ok(Ok(Some(c))) if buf.len() + c.len() <= UPSTREAM_MAX_BUFFER => {
                        buf.extend_from_slice(&c)
                    }
                    // a chunk past the buffer cap truncates the answer: name it instead of ending as if complete (R-06)
                    Ok(Ok(Some(_))) => {
                        tracing::warn!(channel = CHANNEL, "channel_stream_overflow");
                        return Some((error_event("upstream_overflow"), None));
                    }
                    // ended, failed or silent past three keep-alives: end; the browser reconnects
                    _ => return None,
                }
            }
        })
        .boxed(),
        Err(CoreError::Code(c)) if c == "conversation_not_found" || c == "binding_not_found" => {
            return cors_opt(
                error(StatusCode::NOT_FOUND, "conversation_not_found"),
                origin,
            );
        }
        Err(e) => {
            tracing::warn!(channel = CHANNEL, error = %e, "channel_stream_failed");
            stream::once(std::future::ready(Event::default().retry(UPSTREAM_RETRY))).boxed()
        }
    };
    // the slot is the stream's: freed when it ends or the customer goes away
    let frames = open.chain(replay).chain(frames).map(move |e| {
        let _slot = &slot;
        Ok::<_, Infallible>(e)
    });
    let mut r = Sse::new(frames)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response();
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store"),
    );
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    cors_opt(r, origin)
}

/// `GET /api/webchat/conversations/{id}/messages?after_ms=`: the stored history, from core.
async fn history(
    State(st): State<EdgeState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let (core_id, origin) = match conversation_access(&st, &headers, &id, query.as_deref()) {
        Ok(a) => a,
        Err((status, code)) => return error(status, code),
    };
    let Some(core) = st.core.as_deref() else {
        return not_configured();
    };
    let after_ms = raw_param(query.as_deref(), "after_ms").and_then(|v| v.parse::<i64>().ok());
    // the token carries `<core conversation id>~<binding id>`; the binding gives the scope agent-api checks
    let customer_files = customer_files_on(&st, &core_id);
    let Some((core_id, scope)) = core_scope(&st, &core_id) else {
        return cors_opt(error(StatusCode::NOT_FOUND, "widget_not_found"), origin);
    };
    if let Err(r) = session_proof(core, &headers, query.as_deref(), &scope, &core_id).await {
        return cors_opt(r, origin);
    }
    let r = match core.history(&core_id, scope, after_ms).await {
        Ok(h) => {
            // a reloaded tab learns the admin's current customer-files switch here (it has no session open to read it from)
            let mut body = serde_json::to_value(&h).unwrap_or_else(|_| json!({}));
            // citations are filtered here, at the edge: answer_grounding keeps excerpts and store identifiers that
            // must never reach a visitor
            if let Some(msgs) = body
                .get_mut("messages")
                .and_then(serde_json::Value::as_array_mut)
            {
                for m in msgs {
                    let Some(o) = m.as_object_mut() else { continue };
                    let Some(raw) = o.remove("citations") else {
                        continue;
                    };
                    let raw = raw.as_array().cloned().unwrap_or_default();
                    let public = public_citations(&raw);
                    if !public.is_empty() {
                        o.insert("citations".into(), json!(public));
                    }
                }
            }
            if let Some(o) = body.as_object_mut() {
                // EDGE-02: the internal case reference never reaches a visitor (an older core may still send it)
                if let Some(csat) = o.get_mut("csat").and_then(|c| c.as_object_mut()) {
                    csat.remove("case_id");
                }
                o.insert("attachments".into(), json!(customer_files));
            }
            Json(body).into_response()
        }
        Err(e) => {
            tracing::warn!(channel = CHANNEL, error = %e, "channel_history_failed");
            error(StatusCode::BAD_GATEWAY, "upstream_error")
        }
    };
    no_store(cors_opt(r, origin))
}

/// The customer-facing code of a backend failure (no operator detail).
fn public_code(e: &BackendError) -> &'static str {
    match e {
        BackendError::NotConfigured(_)
        | BackendError::Unconfigured(_)
        | BackendError::TokenRequired(_)
        | BackendError::NotLive(_) => "not_available",
        BackendError::Unavailable(_) => "unavailable",
        BackendError::Upstream(_) => "upstream_error",
    }
}

/// A citation as the public web chat relays it: the source's title and its `provenance.source_url` only. The
/// `excerpt` (and the chunk/store identifiers) never leave the platform. A source whose URL is not `http(s)` is
/// dropped: a visitor cannot follow it, and it is never rendered as a link.
/// What the visitor may see of one cited source: its title (≤ 300 chars), plus the source URL when it is an
/// http(s) one. Never the excerpt (customer data), the chunk id or the store path. A tenant's uploaded document
/// has no published URL, so its title alone is the source the visitor is shown, unlinked.
fn public_citations(sources: &[serde_json::Value]) -> Vec<serde_json::Value> {
    // several passages of one source can be cited: one citation per (title, url) pair, in first-seen order
    let mut seen = std::collections::HashSet::new();
    sources
        .iter()
        .filter_map(|s| {
            let title = s
                .get("title")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let url = s
                .get("provenance")
                .and_then(|p| p.get("source_url"))
                .and_then(serde_json::Value::as_str)
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
            let title: String = title.or(url)?.chars().take(300).collect();
            let url = url.map(str::to_owned);
            if !seen.insert((title.clone(), url.clone())) {
                return None;
            }
            let mut out = json!({ "title": title });
            if let Some(url) = url {
                out["provenance"] = json!({ "source_url": url });
            }
            Some(out)
        })
        .collect()
}

fn error_event(code: &'static str) -> Event {
    Event::default()
        .event("error")
        .data(json!({"code": code}).to_string())
}

/// What to remember when a streamed answer finishes: the accepted outcome keyed by the request's dedupe key, so a
/// retried POST returns it instead of running the turn again (R-03). Dropping it before `completed` (a client
/// disconnect mid-answer) forgets the key, so the retry runs the turn instead of being stuck as a duplicate.
struct StreamRecord {
    dedupe: std::sync::Arc<crate::channels::memory::Dedupe>,
    key: String,
    completed: bool,
}

impl Drop for StreamRecord {
    fn drop(&mut self) {
        if !self.completed {
            self.dedupe.forget(ChannelKind::WebChat, &self.key);
        }
    }
}

/// SSE: `delta` `{text}` …, then `done`; the `done` frame carries `{"citations":[…]}` when the answer cited sources
/// (title + `provenance.source_url`), else `{}`; or one `error` `{code}`. The deadline bounds the whole answer.
#[cfg(test)]
fn stream_answer(
    events: BoxStream<'static, Result<BackendEvent, BackendError>>,
    deadline: Duration,
) -> Response {
    stream_answer_recorded(events, deadline, None)
}

fn stream_answer_recorded(
    events: BoxStream<'static, Result<BackendEvent, BackendError>>,
    deadline: Duration,
    record: Option<StreamRecord>,
) -> Response {
    let until = tokio::time::Instant::now() + deadline;
    let frames = stream::unfold(
        Some((events, String::new(), record)),
        move |state| async move {
            let (mut events, mut acc, mut record) = state?;
            loop {
                match tokio::time::timeout_at(until, events.next()).await {
                    Err(_) => {
                        tracing::warn!(channel = CHANNEL, "channel_answer_timeout");
                        return Some((error_event("timeout"), None));
                    }
                    Ok(None) => return Some((error_event("upstream_error"), None)),
                    Ok(Some(Err(e))) => {
                        let code = public_code(&e);
                        tracing::warn!(channel = CHANNEL, code, error = %e, "channel_answer_failed");
                        return Some((error_event(code), None));
                    }
                    Ok(Some(Ok(BackendEvent::Done {
                        citations,
                        retry_after_s,
                        ..
                    }))) => {
                        // Filter through `public_citations` before deciding emptiness: a source with a title but no
                        // followable URL still names a document, so only a source with neither a title nor an
                        // http(s) URL is dropped. The non-stream path filters the same way, so both agree that
                        // "nothing survives" is the empty frame `{}`.
                        let public = public_citations(&citations);
                        if let Some(r) = record.as_mut() {
                            let mut body = json!({"status": "answered", "text": acc});
                            if !public.is_empty() {
                                body["citations"] = json!(public.clone());
                            }
                            if let Some(s) = retry_after_s {
                                body["retry_after_s"] = json!(s);
                            }
                            r.dedupe.remember(ChannelKind::WebChat, &r.key, body);
                            r.completed = true;
                        }
                        let mut payload = serde_json::Map::new();
                        if !public.is_empty() {
                            payload.insert("citations".into(), json!(public));
                        }
                        if let Some(s) = retry_after_s {
                            payload.insert("retry_after_s".into(), json!(s));
                        }
                        let data = serde_json::Value::Object(payload).to_string();
                        return Some((Event::default().event("done").data(data), None));
                    }
                    Ok(Some(Ok(BackendEvent::Delta(t)))) if t.is_empty() => continue,
                    Ok(Some(Ok(BackendEvent::Delta(t)))) => {
                        acc.push_str(&t);
                        let e = Event::default()
                            .event("delta")
                            .data(json!({"text": t}).to_string());
                        return Some((e, Some((events, acc, record))));
                    }
                }
            }
        },
    );
    Sse::new(frames.map(Ok::<_, Infallible>))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// The version in the widget's immutable URL: the first 8 hex of the served bytes' sha256. A fix
/// changes the bytes, so the version changes and every embedder fetches the new file on its next
/// load — the redirect is what makes a long cache safe.
fn widget_version_of(js: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(js))[..8].to_string()
}

impl WebChat {
    /// The versioned URL's stem (`/webchat/widget/<version>.js`).
    fn widget_path(&self) -> String {
        format!("/webchat/widget/{}.js", self.widget_version)
    }
}

/// `/webchat/widget.js`: the stable install URL every embedder keeps in its markup. It is a 302 to
/// the versioned file rather than the bytes: measured 2026-12-13, Cloudflare served this URL with
/// `max-age=14400` over an origin `no-cache`, so a returning visitor kept the old widget for hours
/// and an origin header cannot override Cloudflare's edge/browser TTL rules. The redirect is
/// `no-cache`, and the versioned target it names is immutable — a fix reaches every visitor on the
/// next page load, while an unchanged build is served from cache.
async fn widget_js(State(st): State<EdgeState>) -> Response {
    let Some(wc) = st.webchat.as_deref() else {
        return not_configured();
    };
    match HeaderValue::from_str(&wc.widget_path()) {
        Ok(location) => (
            StatusCode::FOUND,
            [
                (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                (LOCATION, location),
            ],
        )
            .into_response(),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    }
}

/// `/webchat/widget/<version>.js`: the bytes, cacheable for a year because the URL names them.
/// Any other version (a stale embedder after a roll, a typo) is 404, never the current bytes under
/// a stale name.
async fn widget_js_versioned(State(st): State<EdgeState>, Path(file): Path<String>) -> Response {
    let Some(wc) = st.webchat.as_deref() else {
        return not_configured();
    };
    if file != format!("{}.js", wc.widget_version) {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    (
        [
            (CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (CACHE_CONTROL, "public, max-age=31536000, immutable"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        wc.widget_js.clone(),
    )
        .into_response()
}

/// Whether `key` is a web chat binding of this edge (env, or core: one rate-limited pull for a binding created since
/// the last periodic pull, as `handle_session`), so a fresh binding's Try-it link works at once.
async fn demo_key_known(st: &EdgeState, wc: &WebChat, key: &str) -> bool {
    wc.cfg.bindings.contains_key(key)
        || match st.core.as_deref() {
            Some(core) => st
                .bindings
                .find_or_refresh(ChannelKind::WebChat, Side::Customer, key, core)
                .await
                .is_some(),
            None => st
                .bindings
                .find(ChannelKind::WebChat, Side::Customer, key)
                .is_some(),
        }
}

/// The demo page's bridge for an admin test as a known customer. The assertion rides in the URL FRAGMENT (never sent to
/// a server, never in a log), is moved into the widget's identify hook once, and is removed from the address bar so a
/// reload or a copied link carries nothing. The hook answers the assertion the first time it is asked and null after
/// (the assertion is single-use anyway). Without a fragment the page stays an anonymous visitor's.
const DEMO_JS: &str = r#"(function () {
  var a = null;
  try {
    var m = /^#assertion=([A-Za-z0-9_.-]{1,2048})$/.exec(window.location.hash);
    if (m) {
      a = m[1];
      window.history.replaceState(null, "", window.location.pathname + window.location.search);
    }
  } catch (e) {}
  if (a) {
    window.nonagenticChat = {
      identity: function () {
        var v = a;
        a = null;
        return Promise.resolve(v);
      }
    };
  }
})();
"#;

async fn demo_js(State(st): State<EdgeState>) -> Response {
    if st.webchat.is_none() {
        return not_configured();
    }
    (
        [
            (CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (CACHE_CONTROL, "public, max-age=300"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        DEMO_JS,
    )
        .into_response()
}

async fn demo(State(st): State<EdgeState>, RawQuery(query): RawQuery) -> Response {
    let Some(wc) = st.webchat.as_deref() else {
        return not_configured();
    };
    let key = query
        .as_deref()
        .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("key=")))
        .filter(|k| valid_widget_key(k));
    let Some(key) = key else {
        return error(StatusCode::NOT_FOUND, "widget_not_found");
    };
    if !demo_key_known(&st, wc, key).await {
        return error(StatusCode::NOT_FOUND, "widget_not_found");
    }
    let title = "Web chat demo";
    // `key` is `wk_[a-z2-7]{24}`: safe in an attribute without escaping.
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
  body {{ font: 16px/1.5 system-ui, sans-serif; margin: 0; padding: 32px 16px; background: #f6f7f9; color: #1d2330; }}
  main {{ max-width: 640px; margin: 0 auto; }}
  @media (prefers-color-scheme: dark) {{ body {{ background: #14171c; color: #e6e8ec; }} }}
</style>
</head>
<body>
<main>
<h1>{title}</h1>
<p>This page embeds the web chat widget. Open it with the button at the bottom right.</p>
</main>
<script src="/webchat/demo.js"></script>
<script src="/webchat/widget.js" data-widget="{key}" async></script>
</body>
</html>
"#
    );
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CONTENT_SECURITY_POLICY, DEMO_CSP),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (REFERRER_POLICY, "no-referrer"),
            (CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_frames_pass_through_and_oversized_ones_are_dropped() {
        let block = |surface: &str| {
            format!(
                "event: message\ndata: {{\"id\":\"m_1\",\"kind\":\"surface\",\"text\":\"\",\"surface\":{surface}}}"
            )
        };
        let ev = upstream_event(&block(r#"[{"createSurface":{"surfaceId":"card"}}]"#)).unwrap();
        assert_eq!(ev.kind, "surface");
        assert_eq!(ev.text, "");
        assert!(ev.surface.as_ref().is_some_and(|s| s.is_array()));
        // a non-array payload is not a surface
        assert!(upstream_event(&block("\"x\"")).is_none());
        // an oversized envelope list is dropped, never truncated
        let big = format!(
            "[{{\"createSurface\":{{\"surfaceId\":\"{}\"}}}}]",
            "x".repeat(MAX_SURFACE_BYTES)
        );
        assert!(upstream_event(&block(&big)).is_none());
        // text frames still pass with no surface field
        let text = upstream_event(
            "event: message\ndata: {\"id\":\"m_2\",\"kind\":\"text\",\"text\":\"hello\"}",
        )
        .unwrap();
        assert_eq!(text.kind, "text");
        assert!(text.surface.is_none());
    }

    #[test]
    fn message_frames_pass_retry_after_through() {
        let ev = upstream_event(
            "event: message\ndata: {\"id\":\"m_1\",\"kind\":\"text\",\"text\":\"busy\",\"retry_after_s\":5}",
        )
        .unwrap();
        assert_eq!(ev.retry_after_s, Some(5));
        let none = upstream_event(
            "event: message\ndata: {\"id\":\"m_2\",\"kind\":\"text\",\"text\":\"hi\"}",
        )
        .unwrap();
        assert_eq!(none.retry_after_s, None);
        let clamped = upstream_event(
            "event: message\ndata: {\"id\":\"m_3\",\"kind\":\"text\",\"text\":\"busy\",\"retry_after_s\":999}",
        )
        .unwrap();
        assert_eq!(clamped.retry_after_s, Some(300));
    }

    #[test]
    fn a_widget_version_is_eight_hex_and_moves_with_the_bytes() {
        let v = widget_version_of(b"console.log(1)");
        assert_eq!(v.len(), 8);
        assert!(v.chars().all(|c| c.is_ascii_hexdigit()));
        // same bytes, same version; one byte more, another version
        assert_eq!(v, widget_version_of(b"console.log(1)"));
        assert_ne!(v, widget_version_of(b"console.log(2)"));
    }

    #[test]
    fn sign_in_blocks_pass_through_with_a_plain_url_only() {
        let block = |u: &str| format!("event: sign_in\ndata: {{\"url\":{u}}}");
        assert_eq!(
            upstream_sign_in(&block("\"https://shop.example/login\"")),
            Some(Some("https://shop.example/login".to_string()))
        );
        assert_eq!(upstream_sign_in(&block("null")), Some(None));
        assert_eq!(
            upstream_sign_in(&block("\"javascript:alert(1)\"")),
            Some(None)
        );
        // any other block is not a sign-in
        assert_eq!(
            upstream_sign_in("event: message\ndata: {\"kind\":\"text\",\"text\":\"x\"}"),
            None
        );
    }

    #[test]
    fn origins_normalize_or_refuse() {
        assert_eq!(
            normalize_origin(" HTTPS://Shop.Example.com/ ").as_deref(),
            Some("https://shop.example.com")
        );
        assert!(normalize_origin("https://a.b:8443").is_some());
        assert!(normalize_origin("http://localhost:5173").is_some());
        for bad in [
            "http://shop.example.com",
            "https://",
            "https://a..b",
            "https://a.b/path",
            "https://a.b:0",
            "https://a.b:99999",
            "ftp://a.b",
            "https://-a.b",
            "*",
        ] {
            assert!(normalize_origin(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn an_origin_is_admitted_only_for_the_binding_being_served() {
        let wc = WebChat::new(WebChatConfig {
            bindings: BTreeMap::new(),
            allowed_origins: BTreeSet::from(["https://edge.example".to_string()]),
            public_url: "https://chat.nonagentic.ai".to_string(),
        });
        let binding = |origins: &[&str]| {
            let mut b = bindings::Binding::from_env(
                ChannelKind::WebChat,
                "wk_abcdefghijklmnopqrstuvwx",
                Scope {
                    tenant: Uuid::nil(),
                    job_id: Uuid::nil(),
                    job_key: String::new(),
                },
            );
            b.settings = json!({ "allowed_origins": origins });
            b
        };
        let headers = |origin: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(ORIGIN, HeaderValue::from_static(origin));
            h
        };
        let shop = binding(&["https://shop.example"]);
        let other = binding(&["https://other.example"]);
        // the tenant's own site passes for its own binding, never for another tenant's (S-03)
        assert!(allowed_origin_for(&wc, &headers("https://shop.example"), &shop).is_some());
        assert!(allowed_origin_for(&wc, &headers("https://shop.example"), &other).is_none());
        assert!(allowed_origin_for(&wc, &headers("https://other.example"), &shop).is_none());
        // the edge's own origin (the hosted test page) is admitted whatever the binding lists
        assert!(allowed_origin_for(&wc, &headers("https://chat.nonagentic.ai"), &other).is_some());
        // an empty binding list stays "the hosted test page only"
        let empty = binding(&[]);
        assert!(allowed_origin_for(&wc, &headers("https://shop.example"), &empty).is_none());
        assert!(allowed_origin_for(&wc, &headers("https://chat.nonagentic.ai"), &empty).is_some());
    }

    /// @verify=site-agui-token-encoded: a percent-encoded conversation token names the same conversation
    #[test]
    fn raw_param_accepts_percent_encoded_values() {
        let q = "token=abc~2ef.zz%7E1&after_ms=12";
        assert_eq!(raw_param(Some(q), "token").as_deref(), Some("abc~2ef.zz~1"));
        assert_eq!(raw_param(Some(q), "after_ms").as_deref(), Some("12"));
        assert_eq!(raw_param(Some(q), "missing"), None);
        assert_eq!(percent_decode("a%20b%2"), "a b%2");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn a_stream_cursor_rides_in_the_header_or_the_query() {
        let mut h = HeaderMap::new();
        h.insert("last-event-id", HeaderValue::from_static("msg/abc"));
        assert_eq!(last_event_id(&h, None).as_deref(), Some("msg/abc"));
        // the header wins over the query (a native EventSource reconnect carries both)
        assert_eq!(
            last_event_id(&h, Some("last_event_id=msg%2Fquery")).as_deref(),
            Some("msg/abc")
        );
        // the fetch client sends the cursor in the query, which raw_param percent-decodes
        let h = HeaderMap::new();
        assert_eq!(
            last_event_id(&h, Some("token=x&last_event_id=msg%2Fdef&session=y")).as_deref(),
            Some("msg/def")
        );
        // a control character or an overlong cursor is not relayed
        assert_eq!(last_event_id(&h, Some("last_event_id=%0A")), None);
        let long = format!("last_event_id={}", "x".repeat(MAX_LAST_EVENT_ID + 1));
        assert_eq!(last_event_id(&h, Some(&long)), None);
    }

    #[test]
    fn a_conversation_leaves_room_for_reloads_and_second_tabs() {
        let wc = Arc::new(WebChat::new(WebChatConfig {
            bindings: BTreeMap::new(),
            allowed_origins: BTreeSet::new(),
            public_url: "https://chat.nonagentic.ai".to_string(),
        }));
        const {
            assert!(
                MAX_STREAMS_PER_CONVERSATION >= 3,
                "two tabs plus a reload/reconnect overlap must not be refused"
            );
        }
        let mut held = Vec::new();
        for n in 0..MAX_STREAMS_PER_CONVERSATION {
            held.push(
                wc.open_stream("wc_1")
                    .unwrap_or_else(|| panic!("stream {n} refused")),
            );
        }
        assert!(
            wc.open_stream("wc_1").is_none(),
            "the cap still bounds one conversation"
        );
        // another conversation is independent
        assert!(wc.open_stream("wc_2").is_some());
        // dropping a stream frees its slot
        held.pop();
        assert!(wc.open_stream("wc_1").is_some());
    }

    #[test]
    fn keys_and_visitors() {
        assert!(valid_widget_key("wk_abcdefghijklmnopqrstuvwx"));
        assert!(valid_widget_key("wk_234567abcdefghijklmnopqr"));
        assert!(!valid_widget_key("wk_abcdefghijklmnopqrstuvw1"));
        assert!(!valid_widget_key("wk_ABCDEFGHIJKLMNOPQRSTUVWX"));
        assert!(!valid_widget_key("wk_short"));
        assert!(valid_visitor_id("a1b2c3d4"));
        assert!(!valid_visitor_id("short"));
        assert!(!valid_visitor_id("has space 123"));
    }

    #[test]
    fn a_message_id_is_required_and_well_shaped() {
        // R-03: the request's only dedupe key; absent is refused, not defaulted
        assert!(valid_message_id(Some("a1b2c3d4")));
        assert!(valid_message_id(Some(
            "0b9c1e2a-3f45-4c6d-8e7f-a1b2c3d4e5f6"
        )));
        assert!(!valid_message_id(None));
        assert!(!valid_message_id(Some("short")));
        assert!(!valid_message_id(Some("has space 123")));
    }

    #[test]
    fn bucket_refuses_past_capacity_with_a_wait() {
        let mut b = Buckets::<u8>::new((2, Duration::from_secs(60)));
        let now = Instant::now();
        for _ in 0..2 {
            assert!(b.check(&1, now).is_ok());
            b.take(&1);
        }
        let wait = b.check(&1, now).unwrap_err();
        assert!((25..=31).contains(&wait), "{wait}");
        assert!(b.check(&2, now).is_ok());
    }

    #[test]
    fn client_ip_honours_cloudflare_only_behind_a_trusted_proxy() {
        let public: SocketAddr = "192.0.2.9:4000".parse().unwrap();
        let private: SocketAddr = "10.1.2.3:4000".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let shared: SocketAddr = "100.70.1.2:4000".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:10.0.0.5]:4000".parse().unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.1, 10.0.0.1"),
        );
        assert_eq!(client_ip(&h, Some(public)), "192.0.2.9");
        assert_eq!(client_ip(&h, None), "unknown");
        h.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.4"));
        assert_eq!(
            client_ip(&h, Some(public)),
            "192.0.2.9",
            "a public peer cannot spoof its IP"
        );
        assert_eq!(client_ip(&h, Some(private)), "198.51.100.4");
        assert_eq!(client_ip(&h, Some(loopback)), "198.51.100.4");
        assert_eq!(client_ip(&h, Some(shared)), "198.51.100.4");
        assert_eq!(client_ip(&h, Some(mapped)), "198.51.100.4");
        h.insert("cf-connecting-ip", HeaderValue::from_static("not-an-ip"));
        assert_eq!(client_ip(&h, Some(private)), "10.1.2.3");
        h.insert("cf-connecting-ip", HeaderValue::from_static("2001:db8::1"));
        assert_eq!(client_ip(&h, Some(private)), "2001:db8::1");
    }

    #[test]
    fn trusted_proxies_are_the_private_and_platform_ranges() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(trusted_proxy(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "99.64.0.1", "2001:db8::1"] {
            assert!(!trusted_proxy(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_session_names_one_conversation() {
        let id = session_conversation_id("0123456789abcdef");
        assert!(valid_conversation_id(&id), "{id}");
        assert_eq!(id, session_conversation_id("0123456789abcdef"));
        assert_ne!(id, session_conversation_id("0123456789abcdeg"));
    }

    #[test]
    fn a_sign_in_block_is_recognised_by_event_name_or_kind() {
        let named = "event: sign_in\ndata: {\"url\":\"https://shop.example.com/login\"}";
        assert_eq!(
            upstream_sign_in(named),
            Some(Some("https://shop.example.com/login".to_string()))
        );
        let kind = "data: {\"kind\":\"sign_in\"}";
        assert_eq!(upstream_sign_in(kind), Some(None));
        assert_eq!(
            upstream_sign_in("event: sign_in\ndata: {\"url\":\"\"}"),
            Some(None)
        );
        // a message is not a sign-in, and neither is a keep-alive
        assert_eq!(
            upstream_sign_in("event: message\ndata: {\"kind\":\"text\",\"text\":\"hi\"}"),
            None
        );
        assert_eq!(upstream_sign_in(": keep-alive"), None);
    }

    #[test]
    fn a_public_citation_is_its_title_and_url_only() {
        // what the done frame may reveal: the title and, when it is an http(s) source, the source URL. Never the
        // excerpt (customer data), the chunk id or the store path, and never a non-http(s) link the visitor could
        // not safely follow — such a source keeps its title, unlinked (a tenant upload has no published URL).
        let out = public_citations(&[
            json!({
                "chunk_id": "c1",
                "title": "Returns",
                "excerpt": "a customer's own words",
                "store_path": ["tenant/secret"],
                "provenance": {"source_url": "https://shop.example/returns", "page": 2},
            }),
            json!({"title": "Fork bomb", "provenance": {"source_url": "javascript:alert(1)"}}),
            json!({"title": "Remote access troubleshooting"}),
            json!({"provenance": {"source_url": "https://shop.example/no-title"}}),
            json!({"excerpt": "no title and no url"}),
        ]);
        assert_eq!(
            out,
            vec![
                json!({"title": "Returns", "provenance": {"source_url": "https://shop.example/returns"}}),
                json!({"title": "Fork bomb"}),
                json!({"title": "Remote access troubleshooting"}),
                json!({"title": "https://shop.example/no-title", "provenance": {"source_url": "https://shop.example/no-title"}}),
            ]
        );
    }

    /// Live 2026-12-31 (raisemytickets.com "How can I get in touch?"): two passages of the same source were cited
    /// and the visitor saw `Contact — RaiseMyTickets` twice. Identical (title, url) pairs are one citation, in
    /// first-seen order; a different title or a different url is still its own.
    #[test]
    fn public_citations_dedupe_identical_title_and_url_pairs() {
        let out = public_citations(&[
            json!({"title": "Contact — RaiseMyTickets", "provenance": {"source_url": "https://raisemytickets.com/contact"}}),
            json!({"title": "Contact — RaiseMyTickets", "provenance": {"source_url": "https://raisemytickets.com/contact"}}),
            json!({"title": "Pricing", "provenance": {"source_url": "https://shop.example/pricing"}}),
            json!({"title": "Contact — RaiseMyTickets", "provenance": {"source_url": "https://raisemytickets.com/contact-2"}}),
            json!({"title": "Remote access troubleshooting"}),
            json!({"title": " Remote access troubleshooting "}),
            json!({"title": "Pricing", "provenance": {"source_url": "https://shop.example/pricing"}}),
        ]);
        assert_eq!(
            out,
            vec![
                json!({"title": "Contact — RaiseMyTickets", "provenance": {"source_url": "https://raisemytickets.com/contact"}}),
                json!({"title": "Pricing", "provenance": {"source_url": "https://shop.example/pricing"}}),
                json!({"title": "Contact — RaiseMyTickets", "provenance": {"source_url": "https://raisemytickets.com/contact-2"}}),
                json!({"title": "Remote access troubleshooting"}),
            ]
        );
    }

    /// The core-linked edge answers the widget with JSON; the answer's citations must survive that last hop in
    /// the visitor's shape (title + `provenance.source_url`, nothing else), and an answer that cited no
    /// document must not grow an empty `citations` key.
    #[test]
    fn a_core_answered_body_carries_the_public_citations() {
        let body = answer_body(
            "answered",
            Some("Here are the steps".into()),
            None,
            Some("c-1".into()),
            Some("t".into()),
            vec![
                json!({"title": "Remote access troubleshooting", "excerpt": "customer data"}),
                json!({"title": "Runsheet", "provenance": {"source_url": "https://shop.example/runsheet"}}),
                json!({"title": "Fork bomb", "provenance": {"source_url": "javascript:alert(1)"}}),
                json!({}),
            ],
            None,
        );
        assert_eq!(body["status"], "answered");
        assert_eq!(body["text"], "Here are the steps");
        assert_eq!(body["conversation_id"], "c-1");
        assert_eq!(
            body["citations"],
            json!([
                {"title": "Remote access troubleshooting"},
                {"title": "Runsheet", "provenance": {"source_url": "https://shop.example/runsheet"}},
                {"title": "Fork bomb"},
            ])
        );
        assert!(!body.to_string().contains("excerpt"), "{body}");
        assert!(body.get("retry_after_s").is_none(), "no hint by default");
        let none = answer_body("queued", None, None, None, None, Vec::new(), None);
        assert!(none.get("citations").is_none(), "{none}");
        let throttled = answer_body(
            "answered",
            Some("Please try again shortly.".into()),
            None,
            Some("c-1".into()),
            Some("t".into()),
            Vec::new(),
            Some(5),
        );
        assert_eq!(throttled["retry_after_s"], json!(5), "{throttled}");
    }

    #[tokio::test]
    async fn a_two_source_answer_puts_two_citations_on_the_done_frame() {
        use futures_util::StreamExt;
        use http_body_util::BodyExt;

        let sources = json!([
            {"title": "Returns", "excerpt": "customer data", "provenance": {"source_url": "https://shop.example/returns"}},
            {"title": "Shipping", "provenance": {"source_url": "https://shop.example/shipping"}},
        ]);
        let events = futures_util::stream::iter(vec![
            Ok(BackendEvent::Delta("Refunds take 14 days.".into())),
            Ok(BackendEvent::Done {
                usage: None,
                citations: sources.as_array().cloned().unwrap_or_default(),
                retry_after_s: None,
            }),
        ])
        .boxed();
        let body = stream_answer(events, Duration::from_secs(5))
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("event: delta"), "{s}");
        assert!(s.contains("event: done"), "{s}");
        assert!(s.contains("https://shop.example/returns"), "{s}");
        assert!(s.contains("https://shop.example/shipping"), "{s}");
        // the excerpt is dropped at the wire
        assert!(!s.contains("excerpt"), "{s}");
        assert!(!s.contains("customer data"), "{s}");
    }

    #[tokio::test]
    async fn an_answer_without_citations_ends_with_an_empty_done() {
        use futures_util::StreamExt;
        use http_body_util::BodyExt;

        let events = futures_util::stream::iter(vec![Ok(BackendEvent::Done {
            usage: None,
            citations: Vec::new(),
            retry_after_s: None,
        })])
        .boxed();
        let body = stream_answer(events, Duration::from_secs(5))
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("event: done"), "{s}");
        assert!(s.contains("{}"), "{s}");
        assert!(!s.contains("citations"), "{s}");
    }

    /// A source whose URL cannot be followed is still a source: `public_citations` keeps the document's title
    /// and drops only the unfollowable URL (a non-http(s) scheme or `provenance: null`). The done frame names
    /// those documents rather than falling back to `{}`, so the visitor can see what the answer cited.
    #[tokio::test]
    async fn an_answer_whose_sources_are_all_unfollowable_keeps_their_titles() {
        use futures_util::StreamExt;
        use http_body_util::BodyExt;

        let citations = json!([
            {"title": "Fork bomb", "provenance": {"source_url": "javascript:alert(1)"}},
            {"title": "Platform hit", "provenance": null},
            {"title": "No url at all"}
        ]);
        let events = futures_util::stream::iter(vec![Ok(BackendEvent::Done {
            usage: None,
            citations: citations.as_array().cloned().unwrap_or_default(),
            retry_after_s: None,
        })])
        .boxed();
        let body = stream_answer(events, Duration::from_secs(5))
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("event: done"), "{s}");
        assert!(s.contains(r#""title":"Fork bomb""#), "{s}");
        assert!(s.contains(r#""title":"Platform hit""#), "{s}");
        assert!(s.contains(r#""title":"No url at all""#), "{s}");
        assert!(
            !s.contains("javascript:"),
            "an unfollowable URL is not on the wire: {s}"
        );
        assert!(
            !s.contains(r#""citations":[]"#),
            "no empty citations array on the wire: {s}"
        );
    }

    #[test]
    fn agui_messages_accept_the_standard_content_shape_and_the_legacy_text_shape() {
        let legacy: AguiMessage =
            serde_json::from_value(json!({"role": "user", "text": " hi "})).unwrap();
        assert_eq!(legacy.text(), "hi");
        let string_content: AguiMessage =
            serde_json::from_value(json!({"id": "m1", "role": "user", "content": "hello"}))
                .unwrap();
        assert_eq!(string_content.text(), "hello");
        let parts: AguiMessage = serde_json::from_value(json!({
            "id": "m2", "role": "user",
            "content": [{"type": "text", "text": "hello"}, {"type": "image", "url": "x"}, {"type": "text", "text": "world"}]
        }))
        .unwrap();
        assert_eq!(parts.text(), "hello\nworld");
        let body: AguiBody = serde_json::from_value(json!({
            "threadId": "wc_1", "runId": "r1", "messages": [{"id": "m3", "role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "state": {"k": 1}, "tools": [], "context": [], "forwardedProps": {"a2uiAction": null}
        }))
        .unwrap();
        assert_eq!(body.messages[0].text(), "hi");
        assert_eq!(body.state, Some(json!({"k": 1})));
    }

    #[test]
    fn agui_message_ids_are_deterministic_from_the_run_id() {
        let a = agui_message_id("run-1");
        assert_eq!(a, agui_message_id("run-1"));
        assert!(valid_message_id(Some(&a)), "{a}");
        let hashed =
            agui_message_id("a run id with spaces and / punctuation that cannot be a message id");
        assert!(valid_message_id(Some(&hashed)), "{hashed}");
        assert!(hashed.starts_with("agui-"));
        assert_eq!(
            hashed,
            agui_message_id("a run id with spaces and / punctuation that cannot be a message id")
        );
    }

    #[test]
    fn accept_language_header_is_read_bounded_and_trimmed() {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("de-DE, de;q=0.9"));
        assert_eq!(
            accept_language(&headers).as_deref(),
            Some("de-DE, de;q=0.9")
        );
        assert_eq!(accept_language(&HeaderMap::new()), None);
    }

    #[test]
    fn user_agent_and_cf_country_headers_are_read_bounded_and_trimmed() {
        let mut headers = HeaderMap::new();
        assert_eq!(user_agent(&headers), None);
        assert_eq!(cf_country(&headers), None);
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static("Mozilla/5.0 (X11; Linux x86_64) Firefox/121.0"),
        );
        headers.insert("cf-ipcountry", HeaderValue::from_static(" NL "));
        assert_eq!(
            user_agent(&headers).as_deref(),
            Some("Mozilla/5.0 (X11; Linux x86_64) Firefox/121.0")
        );
        assert_eq!(cf_country(&headers).as_deref(), Some("NL"));
    }

    /// The core-linked webchat edge relays `retry_after_s` from core's answered turn into the widget JSON response
    /// and the HTTP `Retry-After` header.
    #[tokio::test]
    async fn a_core_answered_turn_carries_retry_after_in_the_webchat_json_and_header() {
        let app = Router::new().route(
            "/api/internal/channel/inbound",
            post(
                |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    let conversation = body["conversation"]["id"]
                        .as_str()
                        .unwrap_or("wc_missing")
                        .to_string();
                    axum::Json(json!({
                        "status": "answered",
                        "conversation_id": conversation,
                        "case_id": "CS-1",
                        "text": "The image service is busy right now. Please try again shortly.",
                        "retry_after_s": 5
                    }))
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let key = InternalKey::new("webchat-test-internal-key-0123456789").unwrap();
        let core = Arc::new(CoreLink::new(format!("http://{addr}"), key).unwrap());
        let message = WireBody {
            widget_key: "wk_test".into(),
            visitor_id: "visitor-123".into(),
            messages: vec![WireMessage {
                role: "user".into(),
                text: "draw a fox".into(),
            }],
            stream: false,
            conversation_id: None,
            token: None,
            message_id: Some("m-12345678".into()),
            attachments: Vec::new(),
            action: None,
        };
        let wire = WireSession {
            session_id: Some("sess-12345678".into()),
            party_id: "wc:sess-12345678".into(),
            token: None,
            ip_hash: "ab".into(),
        };
        let scope = Scope {
            tenant: Uuid::nil(),
            job_id: Uuid::nil(),
            job_key: "j1".into(),
        };
        let resp = core_message(&core, &message, &scope, Some(Uuid::nil()), wire, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("5"),
            "the HTTP response carries Retry-After"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "answered");
        assert_eq!(body["retry_after_s"], json!(5), "{body}");
    }

    /// The `data:` JSON of one named SSE event in an accumulated response body.
    fn frame_json(seen: &str, event: &str) -> serde_json::Value {
        let marker = format!("event: {event}");
        seen.split("\n\n")
            .find(|block| block.lines().any(|line| line == marker.as_str()))
            .and_then(|block| block.lines().find_map(|line| line.strip_prefix("data: ")))
            .map(|data| serde_json::from_str(data).expect("json frame"))
            .unwrap_or_else(|| panic!("no {event} frame in {seen}"))
    }

    /// Core-linked `stream: true`: the edge writes `: connected` before core's still-pending turn finishes, so a
    /// slow answer sends bytes instead of sitting silent (Cloudflare's 125 s read timeout), and the finished
    /// `delta`/`done` frames carry the JSON answer's public fields plus the conversation id and token the widget
    /// stores. The session gate runs first (session-check for a presented conversation token).
    #[tokio::test]
    async fn a_core_streamed_message_opens_early_and_done_carries_the_conversation_token() {
        use http_body_util::BodyExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let gate = Arc::new(tokio::sync::Notify::new());
        let checks = Arc::new(AtomicUsize::new(0));
        let states = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/api/internal/channel/webchat/session-check",
                post({
                    let checks = Arc::clone(&checks);
                    move || {
                        let checks = Arc::clone(&checks);
                        async move {
                            checks.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({"ok": true}))
                        }
                    }
                }),
            )
            .route(
                "/api/internal/channel/webchat/session-state",
                post({
                    let states = Arc::clone(&states);
                    move || {
                        let states = Arc::clone(&states);
                        async move {
                            states.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({
                                "session_id": "visitor-12345678",
                                "session_token": "visitor-12345678.c2Vzc2lvbg",
                                "expires_at": "2026-12-24T00:00:00Z"
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/internal/channel/inbound",
                post({
                    let gate = Arc::clone(&gate);
                    move || {
                        let gate = Arc::clone(&gate);
                        async move {
                            gate.notified().await;
                            axum::Json(json!({
                                "status": "answered",
                                "conversation_id": "conv-core-1",
                                "case_id": "CS-1",
                                "text": "A slow answer.",
                                "citations": [{
                                    "title": "Returns",
                                    "excerpt": "customer data",
                                    "provenance": {"source_url": "https://shop.example/returns"}
                                }],
                                "retry_after_s": 5
                            }))
                        }
                    }
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let key = InternalKey::new("webchat-test-internal-key-0123456789").unwrap();
        let core = Arc::new(CoreLink::new(format!("http://{addr}"), key.clone()).unwrap());
        let binding_id = Uuid::nil();
        let wire_id = format!("wc_{}", "a".repeat(32));
        let token = issue_token(&key, &wire_id, &format!("conv-core-1~{binding_id}"));
        let message = WireBody {
            widget_key: "wk_test".into(),
            visitor_id: "visitor-123".into(),
            messages: vec![WireMessage {
                role: "user".into(),
                text: "a slow question".into(),
            }],
            stream: true,
            conversation_id: Some(wire_id.clone()),
            token: Some(token),
            message_id: Some("m-12345678".into()),
            attachments: Vec::new(),
            action: None,
        };
        let wire = WireSession {
            session_id: Some("visitor-12345678".into()),
            party_id: "wc:visitor-12345678".into(),
            token: Some("visitor-12345678.c2Vzc2lvbg".into()),
            ip_hash: "ab".into(),
        };
        let scope = Scope {
            tenant: Uuid::nil(),
            job_id: Uuid::nil(),
            job_key: "j1".into(),
        };
        let resp = core_message(&core, &message, &scope, Some(binding_id), wire, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(
            resp.headers()
                .get("x-accel-buffering")
                .and_then(|v| v.to_str().ok()),
            Some("no")
        );
        assert_eq!(
            checks.load(Ordering::SeqCst),
            1,
            "session-check ran before the stream opened"
        );
        assert_eq!(states.load(Ordering::SeqCst), 0);
        // the stream opens with `: connected` while core's turn is still pending
        let mut body = resp.into_body();
        let first = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .expect("the stream opens before the turn finishes")
            .expect("a first frame")
            .expect("a good frame")
            .into_data()
            .expect("data frame");
        assert_eq!(String::from_utf8_lossy(&first).as_ref(), ": connected\n\n");
        gate.notify_one();
        let mut seen = String::new();
        while let Ok(Some(Ok(frame))) =
            tokio::time::timeout(Duration::from_secs(2), body.frame()).await
        {
            if let Ok(d) = frame.into_data() {
                seen.push_str(&String::from_utf8_lossy(&d));
            }
        }
        assert_eq!(
            frame_json(&seen, "delta")["text"],
            "A slow answer.",
            "{seen}"
        );
        let done = frame_json(&seen, "done");
        assert_eq!(done["status"], "answered", "{done}");
        assert_eq!(done["conversation_id"], wire_id.as_str(), "{done}");
        assert_eq!(done["retry_after_s"], json!(5), "{done}");
        assert_eq!(
            done["citations"],
            json!([{"title": "Returns", "provenance": {"source_url": "https://shop.example/returns"}}]),
            "{done}"
        );
        assert!(!done.to_string().contains("customer data"), "{done}");
        let issued = done["token"].as_str().expect("done carries the token");
        assert_eq!(
            verify_token(&key, &wire_id, issued),
            Some(format!("conv-core-1~{binding_id}")),
            "{done}"
        );
    }

    /// A first streamed core message (no conversation token yet): the session gate checks the session state and
    /// the `done` frame issues the session's conversation id and a token naming core's conversation.
    #[tokio::test]
    async fn a_first_streamed_core_message_checks_the_session_state_and_issues_its_token() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let checks = Arc::new(AtomicUsize::new(0));
        let states = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/api/internal/channel/webchat/session-check",
                post({
                    let checks = Arc::clone(&checks);
                    move || {
                        let checks = Arc::clone(&checks);
                        async move {
                            checks.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({"ok": true}))
                        }
                    }
                }),
            )
            .route(
                "/api/internal/channel/webchat/session-state",
                post({
                    let states = Arc::clone(&states);
                    move || {
                        let states = Arc::clone(&states);
                        async move {
                            states.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({
                                "session_id": "visitor-12345678",
                                "session_token": "visitor-12345678.c2Vzc2lvbg",
                                "expires_at": "2026-12-24T00:00:00Z"
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/internal/channel/inbound",
                post(|| async {
                    axum::Json(json!({
                        "status": "answered",
                        "conversation_id": "conv-core-2",
                        "case_id": "CS-2",
                        "text": "First answer."
                    }))
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let key = InternalKey::new("webchat-test-internal-key-0123456789").unwrap();
        let core = Arc::new(CoreLink::new(format!("http://{addr}"), key.clone()).unwrap());
        let binding_id = Uuid::nil();
        let sid = "visitor-12345678";
        let message = WireBody {
            widget_key: "wk_test".into(),
            visitor_id: sid.into(),
            messages: vec![WireMessage {
                role: "user".into(),
                text: "first streamed question".into(),
            }],
            stream: true,
            conversation_id: None,
            token: None,
            message_id: Some("m-12345678".into()),
            attachments: Vec::new(),
            action: None,
        };
        let wire = WireSession {
            session_id: Some(sid.into()),
            party_id: format!("wc:{sid}"),
            token: Some(format!("{sid}.c2Vzc2lvbg")),
            ip_hash: "ab".into(),
        };
        let scope = Scope {
            tenant: Uuid::nil(),
            job_id: Uuid::nil(),
            job_key: "j1".into(),
        };
        let resp = core_message(&core, &message, &scope, Some(binding_id), wire, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(states.load(Ordering::SeqCst), 1);
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        let bytes = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let seen = String::from_utf8_lossy(&bytes);
        assert!(seen.contains(": connected"), "{seen}");
        assert_eq!(
            frame_json(&seen, "delta")["text"],
            "First answer.",
            "{seen}"
        );
        let done = frame_json(&seen, "done");
        let wire_id = session_conversation_id(sid);
        assert_eq!(done["status"], "answered", "{done}");
        assert_eq!(done["conversation_id"], wire_id.as_str(), "{done}");
        let issued = done["token"].as_str().expect("done carries the token");
        assert_eq!(
            verify_token(&key, &wire_id, issued),
            Some(format!("conv-core-2~{binding_id}")),
            "{done}"
        );
    }

    /// While the turn's oneshot is pending the SSE stream emits keep-alive comments (`:`) on its interval; the
    /// completed turn then sends its `delta` and `done`.
    #[tokio::test]
    async fn core_sse_keepalives_while_the_turn_is_pending() {
        use http_body_util::BodyExt;

        let key = InternalKey::new("webchat-test-internal-key-0123456789").unwrap();
        let core = Arc::new(CoreLink::new("http://127.0.0.1:9", key.clone()).unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let binding_id = Uuid::nil();
        let resp = core_sse(
            core,
            rx,
            binding_id,
            "wc_stream_test".into(),
            None,
            Duration::from_millis(10),
        );
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body();
        let first = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .expect("the open comment arrives at once")
            .expect("a first frame")
            .expect("a good frame")
            .into_data()
            .expect("data frame");
        assert_eq!(String::from_utf8_lossy(&first).as_ref(), ": connected\n\n");
        let mut seen = String::new();
        let until = tokio::time::Instant::now() + Duration::from_millis(80);
        while tokio::time::Instant::now() < until {
            match tokio::time::timeout_at(until, body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    if let Ok(d) = frame.into_data() {
                        seen.push_str(&String::from_utf8_lossy(&d));
                    }
                }
                _ => break,
            }
        }
        assert!(
            seen.matches(":\n\n").count() >= 2,
            "keep-alive comments while pending: {seen:?}"
        );
        let done = TurnDone {
            status: "answered",
            text: Some("Slow but complete.".into()),
            kind: None,
            conversation_id: Some("conv-core-3".into()),
            citations: vec![json!({
                "title": "Shipping",
                "provenance": {"source_url": "https://shop.example/shipping"}
            })],
            retry_after_s: Some(3),
        };
        assert!(tx.send(Ok(done)).is_ok());
        let mut tail = String::new();
        while let Ok(Some(Ok(frame))) =
            tokio::time::timeout(Duration::from_secs(2), body.frame()).await
        {
            if let Ok(d) = frame.into_data() {
                tail.push_str(&String::from_utf8_lossy(&d));
            }
        }
        let all = format!("{seen}{tail}");
        assert_eq!(
            frame_json(&all, "delta")["text"],
            "Slow but complete.",
            "{all}"
        );
        let done = frame_json(&all, "done");
        assert_eq!(done["status"], "answered", "{done}");
        assert_eq!(done["conversation_id"], "wc_stream_test", "{done}");
        assert_eq!(done["retry_after_s"], json!(3), "{done}");
        assert_eq!(done["citations"][0]["title"], "Shipping", "{done}");
        let issued = done["token"].as_str().expect("token on done");
        assert_eq!(
            verify_token(&key, "wc_stream_test", issued),
            Some(format!("conv-core-3~{binding_id}")),
            "{done}"
        );
    }

    /// A failed core turn becomes one `error` frame carrying its public code and any `retry_after_s` from the
    /// refusal's `Retry-After` header.
    #[tokio::test]
    async fn a_failed_core_turn_streams_an_error_frame_with_code_and_retry_after() {
        let key = InternalKey::new("webchat-test-internal-key-0123456789").unwrap();
        let core = Arc::new(CoreLink::new("http://127.0.0.1:9", key).unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let resp = core_sse(core, rx, Uuid::nil(), "wc_err".into(), None, KEEP_ALIVE);
        let mut refused = error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        refused
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from(7));
        assert!(
            tx.send(Err(TurnError::new(refused, "rate_limited")))
                .is_ok()
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let seen = String::from_utf8_lossy(&bytes);
        let err = frame_json(&seen, "error");
        assert_eq!(err["code"], "rate_limited", "{err}");
        assert_eq!(err["retry_after_s"], json!(7), "{err}");
    }

    /// In-process (no core) edge: a throttled answer carries `retry_after_s` in the JSON response and its HTTP
    /// `Retry-After` header, and in the SSE `done` frame payload.
    #[tokio::test]
    async fn in_process_answered_turn_carries_retry_after_in_json_header_and_done_frame() {
        use crate::interaction::InteractionBackend;
        use tower::ServiceExt;

        struct Hint;
        impl InteractionBackend for Hint {
            fn respond(
                &self,
                _req: InteractionRequest,
            ) -> BoxStream<'static, Result<BackendEvent, BackendError>> {
                stream::iter(vec![
                    Ok(BackendEvent::Delta("The image service is busy.".into())),
                    Ok(BackendEvent::Done {
                        usage: None,
                        citations: Vec::new(),
                        retry_after_s: Some(5),
                    }),
                ])
                .boxed()
            }
        }
        let key = "wk_aaaaaaaaaaaaaaaaaaaaaaaa";
        let mut st =
            crate::channels::EdgeState::new(crate::channels::Registry::default(), Arc::new(Hint));
        let mut bindings = BTreeMap::new();
        bindings.insert(
            key.to_string(),
            Scope {
                tenant: Uuid::nil(),
                job_id: Uuid::nil(),
                job_key: "j1".into(),
            },
        );
        let mut origins = BTreeSet::new();
        origins.insert("https://shop.example".to_string());
        st.webchat = Some(Arc::new(WebChat::new(WebChatConfig {
            bindings,
            allowed_origins: origins,
            public_url: DEFAULT_PUBLIC_URL.into(),
        })));
        let app = crate::channels::router(st);
        let request = |mid: &str, stream: bool| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/webchat/messages")
                .header("content-type", "application/json")
                .header("origin", "https://shop.example")
                .body(Body::from(
                    json!({
                        "widget_key": key,
                        "visitor_id": "visitor-12345678",
                        "message_id": mid,
                        "messages": [{"role": "user", "text": "draw a fox"}],
                        "stream": stream,
                    })
                    .to_string(),
                ))
                .unwrap()
        };
        let r = app
            .clone()
            .oneshot(request("m-json-0001", false))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("5"),
            "the HTTP response carries Retry-After"
        );
        let bytes = axum::body::to_bytes(r.into_body(), 1_000_000)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["text"], "The image service is busy.");
        assert_eq!(body["retry_after_s"], json!(5), "{body}");

        let r = app
            .clone()
            .oneshot(request("m-sse-00001", true))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        let done = text
            .split("\n\n")
            .find(|b| b.contains("event: done"))
            .unwrap_or_else(|| panic!("no done frame in {text}"));
        let data = done
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .unwrap_or_else(|| panic!("no done data in {text}"));
        let v: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(v["retry_after_s"], json!(5), "{text}");
    }
}

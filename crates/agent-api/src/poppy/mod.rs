//! Poppy 1.0 — the Personal Agent Protocol, served by the agent platform.
//!
//! This unit is the identity surface: the domain's `poppy.json`, its RFC 9728 protected-resource
//! metadata and the issuer's RFC 8414 metadata; the refresh-only token endpoint and the revocation
//! endpoint (authenticated by a `private_key_jwt` client assertion, spec §4.1/§4.4); and the Session
//! verification every resource request carries (§5.2/§5.3), bound to ONE agent tenant + job per
//! Poppy client (`poppy_client_tenants`, owner decision 2026-12-13).
//!
//! This company offers signed-out Sessions only (`auth.disabled`), so the token endpoint refuses
//! every refresh with `invalid_grant` and revocation always succeeds (RFC 7009) — there is no
//! refreshable credential to revoke. Conversations (§8), tasks and feedback (§9) are implemented
//! in [`conversations`] and [`tasks`] over [`session::authenticate_session`]; the documents here
//! name their endpoints so a Personal Agent can discover them.
use std::collections::HashSet;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};

use crate::state::AppState;

use self::clients::{now_unix, resolve_client, verify_client_assertion};
use self::error::{PoppyError, PoppyResult, revoked};

pub mod clients;
pub mod conversations;
pub mod discovery;
pub mod error;
pub mod jose;
pub mod session;
pub mod sweep;
pub mod tasks;

const CLIENT_ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const MAX_FORM_BYTES: usize = 16 * 1024;
/// The token/revocation network window (spec: a per-network pre-check before anything is verified).
const RATE_WINDOW_S: i32 = 600;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/.well-known/poppy.json", get(poppy_json))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server/poppy",
            get(authorization_server),
        )
        .route("/poppy/token", post(token))
        .route("/poppy/revoke", post(revoke))
        .route("/poppy/conversations", post(conversations::start))
        .route(
            "/poppy/conversations/{id}/messages",
            post(conversations::message),
        )
        .route(
            "/poppy/conversations/{id}/events",
            get(conversations::events),
        )
        .route(
            "/poppy/conversations/{id}/handoff",
            post(conversations::handoff),
        )
        .route(
            "/poppy/conversations/{id}/handoff/cancel",
            post(conversations::handoff_cancel),
        )
        .route(
            "/poppy/conversations/{id}/close",
            post(conversations::close),
        )
        .route("/poppy/tasks", get(tasks::tasks))
        .route("/poppy/feedback", post(tasks::feedback))
}

async fn poppy_json(State(st): State<AppState>) -> Response {
    no_store(discovery::poppy_document(&st.cfg.poppy))
}

async fn protected_resource(State(st): State<AppState>) -> Response {
    no_store(discovery::protected_resource_metadata(&st.cfg.poppy))
}

async fn authorization_server(State(st): State<AppState>) -> Response {
    no_store(discovery::authorization_server_metadata(&st.cfg.poppy))
}

/// Every Poppy response is `Cache-Control: no-store`: the documents and the refusals must reflect
/// the deployment's state the moment it changes.
fn no_store(value: serde_json::Value) -> Response {
    let mut resp = axum::Json(value).into_response();
    let h = resp.headers_mut();
    h.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    h.insert(
        axum::http::header::PRAGMA,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    resp
}

/// `POST /poppy/token` (spec §4.4): refresh only, and this deployment has nothing to refresh. A
/// valid client assertion with any refresh token is answered `invalid_grant`; an invalid one is
/// `invalid_client` (RFC 7523 §3.2).
async fn token(
    State(st): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip_hash = network_hash(&headers, peer);
    match token_inner(&st, &headers, &body, &ip_hash).await {
        Ok(()) => PoppyError::new(
            "invalid_grant",
            StatusCode::BAD_REQUEST,
            "this Company offers no sign-in and issues no refresh tokens",
        )
        .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn token_inner(
    st: &AppState,
    headers: &HeaderMap,
    body: &Bytes,
    ip_hash: &str,
) -> PoppyResult<()> {
    limit(st, ip_hash).await?;
    let form = parse_form(headers, body)?;
    let get = |k: &str| {
        form.iter()
            .find(|(name, _)| name == k)
            .map(|(_, v)| v.as_str())
    };
    let grant =
        get("grant_type").ok_or_else(|| PoppyError::invalid_request("grant_type is required"))?;
    if grant != "refresh_token" {
        return Err(PoppyError::new(
            "unsupported_grant_type",
            StatusCode::BAD_REQUEST,
            "this Company offers no sign-in; only refresh_token is accepted",
        ));
    }
    let assertion = get("client_assertion").filter(|a| !a.is_empty());
    if get("client_assertion_type") != Some(CLIENT_ASSERTION_TYPE) || assertion.is_none() {
        return Err(PoppyError::invalid_client(
            "private_key_jwt client authentication is required",
        ));
    }
    let assertion = assertion.unwrap_or_default();
    let iss = jose::decode_jwt(assertion)
        .and_then(|j| {
            j.payload
                .get("iss")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .ok_or_else(|| PoppyError::invalid_client("client assertion has no iss"))?;
    if let Some(cid) = get("client_id")
        && cid != iss
    {
        return Err(PoppyError::invalid_client(
            "client_id does not match the client assertion",
        ));
    }
    let client = resolve_client(st, &iss, ip_hash).await?;
    verify_client_assertion(st, assertion, &client, &st.cfg.poppy.issuer(), now_unix()).await?;
    if get("refresh_token").is_none() {
        return Err(PoppyError::invalid_request("refresh_token is required"));
    }
    Ok(())
}

/// `POST /poppy/revoke` (RFC 7009): a well-formed request always succeeds. With `auth.disabled`
/// there is no refreshable credential to revoke, and an agent that revokes must not see a failure it
/// cannot act on.
async fn revoke(
    State(st): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip_hash = network_hash(&headers, peer);
    if let Err(e) = revoke_inner(&st, &headers, &body, &ip_hash).await {
        return e.into_response();
    }
    revoked()
}

async fn revoke_inner(
    st: &AppState,
    headers: &HeaderMap,
    body: &Bytes,
    ip_hash: &str,
) -> PoppyResult<()> {
    limit(st, ip_hash).await?;
    parse_form(headers, body)?;
    Ok(())
}

/// The per-network pre-check that runs before anything about the caller is verified.
async fn limit(st: &AppState, ip_hash: &str) -> PoppyResult<()> {
    let key = format!("poppy-token-ip:{ip_hash}");
    match crate::conversations::webchat_sessions::hit(
        &st.db,
        &key,
        RATE_WINDOW_S,
        st.cfg.poppy.token_requests_per_ip,
    )
    .await
    .map_err(|_| PoppyError::internal())?
    {
        Some(retry) => Err(PoppyError::rate_limited(retry)),
        None => Ok(()),
    }
}

/// The network key of this request: the edge-visible client IP, hashed (the raw IP is never stored).
pub fn network_hash(
    headers: &HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> String {
    let ip = crate::channels::webchat::client_ip(headers, peer.map(|Extension(ConnectInfo(a))| a));
    jose::sha256_hex(&ip)
}

/// An `application/x-www-form-urlencoded` body: the exact content type, a 16 KiB cap, and no
/// repeated parameter (an OAuth body MUST NOT repeat one).
fn parse_form(headers: &HeaderMap, body: &Bytes) -> PoppyResult<Vec<(String, String)>> {
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !content_type.starts_with("application/x-www-form-urlencoded") {
        return Err(PoppyError::invalid_request(
            "body must be application/x-www-form-urlencoded",
        ));
    }
    if body.len() > MAX_FORM_BYTES {
        return Err(PoppyError::invalid_request("body too large"));
    }
    let pairs: Vec<(String, String)> = form_urlencoded::parse(body).into_owned().collect();
    let mut seen = HashSet::with_capacity(pairs.len());
    for (name, _) in &pairs {
        if !seen.insert(name.clone()) {
            return Err(PoppyError::invalid_request(format!(
                "parameter {name} repeated"
            )));
        }
    }
    Ok(pairs)
}

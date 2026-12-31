//! The HTTP surface of `channel-ingress`:
//!
//! - `POST /api/{kind}/webhook/{binding_id}` — `kind` = `telegram` (Phase 1; any other kind is 404). One path shape
//!   for every product; the route table names the owner.
//! - `GET /healthz`, `GET /readyz` — liveness and readiness (listening + route table loaded). No binding ids or
//!   secrets are exposed.
//!
//! Request order: kind → optional IP allow-list → per-IP token bucket → route lookup (unknown/disabled/invalid id is
//! a 200 no-op) → per-binding token bucket → 256 KiB body cap (413, nothing delivered) → `update_id` dedupe (200
//! no-op when already delivered) → forward to the requesting product → record the `update_id` only after an upstream
//! 2xx. A non-2xx upstream answer is never turned into 200.
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::json;

use crate::cidr::TrustedCidrs;
use crate::config::Config;
use crate::dedupe::DedupeCache;
use crate::limits::RateLimiter;
use crate::proxy::{self, MAX_BODY_BYTES};
use crate::routes::{RouteRegistry, SUPPORTED_KINDS, TableRegistry, valid_binding_id};

#[derive(Clone)]
pub struct AppState {
    pub routes: Arc<dyn RouteRegistry>,
    pub http: reqwest::Client,
    pub limits: Arc<RateLimiter>,
    pub dedupe: Arc<DedupeCache>,
    pub trusted: TrustedCidrs,
    pub upstream_timeout: Duration,
    pub body_limit: usize,
}

impl AppState {
    pub fn new(routes: Arc<dyn RouteRegistry>, cfg: &Config) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // products answer in-cluster; a redirect is never expected and must not be followed blindly
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            routes,
            http,
            limits: Arc::new(RateLimiter::new(cfg.rate)),
            dedupe: Arc::new(DedupeCache::new(cfg.dedupe_ttl, cfg.dedupe_max)),
            trusted: cfg.trusted_cidrs.clone(),
            upstream_timeout: cfg.upstream_timeout,
            body_limit: MAX_BODY_BYTES,
        })
    }

    /// A state over a fixed in-memory table (tests, and simple local runs).
    pub fn with_table(table: crate::routes::RouteTable, cfg: &Config) -> anyhow::Result<Self> {
        Self::new(Arc::new(TableRegistry(Arc::new(table))), cfg)
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/api/{kind}/webhook/{binding_id}", post(webhook))
        .with_state(state)
}

async fn healthz() -> axum::Json<serde_json::Value> {
    axum::Json(json!({"status": "ok"}))
}

async fn readyz(State(st): State<AppState>) -> axum::Json<serde_json::Value> {
    axum::Json(json!({
        "status": "ready",
        "routes": st.routes.count(),
        "kinds": SUPPORTED_KINDS,
    }))
}

/// The caller's IP: `CF-Connecting-IP` (set by Cloudflare in front of the ingress), else `X-Real-IP`, else the first
/// `X-Forwarded-For` entry, else the socket peer. Proxy headers are trustworthy only while the ingress is reachable
/// only through that proxy (or the default-off `INGRESS_TRUSTED_CIDRS` is unused).
pub fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    for name in ["cf-connecting-ip", "x-real-ip"] {
        if let Some(ip) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return ip;
        }
    }
    if let Some(ip) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
    {
        return ip;
    }
    peer.ip()
}

async fn webhook(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((kind, binding_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !SUPPORTED_KINDS.contains(&kind.as_str()) {
        return proxy::telegram_error(StatusCode::NOT_FOUND, "Not Found", None);
    }
    let ip = client_ip(&headers, peer);
    if !st.trusted.is_empty() && !st.trusted.allows(ip) {
        tracing::info!(%ip, kind = %kind, "channel_ingress_ip_refused");
        return proxy::telegram_error(StatusCode::FORBIDDEN, "Forbidden", None);
    }
    if let Err(retry_after) = st.limits.check_ip(&ip.to_string()) {
        tracing::info!(%ip, retry_after, "channel_ingress_ip_rate_limited");
        return proxy::telegram_error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("Too Many Requests: retry after {retry_after}"),
            Some(retry_after),
        );
    }
    if !valid_binding_id(&binding_id) {
        return proxy::ok_noop();
    }
    let Some(route) = st.routes.lookup(&binding_id).await else {
        // unknown, disabled or otherwise unroutable: a uniform 200 no-op (never an existence oracle)
        return proxy::ok_noop();
    };
    if route.kind != kind {
        return proxy::ok_noop();
    }
    if let Err(retry_after) = st.limits.check_binding(&binding_id) {
        tracing::info!(binding = %binding_id, retry_after, "channel_ingress_binding_rate_limited");
        return proxy::telegram_error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("Too Many Requests: retry after {retry_after}"),
            Some(retry_after),
        );
    }
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        && len > st.body_limit as u64
    {
        return proxy::telegram_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request Entity Too Large",
            None,
        );
    }
    let body = match to_bytes(body, st.body_limit).await {
        Ok(b) => b,
        Err(_) => {
            return proxy::telegram_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request Entity Too Large",
                None,
            );
        }
    };
    let update_id = proxy::telegram_update_id(&body);
    if let Some(id) = update_id
        && st.dedupe.is_seen(&binding_id, id)
    {
        return proxy::ok_noop();
    }
    let outcome = proxy::forward(
        &st.http,
        &route,
        &kind,
        &binding_id,
        &headers,
        body,
        st.upstream_timeout,
    )
    .await;
    if outcome.delivered {
        if let Some(id) = update_id {
            st.dedupe.mark(&binding_id, id);
        }
        tracing::info!(
            product = route.product.as_str(),
            binding = %binding_id,
            "channel_ingress_delivered"
        );
    } else {
        tracing::warn!(
            product = route.product.as_str(),
            binding = %binding_id,
            status = outcome.response.status().as_u16(),
            "channel_ingress_upstream_failed"
        );
    }
    outcome.response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn client_ip_prefers_cloudflare_then_real_ip_then_forwarded_then_peer() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let mut h = HeaderMap::new();
        assert_eq!(client_ip(&h, peer), "127.0.0.1".parse::<IpAddr>().unwrap());
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.2, 203.0.113.1"),
        );
        assert_eq!(
            client_ip(&h, peer),
            "198.51.100.2".parse::<IpAddr>().unwrap()
        );
        h.insert("x-real-ip", HeaderValue::from_static("203.0.113.5"));
        assert_eq!(
            client_ip(&h, peer),
            "203.0.113.5".parse::<IpAddr>().unwrap()
        );
        h.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.9"));
        assert_eq!(
            client_ip(&h, peer),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        // an unparseable CF header falls through rather than refusing the request
        h.insert("cf-connecting-ip", HeaderValue::from_static("not-an-ip"));
        assert_eq!(
            client_ip(&h, peer),
            "203.0.113.5".parse::<IpAddr>().unwrap()
        );
    }
}

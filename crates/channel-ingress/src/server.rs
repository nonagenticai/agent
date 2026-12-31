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

/// The peers allowed to set `CF-Connecting-IP`: loopback, RFC1918, link-local, IPv6 unique-local, and the
/// 100.64/10 shared range (the cluster, tailnet and cloudflared path). Mirrors agent-api's web chat guard
/// (`crates/agent-api/src/channels/webchat.rs`): a public peer is a client talking to the ingress directly, so its
/// header is a claim, not an observation.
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

/// The caller's IP for the allow-list and the per-IP rate-limit key: `CF-Connecting-IP` (set by Cloudflare, which
/// overwrites a client's own) only when the socket peer is a trusted proxy, else the socket peer itself.
/// `X-Forwarded-For` and `X-Real-IP` are never trusted: from an untrusted peer they would let a client spoof the
/// allow-list or rotate its rate-limit key; even behind the proxy Cloudflare owns `CF-Connecting-IP`, not them.
/// `to_canonical` folds an IPv4-mapped `::ffff:a.b.c.d` peer into its IPv4 address for both trust and the key.
pub fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    let peer = peer.ip().to_canonical();
    if trusted_proxy(peer)
        && let Some(ip) = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
    {
        return ip.to_canonical();
    }
    peer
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

    fn ip(s: &str) -> IpAddr {
        s.parse::<IpAddr>().unwrap()
    }

    fn ip4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn client_ip_honours_cloudflare_only_behind_a_trusted_proxy() {
        let public: SocketAddr = "192.0.2.9:4000".parse().unwrap();
        let private: SocketAddr = "10.1.2.3:4000".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let shared = SocketAddr::new(ip4(100, 70, 1, 2), 4000);
        let mapped: SocketAddr = "[::ffff:10.0.0.5]:4000".parse().unwrap();
        let mut h = HeaderMap::new();
        // X-Forwarded-For and X-Real-IP are never trusted, not even from a trusted peer
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.2, 203.0.113.1"),
        );
        h.insert("x-real-ip", HeaderValue::from_static("203.0.113.5"));
        assert_eq!(client_ip(&h, public), ip("192.0.2.9"));
        assert_eq!(client_ip(&h, private), ip("10.1.2.3"));
        assert_eq!(client_ip(&h, loopback), ip("127.0.0.1"));
        // CF-Connecting-IP is trusted from the proxy path only: a public peer cannot spoof it
        h.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.4"));
        assert_eq!(client_ip(&h, public), ip("192.0.2.9"));
        assert_eq!(client_ip(&h, private), ip("198.51.100.4"));
        assert_eq!(client_ip(&h, loopback), ip("198.51.100.4"));
        assert_eq!(client_ip(&h, shared), ip("198.51.100.4"));
        assert_eq!(client_ip(&h, mapped), ip("198.51.100.4"));
        // an unparseable CF header falls back to the peer rather than refusing the request
        h.insert("cf-connecting-ip", HeaderValue::from_static("not-an-ip"));
        assert_eq!(client_ip(&h, private), ip("10.1.2.3"));
        h.insert("cf-connecting-ip", HeaderValue::from_static("2001:db8::1"));
        assert_eq!(client_ip(&h, private), ip("2001:db8::1"));
        // a mapped IPv4 loopback peer is canonicalised and trusts the header too
        let mapped_loopback: SocketAddr = "[::ffff:127.0.0.1]:4000".parse().unwrap();
        h.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.4"));
        assert_eq!(client_ip(&h, mapped_loopback), ip("198.51.100.4"));
    }

    #[test]
    fn trusted_proxies_are_the_private_and_platform_ranges() {
        let trusted = [
            ip("127.0.0.1"),
            ip4(10, 0, 0, 5),
            ip("172.16.4.2"),
            ip("192.168.1.2"),
            ip("169.254.1.1"),
            ip4(100, 64, 0, 1),
            ip4(100, 127, 255, 254),
            ip("::1"),
            ip("fd00::1"),
            ip("fe80::1"),
        ];
        // No value in the panic message: the address is not logged (CodeQL cleartext-logging).
        for addr in trusted {
            assert!(trusted_proxy(addr));
        }
        let public = [
            ip("192.0.2.9"),
            ip("203.0.113.1"),
            ip("198.51.100.1"),
            ip("8.8.8.8"),
            ip4(100, 63, 0, 1),
            ip4(100, 128, 0, 1),
            ip("2001:db8::1"),
        ];
        for addr in public {
            assert!(!trusted_proxy(addr));
        }
    }
}

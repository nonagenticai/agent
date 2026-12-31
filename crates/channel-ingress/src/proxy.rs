//! Forwarding one verified-by-nobody, capped, rate-limited, de-duplicated Telegram update to the product that owns
//! the binding, and mapping the product's answer back to Telegram.
//!
//! Each product keeps its own authentication and persisted dedupe; the ingress only carries the raw body and the
//! request's `Content-Type` and `X-*` headers (the Telegram `X-Telegram-Bot-Api-Secret-Token` and any other `X-*`
//! auth header) to the product's in-cluster inbound path:
//!
//! | product | forwarded path |
//! |---|---|
//! | `agent` | `POST {target}/api/channels/{kind}/webhook/{binding_id}` (agent-edge; it verifies the binding's HMAC) |
//! | `conveyor` | `POST {target}/api/channels/{binding_id}/inbound` (per-binding sealed secret) |
//! | `carebus` | `POST {target}/api/telegram/webhook` (carebus's own secret / allow-list) |
//!
//! Response mapping: 2xx is relayed (streamed) and `delivered = true`; upstream 401/403 becomes 401; upstream 429 and
//! 503 are relayed with a Telegram-style `parameters.retry_after` (from the upstream header or JSON, else a default);
//! any other 5xx, a redirect or a transport error becomes 503 with `retry_after` so Telegram retries; any other 4xx
//! is relayed unchanged. A non-2xx upstream result is never turned into 200.
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::routes::{Product, Route};

/// Telegram webhook bodies are well under this; a larger one is 413 and delivered nowhere.
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// Default `retry_after` (seconds) when an upstream 503/5xx or transport error carries none.
pub const DEFAULT_RETRY_AFTER_S: u64 = 5;
/// Default `retry_after` (seconds) for an upstream 429 that carries none.
pub const DEFAULT_RATE_LIMIT_RETRY_AFTER_S: u64 = 1;

/// One forwarding result. `delivered` is true only for an upstream 2xx (the only case the edge dedupes on).
pub struct ForwardOutcome {
    pub response: Response,
    pub delivered: bool,
}

/// The in-cluster URL for `binding_id` on `route`'s product. `route.target_url` is a base URL (no query/fragment).
pub fn upstream_url(route: &Route, kind: &str, binding_id: &str) -> String {
    let base = route.target_url.trim_end_matches('/');
    match route.product {
        Product::Agent => format!("{base}/api/channels/{kind}/webhook/{binding_id}"),
        Product::Conveyor => format!("{base}/api/channels/{binding_id}/inbound"),
        Product::Carebus => format!("{base}/api/telegram/webhook"),
    }
}

/// The headers forwarded to a product: `Content-Type` and every `X-*` header (which includes
/// `X-Telegram-Bot-Api-Secret-Token` and any other provider auth header), except the client-IP headers a caller
/// may have shaped. Transport headers, `Host`, `Content-Length` and `Authorization` are not forwarded (the
/// products authenticate by the provider secret header).
///
/// Client-IP headers (`CF-Connecting-IP`, `X-Real-IP`, `X-Forwarded-For`, `True-Client-IP`, `Forwarded`) are
/// stripped: products read them as the visitor's address (e.g. agent-api's `site_channel::raw_ip`), and a caller
/// must not be able to spoof what the product records. The ingress's verified client IP is deliberately not
/// rewritten into them; a product that needs the verified address gets it through an explicit contract, not a
/// header any caller can shadow.
pub fn forward_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src {
        let keep = name == header::CONTENT_TYPE || name.as_str().starts_with("x-");
        if keep && !is_hop_by_hop(name.as_str()) && !is_client_ip_header(name.as_str()) {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// A header that names the caller's IP (as opposed to a provider auth header such as
/// `X-Telegram-Bot-Api-Secret-Token`). Never forwarded across the ingress.
fn is_client_ip_header(name: &str) -> bool {
    matches!(
        name,
        "cf-connecting-ip" | "x-real-ip" | "x-forwarded-for" | "true-client-ip" | "forwarded"
    )
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// A Telegram-style error body: `{"ok":false,"error_code":…,"description":…[, "parameters":{"retry_after":N}]}`.
/// `retry_after` also sets the HTTP `Retry-After` header.
pub fn telegram_error(status: StatusCode, description: &str, retry_after: Option<u64>) -> Response {
    let mut body = json!({
        "ok": false,
        "error_code": status.as_u16(),
        "description": description,
    });
    if let Some(n) = retry_after {
        body["parameters"] = json!({"retry_after": n});
    }
    let mut resp = (status, axum::Json(body)).into_response();
    if let Some(n) = retry_after
        && let Ok(v) = HeaderValue::from_str(&n.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// The Telegram ack body for a no-op (unknown/disabled binding, duplicate update, invalid id).
pub fn ok_noop() -> Response {
    (StatusCode::OK, axum::Json(json!({"ok": true}))).into_response()
}

/// The Telegram `update_id` of a body, when it parses as a JSON object with an integer `update_id`. A body that does
/// not (a malformed payload) is still forwarded; only dedupe needs the id.
pub fn telegram_update_id(body: &[u8]) -> Option<i64> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v.get("update_id")?.as_i64()
}

/// `retry_after` seconds from an upstream `Retry-After` header (delta seconds) or a Telegram-style JSON body
/// (`parameters.retry_after`, `retry_after`, `retry_after_s`, `error.retry_after_s`). Zero is treated as absent.
pub fn parse_retry_after(header_value: Option<&str>, body: &[u8]) -> Option<u64> {
    if let Some(h) = header_value
        && let Ok(n) = h.trim().parse::<u64>()
        && n > 0
    {
        return Some(n);
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    let n = v
        .get("parameters")
        .and_then(|p| p.get("retry_after"))
        .and_then(Value::as_u64)
        .or_else(|| v.get("retry_after").and_then(Value::as_u64))
        .or_else(|| v.get("retry_after_s").and_then(Value::as_u64))
        .or_else(|| {
            v.get("error")
                .and_then(|e| e.get("retry_after_s"))
                .and_then(Value::as_u64)
        })?;
    (n > 0).then_some(n)
}

fn http_status(s: reqwest::StatusCode) -> StatusCode {
    StatusCode::from_u16(s.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

/// Forward one update to the product and map its answer for Telegram.
#[allow(clippy::too_many_arguments)]
pub async fn forward(
    http: &reqwest::Client,
    route: &Route,
    kind: &str,
    binding_id: &str,
    headers: &HeaderMap,
    body: Bytes,
    timeout: Duration,
) -> ForwardOutcome {
    let url = upstream_url(route, kind, binding_id);
    let request = http
        .post(&url)
        .headers(forward_headers(headers))
        .timeout(timeout)
        .body(body);
    let resp = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            // never format the URL or the error text into the response; only the classification is logged
            tracing::warn!(
                product = route.product.as_str(),
                binding = %binding_id,
                timeout = e.is_timeout(),
                "channel_ingress_upstream_transport_error"
            );
            let n = DEFAULT_RETRY_AFTER_S;
            let response = telegram_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("Service Unavailable: retry after {n}"),
                Some(n),
            );
            return ForwardOutcome {
                response,
                delivered: false,
            };
        }
    };
    let status = resp.status();
    if status.is_success() {
        let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).cloned();
        let mut builder = Response::builder().status(http_status(status));
        if let Some(ct) = content_type {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let response = builder
            .body(Body::from_stream(resp.bytes_stream()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        return ForwardOutcome {
            response,
            delivered: true,
        };
    }
    let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).cloned();
    let retry_header = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let up_body = resp.bytes().await.unwrap_or_default();
    let retry = parse_retry_after(retry_header.as_deref(), &up_body);
    let code = status.as_u16();
    let response = if code == 429 {
        let n = retry.unwrap_or(DEFAULT_RATE_LIMIT_RETRY_AFTER_S);
        telegram_error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("Too Many Requests: retry after {n}"),
            Some(n),
        )
    } else if code == 503 {
        let n = retry.unwrap_or(DEFAULT_RETRY_AFTER_S);
        telegram_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("Service Unavailable: retry after {n}"),
            Some(n),
        )
    } else if code == 401 || code == 403 {
        telegram_error(StatusCode::UNAUTHORIZED, "Unauthorized", None)
    } else if status.is_server_error() || status.is_redirection() {
        let n = DEFAULT_RETRY_AFTER_S;
        telegram_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("Service Unavailable: retry after {n}"),
            Some(n),
        )
    } else {
        // any other 4xx is the product's own refusal: relay it unchanged (never 200)
        let mut builder = Response::builder().status(http_status(status));
        if let Some(ct) = content_type {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        builder
            .body(Body::from(up_body))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
    };
    ForwardOutcome {
        response,
        delivered: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::Route;

    fn route(product: Product, target: &str) -> Route {
        Route {
            binding_id: "b-1".into(),
            kind: "telegram".into(),
            product,
            target_url: target.trim_end_matches('/').to_string(),
            enabled: true,
        }
    }

    #[test]
    fn each_product_gets_its_own_inbound_path() {
        let agent = route(Product::Agent, "http://agent-edge.agent:8099");
        assert_eq!(
            upstream_url(&agent, "telegram", "b-1"),
            "http://agent-edge.agent:8099/api/channels/telegram/webhook/b-1"
        );
        let conveyor = route(Product::Conveyor, "http://conveyor.conveyor:8930/");
        assert_eq!(
            upstream_url(&conveyor, "telegram", "b-1"),
            "http://conveyor.conveyor:8930/api/channels/b-1/inbound"
        );
        let carebus = route(Product::Carebus, "http://carebus.care-bus:8100");
        assert_eq!(
            upstream_url(&carebus, "telegram", "b-1"),
            "http://carebus.care-bus:8100/api/telegram/webhook"
        );
    }

    #[test]
    fn only_content_type_and_x_headers_are_forwarded() {
        let mut src = HeaderMap::new();
        src.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        src.insert(
            "x-telegram-bot-api-secret-token",
            HeaderValue::from_static("test-secret"),
        );
        src.insert("x-other-auth", HeaderValue::from_static("other"));
        src.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.9"));
        src.insert("x-real-ip", HeaderValue::from_static("203.0.113.8"));
        src.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.7, 10.0.0.1"),
        );
        src.insert("true-client-ip", HeaderValue::from_static("203.0.113.6"));
        src.insert("forwarded", HeaderValue::from_static("for=203.0.113.5"));
        src.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer nope"),
        );
        src.insert(header::HOST, HeaderValue::from_static("channels.example"));
        src.insert(header::CONTENT_LENGTH, HeaderValue::from_static("12"));
        src.insert(header::USER_AGENT, HeaderValue::from_static("TelegramBot"));
        let out = forward_headers(&src);
        assert_eq!(out.get(header::CONTENT_TYPE).unwrap(), "application/json");
        assert_eq!(
            out.get("x-telegram-bot-api-secret-token").unwrap(),
            "test-secret"
        );
        assert_eq!(out.get("x-other-auth").unwrap(), "other");
        for stripped in [
            "cf-connecting-ip",
            "x-real-ip",
            "x-forwarded-for",
            "true-client-ip",
            "forwarded",
        ] {
            assert!(
                out.get(stripped).is_none(),
                "client-IP header {stripped} must not be forwarded"
            );
        }
        assert!(out.get(header::AUTHORIZATION).is_none());
        assert!(out.get(header::HOST).is_none());
        assert!(out.get(header::CONTENT_LENGTH).is_none());
        assert!(out.get(header::USER_AGENT).is_none());
    }

    #[test]
    fn update_id_is_read_from_telegram_json_only() {
        assert_eq!(
            telegram_update_id(br#"{"update_id": 12345, "message": {}}"#),
            Some(12345)
        );
        assert_eq!(telegram_update_id(br#"{"message": {}}"#), None);
        assert_eq!(telegram_update_id(b"not json"), None);
        assert_eq!(telegram_update_id(br#"{"update_id": "123"}"#), None);
    }

    #[test]
    fn retry_after_comes_from_the_header_or_the_json_body() {
        assert_eq!(parse_retry_after(Some("7"), b""), Some(7));
        assert_eq!(parse_retry_after(Some("0"), b""), None);
        assert_eq!(parse_retry_after(None, br#"{"retry_after": 3}"#), Some(3));
        assert_eq!(
            parse_retry_after(None, br#"{"parameters": {"retry_after": 11}}"#),
            Some(11)
        );
        assert_eq!(
            parse_retry_after(None, br#"{"error": {"retry_after_s": 9}}"#),
            Some(9)
        );
        assert_eq!(parse_retry_after(None, b"nope"), None);
        assert_eq!(
            parse_retry_after(Some("4"), br#"{"retry_after": 99}"#),
            Some(4),
            "the header wins over the body"
        );
    }

    #[test]
    fn telegram_errors_carry_the_retry_after_parameter_and_header() {
        let r = telegram_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too Many Requests: retry after 4",
            Some(4),
        );
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(r.headers().get(header::RETRY_AFTER).unwrap(), "4");
    }
}

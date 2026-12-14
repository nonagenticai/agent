//! Shared pieces of the public site channel (TAP + UCP, ports of chat-bridge `src/tap/` and
//! `src/ucp/`): the in-process rate limiter, client-IP hashing, random ids, and the SSRF-guarded
//! JSON fetch both key directories and UCP platform profiles use.
//!
//! None of this is tenant data: the endpoints are anonymous public protocol doors (like nonagentic.ai's
//! chat-bridge), so they carry no tenant context; their state tables are `Class::Protocol` (app-only,
//! never platform-readable, retention-bounded; see migration 0276).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Chat-bridge `budget.windowSeconds`: the sliding-window length of the site-channel limiter.
pub const RATE_WINDOW_SECONDS: i64 = 600;

#[derive(Clone, Copy)]
struct Window {
    count: i64,
    reset_at_ms: i64,
}

/// Fixed-window per-key limiter (port of chat-bridge `src/ratelimit.ts` `hit` for named buckets).
/// One instance lives per `agent-api` process; expired windows are reclaimed lazily so a stream of
/// never-seen IPs cannot grow the map without bound.
#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<String, Window>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Count one hit against `prefix:key`; false when the window already holds `limit` hits.
    pub fn allow(&self, prefix: &str, key: &str, limit: i64, window_seconds: i64) -> bool {
        if limit <= 0 {
            return false;
        }
        let now = Self::now_ms();
        let k = format!("{prefix}:{key}");
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 10_000 {
            map.retain(|_, w| w.reset_at_ms > now);
        }
        match map.get_mut(&k) {
            None => {
                map.insert(
                    k,
                    Window {
                        count: 1,
                        reset_at_ms: now + window_seconds * 1000,
                    },
                );
                true
            }
            Some(w) if w.reset_at_ms <= now => {
                w.count = 1;
                w.reset_at_ms = now + window_seconds * 1000;
                true
            }
            Some(w) => {
                if w.count >= limit {
                    false
                } else {
                    w.count += 1;
                    true
                }
            }
        }
    }

    /// Seconds until the bucket rolls over (at least 1; a never-seen bucket answers 1).
    pub fn retry_after(&self, prefix: &str, key: &str) -> u64 {
        let now = Self::now_ms();
        let k = format!("{prefix}:{key}");
        let map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&k) {
            None => 1,
            Some(w) => {
                let left = w.reset_at_ms - now;
                if left <= 0 {
                    1
                } else {
                    ((left + 999) / 1000).max(1) as u64
                }
            }
        }
    }
}

pub fn sha256_hex(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest.as_slice() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `bytes` random bytes, base64url without padding (chat-bridge `poppy/jose.ts randomId`).
pub fn random_id(bytes: usize) -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .expect("system RNG unavailable");
    URL_SAFE_NO_PAD.encode(buf)
}

/// The visitor's IP from the edge headers (`cf-connecting-ip`, then the first `x-forwarded-for` hop),
/// bounded to a parsed IP; "unknown" when neither names one. The raw IP is never stored, only its hash.
pub fn raw_ip(headers: &HeaderMap) -> String {
    let parsed = |raw: &str| -> Option<String> {
        raw.trim()
            .parse::<IpAddr>()
            .ok()
            .map(|ip| ip.to_canonical().to_string())
    };
    if let Some(ip) = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(parsed)
    {
        return ip;
    }
    if let Some(ip) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .and_then(parsed)
    {
        return ip;
    }
    "unknown".to_string()
}

/// The per-network key: sha256 hex of the parsed IP (or "unknown").
pub fn ip_hash(headers: &HeaderMap) -> String {
    sha256_hex(&raw_ip(headers))
}

pub fn user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(400).collect::<String>())
        .filter(|s| !s.is_empty())
}

pub fn cf_country(headers: &HeaderMap) -> Option<String> {
    headers
        .get("cf-ipcountry")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
}

/// Percent-decode a path segment (the JS `decodeURIComponent` the UCP router applied to ids).
pub fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The JSON error body chat-bridge's `jsonResponse` produced: `Cache-Control: no-store`,
/// `Pragma: no-cache`, `content-type: application/json`.
pub fn json_response(status: StatusCode, body: Value) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut r = (status, axum::Json(body)).into_response();
    let h = r.headers_mut();
    h.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    h.insert(
        axum::http::header::PRAGMA,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    r
}

// ── SSRF-guarded JSON fetch (chat-bridge `poppy/safe-fetch.ts`) ───────────────────────────────────────

#[derive(Debug, Clone)]
pub enum FetchError {
    /// The URL or the connected address was refused by the outbound guard.
    Refused(String),
    /// A transport failure (timeout, connection error); never the URL's fault in our report.
    Network(String),
}

impl FetchError {
    pub fn message(&self) -> &str {
        match self {
            FetchError::Refused(m) | FetchError::Network(m) => m,
        }
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, FetchError::Refused(_))
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

pub struct FetchedJson {
    pub body: Value,
    pub max_age_seconds: Option<i64>,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
}

/// `host[:port]` of a URL, lower-cased: the form the local-test allow-list names.
pub fn host_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// The URL rules alone (chat-bridge `checkFetchableUrl`): https (or http for an allow-listed test
/// host), no credentials, no fragment, port 443 only unless allow-listed, no disallowed IP literal.
pub fn check_fetchable_url(raw: &str, insecure_hosts: &[String]) -> Result<Url, FetchError> {
    let url = Url::parse(raw.trim()).map_err(|_| FetchError::Refused("not a URL".to_string()))?;
    let host = host_key(&url);
    let insecure_ok = insecure_hosts
        .iter()
        .any(|h| h.trim().eq_ignore_ascii_case(&host));
    if url.scheme() != "https" && !(insecure_ok && url.scheme() == "http") {
        return Err(FetchError::Refused("not an https URL".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::Refused("URL carries credentials".into()));
    }
    if url.fragment().is_some() {
        return Err(FetchError::Refused("URL has a fragment".into()));
    }
    if !insecure_ok && url.port().is_some() {
        return Err(FetchError::Refused("only port 443 is fetched".into()));
    }
    if !insecure_ok {
        let bare = url
            .host_str()
            .unwrap_or_default()
            .trim_start_matches('[')
            .trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>()
            && !crate::netguard::is_public(ip)
        {
            return Err(FetchError::Refused("address not allowed".into()));
        }
    }
    Ok(url)
}

fn is_json_content_type(raw: &str) -> bool {
    let ct = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some(rest) = ct.strip_prefix("application/") else {
        return false;
    };
    if rest == "json" {
        return true;
    }
    if let Some(prefix) = rest.strip_suffix("+json") {
        return !prefix.is_empty()
            && prefix.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')
            });
    }
    false
}

pub fn max_age_of(cache_control: &str) -> Option<i64> {
    let cc = cache_control.to_ascii_lowercase();
    if cc.contains("no-store") || cc.contains("no-cache") {
        return Some(0);
    }
    for name in ["s-maxage", "max-age"] {
        let mut from = 0;
        while let Some(idx) = cc[from..].find(name) {
            let at = from + idx;
            let boundary = at == 0
                || !cc.as_bytes()[at - 1].is_ascii_alphanumeric() && cc.as_bytes()[at - 1] != b'-';
            let rest = &cc[at + name.len()..];
            if boundary && let Some(v) = rest.strip_prefix('=') {
                let digits: String = v
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = digits.parse::<i64>() {
                    return Some(n);
                }
            }
            from = at + name.len();
        }
    }
    None
}

/// One bounded GET of a JSON document (chat-bridge `safeFetchJson`): no redirects, no proxy, a
/// total timeout, a hard byte cap, the public-address guard pinning DNS unless the host is on the
/// local-tests-only insecure list, and the response must be a 200 with a JSON content type.
pub async fn safe_fetch_json(
    raw: &str,
    policy: &crate::netguard::Policy,
    insecure_hosts: &[String],
    accept: &str,
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<FetchedJson, FetchError> {
    let url = check_fetchable_url(raw, insecure_hosts)?;
    let host = host_key(&url);
    let insecure_ok = insecure_hosts
        .iter()
        .any(|h| h.trim().eq_ignore_ascii_case(&host));
    let timeout = Duration::from_millis(timeout_ms);
    let (client, request_url) = if insecure_ok {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(timeout)
            .build()
            .map_err(|e| FetchError::Network(e.to_string()))?;
        (client, url)
    } else {
        let checked = crate::netguard::check_url(raw, policy, Uuid::nil())
            .map_err(|e| FetchError::Refused(e.detail.clone()))?;
        let client = crate::netguard::pinned_client(&checked, policy, Uuid::nil(), timeout)
            .await
            .map_err(|e| FetchError::Refused(e.detail.clone()))?;
        (client, checked)
    };
    let mut resp = client
        .get(request_url)
        .header(reqwest::header::ACCEPT, accept)
        .header(
            reqwest::header::USER_AGENT,
            "agent-site-channel/1 (+https://nonagentic.ai)",
        )
        .send()
        .await
        .map_err(|e| FetchError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(FetchError::Refused(format!(
            "redirected ({status}); redirects are not followed"
        )));
    }
    if status != 200 {
        return Err(FetchError::Refused(format!("HTTP {status}")));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !is_json_content_type(&content_type) {
        return Err(FetchError::Refused(format!(
            "content-type {} is not JSON",
            if content_type.is_empty() {
                "missing"
            } else {
                &content_type
            }
        )));
    }
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(FetchError::Refused(format!(
            "larger than {max_bytes} bytes"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| FetchError::Network(e.to_string()))?
    {
        if bytes.len() + chunk.len() > max_bytes {
            return Err(FetchError::Refused(format!(
                "larger than {max_bytes} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| FetchError::Refused("body is not JSON".into()))?;
    let max_age_seconds = resp
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .and_then(max_age_of);
    Ok(FetchedJson {
        body,
        max_age_seconds,
        headers: resp.headers().clone(),
        bytes,
    })
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A once-a-minute gate for the opportunistic retention sweep (chat-bridge Poppy's
/// `purgeExpired`, called from the same request path).
#[derive(Default)]
pub struct PurgeGate {
    last_ms: Mutex<i64>,
}

impl PurgeGate {
    fn due(&self, every_ms: i64) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut last = self.last_ms.lock().unwrap_or_else(|e| e.into_inner());
        if now - *last >= every_ms {
            *last = now;
            true
        } else {
            false
        }
    }
}

/// Delete protocol rows past their retention at most once a minute. The TAP nonce cache, UCP
/// idempotency rows and expired checkouts are transient; an order is the fulfilment record and is
/// kept 365 days. A failure is logged, never surfaced: cleanup must not break a request.
pub fn maybe_purge(pool: &sqlx::PgPool, gate: &PurgeGate) {
    if !gate.due(60_000) {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(e) = purge_expired(&pool).await {
            tracing::warn!(error = %e, "site_channel_purge_failed");
        }
    });
}

async fn purge_expired(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM tap_nonces WHERE expires_at < now()")
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM ucp_idempotency WHERE expires_at < now()")
        .execute(pool)
        .await?;
    // UCP orders outlive their checkout (the FK is ON DELETE SET NULL); keep the record a year.
    sqlx::query("DELETE FROM ucp_orders WHERE created_at < now() - interval '365 days'")
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM ucp_checkouts WHERE expires_at < now() - interval '7 days'")
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_age_reads_numeric_directives_and_no_store() {
        assert_eq!(max_age_of("public, max-age=60"), Some(60));
        assert_eq!(max_age_of("s-maxage=120, max-age=60"), Some(120));
        assert_eq!(max_age_of("no-store"), Some(0));
        assert_eq!(max_age_of("no-cache, max-age=10"), Some(0));
        assert_eq!(max_age_of("private"), None);
    }

    #[test]
    fn json_content_type_accepts_http_message_signature_directories() {
        assert!(is_json_content_type("application/json"));
        assert!(is_json_content_type(
            "application/http-message-signatures-directory+json"
        ));
        assert!(is_json_content_type("application/json; charset=utf-8"));
        assert!(!is_json_content_type("text/html"));
        assert!(!is_json_content_type("application/jsonx"));
    }

    #[test]
    fn the_outbound_guard_refuses_private_and_plain_http_urls() {
        for raw in [
            "http://example.com/x",
            "https://u:p@example.com/x",
            "https://example.com:8443/x",
            "https://10.0.0.1/x",
            "https://127.0.0.1/x",
            "not a url",
        ] {
            assert!(check_fetchable_url(raw, &[]).is_err(), "{raw}");
        }
        let allowed = vec!["127.0.0.1:5000".to_string()];
        assert!(check_fetchable_url("http://127.0.0.1:5000/x", &allowed).is_ok());
    }

    #[test]
    fn the_rate_limiter_counts_a_fixed_window_and_answers_retry_after() {
        let rl = RateLimiter::new();
        assert!(rl.allow("p", "k", 2, 600));
        assert!(rl.allow("p", "k", 2, 600));
        assert!(!rl.allow("p", "k", 2, 600));
        assert!(rl.retry_after("p", "k") >= 1);
        assert!(rl.allow("p", "other", 2, 600));
    }
}

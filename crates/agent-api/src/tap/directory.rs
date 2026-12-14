//! Key directories for signed agent requests (Web Bot Auth, draft-ietf-webbotauth-httpsig-protocol-00):
//! a JWKS served as `application/http-message-signatures-directory+json`, found from the request's
//! `Signature-Agent`. Port of chat-bridge `src/tap/directory.ts`.
//!
//! Every fetch goes through the SSRF guard (`site_channel::safe_fetch_json`) — https only, public
//! addresses only (checked at connect time), no redirects, only a 200, bounded time and bytes —
//! because the URL is whatever the request said. Cached in-process by directory URL with keys
//! indexed by RFC 7638 thumbprint (the signature's `keyid`); failures live in their OWN map so a
//! stream of junk Signature-Agent URLs cannot evict a good directory. Bounded four ways: positives
//! live `directory_cache_seconds`, failures `directory_negative_cache_seconds`, each map holds at
//! most `directory_cache_max_entries` (least recently used dropped first), at most
//! `directory_fetches_per_ip` fetches per network per window, and at most
//! `directory_fetches_per_minute` fetches start per minute globally.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;

use super::TapState;
use super::digest::check_content_digest;
use super::keys::{SigAlg, VerifierKey, verifier_from_jwk};
use super::sig::{
    ParsedSigInput, Snapshot, build_signature_base, header_field, parse_sig_input,
    parse_signature_dictionary, parse_signature_input_dictionary, signature_bytes,
};
use crate::http_sf::{Bare, Item, parse_dictionary, parse_item};
use crate::site_channel::{RATE_WINDOW_SECONDS, now_unix, safe_fetch_json};
use crate::state::AppState;

/// The Web Bot Auth key-directory well-known path.
pub const HTTP_MESSAGE_SIGNATURES_DIRECTORY: &str =
    "/.well-known/http-message-signatures-directory";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureAgentType {
    Directory,
    JwksUri,
    Cimd,
}

impl SignatureAgentType {
    pub fn as_str(self) -> &'static str {
        match self {
            SignatureAgentType::Directory => "directory",
            SignatureAgentType::JwksUri => "jwks_uri",
            SignatureAgentType::Cimd => "cimd",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureAgentEntry {
    pub label: String,
    pub uri: String,
    pub kind: SignatureAgentType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedSignatureAgent {
    Current(Vec<SignatureAgentEntry>),
    Legacy(SignatureAgentEntry),
}

impl ParsedSignatureAgent {
    pub fn entries(&self) -> &[SignatureAgentEntry] {
        match self {
            ParsedSignatureAgent::Current(v) => v,
            ParsedSignatureAgent::Legacy(e) => std::slice::from_ref(e),
        }
    }
}

fn parse_type_param(param: Option<&Bare>) -> Result<SignatureAgentType, String> {
    let Some(param) = param else {
        return Ok(SignatureAgentType::Directory);
    };
    let name = match param {
        Bare::String(s) => s.as_str(),
        Bare::Token(t) => t.as_str(),
        _ => return Err("Signature-Agent type must be a string".into()),
    };
    match name {
        "directory" => Ok(SignatureAgentType::Directory),
        "jwks_uri" => Ok(SignatureAgentType::JwksUri),
        "cimd" => Ok(SignatureAgentType::Cimd),
        other => Err(format!("unsupported Signature-Agent type {other}")),
    }
}

fn validate_discovery_uri(uri: &str, kind: SignatureAgentType) -> Result<(), String> {
    let url = reqwest::Url::parse(uri).map_err(|_| "Signature-Agent is not a URL".to_string())?;
    let scheme = url.scheme();
    match kind {
        SignatureAgentType::Directory => {
            if scheme != "http" && scheme != "https" {
                return Err("directory Signature-Agent must use http or https".into());
            }
        }
        SignatureAgentType::JwksUri | SignatureAgentType::Cimd => {
            if scheme != "https" {
                return Err(format!("{} Signature-Agent must use https", kind.as_str()));
            }
        }
    }
    Ok(())
}

/// Parse `Signature-Agent` (port of `web-bot-auth` `parseSignatureAgentHeader`): a structured-field
/// dictionary of `label="uri";type=…`, else the legacy single-item form `"uri"`.
pub fn parse_signature_agent_header(header: &str) -> Result<ParsedSignatureAgent, String> {
    let current = (|| -> Result<ParsedSignatureAgent, String> {
        let dict = parse_dictionary(header)?;
        if dict.is_empty() {
            return Err("Signature-Agent header must not be empty".into());
        }
        let mut entries = Vec::with_capacity(dict.len());
        for (label, member) in dict.iter() {
            let uri = match member.value() {
                Some(Bare::String(s)) => s.clone(),
                _ => return Err("Signature-Agent values must be strings".into()),
            };
            let kind = parse_type_param(member.param("type"))?;
            validate_discovery_uri(&uri, kind)?;
            entries.push(SignatureAgentEntry {
                label: label.clone(),
                uri,
                kind,
            });
        }
        Ok(ParsedSignatureAgent::Current(entries))
    })();
    if let Ok(parsed) = current {
        return Ok(parsed);
    }
    let item: Item =
        parse_item(header).map_err(|e| format!("failed to parse Signature-Agent header: {e}"))?;
    let Bare::String(uri) = item.value else {
        return Err("legacy Signature-Agent must be a string".into());
    };
    validate_discovery_uri(&uri, SignatureAgentType::Directory)?;
    Ok(ParsedSignatureAgent::Legacy(SignatureAgentEntry {
        label: String::new(),
        uri,
        kind: SignatureAgentType::Directory,
    }))
}

/// Where the keys for a Signature-Agent entry live. `directory` (the default) names the agent's
/// origin; the well-known path is appended unless the URI already is that path. `jwks_uri` IS the
/// key set's URL. `cimd` is not supported: no signer we know of uses it.
pub fn directory_url(entry: &SignatureAgentEntry) -> Option<String> {
    let url = reqwest::Url::parse(&entry.uri).ok()?;
    match entry.kind {
        SignatureAgentType::JwksUri => Some(url.to_string()),
        SignatureAgentType::Directory => {
            if url.path() == HTTP_MESSAGE_SIGNATURES_DIRECTORY {
                Some(format!("{}{}", origin(&url), url.path()))
            } else {
                Some(format!(
                    "{}{}",
                    origin(&url),
                    HTTP_MESSAGE_SIGNATURES_DIRECTORY
                ))
            }
        }
        SignatureAgentType::Cimd => None,
    }
}

fn origin(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match url.port() {
        Some(p) => format!("{}://{host}:{p}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

#[derive(Clone, Debug)]
pub struct Directory {
    pub url: String,
    pub ok: bool,
    /// `keyid` (RFC 7638 thumbprint) → verifier.
    pub keys: HashMap<String, VerifierKey>,
    /// Whether the directory response carried a valid signature of its own (tag
    /// `http-message-signatures-directory`). RECOMMENDED by the draft, not required; recorded as
    /// evidence and a directory without one is still used.
    pub signed: bool,
    pub error: Option<String>,
    pub expires_at_ms: i64,
}

impl Directory {
    fn miss(url: &str, error: &str) -> Self {
        Self {
            url: url.to_string(),
            ok: false,
            keys: HashMap::new(),
            signed: false,
            error: Some(error.to_string()),
            expires_at_ms: 0,
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn fresh(map: &mut Vec<Directory>, url: &str, now: i64) -> Option<Directory> {
    let idx = map.iter().position(|d| d.url == url)?;
    if map[idx].expires_at_ms <= now {
        map.remove(idx);
        return None;
    }
    // LRU refresh on hit: move the entry to the young end (last).
    let d = map.remove(idx);
    let out = d.clone();
    map.push(d);
    Some(out)
}

/// A fresh cached directory (ok or a remembered failure), or `None`. Never fetches — the in-page
/// hints include uses this, because the proxy gives that subrequest one second.
pub fn cached_directory(st: &TapState, url: &str, now: i64) -> Option<Directory> {
    let mut cache = st.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(d) = fresh(&mut cache.ok, url, now) {
        return Some(d);
    }
    fresh(&mut cache.failed, url, now)
}

fn remember(st: &TapState, d: Directory, max_entries: usize) -> Directory {
    let max = max_entries.max(1);
    let mut cache = st.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
    if d.ok {
        cache.failed.retain(|x| x.url != d.url);
        cache.ok.retain(|x| x.url != d.url);
        while cache.ok.len() >= max {
            cache.ok.remove(0);
        }
        cache.ok.push(d.clone());
    } else {
        cache.failed.retain(|x| x.url != d.url);
        while cache.failed.len() >= max {
            cache.failed.remove(0);
        }
        cache.failed.push(d.clone());
    }
    d
}

/// Claim the fetch of `url`. `true` means this caller owns it; `false` means another fetch is in
/// flight and the returned watch reports when it ends (the result will be in the cache).
fn claim_inflight(st: &TapState, url: &str) -> (bool, u64, tokio::sync::watch::Sender<bool>) {
    let mut map = st.dir_inflight.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((generation, tx)) = map.get(url) {
        return (false, *generation, tx.clone());
    }
    let generation = st.dir_generation.fetch_add(1, Ordering::Relaxed) + 1;
    let (tx, _rx) = tokio::sync::watch::channel(false);
    map.insert(url.to_string(), (generation, tx.clone()));
    (true, generation, tx)
}

fn release_inflight(
    st: &TapState,
    url: &str,
    generation: u64,
    tx: tokio::sync::watch::Sender<bool>,
) {
    {
        let mut map = st.dir_inflight.lock().unwrap_or_else(|e| e.into_inner());
        // A slow or cancelled owner must never release a newer owner's claim.
        if map.get(url).map(|(g, _)| *g) == Some(generation) {
            map.remove(url);
        }
    }
    // A watch receiver created after this still reads `true`, so a waiter cannot miss it.
    let _ = tx.send_replace(true);
}

/// Charge one directory fetch against the per-network share and the global per-minute budget.
fn take_fetch_budget(st: &AppState, ip_hash: Option<&str>) -> Result<(), &'static str> {
    if let Some(ip) = ip_hash
        && !st.tap.limiter.allow(
            "tap-dir",
            ip,
            st.cfg.tap.directory_fetches_per_ip as i64,
            RATE_WINDOW_SECONDS,
        )
    {
        return Err("too many new key directories from this network");
    }
    let now = now_ms();
    let mut budget = st
        .tap
        .fetch_budget
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if now - budget.window_start_ms >= 60_000 {
        budget.window_start_ms = now;
        budget.count = 0;
    }
    if budget.count >= st.cfg.tap.directory_fetches_per_minute {
        return Err("directory fetch budget exhausted");
    }
    budget.count += 1;
    Ok(())
}

/// The directory, from cache or fetched once. Never throws: a failure is a `Directory` with
/// `ok=false`, cached for `directory_negative_cache_seconds`. Over the per-network or per-minute
/// budget it returns an uncached failure, so a later request can try again.
pub async fn get_directory(
    st: &AppState,
    url: &str,
    cache_only: bool,
    ip_hash: Option<&str>,
) -> Directory {
    let now = now_ms();
    if let Some(hit) = cached_directory(&st.tap, url, now) {
        return hit;
    }
    if cache_only {
        // Never wait (the in-page hints include has a one-second budget): one caller fetches into
        // the cache in the background, a concurrent caller is answered "not cached yet".
        let (owner, generation, tx) = claim_inflight(&st.tap, url);
        if !owner {
            return Directory::miss(url, "directory not cached yet");
        }
        if let Some(hit) = cached_directory(&st.tap, url, now_ms()) {
            release_inflight(&st.tap, url, generation, tx);
            return hit;
        }
        if let Err(reason) = take_fetch_budget(st, ip_hash) {
            release_inflight(&st.tap, url, generation, tx);
            return Directory::miss(url, reason);
        }
        let st2 = st.clone();
        let url2 = url.to_string();
        tokio::spawn(async move {
            let d = fetch_directory(&st2, &url2).await;
            let max = st2.cfg.tap.directory_cache_max_entries;
            // Remember BEFORE releasing, so a waiter always finds the answer in the cache.
            remember(&st2.tap, d, max);
            release_inflight(&st2.tap, &url2, generation, tx);
        });
        return Directory::miss(url, "directory not cached yet");
    }
    // A first-time valid signed request must not be answered `unverified` because a concurrent
    // request happens to be fetching the same directory: wait for it, then read the cache. The
    // bounded retry also covers a fetch that panicked before releasing its claim.
    let wait = std::time::Duration::from_millis(st.cfg.tap.fetch_timeout_ms.saturating_add(1_000));
    for _ in 0..3 {
        if let Some(hit) = cached_directory(&st.tap, url, now_ms()) {
            return hit;
        }
        let (owner, generation, tx) = claim_inflight(&st.tap, url);
        if owner {
            if let Some(hit) = cached_directory(&st.tap, url, now_ms()) {
                release_inflight(&st.tap, url, generation, tx);
                return hit;
            }
            if let Err(reason) = take_fetch_budget(st, ip_hash) {
                release_inflight(&st.tap, url, generation, tx);
                return Directory::miss(url, reason);
            }
            let d = fetch_directory(st, url).await;
            let max = st.cfg.tap.directory_cache_max_entries;
            // Remember BEFORE releasing, so a waiter always finds the answer in the cache.
            remember(&st.tap, d.clone(), max);
            release_inflight(&st.tap, url, generation, tx);
            return d;
        }
        let mut done = tx.subscribe();
        if tokio::time::timeout(wait, done.wait_for(|finished| *finished))
            .await
            .is_err()
        {
            // The owner was cancelled or wedged. Release our generation only (a newer owner's
            // claim is untouched) so a later loop can fetch instead of waiting forever.
            release_inflight(&st.tap, url, generation, tx);
        }
    }
    Directory::miss(url, "directory fetch did not complete")
}

const MAX_KEYS: usize = 20;

async fn fetch_directory(st: &AppState, url: &str) -> Directory {
    let now = now_ms();
    let negative = |error: String| Directory {
        url: url.to_string(),
        ok: false,
        keys: HashMap::new(),
        signed: false,
        error: Some(error),
        expires_at_ms: now + st.cfg.tap.directory_negative_cache_seconds * 1000,
    };
    let fetched = match safe_fetch_json(
        url,
        &st.cfg.connector_policy,
        &st.cfg.tap.allow_insecure_directory_hosts,
        "application/http-message-signatures-directory+json, application/json",
        st.cfg.tap.fetch_timeout_ms,
        st.cfg.tap.fetch_max_bytes,
    )
    .await
    {
        Ok(f) => f,
        Err(e) => return negative(e.message().to_string()),
    };
    let Some(keys_array) = fetched.body.get("keys").and_then(|k| k.as_array()) else {
        return negative("not a JWK Set".into());
    };
    let mut keys: HashMap<String, VerifierKey> = HashMap::new();
    for jwk in keys_array.iter().take(MAX_KEYS) {
        if let Some(v) = verifier_from_jwk(jwk) {
            keys.insert(v.keyid.clone(), v);
        }
    }
    if keys.is_empty() {
        return negative("no usable Ed25519, RSA-PSS or ECDSA key".into());
    }
    let signed = directory_signature_valid(st, url, &fetched.headers, &fetched.bytes, &keys);
    Directory {
        url: url.to_string(),
        ok: true,
        keys,
        signed,
        error: None,
        expires_at_ms: now + st.cfg.tap.directory_cache_seconds * 1000,
    }
}

fn validate_known_params(params: &[(String, Bare)]) -> bool {
    for (name, value) in params {
        match name.as_str() {
            "created" | "expires" => {
                if !matches!(value, Bare::Integer(_)) {
                    return false;
                }
            }
            "nonce" | "alg" | "keyid" | "tag" => {
                if !matches!(value, Bare::String(_)) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn param_str<'a>(params: &'a [(String, Bare)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.as_str())
}

fn param_int(params: &[(String, Bare)], name: &str) -> Option<i64> {
    params
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.as_i64())
}

fn identity_required_authority(parsed: &ParsedSigInput) -> bool {
    parsed.components.iter().any(|c| {
        c.name == "@authority"
            && c.params.len() == 1
            && c.params[0].0 == "req"
            && c.params[0].1 == Bare::Bool(true)
    })
}

/// The directory's own signature (draft section "Key directory"): tag
/// `http-message-signatures-directory`, covering `"@authority";req` (and usually content-digest),
/// made with a key IN the directory. True if any one label verifies; any failure is just `false`.
fn directory_signature_valid(
    st: &AppState,
    url: &str,
    headers: &HeaderMap,
    bytes: &[u8],
    keys: &HashMap<String, VerifierKey>,
) -> bool {
    let Some(signature_header) = header_field(headers, "signature") else {
        return false;
    };
    let Some(input_header) = header_field(headers, "signature-input") else {
        return false;
    };
    let Ok(inputs) = parse_signature_input_dictionary(&input_header) else {
        return false;
    };
    let Ok(signatures) = parse_signature_dictionary(&signature_header) else {
        return false;
    };
    let labels: Vec<String> = inputs
        .iter()
        .filter(|(_, m)| {
            m.param("tag") == Some(&Bare::String("http-message-signatures-directory".into()))
        })
        .map(|(label, _)| label.clone())
        .collect();
    let now = now_unix();
    let skew = st.cfg.tap.clock_skew_seconds;
    let allowed = [
        SigAlg::Ed25519,
        SigAlg::RsaPssSha512,
        SigAlg::Ps384,
        SigAlg::Es256,
    ];
    for label in labels {
        let Some(input_member) = inputs.get(&label) else {
            continue;
        };
        let Ok(parsed) = parse_sig_input(input_member) else {
            continue;
        };
        let Some(sig_member) = signatures.get(&label) else {
            continue;
        };
        let Ok(signature) = signature_bytes(sig_member) else {
            continue;
        };
        if !validate_known_params(&parsed.params) {
            continue;
        }
        if !identity_required_authority(&parsed) {
            continue;
        }
        let Some(keyid) = param_str(&parsed.params, "keyid") else {
            continue;
        };
        if let Some(created) = param_int(&parsed.params, "created")
            && created > now + skew
        {
            continue;
        }
        if let Some(expires) = param_int(&parsed.params, "expires")
            && expires < now - skew
        {
            continue;
        }
        let Some(verifier) = keys.get(keyid) else {
            continue;
        };
        if !allowed.contains(&verifier.alg) {
            continue;
        }
        if let Some(claimed) = param_str(&parsed.params, "alg")
            && SigAlg::parse_claimed(claimed) != Some(verifier.alg)
        {
            continue;
        }
        let snapshot = Snapshot::Response {
            status: 200,
            headers,
            request_method: "GET",
            request_target_uri: url,
        };
        let Ok(base) = build_signature_base(&snapshot, &parsed) else {
            continue;
        };
        if !verifier.verify(&base, &signature) {
            continue;
        }
        if parsed.components.iter().any(|c| c.name == "content-digest")
            && !check_content_digest(header_field(headers, "content-digest").as_deref(), bytes)
        {
            continue;
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_url_resolves_the_wk_path_and_jwks_uri_and_refuses_cimd() {
        let entry = |uri: &str, kind| SignatureAgentEntry {
            label: "sig1".into(),
            uri: uri.into(),
            kind,
        };
        assert_eq!(
            directory_url(&entry("https://chatgpt.com", SignatureAgentType::Directory)).as_deref(),
            Some("https://chatgpt.com/.well-known/http-message-signatures-directory")
        );
        assert_eq!(
            directory_url(&entry(
                "https://a.example/some/path",
                SignatureAgentType::Directory
            ))
            .as_deref(),
            Some("https://a.example/.well-known/http-message-signatures-directory")
        );
        assert_eq!(
            directory_url(&entry(
                "https://a.example/keys.json",
                SignatureAgentType::JwksUri
            ))
            .as_deref(),
            Some("https://a.example/keys.json")
        );
        assert_eq!(
            directory_url(&entry("https://a.example/card", SignatureAgentType::Cimd)),
            None
        );
    }

    #[test]
    fn parses_dictionary_and_legacy_signature_agent_headers() {
        let d = parse_signature_agent_header(r#"sig1="https://chatgpt.com""#).unwrap();
        assert_eq!(
            d,
            ParsedSignatureAgent::Current(vec![SignatureAgentEntry {
                label: "sig1".into(),
                uri: "https://chatgpt.com".into(),
                kind: SignatureAgentType::Directory,
            }])
        );
        let l = parse_signature_agent_header(r#""https://chatgpt.com""#).unwrap();
        assert_eq!(l.entries()[0].label, "");
        assert!(parse_signature_agent_header("not a header").is_err());
        assert!(parse_signature_agent_header(r#"sig1="ftp://x""#).is_err());
    }
}

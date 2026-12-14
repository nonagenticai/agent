//! Signed agent requests: Web Bot Auth (draft-ietf-webbotauth-httpsig-protocol-00) and the Visa
//! Trusted Agent Protocol profile of it, both RFC 9421 HTTP Message Signatures. Port of chat-bridge
//! `src/tap/verify.ts`.
//!
//! A LABEL and a rate tier, NEVER a gate. Nothing here refuses a request because of what this
//! returns: an invalid or missing signature is handled exactly like unsigned traffic. What a
//! `verified` buys is a name from the signer's key directory and a higher per-network tier
//! ([`earns_rate_tier`]) when the signer host is trusted.
//!
//! Outcomes:
//!   absent      no Signature / Signature-Input (no work done);
//!   verified    a recognised tag, required coverage, a window in bounds, and a valid signature
//!               by a key in the Signature-Agent's directory;
//!   invalid     provably wrong: malformed fields, missing coverage, outside the time window, a
//!               body that does not match its Content-Digest, a replayed Visa nonce, or a
//!               signature that does not verify;
//!   unverified  we could not get the key: no Signature-Agent, the directory fetch failed or was
//!               over budget, or the keyid is not in it — the fault may be ours or the network's.
//!
//! Visa TAP tags (`agent-browser-auth`, `agent-payer-auth`) must cover `@authority` and `@path`,
//! carry a nonce, live <= 8 minutes, and the nonce is refused a second time (`tap_nonces`).

use axum::http::{HeaderMap, Method, Uri};

use super::TapConfig;
use super::digest::check_content_digest;
use super::directory::{
    ParsedSignatureAgent, directory_url, get_directory, parse_signature_agent_header,
};
use super::keys::{SigAlg, VerifierKey};
use super::sig::{
    Component, ParsedSigInput, Snapshot, build_signature_base, header_field, parse_sig_input,
    parse_signature_dictionary, parse_signature_input_dictionary, signature_bytes,
};
use crate::http_sf::Bare;
use crate::site_channel::now_unix;
use crate::state::AppState;

pub const WBA_TAG: &str = "web-bot-auth";
pub const VISA_TAGS: [&str; 2] = ["agent-browser-auth", "agent-payer-auth"];
const MAX_NONCE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapOutcome {
    Verified,
    Invalid,
    Unverified,
    Absent,
}

impl TapOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            TapOutcome::Verified => "verified",
            TapOutcome::Invalid => "invalid",
            TapOutcome::Unverified => "unverified",
            TapOutcome::Absent => "absent",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapResult {
    pub result: TapOutcome,
    /// The Signature-Agent ORIGIN the signature named (e.g. `https://chatgpt.com`), null when none.
    pub agent: Option<String>,
    /// Its host (with port when non-default).
    pub host: Option<String>,
    pub tag: Option<String>,
    pub keyid: Option<String>,
    /// Whether the key directory's response was itself signed (None: not fetched).
    pub directory_signed: Option<bool>,
    /// Why it is not `verified`, for logs and tests. Never shown to the client.
    pub reason: Option<String>,
}

impl TapResult {
    pub fn absent() -> Self {
        Self {
            result: TapOutcome::Absent,
            agent: None,
            host: None,
            tag: None,
            keyid: None,
            directory_signed: None,
            reason: None,
        }
    }
}

/// The request body as the caller read it for the Content-Digest check: absent for a bodyless
/// request, `TooLarge` for one over `tap.max_body_bytes` (never part of a `verified`).
pub enum SignedBody<'a> {
    None,
    TooLarge,
    Bytes(&'a [u8]),
}

#[derive(Clone, Debug, Default)]
pub struct VerifyOptions {
    /// Never wait on a directory fetch (the in-page hints include has a one-second budget): an
    /// uncached directory reads `unverified` and is fetched in the background for the next request.
    pub cache_only: bool,
    /// Overrides [`public_url_for`] for a caller that knows better.
    pub public_url: Option<String>,
    /// The caller's hashed IP, charged for any directory fetch this check starts.
    pub ip_hash: Option<String>,
}

/// An unsigned request costs one header lookup — no switch read, no database.
pub fn has_signature(headers: &HeaderMap) -> bool {
    headers.contains_key("signature") && headers.contains_key("signature-input")
}

fn site_origin(url: &reqwest::Url) -> String {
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

fn host_port_lower(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    }
}

/// The URL the signer actually requested, which is what its `@authority` / `@target-uri` / `@path`
/// were computed over. NEVER the Host this pod sees:
///   `/api/*`        the public agent API host (`AGENT_PUBLIC_URL`);
///   everything else `SITE_PUBLIC_URL` + the path the visitor asked for (`X-Original-URI`, on
///                   `X-Original-Host` when it is the site or a subdomain of it).
pub fn public_url_for(st: &AppState, uri: &Uri, headers: &HeaderMap) -> String {
    let raw_path = uri.path();
    let raw_query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    if raw_path.starts_with("/api/") {
        let chat_origin = reqwest::Url::parse(&st.cfg.identity.public_url)
            .map(|u| site_origin(&u))
            .unwrap_or_else(|_| st.cfg.identity.public_url.trim_end_matches('/').to_string());
        return format!("{chat_origin}{raw_path}{raw_query}");
    }
    let fallback = format!("{raw_path}{raw_query}");
    let orig = headers
        .get("x-original-uri")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.starts_with('/') && !s.bytes().any(|b| b <= 0x20 || b == 0x7f));
    let pathq = orig.map(str::to_string).unwrap_or(fallback);
    let site = reqwest::Url::parse(&st.cfg.site_public_url)
        .unwrap_or_else(|_| reqwest::Url::parse("https://nonagentic.ai").expect("literal URL"));
    let site_host = site.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = headers
        .get("x-original-host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let valid_host = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    let ours = valid_host && (host == site_host || host.ends_with(&format!(".{site_host}")));
    let origin = if ours {
        format!("{}://{host}", site.scheme())
    } else {
        site_origin(&site)
    };
    format!("{origin}{pathq}")
}

fn param_str<'a>(params: &'a [(String, Bare)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.as_str())
}

fn param_value<'a>(params: &'a [(String, Bare)], name: &str) -> Option<&'a Bare> {
    params.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v)
}

fn with(base: &TapResult, outcome: TapOutcome, reason: Option<String>) -> TapResult {
    TapResult {
        result: outcome,
        reason,
        ..base.clone()
    }
}

fn outcome(board: &TapResult, result: TapOutcome, reason: &str) -> TapResult {
    with(board, result, Some(reason.to_string()))
}

/// Verify a signed request (§ [`verify_agent_signature`]). Never refuses the request by itself.
pub async fn verify_agent_signature(
    st: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: SignedBody<'_>,
    opts: VerifyOptions,
) -> TapResult {
    if !has_signature(headers) {
        return TapResult::absent();
    }
    match verify_signed(st, method, uri, headers, body, &opts).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "tap_verification_error");
            let base = TapResult::absent();
            with(
                &base,
                TapOutcome::Unverified,
                Some(format!("internal: {e}")),
            )
        }
    }
}

async fn verify_signed(
    st: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: SignedBody<'_>,
    opts: &VerifyOptions,
) -> Result<TapResult, String> {
    let cfg: &TapConfig = &st.cfg.tap;

    // ── Which signature: the first label carrying a tag we know ────────────────────────────────
    let Some(input_header) = header_field(headers, "signature-input") else {
        return Ok(with(
            &TapResult::absent(),
            TapOutcome::Invalid,
            Some("malformed Signature-Input".into()),
        ));
    };
    let input_dict = match parse_signature_input_dictionary(&input_header) {
        Ok(d) => d,
        Err(_) => {
            // A non-dictionary is malformed; a dictionary with non-inner-list members is simply
            // skipped below (the selection rule reads `Array.isArray(v[0])`).
            match crate::http_sf::parse_dictionary(&input_header) {
                Ok(d) => d,
                Err(_) => {
                    return Ok(with(
                        &TapResult::absent(),
                        TapOutcome::Invalid,
                        Some("malformed Signature-Input".into()),
                    ));
                }
            }
        }
    };
    let mut selected: Option<(String, ParsedSigInput)> = None;
    for (label, member) in input_dict.iter() {
        let Some(tag) = member.param("tag").and_then(Bare::as_str) else {
            continue;
        };
        if tag != WBA_TAG && !VISA_TAGS.contains(&tag) {
            continue;
        }
        if !matches!(member, crate::http_sf::Member::InnerList { .. }) {
            continue;
        }
        let parsed = match parse_sig_input(member) {
            Ok(p) => p,
            Err(e) => {
                return Ok(with(
                    &TapResult::absent(),
                    TapOutcome::Invalid,
                    Some(format!("MalformedField: {e}")),
                ));
            }
        };
        selected = Some((label.clone(), parsed));
        break;
    }
    let Some((label, parsed)) = selected else {
        return Ok(with(
            &TapResult::absent(),
            TapOutcome::Invalid,
            Some("no signature tagged web-bot-auth, agent-browser-auth or agent-payer-auth".into()),
        ));
    };

    let tag = param_str(&parsed.params, "tag").unwrap_or("").to_string();
    let visa = VISA_TAGS.contains(&tag.as_str());
    let keyid_param = param_value(&parsed.params, "keyid");
    let keyid_for_base = keyid_param.and_then(Bare::as_str).map(str::to_string);
    let mut base = TapResult {
        result: TapOutcome::Invalid,
        agent: None,
        host: None,
        tag: Some(tag.clone()),
        keyid: keyid_for_base.clone(),
        directory_signed: None,
        reason: None,
    };

    // ── Profile: parameters, window, coverage ───────────────────────────────────────────────────
    let Some(keyid) = keyid_param.and_then(Bare::as_str).filter(|k| !k.is_empty()) else {
        return Ok(outcome(&base, TapOutcome::Invalid, "keyid missing"));
    };
    let keyid = keyid.to_string();
    let created = match param_value(&parsed.params, "created") {
        Some(Bare::Integer(n)) => *n,
        _ => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "created and expires must be integers",
            ));
        }
    };
    let expires = match param_value(&parsed.params, "expires") {
        Some(Bare::Integer(n)) => *n,
        _ => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "created and expires must be integers",
            ));
        }
    };
    let window = expires - created;
    let max_window = if visa {
        cfg.visa_max_window_seconds
    } else {
        cfg.web_bot_auth_max_window_seconds
    };
    if window < 0 {
        return Ok(outcome(&base, TapOutcome::Invalid, "created after expires"));
    }
    if window > max_window {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            &format!("validity window {window}s exceeds {max_window}s for {tag}"),
        ));
    }
    let bare = |name: &str| parsed.components.iter().any(|c| c.bare(name));
    if !bare("@authority") && !bare("@target-uri") {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "must cover @authority or @target-uri",
        ));
    }
    let nonce_param = param_value(&parsed.params, "nonce");
    if visa {
        if !bare("@authority") || !bare("@path") {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                &format!("{tag} must cover @authority and @path"),
            ));
        }
        match nonce_param {
            Some(Bare::String(s)) if !s.is_empty() && s.len() <= MAX_NONCE => {}
            _ => {
                return Ok(outcome(
                    &base,
                    TapOutcome::Invalid,
                    &format!("{tag} requires a nonce"),
                ));
            }
        }
    } else if let Some(nonce) = nonce_param {
        let ok = matches!(nonce, Bare::String(s) if s.len() <= MAX_NONCE);
        if !ok {
            return Ok(outcome(&base, TapOutcome::Invalid, "malformed nonce"));
        }
    }

    // ── Signature-Agent: where the key is, and that the signature covers it ────────────────────
    let Some(sa_header) = header_field(headers, "signature-agent") else {
        return Ok(outcome(
            &base,
            TapOutcome::Unverified,
            "no Signature-Agent: no key directory to look in",
        ));
    };
    let parsed_agent = match parse_signature_agent_header(&sa_header) {
        Ok(p) => p,
        Err(_) => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "malformed Signature-Agent",
            ));
        }
    };
    let keyed: Vec<&Component> = parsed
        .components
        .iter()
        .filter(|c| {
            c.name == "signature-agent"
                && c.params.len() == 1
                && matches!(c.param("key"), Some(Bare::String(_)))
        })
        .collect();
    let entry = match (&parsed_agent, keyed.len()) {
        (ParsedSignatureAgent::Current(entries), 1) => {
            let key = keyed[0].param("key").and_then(Bare::as_str).unwrap_or("");
            entries.iter().find(|e| e.label == key).cloned()
        }
        (_, 0) if bare("signature-agent") => {
            let entries = parsed_agent.entries();
            if entries.len() == 1 {
                Some(entries[0].clone())
            } else {
                entries.iter().find(|e| e.label == label).cloned()
            }
        }
        _ => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "must cover exactly one signature-agent member",
            ));
        }
    };
    let Some(entry) = entry else {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "the covered Signature-Agent member does not exist",
        ));
    };
    let Ok(agent_url) = reqwest::Url::parse(&entry.uri) else {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "Signature-Agent is not a URL",
        ));
    };
    let agent_origin = site_origin(&agent_url);
    base.agent = Some(agent_origin.clone());
    base.host = Some(host_port_lower(&agent_url));

    // ── The body: a body must be covered by content-digest, and match it ───────────────────────
    let bytes: &[u8] = match body {
        SignedBody::TooLarge => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                &format!("body over {} bytes; not checked", cfg.max_body_bytes),
            ));
        }
        SignedBody::None => &[],
        SignedBody::Bytes(b) => b,
    };
    if bare("content-digest") {
        let digest_header = header_field(headers, "content-digest");
        if !check_content_digest(digest_header.as_deref(), bytes) {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "Content-Digest does not match the body",
            ));
        }
    } else if !bytes.is_empty() {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "a request with a body must cover content-digest",
        ));
    }

    // ── The key ────────────────────────────────────────────────────────────────────────────────
    let Some(dir_url) = directory_url(&entry) else {
        return Ok(outcome(
            &base,
            TapOutcome::Unverified,
            &format!(
                "Signature-Agent type {} is not supported",
                entry.kind.as_str()
            ),
        ));
    };
    let dir = get_directory(st, &dir_url, opts.cache_only, opts.ip_hash.as_deref()).await;
    if !dir.ok {
        let reason = dir.error.as_deref().unwrap_or("unavailable");
        return Ok(outcome(
            &base,
            TapOutcome::Unverified,
            &format!("key directory: {reason}"),
        ));
    }
    base.directory_signed = Some(dir.signed);
    let Some(verifier) = dir.keys.get(&keyid) else {
        return Ok(outcome(
            &base,
            TapOutcome::Unverified,
            "keyid not in the key directory",
        ));
    };

    // ── The signature, over the URL the signer requested ───────────────────────────────────────
    let sig_header = match header_field(headers, "signature") {
        Some(s) => s,
        None => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "MissingField: Missing field signature",
            ));
        }
    };
    let signatures = match parse_signature_dictionary(&sig_header) {
        Ok(d) => d,
        Err(e) => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                &format!("MalformedField: {e}"),
            ));
        }
    };
    let labels_match = signatures.len() == input_dict.len()
        && signatures.iter().all(|(l, _)| input_dict.get(l).is_some());
    if !labels_match {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "LabelMismatch: Signature and Signature-Input label sets differ",
        ));
    }
    let Some(sig_member) = signatures.get(&label) else {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            &format!("LabelMismatch: Label {label} is not present in both signature fields"),
        ));
    };
    let signature = match signature_bytes(sig_member) {
        Ok(s) => s,
        Err(e) => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                &format!("MalformedField: {e}"),
            ));
        }
    };
    let public_url = opts
        .public_url
        .clone()
        .unwrap_or_else(|| public_url_for(st, uri, headers));
    let snapshot = Snapshot::Request {
        method: method.as_str(),
        target_uri: &public_url,
        headers,
    };
    let signature_base = match build_signature_base(&snapshot, &parsed) {
        Ok(b) => b,
        Err(e) => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                &format!("MalformedField: {e}"),
            ));
        }
    };

    let now = now_unix();
    let skew = cfg.clock_skew_seconds;
    if created > now + skew {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "PolicyViolation: Signature was created in the future",
        ));
    }
    if expires < now - skew {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "PolicyViolation: Signature has expired",
        ));
    }
    if now - created > max_window + skew {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "PolicyViolation: Signature is too old",
        ));
    }

    let allowed: [SigAlg; 4] = [
        SigAlg::Ed25519,
        SigAlg::RsaPssSha512,
        SigAlg::Ps384,
        SigAlg::Es256,
    ];
    let claimed = match param_value(&parsed.params, "alg") {
        None => None,
        Some(Bare::String(s)) => match SigAlg::parse_claimed(s) {
            Some(a) if allowed.contains(&a) => Some(a),
            _ => {
                return Ok(outcome(
                    &base,
                    TapOutcome::Invalid,
                    &format!("PolicyViolation: Algorithm {s} is not allowed"),
                ));
            }
        },
        Some(_) => {
            return Ok(outcome(
                &base,
                TapOutcome::Invalid,
                "MalformedField: alg must be a string",
            ));
        }
    };
    if !allowed.contains(&verifier.alg) {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "PolicyViolation: verifier algorithm is not allowed",
        ));
    }
    if let Some(claimed) = claimed
        && claimed != verifier.alg
    {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            &format!(
                "AlgorithmMismatch: Claimed algorithm {} does not match {}",
                claimed.as_str(),
                verifier.alg.as_str()
            ),
        ));
    }
    if !verify_with(verifier, &signature_base, &signature) {
        return Ok(outcome(
            &base,
            TapOutcome::Invalid,
            "VerificationFailed: Signature verification failed",
        ));
    }

    // Opportunistic retention sweep (at most once a minute across the process).
    crate::site_channel::maybe_purge(&st.db, &st.purge);

    // ── Visa: one use per nonce, per signer, for the signature's life ─────────────────────────
    // Only after the signature verified, so a forged request cannot burn a real signer's nonce.
    if visa {
        let nonce = param_str(&parsed.params, "nonce").unwrap_or("");
        let expires_at = (expires + skew) as f64;
        let inserted = sqlx::query(
            "INSERT INTO tap_nonces (agent, nonce, expires_at) \
             VALUES ($1, $2, to_timestamp($3::double precision)) \
             ON CONFLICT (agent, nonce) DO NOTHING \
             RETURNING nonce",
        )
        .bind(&agent_origin)
        .bind(nonce)
        .bind(expires_at)
        .fetch_optional(&st.db)
        .await;
        match inserted {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(outcome(&base, TapOutcome::Invalid, "nonce already used")),
            Err(e) => {
                return Ok(outcome(
                    &base,
                    TapOutcome::Unverified,
                    &format!("nonce check unavailable: {e}"),
                ));
            }
        }
    }
    Ok(with(&base, TapOutcome::Verified, None))
}

fn verify_with(verifier: &VerifierKey, message: &[u8], signature: &[u8]) -> bool {
    verifier.verify(message, signature)
}

/// Signers whose keys are public or ours to test with: a valid signature from them proves nothing
/// about who is calling. Named like any signer, never trusted with the rate tier, whatever
/// `TAP_TIER_HOSTS` says.
pub const TEST_SIGNER_HOSTS: [&str; 2] = [
    "nonagentic.ai",
    "http-message-signatures-example.research.cloudflare.com",
];

/// Whether a verified signer host gets the higher ceiling: on `tier_hosts`, and not a public test
/// signer (whose signature proves nothing about who is calling).
pub fn host_earns_rate_tier(tier_hosts: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    !TEST_SIGNER_HOSTS.contains(&host.as_str()) && tier_hosts.iter().any(|h| h == &host)
}

/// The higher per-network ceilings: VERIFIED and the signer host is on `tap.tier_hosts`.
pub fn earns_rate_tier(st: &AppState, t: &TapResult) -> bool {
    if t.result != TapOutcome::Verified {
        return false;
    }
    let mut host = t.host.clone();
    if host.is_none()
        && let Some(agent) = &t.agent
        && let Ok(url) = reqwest::Url::parse(agent)
    {
        host = Some(url.host_str().unwrap_or_default().to_ascii_lowercase());
    }
    let Some(host) = host else {
        return false;
    };
    host_earns_rate_tier(&st.cfg.tap.tier_hosts, &host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsigned_request_is_absent_without_any_state() {
        let headers = HeaderMap::new();
        assert!(!has_signature(&headers));
    }

    #[test]
    fn test_signers_never_earn_the_rate_tier_even_if_listed() {
        let mut hosts: Vec<String> = TEST_SIGNER_HOSTS.iter().map(|h| h.to_string()).collect();
        hosts.push("chatgpt.com".to_string());
        for host in TEST_SIGNER_HOSTS {
            assert!(!host_earns_rate_tier(&hosts, host), "{host}");
        }
        assert!(host_earns_rate_tier(&hosts, "ChatGPT.com"));
        assert!(!host_earns_rate_tier(&hosts, "evil.example"));
    }
}

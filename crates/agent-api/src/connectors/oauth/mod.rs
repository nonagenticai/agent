//! Authorization-code OAuth connect (the browser half of [`AuthKind::Oauth2AuthorizationCode`], B7). The call path
//! already exists — the executor presents the stored `secret.access_token` and
//! [`crate::connectors::transport::auth::refresh_authorization_code`] renews it — so this module only implements the
//! one-time connect: an integrations manager starts it ([`crate::connectors::routes::oauth::start`]), the provider
//! redirects the browser back to the public callback, and the callback exchanges the code and seals the resulting
//! tokens into the instance's ordinary credential (a new `credential_version`, which is what a connect is).
//!
//! - State is 32 random bytes, base64url; only its SHA-256 hex is stored (`connector_oauth_state`, platform class).
//! - PKCE is S256: verifier = base64url(32 random bytes) (43 chars), challenge = base64url(sha256(verifier)).
//! - The verifier is sealed with [`custody::seal_fields`] under AAD `tenant ‖ "oauth_state" ‖ state-row uuid`, so it
//!   opens only for the row it was minted for. The callback reads the row as `agent_platform` (the unauthenticated
//!   route learns the tenant there), consumes it atomically, and only then opens a tenant-scoped transaction.
//! - Nothing here logs or echoes a code, verifier or token.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::connectors::transport::auth::{self, AuthSpec};
use crate::connectors::transport::{Transport, body_value, read_capped, transport_error};
use crate::connectors::wire::{CallSecrets, OpError};
use crate::netguard::{self, Policy};

/// The callback's error redirects originate from the public site; no token endpoint answer is printed.
fn auth_failed(detail: impl Into<String>) -> OpError {
    OpError::new("connector_auth_failed", detail)
}

fn misconfigured(detail: impl Into<String>) -> OpError {
    OpError::new("connector_misconfigured", detail)
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(scalar).filter(|s| !s.is_empty())
}

fn rng() -> &'static SystemRandom {
    static RNG: std::sync::OnceLock<SystemRandom> = std::sync::OnceLock::new();
    RNG.get_or_init(SystemRandom::new)
}

/// `n` random bytes, base64url without padding.
fn random_token(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rng().fill(&mut bytes).expect("the system random generator");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A browser-round-trip state token: 32 random bytes, base64url without padding.
pub fn state_token() -> String {
    random_token(32)
}

/// The stored form of a state token: SHA-256, lower-case hex.
pub fn state_hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// PKCE S256: verifier = base64url(32 random bytes); challenge = base64url(sha256(verifier)).
#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
    /// Always `S256`.
    pub method: &'static str,
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce")
            .field("verifier_len", &self.verifier.len())
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// The RFC 7636 S256 challenge of a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()).as_slice())
}

/// A fresh verifier (43 chars, inside RFC 7636's 43–128) and its S256 challenge.
pub fn pkce_pair() -> Pkce {
    let verifier = random_token(32);
    Pkce {
        challenge: pkce_challenge(&verifier),
        verifier,
        method: "S256",
    }
}

/// The AAD of the sealed verifier: `tenant ‖ "oauth_state" ‖ state-row uuid`.
pub fn state_aad(tenant: Uuid, state_id: Uuid) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + 11 + 16);
    out.extend_from_slice(tenant.as_bytes());
    out.extend_from_slice(b"oauth_state");
    out.extend_from_slice(state_id.as_bytes());
    out
}

/// The provider's authorization URL for one connect attempt, as the browser should open it. The configured
/// `authorization_url` must pass [`netguard::check_url`] for the tenant; it is checked BEFORE the query is built,
/// because `check_url`'s base-URL shape rule refuses a query on the configured URL. The added parameters are ours.
#[allow(clippy::too_many_arguments)]
pub fn authorize_url(
    policy: &Policy,
    tenant: Uuid,
    authorization_url: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    pkce: &Pkce,
    scope: Option<&str>,
) -> Result<String, OpError> {
    let mut url = netguard::check_url(authorization_url, policy, tenant)?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code");
        q.append_pair("client_id", client_id);
        q.append_pair("redirect_uri", redirect_uri);
        q.append_pair("state", state);
        q.append_pair("code_challenge", &pkce.challenge);
        q.append_pair("code_challenge_method", pkce.method);
        if let Some(scope) = scope.map(str::trim).filter(|s| !s.is_empty()) {
            q.append_pair("scope", scope);
        }
    }
    Ok(url.to_string())
}

/// The token endpoint's answer to one authorization-code exchange. `Debug` shows no token bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenSet {
    pub access_token: String,
    /// Present when the provider issued one (the caller persists it for [`auth::refresh_authorization_code`]).
    pub refresh_token: Option<String>,
    /// Epoch seconds at which the stored access token is stale: `expires_in` (default 300) minus the 60 s margin,
    /// exactly what the runtime's refresh path records.
    pub expires_at: i64,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// One `authorization_code` grant against the (netguarded, pinned) token URL, client authentication as
/// [`auth::refresh_authorization_code`] (`client_secret_post` unless `auth_params.client_auth` is `basic`), with the
/// same response parsing: `access_token` required, `expires_in` default 300, a rotated `refresh_token` kept.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_code(
    t: &Transport,
    tenant: Uuid,
    spec: &AuthSpec,
    secrets: &CallSecrets,
    timeout: Duration,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<TokenSet, OpError> {
    let token_url = match spec.params.get("token_url_template") {
        Some(tpl) => auth::render(tpl, secrets)?,
        None => field(&secrets.config, "token_url").ok_or_else(|| {
            misconfigured(
                "oauth2_authorization_code needs config.token_url or auth_params.token_url_template",
            )
        })?,
    };
    let url = netguard::check_url(&token_url, t.policy(), tenant)?;
    let client_id = field(&secrets.config, "client_id")
        .ok_or_else(|| misconfigured("oauth2_authorization_code needs config.client_id"))?;
    let client_secret = field(&secrets.secret, "client_secret")
        .ok_or_else(|| auth_failed("the credential has no secret.client_secret"))?;
    let basic = spec.params.get("client_auth").map(String::as_str) == Some("basic");
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];
    if !basic {
        form.push(("client_id", client_id.as_str()));
        form.push(("client_secret", client_secret.as_str()));
    }
    let client = netguard::pinned_client(&url, t.policy(), tenant, timeout).await?;
    let mut req = client
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(auth::form_encode(&form));
    if basic {
        req = req.basic_auth(client_id.as_str(), Some(client_secret.as_str()));
    }
    let mut resp = req
        .send()
        .await
        .map_err(|e| transport_error(&e, "the token endpoint"))?;
    let status = resp.status();
    let bytes = read_capped(&mut resp, "the token endpoint").await?;
    if !status.is_success() {
        let code = if matches!(status.as_u16(), 400 | 401 | 403) {
            "connector_auth_failed"
        } else {
            "upstream_unavailable"
        };
        return Err(OpError::new(
            code,
            format!("the token endpoint answered HTTP {}", status.as_u16()),
        ));
    }
    let body = body_value(&bytes);
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| auth_failed("the token endpoint answered without an access_token"))?
        .to_string();
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let expires_in = match body.get("expires_in") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
    .unwrap_or(300);
    let ttl = i64::try_from(expires_in.saturating_sub(60)).unwrap_or(i64::MAX);
    Ok(TokenSet {
        access_token,
        refresh_token,
        expires_at: unix_now().saturating_add(ttl),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Url;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn pkce_matches_the_rfc7636_appendix_b_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_fresh_pkce_verifier_is_43_urlsafe_chars() {
        let p = pkce_pair();
        assert_eq!(p.verifier.len(), 43);
        assert!(p.verifier.bytes().all(|b| b.is_ascii_alphanumeric()
            || b == b'-'
            || b == b'_'
            || b == b'.'
            || b == b'~'));
        assert_eq!(p.challenge, pkce_challenge(&p.verifier));
        assert_eq!(p.method, "S256");
        assert_eq!(state_token().len(), 43);
    }

    #[test]
    fn the_state_hash_is_sha256_hex() {
        // SHA-256("abc")
        assert_eq!(
            state_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_authorize_url_carries_state_pkce_redirect_and_rendered_scope() {
        let p = pkce_pair();
        let secrets = CallSecrets {
            config: json!({"realm": "acme"}).as_object().cloned().unwrap(),
            secret: Map::new(),
        };
        let scope = auth::render("crm.read {{config.realm}}", &secrets).unwrap();
        let out = authorize_url(
            &Policy::default(),
            Uuid::nil(),
            "https://idp.example.com/oauth/authorize",
            "client-1",
            "https://app.example.com/api/connectors/oauth/callback",
            "the-state",
            &p,
            Some(&scope),
        )
        .unwrap();
        let url = Url::parse(&out).unwrap();
        let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(q.get("state").map(String::as_str), Some("the-state"));
        assert_eq!(
            q.get("code_challenge").map(String::as_str),
            Some(p.challenge.as_str())
        );
        assert_eq!(
            q.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            q.get("redirect_uri").map(String::as_str),
            Some("https://app.example.com/api/connectors/oauth/callback")
        );
        assert_eq!(q.get("scope").map(String::as_str), Some("crm.read acme"));
        assert_eq!(q.get("response_type").map(String::as_str), Some("code"));
    }

    #[test]
    fn the_state_aad_binds_tenant_and_state_row() {
        let a = Uuid::nil();
        let b = Uuid::from_u128(1);
        let row = Uuid::from_u128(2);
        assert_ne!(state_aad(a, row), state_aad(b, row));
        assert_ne!(state_aad(a, row), state_aad(a, Uuid::from_u128(3)));
        assert_eq!(state_aad(a, row).len(), 16 + b"oauth_state".len() + 16);
    }
}

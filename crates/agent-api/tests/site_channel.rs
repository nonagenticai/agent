//! U7 (TAP) and U8 (UCP) — the public site channel ported from chat-bridge.
//!
//! Real Postgres via the shared harness; key directories and platform profiles are loopback servers
//! admitted through the tests-only `*_ALLOW_INSECURE_*_HOSTS` allow-lists.
use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_api::tap::directory::get_directory;
use agent_api::tap::verify::{SignedBody, TapOutcome, VerifyOptions, verify_agent_signature};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
use rsa::traits::PublicKeyParts;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

// ── helpers ─────────────────────────────────────────────────────────────────────────────────────

async fn send_raw(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = app.clone().oneshot(req).await.expect("router infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn json_of(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned()))
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn listen(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("127.0.0.1:{port}")
}

// ── TAP fixtures ────────────────────────────────────────────────────────────────────────────────

struct EdKey {
    pair: Ed25519KeyPair,
    jwk: Value,
    keyid: String,
}

fn ed_key() -> EdKey {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let x = URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
    let jwk = json!({"kty": "OKP", "crv": "Ed25519", "x": x});
    let keyid = agent_api::tap::keys::jwk_thumbprint(&jwk).unwrap();
    EdKey { pair, jwk, keyid }
}

struct EcKey {
    pair: EcdsaKeyPair,
    jwk: Value,
    keyid: String,
}

fn ec_key() -> EcKey {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let point = pair.public_key().as_ref();
    let x = URL_SAFE_NO_PAD.encode(&point[1..33]);
    let y = URL_SAFE_NO_PAD.encode(&point[33..65]);
    let jwk = json!({"kty": "EC", "crv": "P-256", "x": x, "y": y});
    let keyid = agent_api::tap::keys::jwk_thumbprint(&jwk).unwrap();
    EcKey { pair, jwk, keyid }
}

struct RsaKey {
    key: rsa::PrivateKey,
    jwk: Value,
    keyid: String,
}

fn b64_no_leading_zeros(raw: &[u8]) -> String {
    let first = raw.iter().position(|b| *b != 0).unwrap_or(raw.len());
    URL_SAFE_NO_PAD.encode(&raw[first..])
}

fn rsa_key() -> RsaKey {
    let key = rsa::PrivateKey::new(&mut rand::rng(), 2048).unwrap();
    let n = b64_no_leading_zeros(&key.n().as_ref().to_be_bytes());
    let e = b64_no_leading_zeros(&key.e().to_be_bytes());
    // The directory parser reads `alg` to choose PS384/PS512; RFC 7638's RSA thumbprint ignores it.
    let jwk = json!({"kty": "RSA", "n": n, "e": e, "alg": "PS384"});
    let keyid = agent_api::tap::keys::jwk_thumbprint(&jwk).unwrap();
    RsaKey { key, jwk, keyid }
}

fn public_jwk(jwk: &Value, keyid: &str, alg: &str) -> Value {
    let mut out = jwk.clone();
    out["kid"] = json!(keyid);
    out["alg"] = json!(alg);
    out["use"] = json!("sig");
    out
}

fn content_digest(body: &[u8]) -> String {
    format!(
        "sha-256=:{}:",
        STANDARD.encode(Sha256::digest(body).as_slice())
    )
}

struct Signed {
    headers: HeaderMap,
}

/// Build a Web Bot Auth signed request for `target_url` (`@authority` is its host).
fn sign_ed(
    key: &EdKey,
    directory_origin: &str,
    target_url: &str,
    method: &str,
    body: Option<&[u8]>,
    created: i64,
    expires: i64,
) -> Signed {
    let authority = reqwest::Url::parse(target_url)
        .unwrap()
        .host_str()
        .unwrap()
        .to_string();
    let mut components = vec!["\"@authority\""];
    let mut lines = vec![format!("\"@authority\": {authority}")];
    let sa_header = format!("sig1=\"{directory_origin}\"");
    components.push("\"signature-agent\";key=\"sig1\"");
    lines.push(format!(
        "\"signature-agent\";key=\"sig1\": \"{directory_origin}\""
    ));
    let mut headers = HeaderMap::new();
    headers.insert(
        "signature-agent",
        HeaderValue::from_str(&sa_header).unwrap(),
    );
    if let Some(body) = body {
        let digest = content_digest(body);
        headers.insert("content-digest", HeaderValue::from_str(&digest).unwrap());
        components.push("\"content-digest\"");
        lines.push(format!("\"content-digest\": {digest}"));
    }
    let inner_list = format!("({})", components.join(" "));
    let params = format!(
        ";created={created};expires={expires};keyid=\"{keyid}\";alg=\"ed25519\";tag=\"web-bot-auth\"",
        keyid = key.keyid
    );
    lines.push(format!("\"@signature-params\": {inner_list}{params}"));
    let base = lines.join("\n");
    let sig = key.pair.sign(base.as_bytes());
    let sig_b64 = STANDARD.encode(sig.as_ref());
    headers.insert(
        "signature-input",
        HeaderValue::from_str(&format!("sig1={inner_list}{params}")).unwrap(),
    );
    headers.insert(
        "signature",
        HeaderValue::from_str(&format!("sig1=:{sig_b64}:")).unwrap(),
    );
    let _ = method;
    Signed { headers }
}

fn sign_with_alg(
    keyid: &str,
    alg: &str,
    sign: impl FnOnce(&[u8]) -> Vec<u8>,
    directory_origin: &str,
    target_url: &str,
) -> HeaderMap {
    let authority = reqwest::Url::parse(target_url)
        .unwrap()
        .host_str()
        .unwrap()
        .to_string();
    let inner_list = "(\"@authority\" \"signature-agent\";key=\"sig1\")";
    let created = now();
    let expires = created + 300;
    let params = format!(
        ";created={created};expires={expires};keyid=\"{keyid}\";alg=\"{alg}\";tag=\"web-bot-auth\""
    );
    let base = format!(
        "\"@authority\": {authority}\n\"signature-agent\";key=\"sig1\": \"{directory_origin}\"\n\"@signature-params\": {inner_list}{params}"
    );
    let sig = sign(base.as_bytes());
    let mut headers = HeaderMap::new();
    headers.insert(
        "signature-agent",
        HeaderValue::from_str(&format!("sig1=\"{directory_origin}\"")).unwrap(),
    );
    headers.insert(
        "signature-input",
        HeaderValue::from_str(&format!("sig1={inner_list}{params}")).unwrap(),
    );
    headers.insert(
        "signature",
        HeaderValue::from_str(&format!("sig1=:{}:", STANDARD.encode(sig))).unwrap(),
    );
    headers
}

/// A loopback directory server serving `doc` at the well-known path; returns its origin + fetch count.
async fn directory_server(doc: Value) -> (String, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let doc = Arc::new(doc);
    let app = Router::new().route(
        "/.well-known/http-message-signatures-directory",
        get(move || {
            let c = c.clone();
            let doc = doc.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(200)
                    .header(
                        "content-type",
                        "application/http-message-signatures-directory+json",
                    )
                    .body(Body::from(doc.as_ref().to_string()))
                    .unwrap()
            }
        }),
    );
    (listen(app).await, count)
}

async fn tap_env(directory_host: &str) -> common::TestEnv {
    let host = directory_host.to_string();
    common::env_with(|v| {
        v.insert("TAP_ALLOW_INSECURE_DIRECTORY_HOSTS".into(), host);
    })
    .await
}

// ── TAP tests ───────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn tap_directory_resolves_an_agents_keys() {
    let key = ed_key();
    let doc = json!({"keys": [public_jwk(&key.jwk, &key.keyid, "EdDSA")]});
    let (origin, fetches) = directory_server(doc).await;
    let e = tap_env(&origin).await;
    let url = format!("http://{origin}/.well-known/http-message-signatures-directory");
    let dir = get_directory(&e.state, &url, false, Some("ip-hash")).await;
    assert!(dir.ok, "{:?}", dir.error);
    assert!(!dir.signed);
    assert!(
        dir.keys.contains_key(&key.keyid),
        "keys: {:?}",
        dir.keys.keys().collect::<Vec<_>>()
    );
    assert_eq!(dir.keys[&key.keyid].keyid, key.keyid);
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    // A second lookup is served from the in-process cache.
    let again = get_directory(&e.state, &url, false, Some("ip-hash")).await;
    assert!(again.ok);
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tap_valid_signed_request_is_accepted() {
    let ed = ed_key();
    let ec = ec_key();
    let rsa = rsa_key();
    let doc = json!({"keys": [
        public_jwk(&ed.jwk, &ed.keyid, "EdDSA"),
        public_jwk(&ec.jwk, &ec.keyid, "ES256"),
        public_jwk(&rsa.jwk, &rsa.keyid, "PS384"),
    ]});
    let (host, fetches) = directory_server(doc).await;
    let e = tap_env(&host).await;
    let origin = format!("http://{host}");
    let target = "https://nonagentic.ai/agent/hints";
    let created = now();
    let expires = created + 300;

    // Ed25519, the chat-bridge default.
    let signed = sign_ed(&ed, &origin, target, "GET", None, created, expires);
    let result = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &signed.headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: Some(target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(result.result, TapOutcome::Verified, "{:?}", result.reason);
    assert_eq!(result.tag.as_deref(), Some("web-bot-auth"));
    assert_eq!(result.host.as_deref(), Some(host.as_str()));
    assert_eq!(result.agent.as_deref(), Some(origin.as_str()));
    assert_eq!(result.keyid.as_deref(), Some(ed.keyid.as_str()));
    assert_eq!(result.directory_signed, Some(false));
    assert_eq!(fetches.load(Ordering::SeqCst), 1);

    // ES256 (ECDSA P-256) from the same directory.
    let es_headers = sign_with_alg(
        &ec.keyid,
        "ES256",
        |base| {
            let rng = SystemRandom::new();
            ec.pair.sign(&rng, base).unwrap().as_ref().to_vec()
        },
        &origin,
        target,
    );
    let es = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &es_headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: Some(target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(es.result, TapOutcome::Verified, "{:?}", es.reason);

    // PS384 (RSA-PSS/SHA-384) from the same directory.
    let rs_headers = sign_with_alg(
        &rsa.keyid,
        "PS384",
        |base| rsa.key.pss_sign::<sha2::Sha384>(base).unwrap(),
        &origin,
        target,
    );
    let rs = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &rs_headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: Some(target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(rs.result, TapOutcome::Verified, "{:?}", rs.reason);
    // Directory fetched once, then cached for all three algorithms.
    assert_eq!(fetches.load(Ordering::SeqCst), 1);

    // A body must be covered by Content-Digest and match it.
    let body = br#"{"query":"dutch"}"#;
    let body_target = "https://nonagentic.ai/ucp/catalog/search";
    let with_body = sign_ed(
        &ed,
        &origin,
        body_target,
        "POST",
        Some(&body[..]),
        now(),
        now() + 300,
    );
    let ok = verify_agent_signature(
        &e.state,
        &Method::POST,
        &Uri::from_static("/ucp/catalog/search"),
        &with_body.headers,
        SignedBody::Bytes(&body[..]),
        VerifyOptions {
            cache_only: false,
            public_url: Some(body_target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(ok.result, TapOutcome::Verified, "{:?}", ok.reason);
    let wrong: &[u8] = br#"{"query":"french"}"#;
    let wrong_body = verify_agent_signature(
        &e.state,
        &Method::POST,
        &Uri::from_static("/ucp/catalog/search"),
        &with_body.headers,
        SignedBody::Bytes(&wrong[..]),
        VerifyOptions {
            cache_only: false,
            public_url: Some(body_target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(wrong_body.result, TapOutcome::Invalid);
    assert!(
        wrong_body
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("Content-Digest"),
        "{:?}",
        wrong_body.reason
    );
}

#[tokio::test]
async fn tap_tampered_request_is_refused() {
    let ed = ed_key();
    let doc = json!({"keys": [public_jwk(&ed.jwk, &ed.keyid, "EdDSA")]});
    let (host, _) = directory_server(doc).await;
    let e = tap_env(&host).await;
    let origin = format!("http://{host}");
    let target = "https://nonagentic.ai/agent/hints";
    let created = now();
    let mut signed = sign_ed(&ed, &origin, target, "GET", None, created, created + 300);
    // Flip one base64 character inside the byte sequence: still well-formed, no longer the signature.
    let raw = signed
        .headers
        .get("signature")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let mut bytes = raw.into_bytes();
    let start = b"sig1=:".len() + 5;
    bytes[start] = if bytes[start] == b'A' { b'B' } else { b'A' };
    signed
        .headers
        .insert("signature", HeaderValue::from_bytes(&bytes).unwrap());
    let result = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &signed.headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: Some(target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(result.result, TapOutcome::Invalid, "{:?}", result.reason);
    assert!(
        result
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("VerificationFailed"),
        "{:?}",
        result.reason
    );
}

#[tokio::test]
async fn tap_expired_request_is_refused() {
    let ed = ed_key();
    let doc = json!({"keys": [public_jwk(&ed.jwk, &ed.keyid, "EdDSA")]});
    let (host, _) = directory_server(doc).await;
    let e = tap_env(&host).await;
    let origin = format!("http://{host}");
    let target = "https://nonagentic.ai/agent/hints";
    let t = now();

    let expired = sign_ed(&ed, &origin, target, "GET", None, t - 1000, t - 900);
    let r = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &expired.headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: Some(target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(r.result, TapOutcome::Invalid, "{:?}", r.reason);
    assert!(
        r.reason.as_deref().unwrap_or("").contains("expired"),
        "{:?}",
        r.reason
    );

    let too_long = sign_ed(&ed, &origin, target, "GET", None, t, t + 25 * 3600);
    let r = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &too_long.headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: Some(target.to_string()),
            ip_hash: Some("ip-hash".into()),
        },
    )
    .await;
    assert_eq!(r.result, TapOutcome::Invalid, "{:?}", r.reason);
    assert!(
        r.reason.as_deref().unwrap_or("").contains("window"),
        "{:?}",
        r.reason
    );
}

#[tokio::test]
async fn tap_visa_nonce_is_refused_on_replay() {
    let ed = ed_key();
    let doc = json!({"keys": [public_jwk(&ed.jwk, &ed.keyid, "EdDSA")]});
    let (host, _) = directory_server(doc).await;
    let e = tap_env(&host).await;
    let origin = format!("http://{host}");
    let target = "https://nonagentic.ai/agent/hints";
    let created = now();
    let expires = created + 120;
    let nonce = format!("n-{}", uuid::Uuid::new_v4());
    let inner = "(\"@authority\" \"@path\" \"signature-agent\";key=\"sig1\")";
    let params = format!(
        ";created={created};expires={expires};keyid=\"{keyid}\";alg=\"ed25519\";nonce=\"{nonce}\";tag=\"agent-browser-auth\"",
        keyid = ed.keyid
    );
    let base = format!(
        "\"@authority\": nonagentic.ai\n\"@path\": /agent/hints\n\"signature-agent\";key=\"sig1\": \"{origin}\"\n\"@signature-params\": {inner}{params}"
    );
    let sig = ed.pair.sign(base.as_bytes());
    let mut headers = HeaderMap::new();
    headers.insert(
        "signature-agent",
        HeaderValue::from_str(&format!("sig1=\"{origin}\"")).unwrap(),
    );
    headers.insert(
        "signature-input",
        HeaderValue::from_str(&format!("sig1={inner}{params}")).unwrap(),
    );
    headers.insert(
        "signature",
        HeaderValue::from_str(&format!("sig1=:{}:", STANDARD.encode(sig.as_ref()))).unwrap(),
    );
    let opts = || VerifyOptions {
        cache_only: false,
        public_url: Some(target.to_string()),
        ip_hash: Some("ip-hash".into()),
    };
    let first = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &headers,
        SignedBody::None,
        opts(),
    )
    .await;
    assert_eq!(first.result, TapOutcome::Verified, "{:?}", first.reason);
    assert_eq!(first.tag.as_deref(), Some("agent-browser-auth"));
    let replay = verify_agent_signature(
        &e.state,
        &Method::GET,
        &Uri::from_static("/agent/hints"),
        &headers,
        SignedBody::None,
        opts(),
    )
    .await;
    assert_eq!(replay.result, TapOutcome::Invalid, "{:?}", replay.reason);
    assert!(
        replay.reason.as_deref().unwrap_or("").contains("nonce"),
        "{:?}",
        replay.reason
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM tap_nonces WHERE agent = $1 AND nonce = $2",
    )
    .bind(&origin)
    .bind(&nonce)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn tap_hints_and_directory_routes_are_served() {
    let e = common::env().await;
    let doc = agent_api::tap::test_agent::TAP_TEST_AGENT_DIRECTORY;
    let (s, headers, bytes) = send_raw(
        &e.app,
        Request::get("/.well-known/http-message-signatures-directory")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        headers.get("content-type").unwrap().to_str().unwrap(),
        "application/http-message-signatures-directory+json"
    );
    assert_eq!(
        headers.get("cache-control").unwrap().to_str().unwrap(),
        "no-store"
    );
    let value = json_of(&bytes);
    let committed: Value = serde_json::from_str(doc).unwrap();
    assert_eq!(value, committed);
    assert_eq!(
        agent_api::tap::keys::jwk_thumbprint(&value["keys"][0]).as_deref(),
        value["keys"][0]["kid"].as_str()
    );
    assert_eq!(bytes.as_slice(), doc.as_bytes());

    let (s, _, bytes) = send_raw(
        &e.app,
        Request::get("/agent/hints?slot=head")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let head = String::from_utf8(bytes).unwrap();
    assert!(head.contains("rel=\"alternate\""), "{head}");
    assert!(head.contains("https://nonagentic.ai/agents.md"), "{head}");

    let (s, headers, bytes) = send_raw(
        &e.app,
        Request::get("/agent/hints?slot=body")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        headers.get("content-type").unwrap().to_str().unwrap(),
        "text/html; charset=utf-8"
    );
    let body = String::from_utf8(bytes).unwrap();
    assert!(body.contains("For AI agents"), "{body}");
    assert!(body.contains("https://nonagentic.ai/llms.txt"), "{body}");

    let (s, _, bytes) = send_raw(
        &e.app,
        Request::get("/agent/hints").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(bytes.is_empty());
}

// ── UCP fixtures ────────────────────────────────────────────────────────────────────────────────

fn platform_profile_json() -> Value {
    json!({
        "name": "Non-Agentic UCP test platform",
        "ucp": {
            "version": "2026-08-25",
            "services": {
                "dev.ucp.shopping": [{
                    "version": "2026-08-25",
                    "spec": "https://ucp.dev/2026-08-25/specification/overview/",
                    "transport": "rest",
                    "schema": "https://ucp.dev/2026-08-25/services/shopping/rest.openapi.json"
                }]
            },
            "capabilities": {
                "dev.ucp.shopping.checkout": [{"version": "2026-08-25"}],
                "dev.ucp.shopping.catalog.search": [{"version": "2026-08-25"}],
                "dev.ucp.shopping.catalog.lookup": [{"version": "2026-08-25"}]
            },
            "payment_handlers": {}
        }
    })
}

async fn ucp_env() -> (common::TestEnv, String) {
    ucp_env_with_langs(None).await
}

async fn ucp_env_with_langs(langs: Option<&str>) -> (common::TestEnv, String) {
    let profile = Arc::new(platform_profile_json());
    let app = Router::new().route(
        "/p/{name}",
        get(
            move |axum::extract::Path(name): axum::extract::Path<String>| {
                let profile = profile.clone();
                async move {
                    let name = name.strip_suffix(".json").unwrap_or(&name).to_string();
                    match name.as_str() {
                        "agent" | "other" => Json((*profile).clone()).into_response(),
                        "no-checkout" => Json(json!({
                            "ucp": {
                                "version": "2026-08-25",
                                "capabilities": {
                                    "dev.ucp.shopping.order": [{"version": "2026-08-25"}]
                                }
                            }
                        }))
                        .into_response(),
                        "old" => {
                            Json(json!({"ucp": {"version": "2026-01-11", "capabilities": {}}}))
                                .into_response()
                        }
                        "no-ucp" => Json(json!({"hello": "world"})).into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ),
    );
    let host = listen(app).await;
    let host2 = host.clone();
    let e = common::env_with(|v| {
        v.insert("UCP_ALLOW_INSECURE_PROFILE_HOSTS".into(), host2);
        if let Some(langs) = langs {
            v.insert("UCP_AVAILABLE_LANGS".into(), langs.to_string());
        }
    })
    .await;
    (e, host)
}

fn req_with(
    method: &str,
    path: &str,
    profile_url: &str,
    ip: &str,
    body: Option<Value>,
    idem: Option<&str>,
) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("ucp-agent", format!("profile=\"{profile_url}\""))
        .header("cf-connecting-ip", ip)
        .header("accept", "application/json");
    if let Some(k) = idem {
        b = b.header("idempotency-key", k);
    }
    match body {
        Some(body) => b
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    }
}

fn profile_url(host: &str, name: &str) -> String {
    format!("http://{host}/p/{name}.json")
}

// ── UCP tests ───────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ucp_profile_and_catalog_reads_work() {
    let (e, host) = ucp_env().await;
    let (s, headers, bytes) = send_raw(
        &e.app,
        Request::get("/.well-known/ucp")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        headers.get("cache-control").unwrap().to_str().unwrap(),
        "public, max-age=60"
    );
    let p = json_of(&bytes);
    assert_eq!(p["ucp"]["version"], "2026-08-25");
    assert_eq!(
        p["ucp"]["services"]["dev.ucp.shopping"][0]["endpoint"],
        "https://nonagentic.ai/ucp"
    );
    let mut caps: Vec<_> = p["ucp"]["capabilities"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    caps.sort();
    assert_eq!(
        caps,
        vec![
            "dev.ucp.shopping.catalog.lookup".to_string(),
            "dev.ucp.shopping.catalog.search".to_string(),
            "dev.ucp.shopping.checkout".to_string()
        ]
    );
    assert!(
        p["ucp"]["capabilities"]
            .get("dev.ucp.shopping.order")
            .is_none()
    );
    assert_eq!(p["ucp"]["payment_handlers"], json!({}));

    let (s, _, bytes) = send_raw(
        &e.app,
        Request::get("/ucp-test-agent/profile.json")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let test_profile = json_of(&bytes);
    assert_eq!(test_profile["name"], "Non-Agentic UCP test platform");
    assert_eq!(test_profile["ucp"]["version"], "2026-08-25");

    let prof = profile_url(&host, "agent");
    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/catalog/search",
            &prof,
            "203.0.113.10",
            Some(json!({"query": "dutch"})),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let search = json_of(&bytes);
    assert_eq!(search["ucp"]["status"], "success");
    assert_eq!(
        search["products"][0]["variants"][0]["id"],
        "common-practice-epub-nl"
    );
    assert_eq!(
        search["products"][0]["variants"][0]["price"],
        json!({"amount": 0, "currency": "EUR"})
    );

    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/catalog/lookup",
            &prof,
            "203.0.113.11",
            Some(json!({"ids": ["common-practice", "nope"]})),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let lookup = json_of(&bytes);
    assert_eq!(
        lookup["products"][0]["variants"].as_array().unwrap().len(),
        agent_api::ucp::catalog::EBOOK_LANGS.len()
    );
    assert_eq!(lookup["messages"][0]["code"], "not_found");
    assert_eq!(lookup["messages"][0]["type"], "info");

    // Missing UCP-Agent is a transport error 400 invalid_profile_url.
    let (s, _, bytes) = send_raw(
        &e.app,
        Request::post("/ucp/catalog/search")
            .header("content-type", "application/json")
            .header("cf-connecting-ip", "203.0.113.12")
            .body(Body::from(json!({"query": "dutch"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(json_of(&bytes)["code"], "invalid_profile_url");
}

#[tokio::test]
async fn ucp_unpublished_edition_is_refused_without_a_checkout_row() {
    let (e, host) = ucp_env_with_langs(Some("en")).await;
    let prof = profile_url(&host, "agent");
    let ip = "203.0.113.15";
    let before: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE agent_profile = $1")
            .bind(&prof)
            .fetch_one(&e.owner)
            .await
            .unwrap();

    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/checkout-sessions",
            &prof,
            ip,
            Some(json!({
                "line_items": [{"item": {"id": "common-practice-epub-nl"}, "quantity": 1}],
                "buyer": {"email": "planned@example.org"}
            })),
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let body = json_of(&bytes);
    assert_eq!(body["messages"][0]["code"], "item_unavailable");
    let content = body["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("common-practice-epub-en"),
        "available list must name only the published edition: {content}"
    );
    assert!(
        !content.contains("common-practice-epub-nl"),
        "the refused edition must not be advertised as available: {content}"
    );
    let after: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE agent_profile = $1")
            .bind(&prof)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(after, before, "a refused edition writes no checkout row");
}

#[tokio::test]
async fn ucp_zero_price_checkout_writes_exactly_one_order_row() {
    let (e, host) = ucp_env().await;
    let prof = profile_url(&host, "agent");
    let ip = "203.0.113.20";
    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/checkout-sessions",
            &prof,
            ip,
            Some(json!({
                "line_items": [{"item": {"id": "common-practice-epub-nl"}, "quantity": 1}],
                "buyer": {"email": "ucp-reader@example.org"}
            })),
            None,
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let created = json_of(&bytes);
    assert_eq!(created["status"], "ready_for_complete");
    assert_eq!(created["currency"], "EUR");
    assert_eq!(created["totals"][0]["amount"], 0);
    let id = created["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("chk_"), "{id}");

    let count = |table: &'static str, checkout: String| {
        let pool = e.owner.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*)::bigint FROM {table} WHERE checkout_id = $1"
            )))
            .bind(&checkout)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let checkouts: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE id = $1")
            .bind(&id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(checkouts, 1);
    let orders: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_orders WHERE checkout_id = $1")
            .bind(&id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(orders, 0, "no order row before Complete");

    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            &format!("/ucp/checkout-sessions/{id}/complete"),
            &prof,
            ip,
            Some(json!({"payment": {}})),
            Some("k-zero-1"),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let done = json_of(&bytes);
    assert_eq!(done["status"], "completed");
    assert!(done.get("continue_url").is_none());
    let order_id = done["order"]["id"].as_str().unwrap().to_string();
    assert!(order_id.starts_with("ord_"), "{order_id}");
    assert_eq!(
        done["order"]["permalink_url"],
        "https://nonagentic.ai/book/thanks"
    );
    assert_eq!(count("ucp_orders", id.clone()).await, 1);

    let row = sqlx::query(
        "SELECT email, language, amount, currency, status FROM ucp_orders WHERE checkout_id = $1",
    )
    .bind(&id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    use sqlx::Row;
    assert_eq!(row.get::<String, _>("email"), "ucp-reader@example.org");
    assert_eq!(row.get::<String, _>("language"), "nl");
    assert_eq!(row.get::<i32, _>("amount"), 0);
    assert_eq!(row.get::<String, _>("currency"), "EUR");
    assert_eq!(row.get::<String, _>("status"), "placed");

    let st: String = sqlx::query_scalar("SELECT status FROM ucp_checkouts WHERE id = $1")
        .bind(&id)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(st, "completed");

    // A second Complete is refused 409 checkout_completed and writes no second order row.
    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            &format!("/ucp/checkout-sessions/{id}/complete"),
            &prof,
            ip,
            Some(json!({"payment": {}})),
            None,
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(json_of(&bytes)["messages"][0]["code"], "checkout_completed");
    assert_eq!(count("ucp_orders", id.clone()).await, 1);
    let checkouts: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE id = $1")
            .bind(&id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(checkouts, 1);
}

#[tokio::test]
async fn ucp_idempotent_replay_writes_no_new_rows() {
    let (e, host) = ucp_env().await;
    let prof = profile_url(&host, "agent");
    let ip = "203.0.113.30";
    let create_body = json!({
        "line_items": [{"item": {"id": "common-practice-epub-en"}, "quantity": 1}],
        "buyer": {"email": "ucp-idem@example.org"}
    });
    let (s, _, bytes_a) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/checkout-sessions",
            &prof,
            ip,
            Some(create_body.clone()),
            Some("k-create-1"),
        ),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes_a)
    );
    let created = json_of(&bytes_a);
    let id = created["id"].as_str().unwrap().to_string();

    let (s, headers, bytes_b) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/checkout-sessions",
            &prof,
            ip,
            Some(create_body),
            Some("k-create-1"),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(
        headers
            .get("idempotent-replayed")
            .unwrap()
            .to_str()
            .unwrap(),
        "true"
    );
    assert_eq!(json_of(&bytes_b), created);
    let checkouts: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE agent_profile = $1")
            .bind(&prof)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(checkouts, 1, "a replayed create writes no second checkout");

    // Reusing the key with a different payload is 409.
    let (s, _, bytes) = send_raw(
        &e.app,
        req_with(
            "POST",
            "/ucp/checkout-sessions",
            &prof,
            ip,
            Some(json!({
                "line_items": [{"item": {"id": "common-practice-epub-en"}, "quantity": 1}],
                "buyer": {"email": "someone-else@example.org"}
            })),
            Some("k-create-1"),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(json_of(&bytes)["code"], "idempotency_key_reused");

    let complete_path = format!("/ucp/checkout-sessions/{id}/complete");
    let complete_body = json!({"payment": {}});
    let (s, _, bytes_a) = send_raw(
        &e.app,
        req_with(
            "POST",
            &complete_path,
            &prof,
            ip,
            Some(complete_body.clone()),
            Some("k-complete-1"),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes_a));
    let completed = json_of(&bytes_a);
    assert_eq!(completed["status"], "completed");
    let orders: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_orders WHERE checkout_id = $1")
            .bind(&id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(orders, 1);

    let (s, headers, bytes_b) = send_raw(
        &e.app,
        req_with(
            "POST",
            &complete_path,
            &prof,
            ip,
            Some(complete_body),
            Some("k-complete-1"),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        headers
            .get("idempotent-replayed")
            .unwrap()
            .to_str()
            .unwrap(),
        "true"
    );
    assert_eq!(json_of(&bytes_b), completed);
    let orders: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_orders WHERE checkout_id = $1")
            .bind(&id)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(orders, 1, "a replayed Complete writes no order row");
    let checkouts: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE agent_profile = $1")
            .bind(&prof)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(checkouts, 1);
}

#[tokio::test]
async fn protocol_rows_past_retention_are_swept() {
    let e = common::env().await;
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let agent = format!("https://purge-{tag}.example");
    let nonce = format!("n-{tag}");
    let scope = format!("scope-{tag}");
    let checkout = format!("chk_{tag}");
    let linked = format!("ord_{tag}l");
    let old = format!("ord_{tag}o");

    sqlx::query(
        "INSERT INTO tap_nonces (agent, nonce, expires_at) \
         VALUES ($1, $2, now() - interval '1 minute')",
    )
    .bind(&agent)
    .bind(&nonce)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO ucp_idempotency (scope, key, fingerprint, expires_at) \
         VALUES ($1, 'k', 'fp', now() - interval '1 minute')",
    )
    .bind(&scope)
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO ucp_checkouts \
            (id, ip_hash, agent_profile, client_label, line_items, status, expires_at) \
         VALUES ($1, 'ip', 'https://purge.example/p.json', 'purge', '[]'::jsonb, 'canceled', \
                 now() + interval '1 hour')",
    )
    .bind(&checkout)
    .execute(&e.owner)
    .await
    .unwrap();
    // A live order linked to the checkout: the checkout sweep must detach, not delete, it.
    sqlx::query(
        "INSERT INTO ucp_orders (order_id, checkout_id, email, language, label) \
         VALUES ($1, $2, 'purge@example.org', 'en', 'purge')",
    )
    .bind(&linked)
    .bind(&checkout)
    .execute(&e.owner)
    .await
    .unwrap();
    // An order past its own 365-day retention, already detached from any checkout.
    sqlx::query(
        "INSERT INTO ucp_orders (order_id, checkout_id, email, language, label) \
         VALUES ($1, NULL, 'old@example.org', 'en', 'old')",
    )
    .bind(&old)
    .execute(&e.owner)
    .await
    .unwrap();
    // Only now make them expired, so a concurrent sweep from another test cannot delete the
    // checkout between these inserts and break the order's foreign key.
    sqlx::query("UPDATE ucp_checkouts SET expires_at = now() - interval '8 days' WHERE id = $1")
        .bind(&checkout)
        .execute(&e.owner)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE ucp_orders SET created_at = now() - interval '400 days' WHERE order_id = $1",
    )
    .bind(&old)
    .execute(&e.owner)
    .await
    .unwrap();

    agent_api::site_channel::maybe_purge(
        &e.state.db,
        &agent_api::site_channel::PurgeGate::default(),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let nonces: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM tap_nonces WHERE agent = $1")
                .bind(&agent)
                .fetch_one(&e.owner)
                .await
                .unwrap();
        let idem: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_idempotency WHERE scope = $1")
                .bind(&scope)
                .fetch_one(&e.owner)
                .await
                .unwrap();
        let checkouts: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_checkouts WHERE id = $1")
                .bind(&checkout)
                .fetch_one(&e.owner)
                .await
                .unwrap();
        let orders: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM ucp_orders WHERE order_id = $1")
                .bind(&old)
                .fetch_one(&e.owner)
                .await
                .unwrap();
        if nonces == 0 && idem == 0 && checkouts == 0 && orders == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "purge did not complete: nonces={nonces} idem={idem} checkouts={checkouts} old_order={orders}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let linked_checkout: Option<String> =
        sqlx::query_scalar("SELECT checkout_id FROM ucp_orders WHERE order_id = $1")
            .bind(&linked)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert!(
        linked_checkout.is_none(),
        "the surviving order must be detached, not deleted"
    );
}

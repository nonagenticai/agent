//! Poppy 1.0 (Personal Agent Protocol) identity surface: the three discovery documents are served and
//! agree on one issuer; the token endpoint verifies a `private_key_jwt` client assertion and answers
//! every refresh `invalid_grant`; a Session JWT is verified through its delegation and resolves the
//! Poppy client to its OWN agent tenant + job (`poppy_client_tenants`).
use crate::common;

use agent_api::poppy::session::{VERSION_HEADER, authenticate_session};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const CLIENT_A: &str = "https://agent-a.example/agent.json";
const CLIENT_B: &str = "https://agent-b.example/agent.json";
const ISSUER: &str = "https://nonagentic.ai/poppy";

async fn get(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let r = Request::get(path).body(Body::empty()).unwrap();
    common::send(app, r).await
}

async fn post(app: &axum::Router, path: &str, body: String) -> (StatusCode, Value) {
    let r = Request::post(path)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    common::send(app, r).await
}

#[tokio::test]
async fn the_discovery_documents_are_served_and_agree_on_one_issuer() {
    let e = common::env().await;
    let (s, doc) = get(&e.app, "/.well-known/poppy.json").await;
    assert_eq!(s, StatusCode::OK, "{doc}");
    assert_eq!(doc["protocol_version"], "1.0");
    assert_eq!(doc["auth"]["disabled"], true);
    let issuer = doc["auth"]["issuer"].as_str().unwrap().to_string();
    assert!(issuer.ends_with("/poppy"), "{issuer}");

    let (s, resource) = get(&e.app, "/.well-known/oauth-protected-resource").await;
    assert_eq!(s, StatusCode::OK, "{resource}");
    assert_eq!(resource["authorization_servers"][0], issuer);

    let (s, server) = get(&e.app, "/.well-known/oauth-authorization-server/poppy").await;
    assert_eq!(s, StatusCode::OK, "{server}");
    assert_eq!(server["issuer"], issuer);
    assert_eq!(server["protected_resources"][0], resource["resource"]);
}

#[tokio::test]
async fn every_refresh_is_refused_and_revocation_succeeds() {
    let e = common::env().await;
    let (s, body) = post(&e.app, "/poppy/token", "grant_type=refresh_token".into()).await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("invalid_client"))
    );
    let (s, body) = post(&e.app, "/poppy/revoke", "token=x".into()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body, Value::Null);
}

// ── fixtures ───────────────────────────────────────────────────────────────────

struct Key {
    pair: EcdsaKeyPair,
    /// The public JWK, with the RFC 7638 thumbprint as `kid`.
    jwk: Value,
    kid: String,
}

fn key() -> Key {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let point = pair.public_key().as_ref();
    let jwk = json!({
        "kty": "EC",
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
        "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
    });
    let kid = agent_api::poppy::jose::jwk_thumbprint(&jwk).unwrap();
    let jwk = json!({
        "kty": "EC", "crv": "P-256",
        "x": jwk["x"], "y": jwk["y"], "kid": kid, "alg": "ES256", "use": "sig"
    });
    Key { pair, jwk, kid }
}

fn sign(key: &Key, header: Value, payload: Value) -> String {
    let rng = SystemRandom::new();
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(payload.to_string())
    );
    let sig = key.pair.sign(&rng, input.as_bytes()).unwrap();
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
}

fn assertion(root: &Key, client_id: &str, now: i64, jti: &str) -> String {
    sign(
        root,
        json!({"alg": "ES256", "typ": "JWT", "kid": root.kid}),
        json!({
            "iss": client_id, "sub": client_id, "aud": ISSUER,
            "iat": now, "exp": now + 120, "jti": jti,
        }),
    )
}

/// A delegation signed by `root` that delegates to `delegated` (its RFC 7638 thumbprint is the kid
/// of the Session JWT).
fn delegation(root: &Key, delegated: &Key, client_id: &str, now: i64) -> String {
    sign(
        root,
        json!({"alg": "ES256", "typ": "poppy-delegation+jwt", "kid": root.kid}),
        json!({
            "iss": client_id, "iat": now, "exp": now + 3_600,
            "cnf": {"jwk": delegated.jwk},
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn session(
    signer: &Key,
    delegated: &Key,
    dlg: &str,
    client_id: &str,
    sid: &str,
    sub: &str,
    now: i64,
    htm: &str,
    htu: &str,
) -> String {
    sign(
        signer,
        json!({
            "alg": "ES256", "typ": "poppy-session+jwt",
            "kid": delegated.kid, "poppy_dlg": dlg,
        }),
        json!({
            "iss": client_id, "sid": sid, "sub": sub,
            "aud": ISSUER, "htm": htm, "htu": htu,
            "iat": now, "jti": "sess-jti-0000000000000001",
        }),
    )
}

async fn tenant_and_job(owner: &PgPool) -> (Uuid, Uuid) {
    let tenant = Uuid::new_v4();
    // One tenant name per row: `tenants_name_lower` is unique.
    common::insert_tenant(owner, tenant, &format!("Poppy {tenant}")).await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, 'web', 'Web', '[]', 'test') RETURNING id",
    )
    .bind(tenant)
    .fetch_one(owner)
    .await
    .unwrap();
    (tenant, job)
}

/// A fresh `poppy_clients` row (so no document fetch is attempted) and its tenant mapping.
async fn provision(owner: &PgPool, client_id: &str, jwks: &[Value]) -> (Uuid, Uuid) {
    let (tenant, job) = tenant_and_job(owner).await;
    sqlx::query(
        "INSERT INTO poppy_clients (client_id, client_name, metadata, jwks, expires_at) \
         VALUES ($1, 'Test Agent', $2, $3, now() + interval '1 hour') \
         ON CONFLICT (client_id) DO UPDATE SET jwks = EXCLUDED.jwks, expires_at = EXCLUDED.expires_at",
    )
    .bind(client_id)
    .bind(json!({"client_id": client_id, "jwks_uri": "https://agent.example/jwks.json"}))
    .bind(Value::Array(jwks.to_vec()))
    .execute(owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO poppy_client_tenants (client_id, tenant_id, job_id) VALUES ($1, $2, $3)",
    )
    .bind(client_id)
    .bind(tenant)
    .bind(job)
    .execute(owner)
    .await
    .unwrap();
    (tenant, job)
}

fn headers(session_jwt: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(VERSION_HEADER, HeaderValue::from_static("1.0"));
    h.insert(
        agent_api::poppy::session::SESSION_HEADER,
        HeaderValue::from_str(session_jwt).unwrap(),
    );
    h
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_client_assertion_is_accepted_once_and_its_replay_is_refused() {
    let e = common::env().await;
    let root = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let form = format!(
        "grant_type=refresh_token&client_assertion_type={}&client_assertion={}&refresh_token=x",
        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        assertion(&root, CLIENT_A, now(), "assertion-jti-0000000001"),
    );
    let (s, first) = post(&e.app, "/poppy/token", form.clone()).await;
    assert_eq!(
        (s, first["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_grant")),
        "{first}"
    );
    let (s, replayed) = post(&e.app, "/poppy/token", form).await;
    assert_eq!(
        (s, replayed["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("invalid_client")),
        "a replayed jti must be refused: {replayed}"
    );
}

#[tokio::test]
async fn a_session_resolves_its_own_client_tenant_and_job() {
    let e = common::env().await;
    for (client_id, sub) in [(CLIENT_A, "user-a"), (CLIENT_B, "user-b")] {
        let root = key();
        let delegated = key();
        let (tenant, job) = provision(&e.owner, client_id, std::slice::from_ref(&root.jwk)).await;
        let t = now();
        let dlg = delegation(&root, &delegated, client_id, t);
        let jwt = session(
            &delegated,
            &delegated,
            &dlg,
            client_id,
            "sid-1",
            sub,
            t,
            "POST",
            "https://nonagentic.ai/poppy/conversations",
        );
        let caller = authenticate_session(
            &e.state,
            &headers(&jwt),
            "POST",
            "/poppy/conversations",
            "test-ip",
        )
        .await
        .expect("a valid session");
        assert_eq!((caller.tenant, caller.job), (tenant, job), "{client_id}");
        assert_eq!(caller.user_id, sub);
        assert_eq!(caller.sid, "sid-1");
        let (row_tenant, row_job): (Uuid, Uuid) =
            sqlx::query_as("SELECT tenant_id, job_id FROM poppy_sessions WHERE id = $1")
                .bind(&caller.session_id)
                .fetch_one(&e.owner)
                .await
                .unwrap();
        assert_eq!(
            (row_tenant, row_job),
            (tenant, job),
            "the session row carries the mapping"
        );
    }
}

#[tokio::test]
async fn a_session_bound_to_another_request_is_refused() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let t = now();
    let dlg = delegation(&root, &delegated, CLIENT_A, t);

    // wrong htu
    let jwt = session(
        &delegated,
        &delegated,
        &dlg,
        CLIENT_A,
        "sid-1",
        "u",
        t,
        "POST",
        "https://nonagentic.ai/poppy/conversations",
    );
    let err = authenticate_session(&e.state, &headers(&jwt), "POST", "/poppy/tasks", "ip")
        .await
        .expect_err("another URL");
    assert_eq!(err.code, "invalid_session");

    // wrong htm
    let err = authenticate_session(
        &e.state,
        &headers(&jwt),
        "GET",
        "/poppy/conversations",
        "ip",
    )
    .await
    .expect_err("another method");
    assert_eq!(err.code, "invalid_session");
}

#[tokio::test]
async fn a_root_key_signed_session_is_refused() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let t = now();
    let dlg = delegation(&root, &delegated, CLIENT_A, t);
    // Correct kid (the delegated key's thumbprint), signed by the ROOT key: only a delegated key
    // may sign a Session JWT, so the signature must not verify.
    let jwt = session(
        &root,
        &delegated,
        &dlg,
        CLIENT_A,
        "sid-1",
        "u",
        t,
        "POST",
        "https://nonagentic.ai/poppy/conversations",
    );
    let err = authenticate_session(
        &e.state,
        &headers(&jwt),
        "POST",
        "/poppy/conversations",
        "ip",
    )
    .await
    .expect_err("root-key-signed session");
    assert_eq!(err.code, "invalid_session");
}

#[tokio::test]
async fn an_unmapped_client_is_refused_and_a_foreign_version_is_refused() {
    let e = common::env().await;
    let root = key();
    // A client document exists, but no `poppy_client_tenants` row: no tenant to act in.
    sqlx::query(
        "INSERT INTO poppy_clients (client_id, client_name, metadata, jwks, expires_at) \
         VALUES ($1, 'Test Agent', $2, $3, now() + interval '1 hour')",
    )
    .bind(CLIENT_A)
    .bind(json!({"client_id": CLIENT_A}))
    .bind(Value::Array(vec![root.jwk.clone()]))
    .execute(&e.owner)
    .await
    .unwrap();
    let delegated = key();
    let t = now();
    let dlg = delegation(&root, &delegated, CLIENT_A, t);
    let jwt = session(
        &delegated,
        &delegated,
        &dlg,
        CLIENT_A,
        "sid-1",
        "u",
        t,
        "POST",
        "https://nonagentic.ai/poppy/conversations",
    );
    let err = authenticate_session(
        &e.state,
        &headers(&jwt),
        "POST",
        "/poppy/conversations",
        "ip",
    )
    .await
    .expect_err("unmapped client");
    assert_eq!(err.code, "invalid_session");

    let mut wrong = HeaderMap::new();
    wrong.insert(VERSION_HEADER, HeaderValue::from_static("0.2"));
    let err = authenticate_session(&e.state, &wrong, "POST", "/poppy/conversations", "ip")
        .await
        .expect_err("version");
    assert_eq!(err.code, "version_unsupported");
}

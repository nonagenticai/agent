//! Poppy 1.0 (Personal Agent Protocol) identity surface: the three discovery documents are served and
//! agree on one issuer; the token endpoint verifies a `private_key_jwt` client assertion and answers
//! every refresh `invalid_grant`; a Session JWT is verified through its delegation and resolves the
//! Poppy client to its OWN agent tenant + job (`poppy_client_tenants`).
use crate::common;

use agent_api::poppy::session::{VERSION_HEADER, authenticate_session};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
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

/// @verify=poppy-identity-discovery: the discovery documents are served and agree on one issuer and domain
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

/// @verify=poppy-client-assertion-once: a valid private_key_jwt client assertion is accepted once and its replay is refused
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

/// @verify=poppy-client-per-tenant: each Poppy client's Session resolves to its own tenant and job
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

/// @verify=poppy-session-bound-request: a Session JWT is refused when its htm or htu does not match the request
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

/// @verify=poppy-session-root-key-refused: a Session JWT signed directly by a root key is refused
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

/// @verify=poppy-client-unmapped-refused: a client with no tenant mapping is refused, and a foreign Poppy-Version is refused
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

// ── conversations (P2) ───────────────────────────────────────────────────────

fn session_for(
    client_id: &str,
    root: &Key,
    delegated: &Key,
    sub: &str,
    htm: &str,
    path: &str,
) -> String {
    let t = now();
    let dlg = delegation(root, delegated, client_id, t);
    session(
        delegated,
        delegated,
        &dlg,
        client_id,
        "sid-1",
        sub,
        t,
        htm,
        &format!("https://nonagentic.ai{path}"),
    )
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    jwt: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (content_type, payload) = match body {
        Some(b) => (Some("application/json"), Some(b.to_string())),
        None => (None, None),
    };
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .body(match payload {
            Some(p) => Body::from(p),
            None => Body::empty(),
        })
        .unwrap();
    req.headers_mut().extend(headers(jwt));
    if let Some(ct) = content_type {
        req.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static(ct),
        );
    }
    common::send(app, req).await
}

/// [`call`] without body parsing: the Poppy spec distinguishes an empty body from a `null` one.
async fn call_raw(
    app: &axum::Router,
    method: &str,
    path: &str,
    jwt: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Bytes) {
    let (content_type, payload) = match body {
        Some(b) => (Some("application/json"), Some(b.to_string())),
        None => (None, None),
    };
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .body(match payload {
            Some(p) => Body::from(p),
            None => Body::empty(),
        })
        .unwrap();
    req.headers_mut().extend(headers(jwt));
    if let Some(ct) = content_type {
        req.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static(ct),
        );
    }
    let resp = app
        .clone()
        .oneshot(req)
        .await
        .expect("router is infallible");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (status, headers, bytes)
}

async fn start_conversation(
    e: &common::TestEnv,
    root: &Key,
    delegated: &Key,
    request: &str,
    text: &str,
) -> String {
    let jwt = session_for(
        CLIENT_A,
        root,
        delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, body) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({"id": request, "message": {"author": {"type": "agent"}, "text": text}})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    body["conversation_id"].as_str().unwrap().to_string()
}

/// @verify=poppy-conversation-closed: a closed conversation takes no more messages
/// @verify=poppy-conversation-events: the event log is read from a cursor and every event has an evt_ id
/// @verify=poppy-conversation-start: a conversation starts with its first message and a replay returns the original answer
#[tokio::test]
async fn a_conversation_starts_reads_its_events_and_closes() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let conv = start_conversation(&e, &root, &delegated, "req-0000000000000001", "Hello").await;

    // the same request replayed returns the original answer, never a second conversation
    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, replayed) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({"id": "req-0000000000000001", "message": {"author": {"type": "agent"}, "text": "Hello"}})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{replayed}");
    assert_eq!(replayed["conversation_id"], conv, "{replayed}");

    let events_path = format!("/poppy/conversations/{conv}/events");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "GET", &events_path);
    let (s, ev) = call(&e.app, "GET", &events_path, &jwt, None).await;
    assert_eq!(s, StatusCode::OK, "{ev}");
    let first = &ev["events"][0];
    assert_eq!(first["type"], "message", "{ev}");
    assert_eq!(first["message"]["text"], "Hello", "{ev}");
    assert!(first["id"].as_str().unwrap().starts_with("evt_"), "{first}");

    let close_path = format!("/poppy/conversations/{conv}/close");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &close_path);
    let (s, closed) = call(
        &e.app,
        "POST",
        &close_path,
        &jwt,
        Some(json!({"id": "req-0000000000000002"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{closed}");

    // §8.12: closing again is 202 and adds no event (the kit's conversations.close-again).
    let events_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM poppy_event WHERE conversation_id = $1")
            .bind(&conv)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &close_path);
    let (s, again) = call(
        &e.app,
        "POST",
        &close_path,
        &jwt,
        Some(json!({"id": "req-0000000000000004"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{again}");
    let events_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM poppy_event WHERE conversation_id = $1")
            .bind(&conv)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(events_after, events_before, "a second close added an event");

    let msg_path = format!("/poppy/conversations/{conv}/messages");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &msg_path);
    let (s, refused) = call(
        &e.app,
        "POST",
        &msg_path,
        &jwt,
        Some(json!({"id": "req-0000000000000003", "message": {"author": {"type": "agent"}, "text": "Are you there?"}})),
    )
    .await;
    assert_eq!(
        (s, refused["error"].as_str()),
        (StatusCode::CONFLICT, Some("conversation_closed")),
        "{refused}"
    );
}

/// @verify=poppy-request-id-conflict: a reused request id with another body is refused
#[tokio::test]
async fn a_request_id_reused_with_another_body_conflicts() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    start_conversation(&e, &root, &delegated, "req-0000000000000010", "First").await;
    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, body) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({"id": "req-0000000000000010", "message": {"author": {"type": "agent"}, "text": "Different"}})),
    )
    .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("request_id_conflict")),
        "{body}"
    );
}

/// @verify=poppy-conversation-foreign: another client cannot read a conversation
#[tokio::test]
async fn another_clients_conversation_is_not_found() {
    let e = common::env().await;
    let root_a = key();
    let delegated_a = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root_a.jwk)).await;
    let conv = start_conversation(&e, &root_a, &delegated_a, "req-0000000000000020", "Mine").await;

    let root_b = key();
    let delegated_b = key();
    provision(&e.owner, CLIENT_B, std::slice::from_ref(&root_b.jwk)).await;
    let events_path = format!("/poppy/conversations/{conv}/events");
    let jwt = session_for(
        CLIENT_B,
        &root_b,
        &delegated_b,
        "user-b",
        "GET",
        &events_path,
    );
    let (s, body) = call(&e.app, "GET", &events_path, &jwt, None).await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("conversation_not_found")),
        "{body}"
    );
}

/// @verify=poppy-tasks-feedback: tasks name the feedback endpoint and a report is filed
#[tokio::test]
async fn tasks_name_the_feedback_endpoint_and_a_report_is_filed() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    let (tenant, _job) = provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;

    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "GET", "/poppy/tasks");
    let (s, tasks) = call(&e.app, "GET", "/poppy/tasks", &jwt, None).await;
    assert_eq!(s, StatusCode::OK, "{tasks}");
    assert_eq!(
        tasks["feedback"]["endpoint"], "https://nonagentic.ai/poppy/feedback",
        "{tasks}"
    );

    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/feedback",
    );
    let (s, headers, filed) = call_raw(
        &e.app,
        "POST",
        "/poppy/feedback",
        &jwt,
        Some(json!({"task": "refund", "description": "The agent could not start a refund."})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{filed:?}");
    // §9.3: 202 with no body — a `null` JSON document is a body (the kit's feedback.accepted).
    assert!(
        filed.is_empty(),
        "202 must carry no body, got {:?}",
        String::from_utf8_lossy(&filed)
    );
    assert!(
        headers.get(axum::http::header::CONTENT_TYPE).is_none(),
        "202 must not declare a JSON body"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM poppy_feedback WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&e.owner)
        .await
        .unwrap();
    assert_eq!(rows, 1);

    let (s, refused) = call(
        &e.app,
        "POST",
        "/poppy/feedback",
        &jwt,
        Some(json!({"task": "refund", "description": "   "})),
    )
    .await;
    assert_eq!(
        (s, refused["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_request")),
        "{refused}"
    );
}

/// @verify=poppy-handoff: a handoff queues exactly one person and its request replays
#[tokio::test]
async fn a_handoff_queues_exactly_one_item_and_its_request_replays() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let conv = start_conversation(
        &e,
        &root,
        &delegated,
        "req-handoff-0000000001",
        "I need a person",
    )
    .await;

    let path = format!("/poppy/conversations/{conv}/handoff");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &path);
    let (s, body) = call(
        &e.app,
        "POST",
        &path,
        &jwt,
        Some(json!({"id": "handoff-req-0000000001"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["conversation_id"], conv, "{body}");

    let (case_id, state): (String, String) = sqlx::query_as(
        "SELECT case_id, state FROM agent_handover_items WHERE conversation_id = $1",
    )
    .bind(&conv)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert!(!case_id.is_empty());
    assert_eq!(state, "queued");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM agent_handover_items WHERE conversation_id = $1")
            .bind(&conv)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(count, 1);
    let handoff: Option<String> = sqlx::query_scalar(
        "SELECT body->>'handoff' FROM poppy_event \
          WHERE conversation_id = $1 AND kind = 'state' ORDER BY seq DESC LIMIT 1",
    )
    .bind(&conv)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(handoff.as_deref(), Some("pending"));

    // the same request id and body replays the original answer and queues nothing again
    let (s, replayed) = call(
        &e.app,
        "POST",
        &path,
        &jwt,
        Some(json!({"id": "handoff-req-0000000001"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{replayed}");
    assert_eq!(replayed, body);
    // a second handoff with a new id while one is open is accepted and still queues one item
    let (s, again) = call(
        &e.app,
        "POST",
        &path,
        &jwt,
        Some(json!({"id": "handoff-req-0000000002"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{again}");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM agent_handover_items WHERE conversation_id = $1")
            .bind(&conv)
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

/// @verify=poppy-handoff-cancel: cancelling before a person joins returns the conversation to the agent
#[tokio::test]
async fn a_handoff_cancel_before_a_person_joins_returns_it_to_the_agent() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let conv = start_conversation(
        &e,
        &root,
        &delegated,
        "req-cancel-0000000001",
        "I need a person",
    )
    .await;

    let handoff = format!("/poppy/conversations/{conv}/handoff");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &handoff);
    let (s, body) = call(
        &e.app,
        "POST",
        &handoff,
        &jwt,
        Some(json!({"id": "cancel-handoff-0000000001"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{body}");

    let cancel = format!("/poppy/conversations/{conv}/handoff/cancel");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &cancel);
    let (s, body) = call(
        &e.app,
        "POST",
        &cancel,
        &jwt,
        Some(json!({"id": "cancel-req-0000000001"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["conversation_id"], conv, "{body}");

    let state: String = sqlx::query_scalar(
        "SELECT state FROM agent_handover_items WHERE conversation_id = $1 ORDER BY queued_at DESC LIMIT 1",
    )
    .bind(&conv)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(state, "returned_to_agent");
    let mode: Option<String> =
        sqlx::query_scalar("SELECT mode FROM conversation_control WHERE conversation_id = $1")
            .bind(&conv)
            .fetch_optional(&e.owner)
            .await
            .unwrap();
    assert_eq!(mode.as_deref(), Some("agent"));
    let handoff: Option<String> = sqlx::query_scalar(
        "SELECT body->>'handoff' FROM poppy_event \
          WHERE conversation_id = $1 AND kind = 'state' ORDER BY seq DESC LIMIT 1",
    )
    .bind(&conv)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(handoff.as_deref(), Some("none"));
}

/// @verify=poppy-sweep: the hourly sweep drops expired replay rows and old request records
#[tokio::test]
async fn the_sweep_drops_expired_replay_rows_and_old_request_records() {
    let e = common::env().await;
    let (tenant, job) = {
        let root = key();
        provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await
    };
    sqlx::query(
        "INSERT INTO poppy_jti (kind, scope_key, jti, expires_at) \
         VALUES ('client_assertion', 'sweep', 'sweep-test', now() - interval '1 hour')",
    )
    .execute(&e.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO poppy_request \
            (tenant_id, job_id, client_id, user_id, request_id, path, content_hash, status, body, conversation_id, created_at) \
         VALUES ($1, $2, 'c', 'u', 'old-request', '/poppy/conversations', 'h', 201, '{}', 'cnv_x', now() - interval '30 days')",
    )
    .bind(tenant)
    .bind(job)
    .execute(&e.owner)
    .await
    .unwrap();

    agent_api::poppy::sweep::sweep(&e.state.db).await.unwrap();

    let jti: i64 = sqlx::query_scalar("SELECT count(*) FROM poppy_jti WHERE jti = 'sweep-test'")
        .fetch_one(&e.owner)
        .await
        .unwrap();
    let request: i64 =
        sqlx::query_scalar("SELECT count(*) FROM poppy_request WHERE request_id = 'old-request'")
            .fetch_one(&e.owner)
            .await
            .unwrap();
    assert_eq!((jti, request), (0, 0));
}

// ── Direct Conversations (§8.10) ─────────────────────────────────────────────

/// The first event in a conversation, `evt_<seq>`: a real event to name as
/// `user_requested_event_id`.
async fn first_event_id(e: &common::TestEnv, conversation: &str) -> String {
    let seq: i64 = sqlx::query_scalar(
        "SELECT seq FROM poppy_event WHERE conversation_id = $1 ORDER BY seq LIMIT 1",
    )
    .bind(conversation)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    format!("evt_{seq}")
}

/// @verify=poppy-direct-open: a direct conversation opens linked to its parent
#[tokio::test]
async fn a_direct_conversation_opens_linked_to_its_parent() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let parent = start_conversation(&e, &root, &delegated, "req-direct-parent-01", "Main").await;
    let event_id = first_event_id(&e, &parent).await;

    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, direct) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({
            "id": "req-direct-open-0001",
            "parent_conversation_id": parent.clone(),
            "user_requested_event_id": event_id.clone(),
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{direct}");
    let direct_id = direct["conversation_id"].as_str().unwrap().to_string();
    assert_ne!(
        direct_id, parent,
        "a direct conversation is its own conversation"
    );

    // exactly one direct_opened on the parent, naming the child
    let opened: Vec<Value> = sqlx::query_scalar(
        "SELECT body FROM poppy_event WHERE conversation_id = $1 AND kind = 'direct_opened'",
    )
    .bind(&parent)
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["conversation_id"], direct_id, "{opened:?}");

    // the child records its link and the requested event
    let (row_parent, row_event): (String, String) = sqlx::query_as(
        "SELECT parent_conversation_id, requested_event_id FROM poppy_conversation \
          WHERE conversation_id = $1",
    )
    .bind(&direct_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(row_parent, parent);
    assert_eq!(row_event, event_id);
}

/// @verify=poppy-direct-open: a direct conversation opens linked to its parent
#[tokio::test]
async fn a_second_open_is_refused_naming_the_first() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let parent = start_conversation(&e, &root, &delegated, "req-direct-parent-02", "Main").await;

    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, first) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({
            "id": "req-direct-open-0002",
            "parent_conversation_id": parent.clone(),
            "message": {"author": {"type": "agent"}, "text": "A side question"},
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let first_id = first["conversation_id"].as_str().unwrap().to_string();

    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, second) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({
            "id": "req-direct-open-0003",
            "parent_conversation_id": parent,
            "message": {"author": {"type": "agent"}, "text": "Another"},
        })),
    )
    .await;
    assert_eq!(
        (s, second["error"].as_str()),
        (StatusCode::CONFLICT, Some("direct_conversation_open")),
        "{second}"
    );
    assert_eq!(
        second["conversation_id"], first_id,
        "the refusal names the open conversation: {second}"
    );
}

/// @verify=poppy-direct-requested-event: a retry of the same requested event returns the same direct conversation
#[tokio::test]
async fn the_same_requested_event_returns_the_same_direct_conversation() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let parent = start_conversation(&e, &root, &delegated, "req-direct-parent-03", "Main").await;
    let event_id = first_event_id(&e, &parent).await;

    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, first) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({
            "id": "req-direct-retry-0001",
            "parent_conversation_id": parent.clone(),
            "user_requested_event_id": event_id.clone(),
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let first_id = first["conversation_id"].as_str().unwrap().to_string();

    // a NEW request id, the SAME parent + requested event: the same conversation, never a second
    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, again) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({
            "id": "req-direct-retry-0002",
            "parent_conversation_id": parent.clone(),
            "user_requested_event_id": event_id,
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{again}");
    assert_eq!(again["conversation_id"], first_id, "{again}");

    let opened: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM poppy_event WHERE conversation_id = $1 AND kind = 'direct_opened'",
    )
    .bind(&parent)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(opened, 1, "a retry must not append a second direct_opened");
}

/// @verify=poppy-direct-close: closing a parent closes its direct conversation on both streams
#[tokio::test]
async fn closing_a_parent_closes_its_direct_conversation_on_both_streams() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let parent = start_conversation(&e, &root, &delegated, "req-direct-parent-04", "Main").await;

    let jwt = session_for(
        CLIENT_A,
        &root,
        &delegated,
        "user-a",
        "POST",
        "/poppy/conversations",
    );
    let (s, direct) = call(
        &e.app,
        "POST",
        "/poppy/conversations",
        &jwt,
        Some(json!({
            "id": "req-direct-open-0004",
            "parent_conversation_id": parent.clone(),
            "message": {"author": {"type": "agent"}, "text": "Side question"},
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{direct}");
    let direct_id = direct["conversation_id"].as_str().unwrap().to_string();

    let close_path = format!("/poppy/conversations/{parent}/close");
    let jwt = session_for(CLIENT_A, &root, &delegated, "user-a", "POST", &close_path);
    let (s, closed) = call(
        &e.app,
        "POST",
        &close_path,
        &jwt,
        Some(json!({"id": "req-direct-close-0001"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{closed}");

    // the child is closed too
    let child_closed: bool = sqlx::query_scalar(
        "SELECT closed_at IS NOT NULL FROM poppy_conversation WHERE conversation_id = $1",
    )
    .bind(&direct_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert!(child_closed, "closing the parent must close the child");

    // direct_closed on the parent naming the child …
    let on_parent: Value = sqlx::query_scalar(
        "SELECT body FROM poppy_event WHERE conversation_id = $1 AND kind = 'direct_closed'",
    )
    .bind(&parent)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(on_parent["conversation_id"], direct_id, "{on_parent}");

    // … and on the child's own stream
    let on_child: Value = sqlx::query_scalar(
        "SELECT body FROM poppy_event WHERE conversation_id = $1 AND kind = 'direct_closed'",
    )
    .bind(&direct_id)
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(on_child["conversation_id"], direct_id, "{on_child}");
}

#[tokio::test]
async fn a_staff_reply_is_mirrored_into_the_poppy_event_log() {
    let e = common::env().await;
    let root = key();
    let delegated = key();
    let (tenant, job) = provision(&e.owner, CLIENT_A, std::slice::from_ref(&root.jwk)).await;
    let conv = start_conversation(&e, &root, &delegated, "req-0000000000000030", "Hello").await;

    sqlx::query(
        "INSERT INTO conversation_message \
            (tenant_id, job_id, conversation_id, role, author, text, at_ms) \
         VALUES ($1, $2, $3, 'staff', 'george', 'Hello from a person', 1)",
    )
    .bind(tenant)
    .bind(job)
    .bind(&conv)
    .execute(&e.owner)
    .await
    .unwrap();

    let mirrored: Option<Value> = sqlx::query_scalar(
        "SELECT body FROM poppy_event \
          WHERE conversation_id = $1 AND kind = 'message' \
            AND body -> 'message' ->> 'text' = 'Hello from a person'",
    )
    .bind(&conv)
    .fetch_optional(&e.owner)
    .await
    .unwrap();
    let body = mirrored.expect("the staff reply is mirrored into the Poppy log");
    assert_eq!(body["message"]["role"], "company", "{body}");
    assert_eq!(body["message"]["author"]["type"], "human", "{body}");
}

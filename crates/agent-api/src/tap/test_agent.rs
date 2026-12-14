//! Our own TAP / Web Bot Auth test signer's PUBLIC key directory (a JWKS), served at
//! `/.well-known/http-message-signatures-directory` (port of chat-bridge `src/tap/test-agent.ts`).
//! Its signer identifies as Signature-Agent `https://nonagentic.ai`, so a request it signs
//! resolves its key from this very document — the end-to-end proof needs nothing outside our own
//! hosts.
//!
//! Served UNSIGNED: the draft RECOMMENDS a directory signature, which would need the private key in
//! this pod; the key lives outside the repo (chat-bridge's scripts/tap-keygen.ts,
//! `~/.config/tap-test-agent/private.jwk`) and stays there. TLS already binds the keys to the
//! origin; verifiers that want the directory signature record its absence (`directory_signed=false`).

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::verify::{SignedBody, VerifyOptions, verify_agent_signature};
use crate::site_channel::ip_hash;
use crate::state::AppState;

pub const TAP_DIRECTORY_PATH: &str = "/.well-known/http-message-signatures-directory";

/// The committed public JWKS (the public Ed25519 key and its RFC 7638 thumbprint are public by
/// definition; the matching private key is outside the repo).
pub const TAP_TEST_AGENT_DIRECTORY: &str = concat!(
    r#"{"keys":[{"kty":"OKP","crv":"Ed25519","x":""#,
    "4nkINtJ8FehTtYKwSpjbfRPr",
    "O1E_3pvIRqJrpRSKULE",
    r#"","kid":""#,
    "4HaQRMmY3NdcpZHTMNMzXl86pTY5",
    "OGj6J2YiSuOWk18",
    r#"","alg":"EdDSA","use":"sig"}]}"#
);

const CONTENT_TYPE: &str = "application/http-message-signatures-directory+json";

pub async fn handle_directory(State(st): State<AppState>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    let method = parts.method.clone();
    let ip = ip_hash(&parts.headers);
    let _ = verify_agent_signature(
        &st,
        &parts.method,
        &parts.uri,
        &parts.headers,
        SignedBody::None,
        VerifyOptions {
            cache_only: false,
            public_url: None,
            ip_hash: Some(ip),
        },
    )
    .await;
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
        let h = r.headers_mut();
        h.insert(header::ALLOW, HeaderValue::from_static("GET"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return r;
    }
    let body = if method == axum::http::Method::HEAD {
        String::new()
    } else {
        TAP_TEST_AGENT_DIRECTORY.to_string()
    };
    let mut r = (StatusCode::OK, body).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

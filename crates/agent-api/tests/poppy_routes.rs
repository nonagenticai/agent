//! Poppy 1.0 (Personal Agent Protocol) discovery and token surface: the three documents are served and agree on one
//! issuer, every refresh is refused with `invalid_grant`, and revocation always succeeds.
use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;

async fn get(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let r = Request::get(path).body(Body::empty()).unwrap();
    common::send(app, r).await
}

async fn post(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let r = Request::post(path)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("grant_type=refresh_token"))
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
    let (s, body) = post(&e.app, "/poppy/token").await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_grant"))
    );
    let (s, body) = post(&e.app, "/poppy/revoke").await;
    assert_eq!(s, StatusCode::OK, "{body}");
}

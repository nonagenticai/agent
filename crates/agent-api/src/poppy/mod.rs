//! Poppy 1.0 — the Personal Agent Protocol, served by the agent platform.
//!
//! This unit is the discovery and token surface (§3, §4): the domain's `poppy.json`, its RFC 9728 protected-resource
//! metadata and the issuer's RFC 8414 metadata, plus the refresh-only token endpoint and the revocation endpoint.
//! This company offers signed-out Sessions only (`auth.disabled`), so the token endpoint refuses every refresh with
//! `invalid_grant` and revocation always succeeds (RFC 7009) — there is no refreshable credential to revoke.
//!
//! Sessions (`Poppy-Session`), conversations (§8), tasks and feedback (§9) are the next units; the documents here
//! already name their endpoints so a Personal Agent can discover them.
use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;

use crate::state::AppState;

pub mod discovery;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/.well-known/poppy.json", get(poppy_json))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server/poppy",
            get(authorization_server),
        )
        .route("/poppy/token", post(token))
        .route("/poppy/revoke", post(revoke))
}

async fn poppy_json() -> axum::Json<serde_json::Value> {
    axum::Json(discovery::poppy_document())
}

async fn protected_resource() -> axum::Json<serde_json::Value> {
    axum::Json(discovery::protected_resource_metadata())
}

async fn authorization_server() -> axum::Json<serde_json::Value> {
    axum::Json(discovery::authorization_server_metadata())
}

/// `POST /poppy/token`: refresh only, and this deployment has nothing to refresh. The spec (§3.2, RFC 8414) still
/// requires the endpoint to exist; every call is `invalid_grant`, as the protocol says for a signed-out company.
async fn token() -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({"error": "invalid_grant"})),
    )
        .into_response()
}

/// `POST /poppy/revoke` (RFC 7009): always succeeds. With no refreshable credential in this deployment there is
/// nothing to revoke, and an agent that revokes must not see a failure it cannot act on.
async fn revoke() -> axum::Json<serde_json::Value> {
    axum::Json(json!({}))
}

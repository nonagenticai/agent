//! `/api/services`: the tenant-owned service registry (tenant-services v1).
//!
//! | route | role | DTO |
//! |---|---|---|
//! | `GET /api/services` | `tenant_admin` | `{services: [ServiceView]}` in catalogue order |
//! | `GET /api/services/{service}` | `tenant_admin` | `ServiceView` |
//! | `PUT /api/services/{service}` | `tenant_admin` | `ServiceWrite` -> `ServiceView` |
//! | `DELETE /api/services/{service}` | `tenant_admin` | `ServiceView` |
//! | `POST /api/services/{service}/test` | `tenant_admin` | `ServiceTestIn` -> `ServiceProbeOut` |
//!
//! Tokens are write-only: omitted/null/blank preserves, `clear_token: true` deletes, a value replaces. No
//! response carries a token. Errors use the contract RFC 9457 problem shape (`application/problem+json`).
use std::marker::PhantomData;

use axum::Router;
use axum::extract::{FromRequest, FromRequestParts, OptionalFromRequest, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Uri, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{any, get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit;
use crate::services::{self, ServiceError, ServiceResult};
use crate::state::AppState;
use crate::tenancy::TenantCtx;
use crate::tenancy::role::{self, RoleMarker};

/// The tenant_admin guard for the services routes. It mirrors `tenancy::Requires` so the router walk sees
/// `Requires<role::TenantAdmin>`, but its rejection uses the tenant-services contract error envelope.
struct Requires<R: RoleMarker>(TenantCtx, PhantomData<R>);

impl<R: RoleMarker> FromRequestParts<AppState> for Requires<R> {
    type Rejection = ServiceError;
    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let t = TenantCtx::from_request_parts(parts, st)
            .await
            .map_err(ServiceError::from)?;
        if t.effective.has(R::ROLE) {
            Ok(Requires(t, PhantomData))
        } else {
            Err(ServiceError::forbidden())
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/services", get(list))
        .route(
            "/api/services/{service}",
            get(get_one).put(put_one).delete(delete_one),
        )
        .route("/api/services/{service}/test", post(test_one))
        // Any other `/api/services*` subpath — a trailing slash on the collection or a service
        // path included — is an RFC 9457 404 problem, not the global JSON envelope.
        .route("/api/services/", any(not_found))
        .route("/api/services/{service}/", any(not_found))
        .route("/api/services/{service}/{*rest}", any(not_found))
        // A wrong method on the five routes is an RFC 9457 405 problem; axum still adds the
        // HTTP-required `Allow` header (GET; GET, PUT, DELETE; POST) to this response.
        .method_not_allowed_fallback(method_not_allowed)
}

async fn not_found() -> ServiceError {
    ServiceError::not_found()
}

/// The contract `Allow` header of a `/api/services*` path: `/api/services` → GET; a service path →
/// GET, PUT, DELETE; its `/test` subpath → POST.
fn allow_for(path: &str) -> Option<&'static str> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segs.as_slice() {
        ["api", "services"] => Some("GET"),
        ["api", "services", _] => Some("GET, PUT, DELETE"),
        ["api", "services", _, "test"] => Some("POST"),
        _ => None,
    }
}

async fn method_not_allowed(uri: Uri) -> Response {
    let mut resp = ServiceError::method_not_allowed().into_response();
    // axum's automatic Allow also lists HEAD; emit the contract's exact method list and the route
    // future leaves an explicit Allow untouched.
    if let Some(allow) = allow_for(uri.path()) {
        resp.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static(allow));
    }
    resp
}

fn known_service(service: &str) -> ServiceResult<()> {
    if services::spec(service).is_some() {
        Ok(())
    } else {
        Err(ServiceError::unprocessable(
            "unknown_service",
            format!("{service} is not a canonical service."),
            Some((
                "service",
                "unknown_service",
                format!("{service} is not canonical"),
            )),
        ))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ServiceBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clear_token: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<Value>,
}

struct ServiceJson(ServiceBody);

fn bad_body() -> ServiceError {
    ServiceError::unprocessable(
        "invalid_field",
        "The request body is not valid JSON or carries an unknown field.",
        Some(("body", "invalid_field", "malformed JSON".into())),
    )
}

impl<S> FromRequest<S> for ServiceJson
where
    S: Send + Sync,
{
    type Rejection = ServiceError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match <axum::Json<ServiceBody> as FromRequest<S>>::from_request(req, state).await {
            Ok(axum::Json(body)) => Ok(Self(body)),
            Err(_) => Err(bad_body()),
        }
    }
}

impl<S> OptionalFromRequest<S> for ServiceJson
where
    S: Send + Sync,
{
    type Rejection = ServiceError;

    async fn from_request(req: Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        match <Option<axum::Json<ServiceBody>> as FromRequest<S>>::from_request(req, state).await {
            Ok(Some(axum::Json(body))) => Ok(Some(Self(body))),
            Ok(None) => Ok(None),
            Err(_) => Err(bad_body()),
        }
    }
}

fn body_value(body: ServiceBody) -> ServiceResult<Value> {
    serde_json::to_value(body).map_err(|_| bad_body())
}

async fn list(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
) -> ServiceResult<Json<Value>> {
    let mut tx = t.begin(&st.db).await.map_err(ServiceError::from)?;
    let rows = services::rows(&mut tx, t.tenant)
        .await
        .map_err(ServiceError::from)?;
    tx.commit().await.map_err(ServiceError::from)?;
    let mut out = Vec::with_capacity(services::service_keys().count());
    for key in services::service_keys() {
        let row = rows.iter().find(|r| r.service == key);
        out.push(services::view_json(key, row));
    }
    Ok(Json(json!({"services": out})))
}

async fn get_one(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    Path(service): Path<String>,
) -> ServiceResult<Json<Value>> {
    known_service(&service)?;
    let mut tx = t.begin(&st.db).await.map_err(ServiceError::from)?;
    let row = services::row(&mut tx, t.tenant, &service)
        .await
        .map_err(ServiceError::from)?;
    tx.commit().await.map_err(ServiceError::from)?;
    Ok(Json(services::view_json(&service, row.as_ref())))
}

/// Read the current row in a short scoped transaction (used before the write transaction to resolve
/// any slot-sync hostname outside it).
async fn read_row(
    t: &TenantCtx,
    st: &AppState,
    service: &str,
) -> ServiceResult<Option<services::EndpointRow>> {
    let mut tx = t.begin(&st.db).await.map_err(ServiceError::from)?;
    let row = services::row(&mut tx, t.tenant, service)
        .await
        .map_err(ServiceError::from)?;
    tx.commit().await.map_err(ServiceError::from)?;
    Ok(row)
}

async fn put_one(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    Path(service): Path<String>,
    ServiceJson(body): ServiceJson,
) -> ServiceResult<Json<Value>> {
    known_service(&service)?;
    let body = body_value(body)?;
    // Resolve the slot-sync destination policy (DNS) before the write transaction begins and no row
    // lock is held; the computed block reasons are passed into `save_endpoint`.
    let pre_existing = read_row(&t, &st, &service).await?;
    let pre_write = services::validate_write(&service, pre_existing.as_ref(), &body)?;
    let (row_block, existing_block) =
        if crate::providers::kinds::Slot::for_service(&service).is_some() {
            let row_block = services::slot_sync_block_reason(
                &service,
                Some(&pre_write.api_format),
                pre_write.destination_url.as_deref(),
            )
            .await;
            let existing_block = match pre_existing.as_ref() {
                Some(r) => services::row_slot_sync_block_reason(r).await,
                None => None,
            };
            (row_block, existing_block)
        } else {
            (None, None)
        };
    let mut tx = t.begin(&st.db).await.map_err(ServiceError::from)?;
    let existing = services::row_for_update(&mut tx, t.tenant, &service)
        .await
        .map_err(ServiceError::from)?;
    let write = services::validate_write(&service, existing.as_ref(), &body)?;
    let row = services::save_endpoint(
        &mut tx,
        st.provider_keyring.as_deref(),
        t.tenant,
        existing.as_ref(),
        &write,
        &t.caller.sub,
        existing_block,
        row_block,
    )
    .await
    .map_err(ServiceError::from)?;
    // CALGUARD-1 (#271): every committed service-endpoint write leaves an audit row naming what changed
    // (provider, api_format, model, destination, whether the credential changed) and never the token, its
    // plaintext or its fingerprint. Same transaction: no row, no write.
    let token_changed = match &write.token {
        services::TokenChange::Keep => false,
        services::TokenChange::Replace(_) => true,
        services::TokenChange::Clear => existing.as_ref().is_some_and(|r| r.token_sealed.is_some()),
    };
    let event = audit::Event::new("service.endpoint.set", "service", service.as_str())
        .detail("service", service.as_str())
        .detail("provider", row.provider.clone())
        .detail("api_format", row.api_format.clone())
        .detail("model", row.model.clone())
        .detail("destination", row.destination_url.clone())
        .detail("token_changed", token_changed);
    audit::record(&mut tx, &t.actor(), event)
        .await
        .map_err(ServiceError::from)?;
    tx.commit().await.map_err(ServiceError::from)?;
    Ok(Json(services::view_json(&service, Some(&row))))
}

async fn delete_one(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    Path(service): Path<String>,
) -> ServiceResult<Json<Value>> {
    known_service(&service)?;
    let pre_existing = read_row(&t, &st, &service).await?;
    let existing_block = if crate::providers::kinds::Slot::for_service(&service).is_some() {
        match pre_existing.as_ref() {
            Some(r) => services::row_slot_sync_block_reason(r).await,
            None => None,
        }
    } else {
        None
    };
    let mut tx = t.begin(&st.db).await.map_err(ServiceError::from)?;
    services::delete_endpoint(&mut tx, t.tenant, &service, &t.caller.sub, existing_block)
        .await
        .map_err(ServiceError::from)?;
    // CALGUARD-1 (#271): the removed endpoint as it stood (from the row read before the delete; null fields
    // when there was nothing to delete) and whether a stored credential went with it — never the token.
    let gone = pre_existing.as_ref();
    let event = audit::Event::new("service.endpoint.delete", "service", service.as_str())
        .detail("service", service.as_str())
        .detail("provider", gone.and_then(|r| r.provider.clone()))
        .detail("api_format", gone.and_then(|r| r.api_format.clone()))
        .detail("model", gone.and_then(|r| r.model.clone()))
        .detail("destination", gone.and_then(|r| r.destination_url.clone()))
        .detail(
            "token_changed",
            gone.is_some_and(|r| r.token_sealed.is_some()),
        );
    audit::record(&mut tx, &t.actor(), event)
        .await
        .map_err(ServiceError::from)?;
    tx.commit().await.map_err(ServiceError::from)?;
    Ok(Json(services::view_json(&service, None)))
}

async fn test_one(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    Path(service): Path<String>,
    body: Option<ServiceJson>,
) -> ServiceResult<Json<Value>> {
    known_service(&service)?;
    let body = match body {
        Some(ServiceJson(body)) => body_value(body)?,
        None => json!({}),
    };
    let row = {
        let mut tx = t.begin(&st.db).await.map_err(ServiceError::from)?;
        let r = services::row(&mut tx, t.tenant, &service)
            .await
            .map_err(ServiceError::from)?;
        tx.commit().await.map_err(ServiceError::from)?;
        r
    };
    let v = services::probe_with_draft(&st, t.tenant, &service, row.as_ref(), &body).await?;
    Ok(Json(v))
}

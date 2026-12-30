//! BYO tenant services (tenant-services v1; `docs/contracts/tenant-services/v1/`).
//!
//! One row per canonical service key in `tenant_service_endpoint`, tenant-scoped under RLS. The token
//! is write-only and sealed with the ProviderSecret keyring (`v2:<kid>:…`); `token_aad` stores the
//! exact scope the value was sealed with (new rows `<tenant>:service_token:<id>`, backfilled rows
//! keep their legacy `<tenant>:llm_key:<id>` or `<tenant>:slot_key:<id>` scope).
//!
//! `catalogue.json` and `destination-policy.json` are embedded as the byte-pinned contract. The
//! services API validates against the catalogue, probes through [`policy`], and answers RFC 9457
//! `application/problem+json` (`type` = code, `detail` = message, `errors` = field errors). Model
//! services have no platform fallback: a missing row is the typed `unconfigured` (503 on invocation).
//! Strata services fall back to the deployment's standard dependency when the tenant has no override row.
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::crypto::keyring::Keyring;
use crate::error::{ApiError, ApiResult};
use crate::providers::secret::{self, SecretKind};
use crate::state::AppState;

pub mod formats;
pub mod policy;

/// Exact bytes of the contract catalogue (SHA-256 pinned in tests and in `policy::tests`).
pub const CATALOGUE_JSON: &str =
    include_str!("../../../../docs/contracts/tenant-services/v1/catalogue.json");
/// Exact bytes of the contract destination policy.
pub const DESTINATION_POLICY_JSON: &str =
    include_str!("../../../../docs/contracts/tenant-services/v1/destination-policy.json");

/// The probe's whole budget.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The DNS budget of the slot-sync destination check.
const SLOT_SYNC_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// The saved fields' limits.
const MAX_URL: usize = 2048;
const MAX_SECRET: usize = 4096;
const MAX_MODEL: usize = 200;
const MAX_PROVIDER: usize = 120;
const MAX_FORMAT: usize = 120;

#[derive(Clone, Debug, Deserialize)]
pub struct FormatDef {
    #[serde(default)]
    pub auth_header: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub probe_method: Option<String>,
    #[serde(default)]
    pub probe_path: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SettingProp {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub minimum: Option<f64>,
    #[serde(default)]
    pub maximum: Option<f64>,
    #[serde(rename = "minLength", default)]
    pub min_length: Option<usize>,
    #[serde(rename = "maxLength", default)]
    pub max_length: Option<usize>,
    #[serde(rename = "enum", default)]
    pub allowed_values: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SettingsSchema {
    #[serde(default = "default_true")]
    pub additional_properties: bool,
    #[serde(default)]
    pub properties: BTreeMap<String, SettingProp>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
pub struct SlotSync {
    pub owner: String,
    pub slot: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ServiceSpec {
    pub key: String,
    pub formats: Vec<String>,
    #[serde(default)]
    pub required_fields: Vec<String>,
    #[serde(default)]
    pub optional_fields: Vec<String>,
    #[serde(default)]
    pub required_any_of: Vec<String>,
    #[serde(default)]
    pub closed_field_values: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_model_format: Option<String>,
    #[serde(default)]
    pub settings_schema: SettingsSchema,
    #[serde(default)]
    pub slot_sync: Option<SlotSync>,
    #[serde(default)]
    pub strata_standard_dependency: bool,
}

impl Default for SettingsSchema {
    fn default() -> Self {
        Self {
            additional_properties: true,
            properties: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Catalogue {
    pub services: Vec<ServiceSpec>,
    #[serde(default)]
    pub format_definitions: BTreeMap<String, FormatDef>,
}

static CATALOGUE: OnceLock<Catalogue> = OnceLock::new();

pub fn catalogue() -> &'static Catalogue {
    CATALOGUE.get_or_init(|| {
        serde_json::from_str(CATALOGUE_JSON).expect("embedded tenant-services catalogue parses")
    })
}

pub fn spec(service: &str) -> Option<&'static ServiceSpec> {
    catalogue().services.iter().find(|s| s.key == service)
}

pub(crate) fn format_def(format: &str) -> Option<&'static FormatDef> {
    catalogue().format_definitions.get(format)
}

/// The canonical keys in catalogue order.
pub fn service_keys() -> impl Iterator<Item = &'static str> {
    catalogue().services.iter().map(|s| s.key.as_str())
}

/// The typed `unconfigured` refusal for a model service with no tenant row.
pub fn unconfigured(service: &str) -> ApiError {
    ApiError::Unavailable(
        "unconfigured",
        format!("{service} is not configured for this tenant; register it on Services."),
        None,
    )
}

// ---- errors ---------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FieldError {
    pub field: String,
    pub code: &'static str,
    pub detail: String,
}

#[derive(Debug)]
pub struct ServiceError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub fields: Vec<FieldError>,
    /// `Retry-After` seconds preserved from an [`ApiError::Unavailable`].
    pub retry_after: Option<u64>,
}

pub type ServiceResult<T> = Result<T, ServiceError>;

impl ServiceError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            fields: Vec::new(),
            retry_after: None,
        }
    }

    /// A wrong method under `/api/services*`: RFC 9457 problem with the `Allow` header the router adds.
    pub fn method_not_allowed() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Method Not Allowed",
        )
    }

    /// An unmatched path under `/api/services*`.
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "Route not found.")
    }

    pub fn unprocessable(
        code: &'static str,
        message: impl Into<String>,
        field: Option<(&str, &'static str, String)>,
    ) -> Self {
        let mut e = Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message);
        if let Some((field, code, detail)) = field {
            e.fields.push(FieldError {
                field: field.to_string(),
                code,
                detail,
            });
        }
        e
    }

    pub fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "this needs the tenant_admin role",
        )
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong on our side.",
        )
    }

    pub fn with_field(
        mut self,
        field: &str,
        code: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        self.fields.push(FieldError {
            field: field.to_string(),
            code,
            detail: detail.into(),
        });
        self
    }
}

impl From<ApiError> for ServiceError {
    fn from(e: ApiError) -> Self {
        let (status, code) = e.status_and_code();
        let retry_after = e.retry_after_s();
        let message = match &e {
            ApiError::Internal(_) => "Something went wrong on our side.".to_string(),
            other => other.to_string(),
        };
        let mut out = Self::new(status, code, message);
        out.retry_after = retry_after;
        out
    }
}

impl From<sqlx::Error> for ServiceError {
    fn from(e: sqlx::Error) -> Self {
        ServiceError::from(ApiError::from(e))
    }
}

impl IntoResponse for ServiceError {
    fn into_response(self) -> Response {
        if self.status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(code = self.code, "service endpoint internal error");
        }
        // RFC 9457 problem details: `type` carries the contract code, `detail` the human message,
        // `errors` the field-level codes, `instance` the request path and `request_id` the request id
        // (contract `ServiceError`).
        let mut obj = Map::new();
        obj.insert("type".into(), json!(self.code));
        obj.insert(
            "title".into(),
            json!(self.status.canonical_reason().unwrap_or("Error")),
        );
        obj.insert("status".into(), json!(self.status.as_u16()));
        obj.insert("detail".into(), json!(self.message));
        obj.insert(
            "instance".into(),
            json!(crate::observability::request_path()),
        );
        obj.insert(
            "request_id".into(),
            json!(crate::observability::request_id()),
        );
        if !self.fields.is_empty() {
            let errors: Vec<Value> = self
                .fields
                .iter()
                .map(|f| json!({"field": f.field, "code": f.code, "detail": f.detail}))
                .collect();
            obj.insert("errors".into(), Value::Array(errors));
        }
        let mut resp = (self.status, Json(Value::Object(obj))).into_response();
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/problem+json"),
        );
        if let Some(s) = self.retry_after {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(s),
            );
        }
        resp
    }
}

// ---- storage -------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct EndpointRow {
    pub id: Uuid,
    pub service: String,
    pub provider: Option<String>,
    pub api_format: Option<String>,
    pub destination_url: Option<String>,
    pub model: Option<String>,
    pub token_sealed: Option<String>,
    pub token_fpr: Option<String>,
    pub token_aad: Option<String>,
    pub settings: Value,
    pub updated_at: DateTime<Utc>,
    pub updated_by: String,
    /// Monotonic per-row working version (0302); historical provider_slot.version for backfilled slots.
    pub version: i32,
}

macro_rules! columns {
    () => {
        "id, service, provider, api_format, destination_url, model, token_sealed, token_fpr, \
         token_aad, settings, updated_at, updated_by, version"
    };
}

pub async fn row(
    c: &mut PgConnection,
    tenant: Uuid,
    service: &str,
) -> ApiResult<Option<EndpointRow>> {
    const SQL: &str = concat!(
        "SELECT ",
        columns!(),
        " FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = $2"
    );
    Ok(sqlx::query_as(SQL)
        .bind(tenant)
        .bind(service)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn row_for_update(
    c: &mut PgConnection,
    tenant: Uuid,
    service: &str,
) -> ApiResult<Option<EndpointRow>> {
    const SQL: &str = concat!(
        "SELECT ",
        columns!(),
        " FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = $2 FOR UPDATE"
    );
    Ok(sqlx::query_as(SQL)
        .bind(tenant)
        .bind(service)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn rows(c: &mut PgConnection, tenant: Uuid) -> ApiResult<Vec<EndpointRow>> {
    const SQL: &str = concat!(
        "SELECT ",
        columns!(),
        " FROM tenant_service_endpoint WHERE tenant_id = $1"
    );
    Ok(sqlx::query_as(SQL).bind(tenant).fetch_all(&mut *c).await?)
}

/// The plaintext of a stored token opened with its exact `token_aad` scope (or the service-token fallback).
pub fn open_stored_token(
    keyring: Option<&Keyring>,
    tenant: Uuid,
    id: Uuid,
    sealed: &str,
    token_aad: Option<&str>,
) -> ApiResult<secret::SecretText> {
    let fallback = secret::aad(tenant, SecretKind::ServiceToken, id);
    let aad = token_aad.unwrap_or(&fallback);
    secret::open_aad(keyring, aad, sealed)
}

/// A row's sealed token as `SecretText`; `None` when none is stored.
pub fn open_token_text(
    keyring: Option<&Keyring>,
    tenant: Uuid,
    row: &EndpointRow,
) -> ApiResult<Option<secret::SecretText>> {
    let Some(sealed) = row.token_sealed.as_deref() else {
        return Ok(None);
    };
    open_stored_token(keyring, tenant, row.id, sealed, row.token_aad.as_deref()).map(Some)
}

/// The plaintext of a row's sealed token; `None` when none is stored.
pub fn open_token(
    keyring: Option<&Keyring>,
    tenant: Uuid,
    row: &EndpointRow,
) -> ApiResult<Option<String>> {
    Ok(open_token_text(keyring, tenant, row)?.map(|t| t.expose().to_string()))
}

/// A tenant's strata override row, when it has one.
#[derive(Clone, Debug)]
pub struct StrataOverride {
    pub destination_url: Option<String>,
    pub token: Option<String>,
}

pub async fn strata_override(
    c: &mut PgConnection,
    st: &AppState,
    tenant: Uuid,
    service: &str,
) -> ApiResult<Option<StrataOverride>> {
    let Some(row) = row(&mut *c, tenant, service).await? else {
        return Ok(None);
    };
    if row.destination_url.is_none() && row.token_sealed.is_none() {
        return Ok(None);
    }
    let token = open_token(st.provider_keyring.as_deref(), tenant, &row)?;
    Ok(Some(StrataOverride {
        destination_url: row.destination_url,
        token,
    }))
}

/// A resolved model-service registration for the runtime.
#[derive(Clone, Debug)]
pub struct ResolvedEndpoint {
    pub id: Uuid,
    pub service: String,
    pub provider: Option<String>,
    pub api_format: String,
    pub destination_url: String,
    pub model: String,
    pub token: Option<String>,
    pub settings: Value,
}

pub async fn resolve_endpoint(
    c: &mut PgConnection,
    keyring: Option<&Keyring>,
    tenant: Uuid,
    service: &str,
) -> ApiResult<ResolvedEndpoint> {
    resolve_endpoint_with(c, keyring, tenant, service, |_, _| false).await
}

/// [`resolve_endpoint`] where `token_from_router(destination, api_format)` says the token is not stored on the
/// row because the caller mints it per tenant (the estate inference-router lane, issue #276): a token-less row
/// there resolves. Every other row keeps the `token_required` refusal.
pub async fn resolve_endpoint_with(
    c: &mut PgConnection,
    keyring: Option<&Keyring>,
    tenant: Uuid,
    service: &str,
    token_from_router: impl Fn(&str, &str) -> bool,
) -> ApiResult<ResolvedEndpoint> {
    let Some(row) = row(&mut *c, tenant, service).await? else {
        return Err(unconfigured(service));
    };
    let Some(destination_url) = row.destination_url.clone() else {
        return Err(unconfigured(service));
    };
    // `model` is required only when the catalogue lists it as a field of the service; model-less services
    // (`jeveration`, `docling`, `unlimited_svg`) resolve from their destination row without one.
    let model_required =
        spec(service).is_some_and(|s| s.required_fields.iter().any(|f| f == "model"));
    let model = match row.model.clone() {
        Some(m) => m,
        None if model_required => return Err(unconfigured(service)),
        None => String::new(),
    };
    let api_format = row
        .api_format
        .clone()
        .or_else(|| spec(service).and_then(|s| s.formats.first().cloned()))
        .ok_or_else(|| unconfigured(service))?;
    let token = open_token(keyring, tenant, &row)?;
    let requires_token =
        spec(service).is_some_and(|s| s.required_fields.iter().any(|f| f == "token"));
    if requires_token && token.is_none() && !token_from_router(&destination_url, &api_format) {
        return Err(ApiError::Unprocessable(
            "token_required",
            format!("{service} requires a token; enter it on Services."),
        ));
    }
    Ok(ResolvedEndpoint {
        id: row.id,
        service: service.to_string(),
        provider: row.provider,
        api_format,
        destination_url,
        model,
        token,
        settings: row.settings,
    })
}

/// The ServiceView JSON (never a token).
pub fn view_json(service: &str, row: Option<&EndpointRow>) -> Value {
    let source = if row.is_some() {
        "tenant"
    } else if spec(service).is_some_and(|s| s.strata_standard_dependency) {
        "standard_dependency"
    } else {
        "unconfigured"
    };
    let (destination_url, provider, api_format, model, token_present, settings) = match row {
        Some(r) => (
            r.destination_url.clone(),
            r.provider.clone(),
            r.api_format.clone(),
            r.model.clone(),
            r.token_sealed.is_some(),
            r.settings.clone(),
        ),
        None => (None, None, None, None, false, json!({})),
    };
    json!({
        "service": service,
        "source": source,
        "destination_url": destination_url,
        "provider": provider,
        "api_format": api_format,
        "model": model,
        "token_present": token_present,
        "settings": settings,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn probe_view(
    source: &str,
    service: &str,
    destination_url: Option<&str>,
    state: &str,
    http_status: Option<u16>,
    status_class: Option<&str>,
    latency_ms: Option<i64>,
    detail: Option<&str>,
) -> Value {
    json!({
        "service": service,
        "source": source,
        "destination_url": destination_url,
        "state": state,
        "http_status": http_status,
        "status_class": status_class,
        "latency_ms": latency_ms,
        "detail": detail,
    })
}

// ---- validation ----------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenChange {
    Keep,
    Clear,
    Replace(String),
}

#[derive(Clone, Debug)]
pub struct ValidatedWrite {
    pub service: String,
    pub destination_url: Option<String>,
    pub provider: Option<String>,
    pub api_format: String,
    pub model: Option<String>,
    pub settings: Value,
    pub token: TokenChange,
}

fn invalid_field(field: &str, detail: impl Into<String>) -> ServiceError {
    ServiceError::unprocessable(
        "invalid_field",
        format!("The field {field} is not valid."),
        Some((field, "invalid_field", detail.into())),
    )
}

/// Whether `field` is listed for `spec` in `required_fields` or `optional_fields`.
fn field_allowed(spec: &ServiceSpec, field: &str) -> bool {
    spec.required_fields.iter().any(|f| f == field)
        || spec.optional_fields.iter().any(|f| f == field)
}

fn missing_required(field: &str, detail: impl Into<String>) -> ServiceError {
    ServiceError::unprocessable(
        "missing_required_field",
        format!("The required field {field} is missing."),
        Some((field, "missing_required_field", detail.into())),
    )
}

fn read_optional_text(map: &Map<String, Value>, field: &str) -> ServiceResult<Option<String>> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Ok(None)
            } else {
                Ok(Some(t.to_string()))
            }
        }
        Some(_) => Err(invalid_field(field, "must be a string or null")),
    }
}

fn validate_settings(spec: &ServiceSpec, raw: Option<&Value>) -> ServiceResult<Value> {
    let Some(raw) = raw else {
        return Ok(json!({}));
    };
    if raw.is_null() {
        return Ok(json!({}));
    }
    let Value::Object(obj) = raw else {
        return Err(invalid_field("settings", "must be a JSON object"));
    };
    let schema = &spec.settings_schema;
    for (key, value) in obj {
        let field_name = format!("settings.{key}");
        let Some(prop) = schema.properties.get(key) else {
            if !schema.additional_properties {
                return Err(ServiceError::unprocessable(
                    "unknown_setting",
                    format!("Unknown setting {key}."),
                    Some((
                        field_name.as_str(),
                        "unknown_setting",
                        format!("{key} is not a setting of {}", spec.key),
                    )),
                ));
            }
            continue;
        };
        if let Some(allowed) = &prop.allowed_values
            && !allowed.contains(value)
        {
            return Err(ServiceError::unprocessable(
                "invalid_setting",
                format!("The setting {key} is not an allowed value."),
                Some((
                    field_name.as_str(),
                    "invalid_setting",
                    "value outside the closed set".into(),
                )),
            ));
        }
        let bad = |detail: String| {
            ServiceError::unprocessable(
                "invalid_setting",
                format!("The setting {key} is not valid."),
                Some((field_name.as_str(), "invalid_setting", detail)),
            )
        };
        match prop.kind.as_str() {
            "integer" => {
                let Some(n) = value.as_i64() else {
                    return Err(bad("must be an integer".into()));
                };
                if let Some(m) = prop.minimum
                    && (n as f64) < m
                {
                    return Err(bad(format!("must be at least {m}")));
                }
                if let Some(m) = prop.maximum
                    && (n as f64) > m
                {
                    return Err(bad(format!("must be at most {m}")));
                }
            }
            "number" => {
                let Some(n) = value.as_f64() else {
                    return Err(bad("must be a number".into()));
                };
                if let Some(m) = prop.minimum
                    && n < m
                {
                    return Err(bad(format!("must be at least {m}")));
                }
                if let Some(m) = prop.maximum
                    && n > m
                {
                    return Err(bad(format!("must be at most {m}")));
                }
            }
            "string" => {
                let Some(s) = value.as_str() else {
                    return Err(bad("must be a string".into()));
                };
                let len = s.chars().count();
                if let Some(m) = prop.min_length
                    && len < m
                {
                    return Err(bad(format!("must be at least {m} characters")));
                }
                if let Some(m) = prop.max_length
                    && len > m
                {
                    return Err(bad(format!("must be at most {m} characters")));
                }
            }
            "boolean" => {
                if !value.is_boolean() {
                    return Err(bad("must be a boolean".into()));
                }
            }
            other => {
                return Err(bad(format!("unsupported setting type {other}")));
            }
        }
    }
    Ok(Value::Object((*obj).clone()))
}

/// Validate a write body against the catalogue. `existing` supplies the token and optional strata
/// destination preservation semantics.
pub fn validate_write(
    service: &str,
    existing: Option<&EndpointRow>,
    body: &Value,
) -> ServiceResult<ValidatedWrite> {
    let Some(spec) = spec(service) else {
        return Err(ServiceError::unprocessable(
            "unknown_service",
            format!("{service} is not a canonical service."),
            Some((
                "service",
                "unknown_service",
                format!("{service} is not canonical"),
            )),
        ));
    };
    let Value::Object(map) = body else {
        return Err(invalid_field("body", "must be a JSON object"));
    };
    const ALLOWED: [&str; 7] = [
        "destination_url",
        "provider",
        "api_format",
        "model",
        "token",
        "clear_token",
        "settings",
    ];
    for key in map.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(invalid_field(key, "unknown field"));
        }
    }
    let clear_token = match map.get("clear_token") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid_field("clear_token", "must be a boolean")),
    };
    let token_raw = match map.get("token") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid_field("token", "must be a string or null")),
    };
    let supplied_token = token_raw
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    if clear_token && supplied_token.is_some() {
        return Err(ServiceError::unprocessable(
            "clear_token_conflict",
            "clear_token cannot be combined with a non-blank token.",
            Some((
                "token",
                "clear_token_conflict",
                "both clear_token and a token were supplied".into(),
            )),
        ));
    }
    if let Some(t) = &supplied_token
        && t.chars().count() > MAX_SECRET
    {
        return Err(invalid_field("token", "token is too long"));
    }

    let destination = read_optional_text(map, "destination_url")?;
    let provider = read_optional_text(map, "provider")?;
    let api_format = read_optional_text(map, "api_format")?;
    let model = read_optional_text(map, "model")?;

    for (field, present) in [
        ("destination_url", destination.is_some()),
        ("provider", provider.is_some()),
        ("model", model.is_some()),
        ("token", supplied_token.is_some()),
    ] {
        if present && !field_allowed(spec, field) {
            return Err(invalid_field(
                field,
                format!("{field} is not a field of {service}"),
            ));
        }
    }

    // Required fields (token has its own write-only semantics below).
    for req in &spec.required_fields {
        match req.as_str() {
            "destination_url" if destination.is_none() => {
                return Err(missing_required(
                    "destination_url",
                    "destination_url is required",
                ));
            }
            "provider" if provider.is_none() => {
                return Err(missing_required("provider", "provider is required"));
            }
            "api_format" if api_format.is_none() => {
                return Err(missing_required("api_format", "api_format is required"));
            }
            "model" if model.is_none() => {
                let defaulted = service == "decision_model"
                    && spec.default_model.is_some()
                    && api_format.as_deref() == spec.default_model_format.as_deref();
                if !defaulted {
                    return Err(missing_required("model", "model is required"));
                }
            }
            _ => {}
        }
    }
    if !spec.required_any_of.is_empty() {
        let mut any = false;
        for f in &spec.required_any_of {
            let provided = match f.as_str() {
                "destination_url" => destination.is_some(),
                "token" => supplied_token.is_some(),
                "provider" => provider.is_some(),
                "api_format" => api_format.is_some(),
                "model" => model.is_some(),
                _ => false,
            };
            if provided {
                any = true;
            }
        }
        if !any {
            let field = spec
                .required_any_of
                .first()
                .map(String::as_str)
                .unwrap_or("destination_url");
            return Err(missing_required(
                field,
                format!("one of {} is required", spec.required_any_of.join(", ")),
            ));
        }
    }

    // api_format: validate when supplied; otherwise default to the sole format (or the decision default).
    let api_format = match api_format {
        Some(f) => {
            if f.chars().count() > MAX_FORMAT {
                return Err(invalid_field("api_format", "api_format is too long"));
            }
            if !spec.formats.iter().any(|x| x == &f) {
                return Err(ServiceError::unprocessable(
                    "invalid_format",
                    format!("{f} is not a format of {service}."),
                    Some((
                        "api_format",
                        "invalid_format",
                        format!("allowed: {}", spec.formats.join(", ")),
                    )),
                ));
            }
            f
        }
        None => {
            if spec.formats.len() == 1 {
                spec.formats[0].clone()
            } else if let Some(f) = &spec.default_model_format {
                f.clone()
            } else if !spec.required_fields.iter().any(|f| f == "api_format") {
                spec.formats.first().cloned().unwrap_or_default()
            } else {
                return Err(missing_required("api_format", "api_format is required"));
            }
        }
    };

    // Closed field values (e.g. video_gen provider dialect).
    if let Some(p) = &provider {
        if p.chars().count() > MAX_PROVIDER {
            return Err(invalid_field("provider", "provider is too long"));
        }
        if let Some(allowed) = spec.closed_field_values.get("provider")
            && !allowed.iter().any(|a| a == p)
        {
            return Err(invalid_field(
                "provider",
                format!("allowed: {}", allowed.join(", ")),
            ));
        }
    }

    let model = match model {
        Some(m) => {
            if m.chars().count() > MAX_MODEL {
                return Err(invalid_field("model", "model is too long"));
            }
            Some(m)
        }
        None if service == "decision_model" && api_format == "systemone_jev" => Some(
            spec.default_model
                .clone()
                .unwrap_or_else(|| "jev-latest".to_string()),
        ),
        None => None,
    };

    let destination = match destination {
        Some(u) => {
            if u.chars().count() > MAX_URL {
                return Err(invalid_field(
                    "destination_url",
                    "destination_url is too long",
                ));
            }
            if let Err(refusal) = policy::check_destination_url(&u) {
                return Err(ServiceError::unprocessable(
                    "destination_not_allowed",
                    "The destination URL is not allowed by the destination policy.",
                    Some((
                        "destination_url",
                        "destination_not_allowed",
                        refusal.code().to_string(),
                    )),
                ));
            }
            Some(u)
        }
        None => {
            // strata overrides are optional base/token pairs; a token-only PUT (a token
            // with no destination_url) uses the deployment URL, so the stored tenant
            // destination is cleared. Every other service required one above.
            if spec.strata_standard_dependency {
                if supplied_token.is_some() {
                    None
                } else {
                    existing.and_then(|r| r.destination_url.clone())
                }
            } else {
                None
            }
        }
    };

    let settings = validate_settings(spec, map.get("settings"))?;

    // Token semantics: blank/omitted preserves, clear deletes, a value replaces.
    let existing_token = existing.is_some_and(|r| r.token_sealed.is_some());
    let token = if clear_token {
        TokenChange::Clear
    } else if let Some(t) = supplied_token {
        TokenChange::Replace(t)
    } else {
        TokenChange::Keep
    };
    let requires_token = spec.required_fields.iter().any(|f| f == "token");
    let final_present = match &token {
        TokenChange::Keep => existing_token,
        TokenChange::Clear => false,
        TokenChange::Replace(_) => true,
    };
    if requires_token && !final_present && !(clear_token && existing_token) {
        return Err(ServiceError::unprocessable(
            "token_required",
            format!("{service} requires a token."),
            Some((
                "token",
                "token_required",
                "a non-blank token is required".into(),
            )),
        ));
    }

    Ok(ValidatedWrite {
        service: service.to_string(),
        destination_url: destination,
        provider,
        api_format,
        model,
        settings,
        token,
    })
}

/// Save a validated registration (insert or full update) and, for services with a slot sync target,
/// mirror it into the tenant's strata slot row. Returns the stored row.
#[allow(clippy::too_many_arguments)]
pub async fn save_endpoint(
    c: &mut PgConnection,
    keyring: Option<&Keyring>,
    tenant: Uuid,
    existing: Option<&EndpointRow>,
    write: &ValidatedWrite,
    by: &str,
    existing_block: Option<&'static str>,
    row_block: Option<&'static str>,
) -> ApiResult<EndpointRow> {
    let id = existing.map_or_else(Uuid::now_v7, |r| r.id);
    let (token_sealed, token_fpr, token_aad) = match &write.token {
        TokenChange::Keep => existing
            .map(|r| {
                (
                    r.token_sealed.clone(),
                    r.token_fpr.clone(),
                    r.token_aad.clone(),
                )
            })
            .unwrap_or((None, None, None)),
        TokenChange::Clear => (None, None, None),
        TokenChange::Replace(plain) => {
            let sealed = secret::seal(keyring, tenant, SecretKind::ServiceToken, id, plain)?;
            let aad = secret::aad(tenant, SecretKind::ServiceToken, id);
            (Some(sealed.sealed), Some(sealed.fingerprint), Some(aad))
        }
    };
    const SQL: &str = concat!(
        "INSERT INTO tenant_service_endpoint \
            (tenant_id, service, id, provider, api_format, destination_url, model, \
             token_sealed, token_fpr, token_aad, settings, updated_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
         ON CONFLICT (tenant_id, service) DO UPDATE \
            SET provider = EXCLUDED.provider, api_format = EXCLUDED.api_format, \
                destination_url = EXCLUDED.destination_url, model = EXCLUDED.model, \
                token_sealed = EXCLUDED.token_sealed, token_fpr = EXCLUDED.token_fpr, \
                token_aad = EXCLUDED.token_aad, settings = EXCLUDED.settings, \
                updated_at = clock_timestamp(), updated_by = EXCLUDED.updated_by, \
                version = tenant_service_endpoint.version + 1 \
         RETURNING ",
        columns!()
    );
    let row: EndpointRow = sqlx::query_as(SQL)
        .bind(tenant)
        .bind(&write.service)
        .bind(id)
        .bind(&write.provider)
        .bind(&write.api_format)
        .bind(&write.destination_url)
        .bind(&write.model)
        .bind(&token_sealed)
        .bind(&token_fpr)
        .bind(&token_aad)
        .bind(&write.settings)
        .bind(by)
        .fetch_one(&mut *c)
        .await?;
    let token_replaced = matches!(write.token, TokenChange::Replace(_));
    let slot = slot_for_service(&row.service);
    let row_blocked = row_block.filter(|_| slot.is_some());
    let existing_blocked = existing.filter(|_| slot.is_some()).and(existing_block);
    let had_public_destination =
        existing.is_some_and(|r| r.destination_url.is_some()) && existing_blocked.is_none();
    sync_slot(
        c,
        tenant,
        &row,
        token_replaced,
        had_public_destination,
        row_blocked,
    )
    .await?;
    if let Some(slot) = slot {
        let from = existing
            .filter(|_| existing_blocked.is_none())
            .and_then(|r| r.model.as_deref());
        let to = if row_blocked.is_none() {
            row.model.as_deref()
        } else {
            None
        };
        crate::knowledge::model_changes::on_slot_saved(c, tenant, slot, from, to, by).await?;
    }
    Ok(row)
}

/// Delete a service registration. Returns whether a row existed.
pub async fn delete_endpoint(
    c: &mut PgConnection,
    tenant: Uuid,
    service: &str,
    by: &str,
    existing_block: Option<&'static str>,
) -> ApiResult<bool> {
    let existing = row(&mut *c, tenant, service).await?;
    let r =
        sqlx::query("DELETE FROM tenant_service_endpoint WHERE tenant_id = $1 AND service = $2")
            .bind(tenant)
            .bind(service)
            .execute(&mut *c)
            .await?;
    if r.rows_affected() > 0 {
        // The removal is decided by the baseline/outbox check (same as `sync_slot`), never by a
        // destination skip reason: a row pushed before its host stopped resolving still holds a
        // strata registration that must be cleared.
        let slot = slot_for_service(service);
        if slot.is_some() {
            sync_slot_removed(c, tenant, service).await?;
        }
        if let Some(slot) = slot {
            let from = existing
                .as_ref()
                .filter(|_| existing_block.is_none())
                .and_then(|r| r.model.as_deref());
            crate::knowledge::model_changes::on_slot_saved(c, tenant, slot, from, None, by).await?;
        }
    }
    Ok(r.rows_affected() > 0)
}

fn slot_for_service(service: &str) -> Option<crate::providers::kinds::Slot> {
    crate::providers::kinds::Slot::for_service(service)
}

fn slot_kind(service: &str, api_format: Option<&str>) -> &'static str {
    match (service, api_format) {
        ("reranker", _) => "cohere",
        ("ocr", _) => "mistral_ocr",
        _ => "openai_compatible",
    }
}

/// The estate's own GPU gateway. strata accepts exactly this host over https (its `trusted_provider_hosts`),
/// although it resolves to a tailnet address inside the cluster.
const PLATFORM_GATEWAY_HOST: &str = "api.nonagentic.ai";

/// Whether `url` is an ordinary provider at the estate gateway: https, exactly [`PLATFORM_GATEWAY_HOST`], the
/// default port and no userinfo. A trailing root dot is another host name and does not match.
fn is_platform_gateway_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(PLATFORM_GATEWAY_HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

/// Why a slot service's destination must not be pushed to strata (`provider_host_not_allowed`): strata only
/// accepts a public host, plus the estate gateway ([`is_platform_gateway_url`]), whose tailnet address is
/// therefore never resolved here. Other internal destinations (the gateway host over http or on another port,
/// `*.internal`, `*.cluster.local`, private/tailnet IP literals) are skipped explicitly instead of failing the
/// outbox row and alerting operators.
/// A public-looking hostname is resolved with the destination-policy resolver and every answer must be public;
/// an empty or any non-public answer skips the row as `non_public_destination`. A DNS lookup failure is
/// transient and retryable: it is not a skip, so it never cancels a pending push or enqueues a removal.
pub async fn slot_sync_skip_reason(url: Option<&str>) -> Option<&'static str> {
    slot_sync_skip_reason_with(url, resolve_slot_host).await
}

/// The real slot-sync hostname resolver: the debug test mapping first, then the system resolver.
async fn resolve_slot_host(host: String, port: u16) -> Option<Vec<std::net::IpAddr>> {
    policy::run_test_host_resolution_probe(&host).await;
    match policy::test_host_resolution(&host) {
        Some(Some(ips)) => return Some(ips),
        Some(None) => return None,
        None => {}
    }
    policy::lookup_host_addrs(&host, port, SLOT_SYNC_RESOLVE_TIMEOUT).await
}

/// [`slot_sync_skip_reason`] with the hostname resolver injected (offline unit tests).
async fn slot_sync_skip_reason_with<F, Fut>(url: Option<&str>, resolve: F) -> Option<&'static str>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<std::net::IpAddr>>>,
{
    let raw = url?.trim();
    let parsed = Url::parse(raw).ok()?;
    if is_platform_gateway_url(&parsed) {
        return None;
    }
    let raw_host = crate::netguard::bare_host(&parsed);
    let host = raw_host.trim_end_matches('.');
    if host == PLATFORM_GATEWAY_HOST {
        return Some("platform_internal_destination");
    }
    if host == "internal"
        || host.ends_with(".internal")
        || host.ends_with(".cluster.local")
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
    {
        return Some("internal_destination");
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return if crate::netguard::is_public(ip) {
            None
        } else {
            Some("non_public_destination")
        };
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    match resolve(host.to_ascii_lowercase(), port).await {
        // A failed DNS lookup is transient: retry on the next save instead of treating the slot as
        // permanently skipped (which would cancel a pending push and queue a removal).
        None => None,
        Some(addrs)
            if addrs.is_empty() || addrs.iter().any(|ip| !crate::netguard::is_public(*ip)) =>
        {
            Some("non_public_destination")
        }
        Some(_) => None,
    }
}

/// Why a slot service registration must not be pushed to strata: its destination is skipped by
/// [`slot_sync_skip_reason`], or it is a chat registration whose format strata's OpenAI chat dialect
/// cannot speak (only `openai_chat` is compatible).
pub async fn slot_sync_block_reason(
    service: &str,
    api_format: Option<&str>,
    destination_url: Option<&str>,
) -> Option<&'static str> {
    slot_sync_block_reason_with(service, api_format, destination_url, resolve_slot_host).await
}

async fn slot_sync_block_reason_with<F, Fut>(
    service: &str,
    api_format: Option<&str>,
    destination_url: Option<&str>,
    resolve: F,
) -> Option<&'static str>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<std::net::IpAddr>>>,
{
    if let Some(reason) = slot_sync_skip_reason_with(destination_url, resolve).await {
        return Some(reason);
    }
    if slot_for_service(service) == Some(crate::providers::kinds::Slot::Chat)
        && api_format != Some("openai_chat")
    {
        return Some("unsupported_chat_format");
    }
    None
}

/// [`slot_sync_block_reason`] for a stored endpoint row.
pub async fn row_slot_sync_block_reason(row: &EndpointRow) -> Option<&'static str> {
    slot_sync_block_reason(
        &row.service,
        row.api_format.as_deref(),
        row.destination_url.as_deref(),
    )
    .await
}

/// Slot-sync block reasons per canonical service key, computed with NO database connection or
/// transaction held. Callers read the tenant's rows in a short scoped query, release it, call this,
/// and pass the map down to the pure evaluation helpers.
pub type SlotBlocks = std::collections::HashMap<String, Option<&'static str>>;

/// Compute the slot-sync block reason of every slot service row of `rows` (DNS resolution runs with
/// no database connection or transaction held).
pub async fn slot_blocks_for_rows(rows: &[EndpointRow]) -> SlotBlocks {
    let mut blocks = SlotBlocks::new();
    for row in rows {
        if slot_for_service(&row.service).is_some() {
            blocks.insert(row.service.clone(), row_slot_sync_block_reason(row).await);
        }
    }
    blocks
}

/// Load a tenant's service rows in a short scoped transaction, release it, then compute the slot-sync
/// block reasons outside any DB connection/transaction. Callers needing the rows too should use
/// [`slot_blocks_for_rows`] after releasing their own read transaction.
pub async fn load_slot_blocks(db: &sqlx::PgPool, tenant: Uuid) -> ApiResult<SlotBlocks> {
    let rows = {
        let mut tx = crate::tenancy::begin_scoped(db, tenant).await?;
        let r = rows(&mut tx, tenant).await?;
        tx.commit().await?;
        r
    };
    Ok(slot_blocks_for_rows(&rows).await)
}

/// A runtime destination refusal: typed 422 `destination_not_allowed` with the policy reason code in
/// the detail (never the raw reason code as the top-level type).
pub fn destination_refusal_error(code: &'static str) -> ApiError {
    ApiError::Unprocessable(
        "destination_not_allowed",
        format!("the destination is not allowed by the destination policy: {code}"),
    )
}

/// A runtime host that did not resolve: 503 `unavailable` with `unresolved_host` in the detail.
pub fn unresolved_destination_error() -> ApiError {
    ApiError::Unavailable(
        "unavailable",
        "the destination host did not resolve (unresolved_host)".into(),
        None,
    )
}

/// Mirror a saved slot service into a `connections_put` outbox row for strata. The sealed token stays on
/// `tenant_service_endpoint`; a newly supplied token sets `key_ref` to that row id, while an unchanged token omits
/// `api_key` so strata keeps the stored key for the same base URL (contract `slot_sync.omit_secret`).
async fn sync_slot(
    c: &mut PgConnection,
    tenant: Uuid,
    row: &EndpointRow,
    token_replaced: bool,
    had_public_destination: bool,
    block_reason: Option<&'static str>,
) -> ApiResult<()> {
    use crate::providers::slots::SlotDesign;
    let Some(slot) = slot_for_service(&row.service) else {
        return Ok(());
    };
    if let Some(reason) = block_reason {
        let host = row
            .destination_url
            .as_deref()
            .map(crate::providers::slots::host_of)
            .unwrap_or_else(|| "the provider".into());
        let target = crate::providers::slots::target_of(slot);
        // Whether strata can hold an older public registration for this slot (a prior public save, an unsent or
        // failed push, or a pushed/observed baseline): it must be removed so strata falls back to its default.
        let removal_needed: bool = slot_removal_needed(c, tenant, slot).await?;
        // Superseded pending/failed/dead pushes of this slot alone are cancelled: they carry an old public URL
        // and the skipped destination is not an operator alert. Rows that also carry another slot are left for
        // that slot's next save; the removal push below preserves their other-slot entries.
        sqlx::query(
            "UPDATE provision_outbox SET status = 'cancelled', completed_at = now(), updated_at = now() \
              WHERE tenant_id = $1 AND target = $2 AND op = 'connections_put' \
                AND status IN ('pending', 'failed', 'dead') \
                AND EXISTS (SELECT 1 FROM jsonb_array_elements(payload->'slots') e \
                             WHERE e->>'slot' = $3) \
                AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(payload->'slots') e \
                                 WHERE e->>'slot' <> $3)",
        )
        .bind(tenant)
        .bind(target.as_str())
        .bind(slot.as_str())
        .execute(&mut *c)
        .await?;
        if had_public_destination || removal_needed {
            // A configured=false entry removes the tenant registration (strata falls back to its default); the
            // removed public URL is never sent, and the skipped internal URL is never queued.
            crate::providers::slots::enqueue_push(c, tenant, slot, None, 0, None).await?;
        }
        tracing::info!(
            service = %row.service,
            host = %host,
            reason,
            "slot_sync_skipped"
        );
        return Ok(());
    }
    let design = SlotDesign {
        kind: slot_kind(&row.service, row.api_format.as_deref()).to_string(),
        base_url: row.destination_url.clone(),
        model: row.model.clone().unwrap_or_default(),
        dims: slot.dims_for(&row.settings),
        secret_id: if token_replaced && row.token_sealed.is_some() {
            Some(row.id)
        } else {
            None
        },
        key_kept: false,
        fingerprint: row.token_fpr.clone(),
        default: false,
    };
    if token_replaced && row.token_sealed.is_some() {
        crate::providers::slots::enqueue_push(c, tenant, slot, Some(&design), row.version, None)
            .await?;
    } else if row.token_sealed.is_some() {
        crate::providers::slots::enqueue_push_omitting_key(
            c,
            tenant,
            slot,
            Some(&design),
            row.version,
            None,
        )
        .await?;
    } else {
        crate::providers::slots::enqueue_push_cleared(
            c,
            tenant,
            slot,
            Some(&design),
            row.version,
            None,
        )
        .await?;
    }
    Ok(())
}

/// Queue the push of every estate-gateway registration that was saved while slot sync still skipped that host:
/// such a save queued nothing, so nothing else ever sends it. A save queues a push naming the row's URL and version,
/// so a row whose push was already queued is left alone and a later pass queues nothing twice (a failed or dead push
/// keeps its own retry). The registration's stored token goes with it, and the working-model change
/// the skipped save did not record is recorded now. `rows` and `blocks` are read and resolved outside `c`'s
/// transaction; each row is locked and re-checked here. Returns how many were queued.
pub async fn queue_unsent_gateway_rows(
    c: &mut PgConnection,
    tenant: Uuid,
    rows: &[EndpointRow],
    blocks: &SlotBlocks,
) -> ApiResult<usize> {
    let mut queued = 0;
    for seen in rows {
        let Some(slot) = slot_for_service(&seen.service) else {
            continue;
        };
        let at_gateway = seen
            .destination_url
            .as_deref()
            .and_then(|u| Url::parse(u.trim()).ok())
            .is_some_and(|u| is_platform_gateway_url(&u));
        if !at_gateway
            || seen.model.is_none()
            || seen.token_sealed.is_none()
            || blocks.get(&seen.service).copied().flatten().is_some()
        {
            continue;
        }
        let Some(row) = row_for_update(&mut *c, tenant, &seen.service).await? else {
            continue;
        };
        if row.version != seen.version {
            // A save landed since `rows` was read; it queued its own push.
            continue;
        }
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                 SELECT 1 FROM provision_outbox o, jsonb_array_elements(o.payload->'slots') e \
                  WHERE o.tenant_id = $1 AND o.target = $2 AND o.op = 'connections_put' \
                    AND e->>'slot' = $3 AND e->>'base_url' = $4 \
                    AND e->>'version' = $5::integer::text)",
        )
        .bind(tenant)
        .bind(crate::providers::slots::target_of(slot).as_str())
        .bind(slot.as_str())
        .bind(
            row.destination_url
                .as_deref()
                .map(crate::providers::slots::canonical_base_url),
        )
        .bind(row.version)
        .fetch_one(&mut *c)
        .await?;
        if known {
            continue;
        }
        sync_slot(&mut *c, tenant, &row, true, false, None).await?;
        crate::knowledge::model_changes::on_slot_saved(
            &mut *c,
            tenant,
            slot,
            None,
            row.model.as_deref(),
            crate::providers::slots::PUBLISHER,
        )
        .await?;
        tracing::info!(%tenant, service = %row.service, "slot_sync_gateway_row_queued");
        queued += 1;
    }
    Ok(queued)
}

/// Whether strata can hold an older public registration for `slot` (a prior public save, an unsent or
/// failed push, or a pushed/observed baseline): it must be removed so strata falls back to its default.
async fn slot_removal_needed(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: crate::providers::kinds::Slot,
) -> ApiResult<bool> {
    let target = crate::providers::slots::target_of(slot);
    Ok(sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM provision_outbox \
              WHERE tenant_id = $1 AND target = $2 AND op = 'connections_put' \
                AND status IN ('pending', 'failed', 'dead') \
                AND EXISTS (SELECT 1 FROM jsonb_array_elements(payload->'slots') e \
                             WHERE e->>'slot' = $3) \
         ) OR EXISTS ( \
             SELECT 1 FROM tenant_service_slot_state \
              WHERE tenant_id = $1 AND slot = $3 \
                AND (pushed_fpr <> 'none' OR observed ->> 'source' = 'tenant'))",
    )
    .bind(tenant)
    .bind(target.as_str())
    .bind(slot.as_str())
    .fetch_one(&mut *c)
    .await?)
}

/// Queue the removal of a slot registration whose tenant service row was deleted, when a strata baseline or
/// unsent push exists.
async fn sync_slot_removed(c: &mut PgConnection, tenant: Uuid, service: &str) -> ApiResult<()> {
    let Some(slot) = slot_for_service(service) else {
        return Ok(());
    };
    if slot_removal_needed(c, tenant, slot).await? {
        crate::providers::slots::enqueue_push(c, tenant, slot, None, 0, None).await?;
    }
    Ok(())
}

// ---- probe ---------------------------------------------------------------------------------------------------------

/// The outcome of a probe request, before JSON shaping.
pub struct ProbeOutcome {
    pub state: &'static str,
    pub http_status: Option<u16>,
    pub status_class: Option<&'static str>,
    pub latency_ms: Option<i64>,
    pub detail: Option<String>,
}

impl ProbeOutcome {
    fn unconfigured() -> Self {
        Self::unconfigured_with_detail(None)
    }
    fn unconfigured_with_detail(detail: Option<String>) -> Self {
        Self {
            state: "unconfigured",
            http_status: None,
            status_class: None,
            latency_ms: None,
            detail,
        }
    }
    fn refused(reason: &str) -> Self {
        Self {
            state: "destination_not_allowed",
            http_status: None,
            status_class: None,
            latency_ms: None,
            detail: Some(reason.to_string()),
        }
    }
    fn unreachable() -> Self {
        Self {
            state: "unreachable",
            http_status: None,
            status_class: None,
            latency_ms: None,
            detail: None,
        }
    }
}

fn status_class(status: u16) -> &'static str {
    match status / 100 {
        2 => "2xx",
        3 => "3xx",
        4 => "4xx",
        5 => "5xx",
        _ => "other",
    }
}

/// Probe a concrete destination URL for `api_format`. Applies the destination policy, pins the
/// client, sends a GET with no redirects and the format's token header, and maps the answer to the
/// contract's probe states. Never returns or logs the token.
pub async fn probe(api_format: &str, destination_url: &str, token: Option<&str>) -> ProbeOutcome {
    probe_with_internal(api_format, destination_url, token, None).await
}

/// [`probe`] with the operator-configured in-cluster inference-router base
/// (`INTERNAL_INFERENCE_ROUTER_URL`). An estate `inference_router` destination is probed at the
/// internal endpoint's ORIGIN `/health` — the same endpoint the runtime calls — with no destination
/// policy call (the URL is operator config, not tenant input); the outcome names it only as
/// `internal_endpoint`, never the URL. Every other destination and format keeps the policy path.
pub async fn probe_with_internal(
    api_format: &str,
    destination_url: &str,
    token: Option<&str>,
    internal_router_url: Option<&str>,
) -> ProbeOutcome {
    if let Some(base) = crate::providers::llm::internal_router_base(
        destination_url,
        api_format,
        internal_router_url,
    ) {
        return probe_internal(&base, api_format, token).await;
    }
    let Some(url_string) = formats::probe_url(destination_url, api_format) else {
        // No probe path for the format is not a destination refusal: the format is not one this
        // contract can probe, so the probe makes no request and says which format it could not probe.
        return ProbeOutcome::unconfigured_with_detail(Some(format!(
            "no probe path for api_format {api_format:?}"
        )));
    };
    // Validate syntax/static rules before the async client build, and surface the specific reason.
    if let Err(r) = policy::check_destination_url(&url_string) {
        return ProbeOutcome::refused(r.code());
    }
    let started = Instant::now();
    let (client, url, _reason) = match policy::pinned_client(&url_string, PROBE_TIMEOUT).await {
        Ok((c, u, r)) => (c, u, r),
        Err(policy::Admission::Refused(reason)) => return ProbeOutcome::refused(reason),
        Err(policy::Admission::Unresolved) => {
            return ProbeOutcome {
                state: "unreachable",
                http_status: None,
                status_class: None,
                latency_ms: None,
                detail: Some("unresolved_host".into()),
            };
        }
        Err(policy::Admission::Unreachable) => return ProbeOutcome::unreachable(),
    };
    let req = formats::apply_auth(client.get(url), api_format, token);
    let sent =
        crate::observability::upstream_http("service_endpoint", "test".into(), req.send()).await;
    let ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let resp = match sent {
        Ok(r) => r,
        Err(_) => return ProbeOutcome::unreachable(),
    };
    let status = resp.status().as_u16();
    let class = status_class(status);
    let state = if (200..300).contains(&status) {
        "reachable"
    } else if status == 401 || status == 403 {
        "unauthorized"
    } else {
        "unexpected_status"
    };
    // A redirect is never followed; reqwest's redirect policy is none. Drain no body.
    let _ = policy::check_response_status(status);
    ProbeOutcome {
        state,
        http_status: Some(status),
        status_class: Some(class),
        latency_ms: Some(ms),
        detail: None,
    }
}

/// The internal-endpoint branch of [`probe_with_internal`]: the operator's in-cluster inference-router
/// client (no destination policy), the format's probe path at the origin, the format's token header,
/// and the same probe state mapping. The outcome's detail is `internal_endpoint`, never the URL.
async fn probe_internal(base: &str, api_format: &str, token: Option<&str>) -> ProbeOutcome {
    let Some(url_string) = formats::origin_probe_url(base, api_format) else {
        return ProbeOutcome::unconfigured_with_detail(Some(format!(
            "no probe path for api_format {api_format:?}"
        )));
    };
    let internal_unreachable = || ProbeOutcome {
        state: "unreachable",
        http_status: None,
        status_class: None,
        latency_ms: None,
        detail: Some("internal_endpoint".into()),
    };
    let Ok(client) = crate::providers::llm::internal_client(PROBE_TIMEOUT) else {
        return internal_unreachable();
    };
    let started = Instant::now();
    let req = formats::apply_auth(client.get(url_string), api_format, token);
    let sent =
        crate::observability::upstream_http("service_endpoint", "test".into(), req.send()).await;
    let ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let resp = match sent {
        Ok(r) => r,
        Err(_) => return internal_unreachable(),
    };
    let status = resp.status().as_u16();
    let class = status_class(status);
    let state = if (200..300).contains(&status) {
        "reachable"
    } else if status == 401 || status == 403 {
        "unauthorized"
    } else {
        "unexpected_status"
    };
    ProbeOutcome {
        state,
        http_status: Some(status),
        status_class: Some(class),
        latency_ms: Some(ms),
        detail: Some("internal_endpoint".into()),
    }
}

/// A quick readiness check that the pinned client can be built for a destination (used by runtime
/// adapters): returns the pinned client and the parsed URL. A policy refusal is the typed 422
/// `destination_not_allowed` with the reason code in the detail; an unresolvable host or an
/// unreachable destination is 503 `unavailable`.
pub async fn pinned_client(
    destination_url: &str,
    timeout: Duration,
) -> Result<(reqwest::Client, Url), ApiError> {
    match policy::pinned_client(destination_url, timeout).await {
        Ok((c, u, _)) => Ok((c, u)),
        Err(policy::Admission::Refused(code)) => Err(destination_refusal_error(code)),
        Err(policy::Admission::Unresolved) => Err(unresolved_destination_error()),
        Err(policy::Admission::Unreachable) => Err(ApiError::Unavailable(
            "unavailable",
            "the service destination could not be reached".into(),
            None,
        )),
    }
}

/// The deployment URL of a strata service (`STRATA_*_URL`), when configured.
fn strata_deployment_url(st: &AppState, service: &str) -> Option<String> {
    let raw = match service {
        "strata_rag" => st.cfg.strata.rag_url.as_deref(),
        "strata_ingest" => st.cfg.strata.ingest_url.as_deref(),
        _ => None,
    }?;
    Some(raw.trim_end_matches('/').to_string())
}

/// Standard-dependency probe for a strata service: deployment URL + the tenant's standard token
/// (static pair or minted bundle token). Returns `None` when the deployment has no URL.
pub async fn probe_standard_dependency(st: &AppState, tenant: Uuid, service: &str) -> ProbeOutcome {
    use crate::strata::Service;
    let svc = match service {
        "strata_rag" => Service::Rag,
        "strata_ingest" => Service::Ingest,
        _ => return ProbeOutcome::unconfigured(),
    };
    let Some(base) = strata_deployment_url(st, service) else {
        return ProbeOutcome::unconfigured();
    };
    if let Err(r) = policy::check_destination_url(&base) {
        return ProbeOutcome::refused(r.code());
    }
    let mut tx = match crate::tenancy::begin_scoped(&st.db, tenant).await {
        Ok(t) => t,
        Err(_) => return ProbeOutcome::unreachable(),
    };
    let binding = match crate::strata::bind_in(st, &mut tx, tenant, svc).await {
        Ok(b) => b,
        Err(_) => return ProbeOutcome::unreachable(),
    };
    drop(tx);
    let plane = match binding.into_plane(st).await {
        Ok(p) => p,
        Err(_) => return ProbeOutcome::unreachable(),
    };
    let base = plane.base_url().to_string();
    let token = plane.bearer().map(str::to_string);
    probe("native", &base, token.as_deref()).await
}

// ---- slot sync DTOs ------------------------------------------------------------------------------------------------

/// A small helper used by tests and validation: the canonical key hash for a registry document.
pub fn contract_sha256(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// Merge a test draft over a stored registration. Omitted draft fields keep the stored value; a
/// non-blank draft token wins without ever being persisted. Returns the effective probe fields.
pub struct TestDraft {
    pub strata_standard_dependency: bool,
    pub destination_url: Option<String>,
    pub api_format: String,
    pub token: Option<String>,
    pub source: &'static str,
}

/// Parse and merge a test body over `stored`. Validation errors are `ServiceError`s; probe policy
/// refusals are returned by [`probe`], not here. Applies the same field length limits as a write.
pub fn merge_test_draft(
    service: &str,
    stored: Option<&EndpointRow>,
    stored_token: Option<String>,
    body: &Value,
) -> ServiceResult<TestDraft> {
    let Some(spec) = spec(service) else {
        return Err(ServiceError::unprocessable(
            "unknown_service",
            format!("{service} is not a canonical service."),
            Some((
                "service",
                "unknown_service",
                format!("{service} is not canonical"),
            )),
        ));
    };
    let Value::Object(map) = body else {
        return Err(invalid_field("body", "must be a JSON object"));
    };
    const ALLOWED: [&str; 6] = [
        "destination_url",
        "provider",
        "api_format",
        "model",
        "token",
        "settings",
    ];
    for key in map.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(invalid_field(key, "unknown field"));
        }
    }
    let draft_dest = read_optional_text(map, "destination_url")?;
    let draft_provider = read_optional_text(map, "provider")?;
    let draft_format = read_optional_text(map, "api_format")?;
    let draft_model = read_optional_text(map, "model")?;
    let draft_token_raw = match map.get("token") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid_field("token", "must be a string or null")),
    };
    let draft_token = draft_token_raw
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    if let Some(t) = &draft_token
        && t.chars().count() > MAX_SECRET
    {
        return Err(invalid_field("token", "token is too long"));
    }
    for (field, present) in [
        ("destination_url", draft_dest.is_some()),
        ("provider", draft_provider.is_some()),
        ("model", draft_model.is_some()),
        ("token", draft_token.is_some()),
    ] {
        if present && !field_allowed(spec, field) {
            return Err(invalid_field(
                field,
                format!("{field} is not a field of {service}"),
            ));
        }
    }
    // Any supplied draft field marks the probe source `draft`.
    let draft_used = draft_dest.is_some()
        || draft_provider.is_some()
        || draft_format.is_some()
        || draft_model.is_some()
        || draft_token.is_some()
        || map.get("settings").is_some_and(|v| !v.is_null());

    let destination_url = draft_dest.or_else(|| stored.and_then(|r| r.destination_url.clone()));
    let provider = draft_provider.or_else(|| stored.and_then(|r| r.provider.clone()));
    let api_format = match draft_format.or_else(|| stored.and_then(|r| r.api_format.clone())) {
        Some(f) => f,
        None => {
            if spec.formats.len() == 1 {
                spec.formats[0].clone()
            } else if let Some(f) = &spec.default_model_format {
                f.clone()
            } else {
                String::new()
            }
        }
    };
    if api_format.chars().count() > MAX_FORMAT {
        return Err(invalid_field("api_format", "api_format is too long"));
    }
    if !api_format.is_empty() && !spec.formats.iter().any(|x| x == &api_format) {
        return Err(ServiceError::unprocessable(
            "invalid_format",
            format!("{api_format} is not a format of {service}."),
            Some((
                "api_format",
                "invalid_format",
                format!("allowed: {}", spec.formats.join(", ")),
            )),
        ));
    }
    if let Some(p) = &provider {
        if p.chars().count() > MAX_PROVIDER {
            return Err(invalid_field("provider", "provider is too long"));
        }
        if let Some(allowed) = spec.closed_field_values.get("provider")
            && !allowed.iter().any(|a| a == p)
        {
            return Err(invalid_field(
                "provider",
                format!("allowed: {}", allowed.join(", ")),
            ));
        }
    }
    let model = match draft_model.or_else(|| stored.and_then(|r| r.model.clone())) {
        Some(m) => Some(m),
        None if service == "decision_model" && api_format == "systemone_jev" => Some(
            spec.default_model
                .clone()
                .unwrap_or_else(|| "jev-latest".to_string()),
        ),
        None => None,
    };
    if let Some(m) = &model
        && m.chars().count() > MAX_MODEL
    {
        return Err(invalid_field("model", "model is too long"));
    }
    if let Some(u) = &destination_url
        && u.chars().count() > MAX_URL
    {
        return Err(invalid_field(
            "destination_url",
            "destination_url is too long",
        ));
    }
    let _settings = match map.get("settings") {
        None | Some(Value::Null) => stored
            .map(|r| r.settings.clone())
            .unwrap_or_else(|| json!({})),
        Some(v) => {
            let merged = v.clone();
            validate_settings(spec, Some(&merged))?
        }
    };
    let token = draft_token.or(stored_token);
    let source = if draft_used {
        "draft"
    } else if stored.is_some() {
        "tenant"
    } else if spec.strata_standard_dependency {
        "standard_dependency"
    } else {
        "unconfigured"
    };
    Ok(TestDraft {
        strata_standard_dependency: spec.strata_standard_dependency,
        destination_url,
        api_format,
        token,
        source,
    })
}

/// Probe with optional draft overrides (the `POST /api/services/{service}/test` body). A draft probe
/// never echoes the draft destination: it reports the stored destination or null.
pub async fn probe_with_draft(
    st: &AppState,
    tenant: Uuid,
    service: &str,
    stored: Option<&EndpointRow>,
    body: &Value,
) -> ServiceResult<Value> {
    let draft_token_supplied = body
        .get("token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let stored_token = match stored {
        Some(r) if !draft_token_supplied => {
            open_token(st.provider_keyring.as_deref(), tenant, r).map_err(ServiceError::from)?
        }
        _ => None,
    };
    let draft = merge_test_draft(service, stored, stored_token, body)?;
    // No stored row and no tenant destination/token: the probe targets the deployment standard
    // dependency with its standard token (a draft api_format/model/settings still probes it, with
    // `source: draft`; a draft destination or token switches to the tenant-chosen pair).
    if draft.strata_standard_dependency
        && stored.is_none()
        && draft.destination_url.is_none()
        && draft.token.is_none()
    {
        let outcome = probe_standard_dependency(st, tenant, service).await;
        let source = if draft.source == "draft" {
            "draft"
        } else {
            "standard_dependency"
        };
        return Ok(probe_view(
            source,
            service,
            None,
            outcome.state,
            outcome.http_status,
            outcome.status_class,
            outcome.latency_ms,
            outcome.detail.as_deref(),
        ));
    }
    let deployment = if draft.strata_standard_dependency {
        strata_deployment_url(st, service)
    } else {
        None
    };
    let dest_owned = draft.destination_url.clone().or(deployment);
    // PROBE-1: a draft probe reports the stored destination (or null when there is no stored row)
    // and never echoes the draft destination.
    let reported: Option<String> = if draft.source == "draft" {
        stored.and_then(|r| r.destination_url.clone())
    } else {
        dest_owned.clone()
    };
    let Some(dest) = dest_owned.as_deref() else {
        let outcome = ProbeOutcome::unconfigured();
        return Ok(probe_view(
            draft.source,
            service,
            None,
            outcome.state,
            outcome.http_status,
            outcome.status_class,
            outcome.latency_ms,
            outcome.detail.as_deref(),
        ));
    };
    // An estate `inference_router` destination is probed at the operator's internal endpoint (the one the
    // runtime calls). Decide that before the destination policy: the internal URL is operator config, not
    // tenant input, so only that branch skips the policy check.
    let internal_router_url = st
        .cfg
        .internal_providers
        .internal_inference_router_url
        .as_deref();
    let internal_target =
        crate::providers::llm::internal_router_base(dest, &draft.api_format, internal_router_url)
            .is_some();
    // The destination policy is evaluated before the missing-token-pair `unconfigured` short
    // circuit: a disallowed draft URL reports destination_not_allowed, never unconfigured.
    if !internal_target && let Err(refusal) = policy::check_destination_url(dest) {
        return Ok(probe_view(
            draft.source,
            service,
            reported.as_deref(),
            "destination_not_allowed",
            None,
            None,
            None,
            Some(refusal.code()),
        ));
    }
    if draft.strata_standard_dependency && draft.destination_url.is_some() && draft.token.is_none()
    {
        let outcome = ProbeOutcome::unconfigured();
        return Ok(probe_view(
            draft.source,
            service,
            reported.as_deref(),
            outcome.state,
            outcome.http_status,
            outcome.status_class,
            outcome.latency_ms,
            outcome.detail.as_deref(),
        ));
    }
    if draft.api_format.is_empty() {
        let outcome = ProbeOutcome::unconfigured();
        return Ok(probe_view(
            draft.source,
            service,
            reported.as_deref(),
            outcome.state,
            outcome.http_status,
            outcome.status_class,
            outcome.latency_ms,
            outcome.detail.as_deref(),
        ));
    }
    let outcome = probe_with_internal(
        &draft.api_format,
        dest,
        draft.token.as_deref(),
        internal_router_url,
    )
    .await;
    Ok(probe_view(
        draft.source,
        service,
        reported.as_deref(),
        outcome.state,
        outcome.http_status,
        outcome.status_class,
        outcome.latency_ms,
        outcome.detail.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(v: Value) -> Value {
        v
    }

    #[test]
    fn catalogue_has_the_nineteen_services_in_order() {
        let keys: Vec<&str> = service_keys().collect();
        assert_eq!(
            keys,
            [
                "llm_small",
                "llm_medium",
                "llm_large",
                "gate_judge",
                "decision_model",
                "embedding",
                "reranker",
                "vlm",
                "ocr",
                "asr",
                "tts",
                "image_gen",
                "video_gen",
                "unlimited_svg",
                "jeveration",
                "docling",
                "media_discovery",
                "strata_rag",
                "strata_ingest"
            ]
        );
    }

    #[test]
    fn validation_refuses_closed_fields_and_unknown_settings() {
        let body = write(json!({
            "destination_url": "https://api.example.com/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "secret"
        }));
        let ok = validate_write("llm_small", None, &body).unwrap();
        assert_eq!(ok.api_format, "openai_chat");

        let mut unknown = body.clone();
        unknown["mystery"] = json!(1);
        assert_eq!(
            validate_write("llm_small", None, &unknown)
                .unwrap_err()
                .code,
            "invalid_field"
        );

        let mut bad_format = body.clone();
        bad_format["api_format"] = json!("systemone_jev");
        assert_eq!(
            validate_write("llm_small", None, &bad_format)
                .unwrap_err()
                .code,
            "invalid_format"
        );

        let mut bad_setting = json!({
            "destination_url": "https://api.example.com/v1",
            "model": "text-embedding-3-small",
            "token": "secret",
            "settings": {"dimensions": 0}
        });
        assert_eq!(
            validate_write("embedding", None, &bad_setting)
                .unwrap_err()
                .code,
            "invalid_setting"
        );
        bad_setting["settings"] = json!({"bogus": 1});
        assert_eq!(
            validate_write("embedding", None, &bad_setting)
                .unwrap_err()
                .code,
            "unknown_setting"
        );

        let mut conflict = body.clone();
        conflict["clear_token"] = json!(true);
        assert_eq!(
            validate_write("llm_small", None, &conflict)
                .unwrap_err()
                .code,
            "clear_token_conflict"
        );
    }

    #[test]
    fn decision_model_defaults_model_for_systemone_jev() {
        let body = json!({
            "destination_url": "https://laya.example",
            "provider": "laya",
            "api_format": "systemone_jev",
            "token": "secret"
        });
        let ok = validate_write("decision_model", None, &body).unwrap();
        assert_eq!(ok.model.as_deref(), Some("jev-latest"));
    }

    #[test]
    fn gate_judge_accepts_chat_formats_only_and_requires_model_and_token() {
        let body = json!({
            "destination_url": "https://router.example.com/inference-router",
            "provider": "inference-router",
            "api_format": "inference_router",
            "model": "local-llm",
            "token": "secret"
        });
        let ok = validate_write("gate_judge", None, &body).unwrap();
        assert_eq!(ok.api_format, "inference_router");
        assert_eq!(ok.model.as_deref(), Some("local-llm"));
        for format in [
            "openai_chat",
            "inference_router",
            "anthropic_messages",
            "google_generate_content",
        ] {
            let mut b = body.clone();
            b["api_format"] = json!(format);
            assert!(validate_write("gate_judge", None, &b).is_ok(), "{format}");
        }
        let mut bad = body.clone();
        bad["api_format"] = json!("systemone_jev");
        assert_eq!(
            validate_write("gate_judge", None, &bad).unwrap_err().code,
            "invalid_format"
        );
        let mut no_model = body.clone();
        no_model.as_object_mut().unwrap().remove("model");
        assert_eq!(
            validate_write("gate_judge", None, &no_model)
                .unwrap_err()
                .code,
            "missing_required_field"
        );
        let mut no_token = body.clone();
        no_token.as_object_mut().unwrap().remove("token");
        assert_eq!(
            validate_write("gate_judge", None, &no_token)
                .unwrap_err()
                .code,
            "token_required"
        );
    }

    #[test]
    fn strata_put_requires_url_or_token() {
        let body = json!({});
        let e = validate_write("strata_rag", None, &body).unwrap_err();
        assert_eq!(e.code, "missing_required_field");
        let body = json!({"destination_url": "https://rag.example"});
        let ok = validate_write("strata_rag", None, &body).unwrap();
        assert_eq!(ok.destination_url.as_deref(), Some("https://rag.example"));
    }

    #[test]
    fn per_service_optional_fields_refuse_unlisted_fields() {
        let body = json!({
            "destination_url": "https://api.example.com/v1",
            "provider": "acme",
            "model": "text-embedding-3-small",
            "token": "secret"
        });
        let e = validate_write("embedding", None, &body).unwrap_err();
        assert_eq!(e.code, "invalid_field");
        assert_eq!(e.fields[0].field, "provider");
        let docling = json!({
            "destination_url": "https://docling.example",
            "model": "m"
        });
        let e = validate_write("docling", None, &docling).unwrap_err();
        assert_eq!(e.code, "invalid_field");
        assert_eq!(e.fields[0].field, "model");
    }

    #[test]
    fn destination_policy_rejects_loopback_and_allows_private() {
        let mut body = json!({
            "destination_url": "https://127.0.0.1/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m",
            "token": "secret"
        });
        assert_eq!(
            validate_write("llm_small", None, &body).unwrap_err().code,
            "destination_not_allowed"
        );
        body["destination_url"] = json!("https://10.0.0.5/v1");
        assert!(validate_write("llm_small", None, &body).is_ok());
    }

    #[test]
    fn token_semantics_keep_replace_and_clear() {
        let row = EndpointRow {
            id: Uuid::new_v4(),
            service: "llm_small".into(),
            provider: Some("acme".into()),
            api_format: Some("openai_chat".into()),
            destination_url: Some("https://api.example.com/v1".into()),
            model: Some("m".into()),
            token_sealed: Some("v2:k:abc".into()),
            token_fpr: Some("00000000".into()),
            token_aad: Some("aad".into()),
            settings: json!({}),
            updated_at: Utc::now(),
            updated_by: "t".into(),
            version: 1,
        };
        let base = json!({
            "destination_url": "https://api.example.com/v1",
            "provider": "acme",
            "api_format": "openai_chat",
            "model": "m"
        });
        assert_eq!(
            validate_write("llm_small", Some(&row), &base)
                .unwrap()
                .token,
            TokenChange::Keep
        );
        let mut blank = base.clone();
        blank["token"] = json!("   ");
        assert_eq!(
            validate_write("llm_small", Some(&row), &blank)
                .unwrap()
                .token,
            TokenChange::Keep
        );
        let mut clear = base.clone();
        clear["clear_token"] = json!(true);
        assert_eq!(
            validate_write("llm_small", Some(&row), &clear)
                .unwrap()
                .token,
            TokenChange::Clear
        );
        let e = validate_write("llm_small", None, &base).unwrap_err();
        assert_eq!(e.code, "token_required");
    }

    #[tokio::test]
    async fn slot_sync_skips_internal_and_non_public_destinations() {
        assert_eq!(
            slot_sync_skip_reason(Some("https://inference-router.internal/v1")).await,
            Some("internal_destination")
        );
        assert_eq!(
            slot_sync_skip_reason(Some("https://10.0.0.5/v1")).await,
            Some("non_public_destination")
        );
        assert_eq!(
            slot_sync_skip_reason(Some("https://198.51.100.10/v1")).await,
            Some("non_public_destination")
        );
        for url in [
            "https://[fd12:3456::10]/v1",
            "https://[::ffff:10.0.0.5]/v1",
            "https://[fe80::1]/v1",
            "https://[::1]/v1",
        ] {
            assert_eq!(
                slot_sync_skip_reason(Some(url)).await,
                Some("non_public_destination"),
                "{url}"
            );
        }
        assert_eq!(
            slot_sync_skip_reason(Some("https://[2606:4700:4700::1111]/v1")).await,
            None
        );
        assert_eq!(
            slot_sync_skip_reason(Some("https://provider.example/v1")).await,
            None
        );
        assert_eq!(slot_sync_skip_reason(None).await, None);
    }

    fn resolve_to(
        ips: &[&str],
    ) -> impl FnOnce(String, u16) -> std::future::Ready<Option<Vec<std::net::IpAddr>>> {
        let ips: Vec<std::net::IpAddr> = ips.iter().map(|s| s.parse().expect("test ip")).collect();
        move |_host: String, _port: u16| std::future::ready(Some(ips))
    }

    /// @verify=TSAF.1.1: a public-looking hostname resolving only to non-public addresses is skipped as
    /// `non_public_destination`, so its slot is never queued for strata.
    #[tokio::test]
    async fn slot_sync_skips_hostname_resolving_non_public() {
        for (url, ips) in [
            ("https://provider.example/v1", &["10.0.0.5"][..]),
            (
                "https://mixed.example/v1",
                &["93.184.216.34", "10.0.0.5"][..],
            ),
            ("https://ula.example/v1", &["fd12:3456::10"][..]),
        ] {
            assert_eq!(
                slot_sync_skip_reason_with(Some(url), resolve_to(ips)).await,
                Some("non_public_destination"),
                "{url}"
            );
            assert_eq!(
                slot_sync_block_reason_with("embedding", None, Some(url), resolve_to(ips)).await,
                Some("non_public_destination"),
                "{url}"
            );
        }
        assert_eq!(
            slot_sync_skip_reason_with(Some("https://empty.example/v1"), resolve_to(&[])).await,
            Some("non_public_destination"),
            "an empty resolution is non-public"
        );
        assert_eq!(
            slot_sync_skip_reason_with(Some("https://gone.example/v1"), |_h: String, _p: u16| {
                std::future::ready(None::<Vec<std::net::IpAddr>>)
            })
            .await,
            None,
            "a DNS lookup failure is transient and never a permanent skip"
        );
    }

    /// The estate gateway is an ordinary provider: it is pushed although it resolves to a tailnet address, and
    /// only as https on the default port with exactly that host.
    #[tokio::test]
    async fn slot_sync_pushes_the_estate_gateway_and_no_lookalike() {
        let tailnet = ["10.0.0.9"];
        for (service, format, url) in [
            (
                "embedding",
                "openai_embeddings",
                "https://api.nonagentic.ai/embedding/v1",
            ),
            (
                "reranker",
                "cohere_rerank",
                "https://api.nonagentic.ai/embedding/v1",
            ),
            ("ocr", "/v1/ocr", "https://api.nonagentic.ai/ocr/v1"),
            (
                "llm_medium",
                "openai_chat",
                "https://API.nonagentic.ai:443/inference-router/v1",
            ),
        ] {
            assert_eq!(
                slot_sync_block_reason_with(service, Some(format), Some(url), resolve_to(&tailnet))
                    .await,
                None,
                "{service} at {url}"
            );
        }
        for (url, reason) in [
            (
                "http://api.nonagentic.ai/embedding/v1",
                "platform_internal_destination",
            ),
            (
                "https://api.nonagentic.ai:8443/embedding/v1",
                "platform_internal_destination",
            ),
            (
                "https://api.nonagentic.ai./embedding/v1",
                "platform_internal_destination",
            ),
            (
                "https://user:pw@api.nonagentic.ai/embedding/v1",
                "platform_internal_destination",
            ),
            (
                "https://evil.api.nonagentic.ai/embedding/v1",
                "non_public_destination",
            ),
            (
                "https://api.nonagentic.ai.evil.example/embedding/v1",
                "non_public_destination",
            ),
            (
                "https://xapi.nonagentic.ai/embedding/v1",
                "non_public_destination",
            ),
            ("https://api.internal/embedding/v1", "internal_destination"),
        ] {
            assert_eq!(
                slot_sync_skip_reason_with(Some(url), resolve_to(&tailnet)).await,
                Some(reason),
                "{url}"
            );
        }
        assert_eq!(
            slot_sync_block_reason_with(
                "llm_medium",
                Some("inference_router"),
                Some("https://api.nonagentic.ai/inference-router"),
                resolve_to(&tailnet),
            )
            .await,
            Some("unsupported_chat_format")
        );
    }

    /// @verify=TSAF.1.2: a hostname resolving to a public address still syncs its embed slot.
    #[tokio::test]
    async fn slot_sync_syncs_public_host_resolved_destination() {
        let public = ["93.184.216.34"];
        assert_eq!(
            slot_sync_skip_reason_with(Some("https://provider.example/v1"), resolve_to(&public))
                .await,
            None
        );
        assert_eq!(
            slot_sync_block_reason_with(
                "embedding",
                Some("openai_embeddings"),
                Some("https://provider.example/v1"),
                resolve_to(&public),
            )
            .await,
            None,
            "the embed slot connection is queued"
        );
    }

    /// @verify=TSAF.4.1: a probe whose format has no probe path is unconfigured (detail names the
    /// format), never a destination refusal.
    #[tokio::test]
    async fn probe_without_probe_path_is_not_a_destination_refusal() {
        let outcome = probe(
            "format_with_no_probe_path",
            "https://93.184.216.34/v1",
            None,
        )
        .await;
        assert_ne!(outcome.state, "destination_not_allowed");
        assert_eq!(outcome.state, "unconfigured");
        let detail = outcome.detail.expect("detail names the format");
        assert!(detail.contains("format_with_no_probe_path"), "{detail}");
    }

    type SeenProbe = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

    /// A loopback fake answering `200`/`status` on `/health` and `/api/health`, recording the request path and
    /// the `Authorization` header.
    async fn probe_fake(status: u16) -> (String, SeenProbe) {
        use axum::extract::State;
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::get;

        #[derive(Clone)]
        struct Fake {
            status: u16,
            seen: SeenProbe,
        }
        async fn hit(
            State(f): State<Fake>,
            uri: axum::http::Uri,
            headers: HeaderMap,
        ) -> StatusCode {
            f.seen.lock().unwrap().push((
                uri.path().to_string(),
                headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            ));
            StatusCode::from_u16(f.status).expect("status")
        }
        let seen: SeenProbe = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route("/health", get(hit))
            .route("/api/health", get(hit))
            .with_state(Fake {
                status,
                seen: seen.clone(),
            });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(l, app).await.unwrap();
        });
        (format!("http://{addr}"), seen)
    }

    fn port_of(base: &str) -> u16 {
        reqwest::Url::parse(base)
            .expect("fake base url")
            .port()
            .expect("fake port")
    }

    /// @verify=TSAF.4.2: an estate inference_router destination probes the operator's internal endpoint at its
    /// ORIGIN `/health` with the format's Bearer token, naming only `internal_endpoint` in the detail.
    #[tokio::test]
    async fn estate_inference_router_probes_the_internal_origin_health() {
        let (base, seen) = probe_fake(200).await;
        for internal in [format!("{base}/api"), base.clone()] {
            let outcome = probe_with_internal(
                "inference_router",
                "https://api.nonagentic.ai/inference-router",
                Some("router-token"),
                Some(&internal),
            )
            .await;
            assert_eq!(outcome.state, "reachable", "{internal}");
            assert_eq!(outcome.http_status, Some(200));
            assert_eq!(outcome.status_class, Some("2xx"));
            assert!(outcome.latency_ms.is_some());
            assert_eq!(outcome.detail.as_deref(), Some("internal_endpoint"));
        }
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        for (path, auth) in seen {
            assert_eq!(path, "/health");
            assert_eq!(auth.as_deref(), Some("Bearer router-token"));
        }
    }

    /// @verify=TSAF.4.3: a BYO inference_router destination keeps its stored URL and the destination policy
    /// (never the internal endpoint), and no internal URL configured keeps the existing policy path.
    #[tokio::test]
    async fn byo_inference_router_probes_the_stored_destination() {
        let (byo_base, byo_seen) = probe_fake(200).await;
        let (internal_base, internal_seen) = probe_fake(200).await;
        policy::allow_test_loopback_port(port_of(&byo_base));
        let stored = format!("{byo_base}/api");
        // Distinct hosts: the destination is 127.0.0.1 and the internal base is localhost, so the stored
        // destination is BYO, not the configured internal host.
        let internal = format!("http://localhost:{}/api", port_of(&internal_base));
        let outcome = probe_with_internal(
            "inference_router",
            &stored,
            Some("byo-token"),
            Some(&internal),
        )
        .await;
        assert_eq!(outcome.state, "reachable");
        assert_eq!(outcome.detail, None, "BYO probe carries no internal detail");
        let seen = byo_seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].0, "/api/health");
        assert_eq!(seen[0].1.as_deref(), Some("Bearer byo-token"));
        assert!(
            internal_seen.lock().unwrap().is_empty(),
            "the internal endpoint is never called for BYO"
        );

        // No configured internal URL keeps the existing policy path (still the stored destination, no detail).
        let hidden =
            probe_with_internal("inference_router", &stored, Some("byo-token"), None).await;
        assert_eq!(hidden.state, "reachable");
        assert_eq!(hidden.detail, None);
        let seen = byo_seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[1].0, "/api/health");
    }

    /// @verify=TSAF.4.4: an internal endpoint that is down answers `unreachable` and never falls back to the
    /// stored destination.
    #[tokio::test]
    async fn internal_endpoint_down_is_unreachable_without_stored_fallback() {
        let (stored_base, stored_seen) = probe_fake(200).await;
        policy::allow_test_loopback_port(port_of(&stored_base));
        // A dead loopback port for the internal endpoint; the stored destination shares its host (localhost)
        // with the internal URL, so it is an estate-router destination that the rewrite replaces.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let stored = format!("http://localhost:{}/api", port_of(&stored_base));
        let internal = format!("http://localhost:{dead_port}/api");
        let outcome =
            probe_with_internal("inference_router", &stored, Some("token"), Some(&internal)).await;
        assert_eq!(outcome.state, "unreachable");
        assert_eq!(outcome.http_status, None);
        assert_eq!(outcome.detail.as_deref(), Some("internal_endpoint"));
        assert!(
            stored_seen.lock().unwrap().is_empty(),
            "no fallback request reaches the stored destination"
        );
    }

    /// @verify=TSAF.4.5: the internal probe maps 401/403 to `unauthorized` and any other non-2xx to
    /// `unexpected_status`, naming only `internal_endpoint`.
    #[tokio::test]
    async fn internal_probe_status_mapping() {
        for (status, expected) in [
            (401u16, "unauthorized"),
            (403, "unauthorized"),
            (404, "unexpected_status"),
            (302, "unexpected_status"),
        ] {
            let (base, seen) = probe_fake(status).await;
            let outcome = probe_with_internal(
                "inference_router",
                "https://api.nonagentic.ai/inference-router",
                Some("tok"),
                Some(&format!("{base}/api")),
            )
            .await;
            assert_eq!(outcome.state, expected, "{status}");
            assert_eq!(outcome.http_status, Some(status));
            assert_eq!(outcome.detail.as_deref(), Some("internal_endpoint"));
            let seen = seen.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert_eq!(
                seen[0].0, "/health",
                "the origin probe path, not the /api/health join: {seen:?}"
            );
            assert_eq!(seen[0].1.as_deref(), Some("Bearer tok"));
        }
    }
}

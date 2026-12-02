//! Authorization-code OAuth connect routes (B7): the authenticated start and the provider's PUBLIC callback.
//!
//! - `POST /api/connections/systems/{id}/oauth/start` (integrations_manager) → 200 `{authorize_url, state}`. The
//!   state row and its sealed PKCE verifier are written in one transaction (tenant-scoped seal, then
//!   `agent_platform` insert). 422 `invalid_input` when the pinned template is not `oauth2_authorization_code`, when
//!   `auth_params.authorization_url` is missing, or when the credential lacks `config.client_id` /
//!   `secret.client_secret`; a URL netguard refuses is a 422 with its code.
//! - `GET /api/connectors/oauth/callback?code&state&error` (PUBLIC, no auth extractor). The state row names the
//!   tenant and instance; it is consumed atomically as `agent_platform` BEFORE any tenant-scoped work, then the
//!   verifier is opened and the code exchanged, and the tokens are sealed into the instance credential (a connect
//!   bumps `credential_version`). Every outcome is a 303 to the connections UI — `?oauth=connected` or
//!   `?oauth_error=<code>` — never a JSON body. A code, verifier or token is never logged or echoed.
use std::time::Duration;

use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::connectors::custody;
use crate::connectors::instances as db;
use crate::connectors::oauth;
use crate::connectors::transport::auth;
use crate::connectors::wire::{AuthKind, CallSecrets};
use crate::error::{ApiError, ApiPath, ApiQuery, ApiResult};
use crate::platform_db;
use crate::state::AppState;
use crate::tenancy::{self, Requires, role};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/connections/systems/{id}/oauth/start", post(start))
        .route("/api/connectors/oauth/callback", get(callback))
}

#[derive(Deserialize)]
struct IdPath {
    id: String,
}

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::Unprocessable("invalid_input", msg.into())
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(scalar)
}

/// `POST /api/connections/systems/{id}/oauth/start`.
async fn start(
    Requires(t, _): Requires<role::IntegrationsManager>,
    State(st): State<AppState>,
    ApiPath(p): ApiPath<IdPath>,
) -> ApiResult<Json<Value>> {
    let mut tx = t.begin(&st.db).await?;
    let inst = db::require(&mut tx, &p.id).await?;
    let tpl = db::pinned_template(&mut tx, &inst).await?;
    if tpl.auth_kind != AuthKind::Oauth2AuthorizationCode {
        return Err(invalid(
            "This system's pinned template is not an authorization-code connector.",
        ));
    }
    let authorization_url = tpl
        .auth_params
        .get("authorization_url")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("The template has no auth_params.authorization_url."))?
        .to_owned();
    let secret =
        custody::open_credential(&mut tx, st.tenant_keyring.as_deref(), t.tenant, &inst.id)
            .await?
            .unwrap_or_default();
    let config = inst.env_map();
    if field(&config, "client_id").is_none() {
        return Err(invalid("The system has no config.client_id."));
    }
    if field(&secret, "client_secret").is_none() {
        return Err(invalid("The credential has no secret.client_secret."));
    }

    let pkce = oauth::pkce_pair();
    let state = oauth::state_token();
    let state_hash = oauth::state_hash(&state);
    let state_id = Uuid::new_v4();
    let redirect_uri = format!(
        "{}/api/connectors/oauth/callback",
        st.cfg.identity.public_url
    );
    let verifier_fields =
        Map::from_iter([("verifier".to_owned(), Value::String(pkce.verifier.clone()))]);
    let blob = custody::seal_fields(
        &mut tx,
        st.tenant_keyring.as_deref(),
        t.tenant,
        &oauth::state_aad(t.tenant, state_id),
        &verifier_fields,
    )
    .await?;
    platform_db::enter(&mut tx).await?;
    sqlx::query(
        "INSERT INTO connector_oauth_state
                (id, tenant_id, instance_id, state_hash, redirect_uri, code_verifier_ciphertext,
                 code_verifier_nonce, dek_version, code_verifier_fingerprint, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now() + interval '10 minutes')",
    )
    .bind(state_id)
    .bind(t.tenant)
    .bind(&inst.id)
    .bind(&state_hash)
    .bind(&redirect_uri)
    .bind(blob.ciphertext.clone())
    .bind(blob.nonce.clone())
    .bind(blob.dek_version)
    .bind(&blob.fingerprint)
    .execute(&mut *tx)
    .await?;
    platform_db::leave(&mut tx).await?;
    tx.commit().await?;

    let secrets = CallSecrets { config, secret };
    let scope = match tpl.auth_params.get("scope_template") {
        Some(template) => Some(
            auth::render(template, &secrets)
                .map_err(|e| ApiError::Unprocessable(e.code, e.detail))?,
        ),
        None => None,
    };
    let authorize_url = oauth::authorize_url(
        st.connectors.policy(),
        t.tenant,
        &authorization_url,
        &field(&secrets.config, "client_id").unwrap_or_default(),
        &redirect_uri,
        &state,
        &pkce,
        scope.as_deref(),
    )
    .map_err(|e| ApiError::Unprocessable(e.code, e.detail))?;
    Ok(Json(
        json!({"authorize_url": authorize_url, "state": state}),
    ))
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// A consumed state row: everything the callback needs, and nothing that identifies the browser.
struct Consumed {
    id: Uuid,
    tenant: Uuid,
    instance_id: String,
    redirect_uri: String,
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
    dek_version: i32,
}

/// The consumed state row as `RETURNING` names it.
#[derive(sqlx::FromRow)]
struct ConsumedRow {
    id: Uuid,
    tenant_id: Uuid,
    instance_id: String,
    redirect_uri: String,
    code_verifier_ciphertext: Vec<u8>,
    code_verifier_nonce: Vec<u8>,
    dek_version: i32,
}

/// One refusal, ready for the 303: the instance whose page to return to (when known) and the code to show.
struct Failure {
    instance: Option<String>,
    code: String,
}

impl Failure {
    fn of(instance: Option<&str>, code: impl Into<String>) -> Self {
        Self {
            instance: instance.map(str::to_owned),
            code: code.into(),
        }
    }

    fn api(instance: Option<&str>, e: &ApiError) -> Self {
        Self::of(instance, e.code())
    }
}

/// `GET /api/connectors/oauth/callback` — public: the authenticated part ended in the state row.
async fn callback(State(st): State<AppState>, ApiQuery(q): ApiQuery<CallbackQuery>) -> Response {
    match finish(&st, q).await {
        Ok(instance) => redirect(&st, Some(instance.as_str()), "oauth=connected"),
        Err(f) => redirect(
            &st,
            f.instance.as_deref(),
            &format!("oauth_error={}", encode(&f.code)),
        ),
    }
}

async fn finish(st: &AppState, q: CallbackQuery) -> Result<String, Failure> {
    let Some(state) = q.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(Failure::of(None, "invalid_input"));
    };
    let consumed = consume(&st.db, state)
        .await
        .map_err(|e| Failure::api(None, &e))?;
    let Some(c) = consumed else {
        return Err(Failure::of(None, "oauth_state_invalid"));
    };
    let inst = c.instance_id.clone();
    if let Some(error) = q.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        // The provider's own code, bounded and percent-encoded on the way out.
        return Err(Failure::of(
            Some(inst.as_str()),
            error.chars().take(64).collect::<String>(),
        ));
    }
    let Some(code) = q.code.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(Failure::of(Some(inst.as_str()), "invalid_input"));
    };

    let mut tx = tenancy::begin_scoped(&st.db, c.tenant)
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &e))?;
    let inst_row = db::require(&mut tx, &inst)
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &e))?;
    let tpl = db::pinned_template(&mut tx, &inst_row)
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &e))?;
    if tpl.auth_kind != AuthKind::Oauth2AuthorizationCode {
        return Err(Failure::of(Some(inst.as_str()), "invalid_input"));
    }
    let opened = custody::open_fields(
        &mut tx,
        st.tenant_keyring.as_deref(),
        c.tenant,
        &oauth::state_aad(c.tenant, c.id),
        &c.ciphertext,
        &c.nonce,
        c.dek_version,
    )
    .await
    .map_err(|e| Failure::api(Some(inst.as_str()), &e))?;
    let verifier = opened
        .get("verifier")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Failure::of(Some(inst.as_str()), "invalid_input"))?;
    let secret = custody::open_credential(&mut tx, st.tenant_keyring.as_deref(), c.tenant, &inst)
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &e))?
        .unwrap_or_default();
    let config = inst_row.env_map();
    let params = tpl.auth_params.clone();
    tx.commit()
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &ApiError::from(e)))?;

    // The token endpoint is remote: no transaction is held across it.
    let spec = auth::AuthSpec {
        kind: AuthKind::Oauth2AuthorizationCode,
        params,
    };
    let secrets = CallSecrets {
        config: config.clone(),
        secret: secret.clone(),
    };
    let tokens = oauth::exchange_code(
        &st.connectors,
        c.tenant,
        &spec,
        &secrets,
        Duration::from_secs(30),
        code,
        &c.redirect_uri,
        &verifier,
    )
    .await
    .map_err(|e| Failure::of(Some(inst.as_str()), e.code))?;

    let mut tx = tenancy::begin_scoped(&st.db, c.tenant)
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &e))?;
    let mut fields =
        custody::open_credential(&mut tx, st.tenant_keyring.as_deref(), c.tenant, &inst)
            .await
            .map_err(|e| Failure::api(Some(inst.as_str()), &e))?
            .unwrap_or_default();
    fields.insert(
        "access_token".to_owned(),
        Value::String(tokens.access_token),
    );
    fields.insert(
        "token_expires_at".to_owned(),
        Value::String(tokens.expires_at.to_string()),
    );
    if let Some(refresh) = tokens.refresh_token {
        fields.insert("refresh_token".to_owned(), Value::String(refresh));
    }
    custody::seal_credential(
        &mut tx,
        st.tenant_keyring.as_deref(),
        c.tenant,
        &inst,
        &fields,
        "oauth-connect",
    )
    .await
    .map_err(|e| Failure::api(Some(inst.as_str()), &e))?;
    tx.commit()
        .await
        .map_err(|e| Failure::api(Some(inst.as_str()), &ApiError::from(e)))?;
    Ok(inst)
}

/// Consume the state row atomically as `agent_platform`: valid hash, not expired, not yet consumed. `None` is a
/// state this tenant never issued (or issued and already used), and is refused without further work.
async fn consume(db: &PgPool, state: &str) -> ApiResult<Option<Consumed>> {
    let mut tx = platform_db::begin_platform(db).await?;
    let row: Option<ConsumedRow> = sqlx::query_as(
        "UPDATE connector_oauth_state SET consumed_at = now() \
          WHERE state_hash = $1 AND consumed_at IS NULL AND expires_at > now() \
          RETURNING id, tenant_id, instance_id, redirect_uri, code_verifier_ciphertext, \
                    code_verifier_nonce, dek_version",
    )
    .bind(oauth::state_hash(state))
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|r| Consumed {
        id: r.id,
        tenant: r.tenant_id,
        instance_id: r.instance_id,
        redirect_uri: r.redirect_uri,
        ciphertext: r.code_verifier_ciphertext,
        nonce: r.code_verifier_nonce,
        dek_version: r.dek_version,
    }))
}

/// 303 to the connections UI (the systems page when the instance is unknown), never a JSON body.
fn redirect(st: &AppState, instance: Option<&str>, query: &str) -> Response {
    let path = match instance.filter(|id| !id.is_empty()) {
        Some(id) => format!(
            "{}/admin/connections/systems/{}",
            st.cfg.identity.public_url,
            encode(id)
        ),
        None => format!("{}/admin/connections/systems", st.cfg.identity.public_url),
    };
    Redirect::to(&format!("{path}?{query}")).into_response()
}

/// Percent-encode one query value (unreserved characters kept).
fn encode(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

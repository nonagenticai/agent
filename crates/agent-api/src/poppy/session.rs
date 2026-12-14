//! Poppy 1.0 Session verification (spec §5.2/§5.3; port of chat-bridge `src/poppy/session.ts`).
//!
//! Every resource request (conversations, tasks, feedback) carries `Poppy-Version: 1.0` and a
//! per-request `Poppy-Session` JWT. Verification runs in the spec's order (Delegated keys): the
//! delegation embedded in `poppy_dlg` is verified with the key its `kid` names in the agent's
//! `jwks_uri`; the Session JWT is then verified with the delegation's `cnf.jwk`, whose RFC 7638
//! thumbprint the Session's `kid` must equal. A Session signed directly with a root key is refused
//! even though that key is in `jwks_uri` — only delegated keys sign Session JWTs.
//!
//! This is also where Poppy meets tenancy: the client_id resolves through `poppy_client_tenants` to
//! ONE agent tenant + job (owner decision 2026-12-13), an unmapped client is refused, and the
//! Session row is written inside a transaction scoped to that tenant and job.
use axum::http::HeaderMap;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use super::clients;
use super::error::{PoppyError, PoppyResult};
use super::jose::{self, Alg};
use crate::state::AppState;
use crate::tenancy;

pub const VERSION: &str = "1.0";
pub const VERSION_HEADER: &str = "poppy-version";
pub const SESSION_HEADER: &str = "poppy-session";
const SESSION_ALG: Alg = Alg::Es256;
const MAX_DELEGATION_LIFETIME: i64 = 24 * 60 * 60;
const ID_RE_LEN: usize = 256;

/// The authenticated caller of one Poppy request, and where their data lives.
#[derive(Clone, Debug)]
pub struct PoppyCaller {
    pub client_id: String,
    pub client_name: String,
    pub user_id: String,
    pub sid: String,
    pub agent_id: Option<String>,
    /// The agent tenant + job the client is mapped to (`poppy_client_tenants`).
    pub tenant: Uuid,
    pub job: Uuid,
    /// The job's key (the runtime scope needs it alongside the id).
    pub job_key: String,
    /// `poppy_sessions.id` — evidence for logs, never a credential.
    pub session_id: String,
}

fn invalid(description: impl Into<String>) -> PoppyError {
    PoppyError::invalid_session(description)
}

fn id_ok(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= ID_RE_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Resolve the tenant + job a Poppy client acts in. Platform data, no tenant context: the mapping is
/// what establishes the tenant in the first place.
pub async fn client_scope(st: &AppState, client_id: &str) -> PoppyResult<(Uuid, Uuid)> {
    let row =
        sqlx::query("SELECT tenant_id, job_id FROM poppy_client_tenants WHERE client_id = $1")
            .bind(client_id)
            .fetch_optional(&st.db)
            .await
            .map_err(|_| PoppyError::internal())?;
    match row {
        Some(r) => Ok((
            r.try_get("tenant_id").map_err(|_| PoppyError::internal())?,
            r.try_get("job_id").map_err(|_| PoppyError::internal())?,
        )),
        None => Err(invalid(
            "this Personal Agent is not provisioned for a tenant on this deployment",
        )),
    }
}

/// Verify the Session headers of one resource request. `path` is the request path only (no query),
/// compared against the Session's `htu` as `<public base><path>`.
pub async fn authenticate_session(
    st: &AppState,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    ip_hash: &str,
) -> PoppyResult<PoppyCaller> {
    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    if header(VERSION_HEADER) != Some(VERSION) {
        return Err(PoppyError::new(
            "version_unsupported",
            axum::http::StatusCode::BAD_REQUEST,
            "Poppy-Version must be 1.0",
        ));
    }
    let raw =
        header(SESSION_HEADER).ok_or_else(|| invalid("a Poppy-Session header is required"))?;
    let session = jose::decode_jwt(raw).ok_or_else(|| invalid("Poppy-Session is not a JWT"))?;
    let h = &session.header;
    if h.get("typ").and_then(Value::as_str) != Some("poppy-session+jwt") {
        return Err(invalid("Poppy-Session typ must be poppy-session+jwt"));
    }
    if h.get("alg").and_then(Value::as_str).and_then(Alg::parse) != Some(SESSION_ALG) {
        return Err(invalid("Poppy-Session alg must be ES256"));
    }
    let kid = h
        .get("kid")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| invalid("Poppy-Session needs a kid"))?
        .to_string();
    let dlg_raw = h
        .get("poppy_dlg")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .ok_or_else(|| invalid("Poppy-Session needs its delegation in poppy_dlg"))?
        .to_string();
    let p = &session.payload;
    let iss = p
        .get("iss")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("Poppy-Session iss must be the client_id"))?
        .to_string();
    let sid = p
        .get("sid")
        .and_then(Value::as_str)
        .filter(|v| id_ok(v))
        .ok_or_else(|| invalid("Poppy-Session needs a sid"))?
        .to_string();
    let user_id = p
        .get("sub")
        .and_then(Value::as_str)
        .filter(|v| id_ok(v))
        .ok_or_else(|| invalid("Poppy-Session needs a sub (the User ID)"))?
        .to_string();
    let agent_id = match p.get("agent_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if id_ok(v) => Some(v.clone()),
        Some(_) => {
            return Err(invalid(
                "Poppy-Session agent_id must be a string when present",
            ));
        }
    };

    let client = match clients::resolve_client(st, &iss, ip_hash).await {
        Ok(c) => c,
        Err(e) if e.code == "rate_limited" => return Err(e),
        Err(_) => return Err(invalid("the Personal Agent was not accepted")),
    };

    // ── the delegation ────────────────────────────────────────────────────────
    let dlg = jose::decode_jwt(&dlg_raw).ok_or_else(|| invalid("poppy_dlg is not a JWT"))?;
    let dh = &dlg.header;
    if dh.get("typ").and_then(Value::as_str) != Some("poppy-delegation+jwt") {
        return Err(invalid("the delegation typ must be poppy-delegation+jwt"));
    }
    let d_alg = dh
        .get("alg")
        .and_then(Value::as_str)
        .and_then(Alg::parse)
        .filter(|a| clients::ASSERTION_ALGS.contains(a))
        .ok_or_else(|| invalid("the delegation alg must be ES256 or PS384"))?;
    let d_kid = dh
        .get("kid")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| invalid("the delegation needs a kid"))?
        .to_string();
    let dp = &dlg.payload;
    if dp.get("iss").and_then(Value::as_str) != Some(client.client_id.as_str()) {
        return Err(invalid("the delegation iss must be the Session iss"));
    }
    let skew = st.cfg.poppy.clock_skew_seconds;
    let now = clients::now_unix();
    let (Some(iat), Some(exp)) = (
        dp.get("iat").and_then(Value::as_i64),
        dp.get("exp").and_then(Value::as_i64),
    ) else {
        return Err(invalid("the delegation needs numeric iat and exp"));
    };
    if exp <= iat {
        return Err(invalid("the delegation exp must be after iat"));
    }
    if exp - iat > MAX_DELEGATION_LIFETIME {
        return Err(invalid("a delegation may last at most 24 hours"));
    }
    if exp < now - skew {
        return Err(invalid("the delegation has expired"));
    }
    if iat > now + skew {
        return Err(invalid("the delegation iat is in the future"));
    }
    let delegated = dp
        .get("cnf")
        .and_then(|c| c.get("jwk"))
        .filter(|j| j.is_object())
        .ok_or_else(|| invalid("the delegation needs cnf.jwk"))?;
    if jose::has_private_members(delegated) {
        return Err(invalid("cnf.jwk must contain only a public key"));
    }
    if jose::public_jwk(delegated).is_none() {
        return Err(invalid("cnf.jwk is not a supported public key"));
    }
    let mut keys = clients::candidate_keys(&client.jwks, d_alg, Some(&d_kid));
    if keys.is_empty()
        && let Some(fresh) = clients::refetch_jwks_once(st, &client).await
    {
        keys = clients::candidate_keys(&fresh, d_alg, Some(&d_kid));
    }
    if keys.is_empty() {
        return Err(invalid("the delegation kid names no key in jwks_uri"));
    }
    verify_delegation(&keys, d_alg, &dlg_raw)?;

    // ── the Session JWT ───────────────────────────────────────────────────────
    let thumb = jose::jwk_thumbprint(delegated)
        .ok_or_else(|| invalid("cnf.jwk is not a supported public key"))?;
    if thumb != kid {
        return Err(invalid(
            "Poppy-Session kid must be the delegated key thumbprint",
        ));
    }
    if !jose::verify_signature(SESSION_ALG, delegated, raw) {
        return Err(invalid("Poppy-Session signature does not verify"));
    }
    if p.get("aud").and_then(Value::as_str) != Some(st.cfg.poppy.issuer().as_str()) {
        return Err(invalid("Poppy-Session aud must be this Company identifier"));
    }
    if p.get("htm").and_then(Value::as_str) != Some(method) {
        return Err(invalid("Poppy-Session htm must match the request method"));
    }
    let expected_htu = format!("{}{}", st.cfg.poppy.public_base_url, path);
    if p.get("htu").and_then(Value::as_str) != Some(expected_htu.as_str()) {
        return Err(invalid("Poppy-Session htu must match the request URL"));
    }
    let Some(session_iat) = p.get("iat").and_then(Value::as_i64) else {
        return Err(invalid("Poppy-Session needs a numeric iat"));
    };
    if session_iat > now + skew {
        return Err(invalid("Poppy-Session iat is in the future"));
    }
    if session_iat < now - st.cfg.poppy.session_window_seconds - skew {
        return Err(invalid(
            "Poppy-Session iat is outside the acceptance window",
        ));
    }
    let _jti = p
        .get("jti")
        .and_then(Value::as_str)
        .filter(|j| !j.is_empty() && j.len() <= 256)
        .ok_or_else(|| invalid("Poppy-Session needs a jti"))?;
    if p.get("ath").is_some() {
        return Err(invalid(
            "Poppy-Session must not carry ath without an access token",
        ));
    }

    // ── the tenant mapping and the Session record ────────────────────────────
    let (tenant, job) = client_scope(st, &client.client_id).await?;
    let job_key: String = {
        let mut tx = crate::conversations::store::begin_job(&st.db, tenant, job)
            .await
            .map_err(|_| PoppyError::internal())?;
        let key: Option<String> = sqlx::query_scalar("SELECT key FROM jobs WHERE id = $1")
            .bind(job)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| PoppyError::internal())?;
        tx.commit().await.map_err(|_| PoppyError::internal())?;
        key.ok_or_else(PoppyError::internal)?
    };
    let touch = start_or_continue_session(
        st,
        tenant,
        job,
        &client.client_id,
        &user_id,
        &sid,
        agent_id.as_deref(),
    )
    .await?;
    if touch.ended {
        return Err(PoppyError::new(
            "session_ended",
            axum::http::StatusCode::BAD_REQUEST,
            "this Session has ended",
        ));
    }
    if let (Some(row_agent), Some(incoming)) = (touch.agent_id.as_deref(), agent_id.as_deref())
        && row_agent != incoming
    {
        return Err(invalid("agent_id changed within a Session"));
    }
    Ok(PoppyCaller {
        client_id: client.client_id.clone(),
        client_name: client.client_name.clone(),
        user_id,
        sid,
        agent_id: agent_id.or(touch.agent_id),
        tenant,
        job,
        job_key,
        session_id: touch.id,
    })
}

fn verify_delegation(keys: &[Value], alg: Alg, dlg_raw: &str) -> PoppyResult<()> {
    if keys.iter().any(|k| jose::verify_signature(alg, k, dlg_raw)) {
        Ok(())
    } else {
        Err(invalid("the delegation signature does not verify"))
    }
}

#[derive(Debug)]
pub struct SessionTouch {
    pub id: String,
    pub agent_id: Option<String>,
    pub ended: bool,
}

/// Session records (§5.3): keyed by (client_id, User ID, sid). An unknown combination starts a
/// signed-out Session; a known one continues it. A row that has ended, or outlived its lifetime,
/// answers `session_ended` rather than starting a new one under the same `sid`.
pub async fn start_or_continue_session(
    st: &AppState,
    tenant: Uuid,
    job: Uuid,
    client_id: &str,
    user_id: &str,
    sid: &str,
    agent_id: Option<&str>,
) -> PoppyResult<SessionTouch> {
    let mut tx = st.db.begin().await.map_err(|_| PoppyError::internal())?;
    tenancy::set_tenant(&mut tx, tenant)
        .await
        .map_err(|_| PoppyError::internal())?;
    tenancy::set_job(&mut tx, job)
        .await
        .map_err(|_| PoppyError::internal())?;
    let select = "SELECT id, agent_id, ended_at, expires_at <= now() AS expired \
                    FROM poppy_sessions WHERE client_id = $1 AND user_id = $2 AND sid = $3";
    let existing = sqlx::query(select)
        .bind(client_id)
        .bind(user_id)
        .bind(sid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| PoppyError::internal())?;
    let touch = match existing {
        Some(row) => touch_of(&row)?,
        None => {
            let id = format!("ses_{}", jose::random_id(18));
            sqlx::query(
                "INSERT INTO poppy_sessions (id, tenant_id, job_id, client_id, user_id, sid, agent_id, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(secs => $8)) \
                 ON CONFLICT (client_id, user_id, sid) DO NOTHING",
            )
            .bind(&id)
            .bind(tenant)
            .bind(job)
            .bind(client_id)
            .bind(user_id)
            .bind(sid)
            .bind(agent_id)
            .bind(st.cfg.poppy.session_ttl_seconds)
            .execute(&mut *tx)
            .await
            .map_err(|_| PoppyError::internal())?;
            // A concurrent first request may have won the insert: read the row either way.
            let row = sqlx::query(select)
                .bind(client_id)
                .bind(user_id)
                .bind(sid)
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| PoppyError::internal())?;
            touch_of(&row)?
        }
    };
    if touch.agent_id.is_none()
        && let Some(a) = agent_id
    {
        sqlx::query(
            "UPDATE poppy_sessions SET agent_id = $4 \
              WHERE client_id = $1 AND user_id = $2 AND sid = $3 AND agent_id IS NULL",
        )
        .bind(client_id)
        .bind(user_id)
        .bind(sid)
        .bind(a)
        .execute(&mut *tx)
        .await
        .map_err(|_| PoppyError::internal())?;
    }
    tx.commit().await.map_err(|_| PoppyError::internal())?;
    Ok(SessionTouch {
        agent_id: touch.agent_id.or_else(|| agent_id.map(str::to_string)),
        ..touch
    })
}

fn touch_of(row: &sqlx::postgres::PgRow) -> PoppyResult<SessionTouch> {
    Ok(SessionTouch {
        id: row.try_get("id").map_err(|_| PoppyError::internal())?,
        agent_id: row
            .try_get("agent_id")
            .map_err(|_| PoppyError::internal())?,
        ended: row
            .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("ended_at")
            .map_err(|_| PoppyError::internal())?
            .is_some()
            || row.try_get("expired").map_err(|_| PoppyError::internal())?,
    })
}

//! Poppy 1.0 Personal Agent identity (spec §4.1; port of chat-bridge `src/poppy/clients.ts`): the
//! `client_id` is an HTTPS URL serving a Client ID Metadata Document, and its `jwks_uri` holds the
//! public keys that sign the agent's client assertions and delegations. Nothing is registered ahead
//! of time — any agent that publishes those two documents may start a Session; abuse is bounded by
//! per-network rate limits, not by turning agents away.
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::error::{PoppyError, PoppyResult};
use super::jose::{self, Alg};
use crate::netguard;
use crate::state::AppState;

/// The algorithms a client assertion (RFC 7523) and a delegation accept (spec §4.1, §5.2).
pub const ASSERTION_ALGS: [Alg; 2] = [Alg::Es256, Alg::Ps384];

#[derive(Clone, Debug)]
pub struct PoppyClient {
    pub client_id: String,
    pub client_name: String,
    pub metadata: Value,
    pub jwks: Vec<Value>,
}

/// A `client_id` that may carry a Poppy document: an https URL with no userinfo, query or fragment.
pub fn check_client_url(raw: &str) -> PoppyResult<Url> {
    if raw.len() > 2048 {
        return Err(PoppyError::invalid_client("client_id is too long"));
    }
    let url = Url::parse(raw)
        .map_err(|_| PoppyError::invalid_client("client_id must be an https URL"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(PoppyError::invalid_client(
            "client_id must be an https URL with no credentials, query or fragment",
        ));
    }
    Ok(url)
}

/// `host[:port]` of a URL, the form `POPPY_ALLOW_INSECURE_CLIENT_HOSTS` names.
fn host_key(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{}:{port}", host.to_ascii_lowercase()),
        (Some(host), None) => host.to_ascii_lowercase(),
        (None, _) => String::new(),
    }
}

/// The same-host rule for `jwks_uri` and `redirect_uris` (spec §4.1): exact host and effective port
/// of the client_id, https only. The strictest reading — a document cannot point at keys somebody
/// else hosts.
fn same_host(client: &Url, raw: &Value) -> bool {
    let Some(raw) = raw.as_str() else {
        return false;
    };
    match Url::parse(raw) {
        Ok(u) => {
            u.scheme() == "https"
                && u.host_str().map(str::to_ascii_lowercase)
                    == client.host_str().map(str::to_ascii_lowercase)
                && u.port_or_known_default() == client.port_or_known_default()
        }
        Err(_) => false,
    }
}

fn parse_max_age(value: &str) -> Option<i64> {
    value.split(',').find_map(|part| {
        let part = part.trim();
        let rest = part.strip_prefix("max-age=")?;
        rest.trim().parse::<i64>().ok()
    })
}

/// One bounded JSON GET: no redirects, no proxy, a total timeout, a hard byte cap, and the body must
/// be a JSON object. `POPPY_ALLOW_INSECURE_CLIENT_HOSTS` hosts skip the public-address guard and may
/// trust `POPPY_CLIENT_CA_FILE` — LOCAL TESTS ONLY.
async fn fetch_json(st: &AppState, raw: &str) -> PoppyResult<(Value, Option<i64>)> {
    let cfg = &st.cfg.poppy;
    let url =
        Url::parse(raw).map_err(|_| PoppyError::invalid_client("client documents must be URLs"))?;
    let insecure = cfg
        .allow_insecure_client_hosts
        .iter()
        .any(|h| h == &host_key(&url));
    let timeout = Duration::from_millis(cfg.fetch_timeout_ms);
    let client = if insecure {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(timeout);
        if let Some(path) = &cfg.client_ca_file {
            let pem = std::fs::read(path)
                .map_err(|_| PoppyError::invalid_client("client document could not be fetched"))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .map_err(|_| PoppyError::invalid_client("client document could not be fetched"))?;
            builder = builder.add_root_certificate(cert);
        }
        builder
            .build()
            .map_err(|_| PoppyError::invalid_client("client document could not be fetched"))?
    } else {
        let checked = netguard::check_url(raw, &st.cfg.connector_policy, Uuid::nil())
            .map_err(|_| PoppyError::invalid_client("client_id must be a public https URL"))?;
        netguard::pinned_client(&checked, &st.cfg.connector_policy, Uuid::nil(), timeout)
            .await
            .map_err(|_| PoppyError::invalid_client("client document could not be fetched"))?
    };
    let mut resp = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "poppy client document fetch failed");
            PoppyError::invalid_client("client document could not be fetched")
        })?;
    if !resp.status().is_success() {
        return Err(PoppyError::invalid_client(
            "client document could not be fetched",
        ));
    }
    if resp
        .content_length()
        .is_some_and(|n| n > cfg.fetch_max_bytes as u64)
    {
        return Err(PoppyError::invalid_client(
            "client document is larger than the fetch cap",
        ));
    }
    let max_age = resp
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_max_age);
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| PoppyError::invalid_client("client document could not be fetched"))?
    {
        if body.len() + chunk.len() > cfg.fetch_max_bytes {
            return Err(PoppyError::invalid_client(
                "client document is larger than the fetch cap",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| PoppyError::invalid_client("client document is not JSON"))?;
    Ok((value, max_age))
}

/// The clamped cache lifetime: the document's own age (min of what we know), clamped to
/// `[client_cache_min, client_cache_max]` so a removed key stops being trusted within the hour.
fn clamp_ttl(st: &AppState, ages: &[Option<i64>]) -> i64 {
    let cfg = &st.cfg.poppy;
    let known: Vec<i64> = ages.iter().filter_map(|a| *a).collect();
    let age = known
        .into_iter()
        .min()
        .unwrap_or(cfg.client_cache_max_seconds);
    age.clamp(cfg.client_cache_min_seconds, cfg.client_cache_max_seconds)
}

async fn fetch_and_store(st: &AppState, client_id: &str) -> PoppyResult<PoppyClient> {
    let url = check_client_url(client_id)?;
    let (doc, doc_age) = fetch_json(st, client_id).await?;
    if doc.get("client_id").and_then(Value::as_str) != Some(client_id) {
        return Err(PoppyError::invalid_client(
            "client metadata client_id does not equal its URL",
        ));
    }
    let jwks_uri = doc.get("jwks_uri").cloned().unwrap_or(Value::Null);
    if !same_host(&url, &jwks_uri) {
        return Err(PoppyError::invalid_client(
            "jwks_uri must be an https URL on the client_id host",
        ));
    }
    if let Some(redirects) = doc.get("redirect_uris") {
        let ok = redirects
            .as_array()
            .is_some_and(|list| list.iter().all(|u| same_host(&url, u)));
        if !ok {
            return Err(PoppyError::invalid_client(
                "redirect_uris must be https URLs on the client_id host",
            ));
        }
    }
    if let Some(method) = doc.get("token_endpoint_auth_method")
        && method.as_str() != Some("private_key_jwt")
    {
        return Err(PoppyError::invalid_client(
            "token_endpoint_auth_method must be private_key_jwt",
        ));
    }
    let (jwks_doc, jwks_age) = fetch_json(st, jwks_uri.as_str().unwrap_or_default()).await?;
    let keys: Vec<Value> = jwks_doc
        .get("keys")
        .and_then(Value::as_array)
        .filter(|k| k.iter().all(Value::is_object))
        .cloned()
        .ok_or_else(|| PoppyError::invalid_client("jwks_uri did not return a JWK Set"))?;
    if keys.iter().any(jose::has_private_members) {
        return Err(PoppyError::invalid_client(
            "jwks_uri contains a private key",
        ));
    }
    let name = doc
        .get("client_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().take(80).collect::<String>())
        .unwrap_or_else(|| url.host_str().unwrap_or_default().to_string());
    let ttl = clamp_ttl(st, &[doc_age, jwks_age]);
    sqlx::query(
        "INSERT INTO poppy_clients (client_id, client_name, metadata, jwks, fetched_at, expires_at, jwks_refetched_at) \
         VALUES ($1, $2, $3, $4, now(), now() + make_interval(secs => $5), now()) \
         ON CONFLICT (client_id) DO UPDATE SET \
           client_name = EXCLUDED.client_name, metadata = EXCLUDED.metadata, jwks = EXCLUDED.jwks, \
           fetched_at = EXCLUDED.fetched_at, expires_at = EXCLUDED.expires_at, \
           jwks_refetched_at = EXCLUDED.jwks_refetched_at",
    )
    .bind(client_id)
    .bind(&name)
    .bind(&doc)
    .bind(Value::Array(keys.clone()))
    .bind(ttl)
    .execute(&st.db)
    .await
    .map_err(|_| PoppyError::internal())?;
    Ok(PoppyClient {
        client_id: client_id.to_string(),
        client_name: name,
        metadata: doc,
        jwks: keys,
    })
}

/// Resolve a client: the cached row while fresh, else the document (charging the per-network
/// new-client window first, so a refused one costs no fetch and no row).
pub async fn resolve_client(
    st: &AppState,
    client_id: &str,
    ip_hash: &str,
) -> PoppyResult<PoppyClient> {
    check_client_url(client_id)?;
    let row = sqlx::query(
        "SELECT client_id, client_name, metadata, jwks, expires_at > now() AS fresh \
           FROM poppy_clients WHERE client_id = $1",
    )
    .bind(client_id)
    .fetch_optional(&st.db)
    .await
    .map_err(|_| PoppyError::internal())?;
    if let Some(row) = row {
        let fresh: bool = row.try_get("fresh").unwrap_or(false);
        if fresh {
            let jwks: Value = row.try_get("jwks").unwrap_or(Value::Array(Vec::new()));
            return Ok(PoppyClient {
                client_id: client_id.to_string(),
                client_name: row
                    .try_get::<Option<String>, _>("client_name")
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| {
                        Url::parse(client_id)
                            .map(|u| host_key(&u))
                            .unwrap_or_default()
                    }),
                metadata: row
                    .try_get("metadata")
                    .map_err(|_| PoppyError::internal())?,
                jwks: jwks.as_array().cloned().unwrap_or_default(),
            });
        }
    } else {
        let key = format!("poppy-ip-newclient:{ip_hash}");
        if let Some(retry) = crate::conversations::webchat_sessions::hit(
            &st.db,
            &key,
            600,
            st.cfg.poppy.new_clients_per_ip,
        )
        .await
        .map_err(|_| PoppyError::internal())?
        {
            return Err(PoppyError::rate_limited(retry));
        }
    }
    fetch_and_store(st, client_id).await
}

/// The keys that may have signed a JWS: matching key type and an optional kid (a key with no `alg`
/// or `use` is still a candidate, as the validator allows).
pub fn candidate_keys(keys: &[Value], alg: Alg, kid: Option<&str>) -> Vec<Value> {
    let kty = match alg {
        Alg::Es256 => "EC",
        Alg::Ps384 => "RSA",
    };
    keys.iter()
        .filter(|k| k.get("kty").and_then(Value::as_str) == Some(kty))
        .filter(|k| {
            k.get("alg")
                .and_then(Value::as_str)
                .is_none_or(|a| a == alg.as_str())
        })
        .filter(|k| {
            k.get("use")
                .and_then(Value::as_str)
                .is_none_or(|u| u == "sig")
        })
        .filter(|k| kid.is_none_or(|want| k.get("kid").and_then(Value::as_str) == Some(want)))
        .cloned()
        .collect()
}

/// Refetch the JWKS at most once per client per `jwks_refetch_seconds`: the claim is one UPDATE, so
/// two concurrent requests cannot both win it, and a stream of bad assertions cannot flood the
/// agent's server.
pub async fn refetch_jwks_once(st: &AppState, client: &PoppyClient) -> Option<Vec<Value>> {
    let claimed = sqlx::query(
        "UPDATE poppy_clients SET jwks_refetched_at = now() \
          WHERE client_id = $1 \
            AND (jwks_refetched_at IS NULL \
                 OR jwks_refetched_at < now() - make_interval(secs => $2)) \
          RETURNING client_id",
    )
    .bind(&client.client_id)
    .bind(st.cfg.poppy.jwks_refetch_seconds)
    .fetch_optional(&st.db)
    .await
    .ok()
    .flatten()?;
    let _ = claimed;
    let jwks_uri = client.metadata.get("jwks_uri")?.as_str()?.to_string();
    let (doc, _) = fetch_json(st, &jwks_uri).await.ok()?;
    let keys: Vec<Value> = doc.get("keys")?.as_array()?.clone();
    if keys.iter().any(jose::has_private_members) {
        return None;
    }
    sqlx::query("UPDATE poppy_clients SET jwks = $2 WHERE client_id = $1")
        .bind(&client.client_id)
        .bind(Value::Array(keys.clone()))
        .execute(&st.db)
        .await
        .ok()?;
    Some(keys)
}

static LAST_PURGE: AtomicI64 = AtomicI64::new(0);

async fn maybe_purge(db: &PgPool, now: i64) {
    let last = LAST_PURGE.load(Ordering::Relaxed);
    if now - last < 60 {
        return;
    }
    if LAST_PURGE
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = sqlx::query("DELETE FROM poppy_jti WHERE expires_at < now()")
        .execute(db)
        .await;
}

/// Consume a client-assertion `jti`: one atomic insert-if-absent. A database failure THROWS (the
/// caller refuses) rather than accepting a proof it could not check.
async fn consume_jti(
    db: &PgPool,
    kind: &str,
    scope_key: &str,
    jti: &str,
    expires_at: i64,
) -> PoppyResult<bool> {
    let rows = sqlx::query(
        "INSERT INTO poppy_jti (kind, scope_key, jti, expires_at) \
         VALUES ($1, $2, $3, to_timestamp($4)) \
         ON CONFLICT (kind, scope_key, jti) DO NOTHING \
         RETURNING jti",
    )
    .bind(kind)
    .bind(scope_key)
    .bind(jti)
    .bind(expires_at)
    .fetch_optional(db)
    .await
    .map_err(|_| PoppyError::internal())?;
    maybe_purge(db, now_unix()).await;
    Ok(rows.is_some())
}

pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Verify a client assertion (spec §4.1, RFC 7523): signed by a key from the client's `jwks_uri`,
/// `iss = sub = client_id`, `aud` the company's issuer as ONE string, a lifetime of at most five
/// minutes, and a `jti` of at least 128 bits refused the second time for this client until it expires.
pub async fn verify_client_assertion(
    st: &AppState,
    token: &str,
    client: &PoppyClient,
    issuer: &str,
    now: i64,
) -> PoppyResult<()> {
    let jwt = jose::decode_jwt(token)
        .ok_or_else(|| PoppyError::invalid_client("client assertion is not a JWT"))?;
    let alg = jwt
        .header
        .get("alg")
        .and_then(Value::as_str)
        .and_then(Alg::parse)
        .filter(|a| ASSERTION_ALGS.contains(a))
        .ok_or_else(|| PoppyError::invalid_client("client assertion alg not accepted"))?;
    if let Some(typ) = jwt.header.get("typ").and_then(Value::as_str)
        && !matches!(typ, "JWT" | "jwt" | "client-authentication+jwt")
    {
        return Err(PoppyError::invalid_client(
            "client assertion typ not accepted",
        ));
    }
    let kid = jwt.header.get("kid").and_then(Value::as_str);
    let mut keys = candidate_keys(&client.jwks, alg, kid);
    if keys.is_empty()
        && kid.is_some()
        && let Some(fresh) = refetch_jwks_once(st, client).await
    {
        keys = candidate_keys(&fresh, alg, kid);
    }
    if keys.is_empty() || !keys.iter().any(|k| jose::verify_signature(alg, k, token)) {
        return Err(PoppyError::invalid_client(
            "client assertion signature does not verify",
        ));
    }
    let p = &jwt.payload;
    if p.get("iss").and_then(Value::as_str) != Some(client.client_id.as_str()) {
        return Err(PoppyError::invalid_client(
            "client assertion iss is not the client_id",
        ));
    }
    if p.get("sub").and_then(Value::as_str) != Some(client.client_id.as_str()) {
        return Err(PoppyError::invalid_client(
            "client assertion sub is not the client_id",
        ));
    }
    if p.get("aud").and_then(Value::as_str) != Some(issuer) {
        return Err(PoppyError::invalid_client(format!(
            "client assertion aud must be exactly {issuer}"
        )));
    }
    let skew = st.cfg.poppy.clock_skew_seconds;
    let num = |k: &str| p.get(k).and_then(Value::as_i64);
    let (Some(iat), Some(exp)) = (num("iat"), num("exp")) else {
        return Err(PoppyError::invalid_client(
            "client assertion needs numeric iat and exp",
        ));
    };
    if exp - iat > 300 || exp <= iat {
        return Err(PoppyError::invalid_client(
            "client assertion exp must be after iat and at most five minutes later",
        ));
    }
    if exp < now - skew {
        return Err(PoppyError::invalid_client("client assertion has expired"));
    }
    if iat > now + skew {
        return Err(PoppyError::invalid_client(
            "client assertion iat is in the future",
        ));
    }
    if let Some(nbf) = p.get("nbf").and_then(Value::as_i64)
        && nbf > now + skew
    {
        return Err(PoppyError::invalid_client(
            "client assertion is not yet valid",
        ));
    }
    let jti = p
        .get("jti")
        .and_then(Value::as_str)
        .filter(|j| (22..=256).contains(&j.len()))
        .ok_or_else(|| {
            PoppyError::invalid_client("client assertion jti must carry at least 128 bits")
        })?;
    if !consume_jti(
        &st.db,
        "client_assertion",
        &client.client_id,
        jti,
        exp + skew,
    )
    .await?
    {
        return Err(PoppyError::invalid_client(
            "client assertion jti was already used",
        ));
    }
    Ok(())
}

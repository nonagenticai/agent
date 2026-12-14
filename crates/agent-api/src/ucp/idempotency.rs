//! Idempotency-Key for the state-changing UCP operations (port of chat-bridge
//! `src/ucp/idempotency.ts`): when a key is sent, the result is stored for
//! `ucp.idempotency_ttl_seconds` (24h), a request with the same key and the same payload gets the
//! stored response back byte for byte, and the same key with a different payload is 409. The key
//! is OPTIONAL (a SHOULD); a request without one simply runs.
//!
//! Claim-then-run: the row is inserted BEFORE the operation (status NULL), so two concurrent
//! requests with one key cannot both run — the second sees the in-flight row and is refused 409.
//! Only a FINAL answer is stored. A 5xx, a 429, and a business outcome that tells the platform to
//! retry soon (`Result.retryable`) are released instead (the row is deleted).

use sqlx::{PgPool, Row};

use crate::site_channel::sha256_hex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Run,
    Replay { status: i32, body: String },
    Conflict { reason: &'static str },
}

/// The payload the match is judged on: method, path and the body as JSON with keys sorted (so a
/// client that re-serialises the same object in another key order is the same request), or the
/// raw text when it is not JSON.
pub fn fingerprint(method: &str, path: &str, body: Option<&[u8]>) -> String {
    let text = body
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let canon = if text.is_empty() {
        String::new()
    } else {
        match serde_json::from_str::<serde_json::Value>(&text) {
            // serde_json's default map is a BTreeMap, so re-serialising sorts every object's keys.
            Ok(value) => serde_json::to_string(&value).unwrap_or_else(|_| text.clone()),
            Err(_) => text.clone(),
        }
    };
    sha256_hex(&format!("{method} {path}\n{canon}"))
}

/// A valid key: 1-255 printable ASCII characters (no spaces).
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 255 && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Claim the key for this request. An expired row is reclaimed in the same statement.
pub async fn claim(
    pool: &PgPool,
    scope: &str,
    key: &str,
    fp: &str,
    ttl_seconds: i64,
) -> Result<Claim, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO ucp_idempotency (scope, key, fingerprint, expires_at) \
         VALUES ($1, $2, $3, now() + (($4::bigint)::double precision * interval '1 second')) \
         ON CONFLICT (scope, key) DO UPDATE \
           SET fingerprint = EXCLUDED.fingerprint, status = NULL, response = NULL, \
               created_at = now(), expires_at = EXCLUDED.expires_at \
         WHERE ucp_idempotency.expires_at < now() \
         RETURNING key",
    )
    .bind(scope)
    .bind(key)
    .bind(fp)
    .bind(ttl_seconds)
    .fetch_optional(pool)
    .await?;
    if inserted.is_some() {
        return Ok(Claim::Run);
    }
    let row = sqlx::query(
        "SELECT fingerprint, status, response FROM ucp_idempotency WHERE scope = $1 AND key = $2",
    )
    .bind(scope)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(Claim::Conflict {
            reason: "in_flight",
        });
    };
    let stored_fp: String = row.get("fingerprint");
    let status: Option<i32> = row.get("status");
    let response: Option<String> = row.get("response");
    if stored_fp != fp {
        return Ok(Claim::Conflict { reason: "mismatch" });
    }
    match (status, response) {
        (Some(status), Some(body)) => Ok(Claim::Replay { status, body }),
        _ => Ok(Claim::Conflict {
            reason: "in_flight",
        }),
    }
}

pub async fn release(pool: &PgPool, scope: &str, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM ucp_idempotency WHERE scope = $1 AND key = $2 AND status IS NULL")
        .bind(scope)
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn finish(
    pool: &PgPool,
    scope: &str,
    key: &str,
    status: i32,
    body: &str,
) -> Result<(), sqlx::Error> {
    if status >= 500 || status == 429 {
        return release(pool, scope, key).await;
    }
    sqlx::query(
        "UPDATE ucp_idempotency SET status = $3, response = $4 \
         WHERE scope = $1 AND key = $2 AND status IS NULL",
    )
    .bind(scope)
    .bind(key)
    .bind(status)
    .bind(body)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_ignores_key_order_and_any_value_change_changes_it() {
        let enc = |v: &serde_json::Value| serde_json::to_vec(v).unwrap();
        let a = fingerprint(
            "POST",
            "/ucp/checkout-sessions",
            Some(enc(&serde_json::json!({"a": 1, "b": {"c": 2, "d": 3}})).as_slice()),
        );
        let reordered = fingerprint(
            "POST",
            "/ucp/checkout-sessions",
            Some(br#"{"b":{"d":3,"c":2},"a":1}"#.as_slice()),
        );
        assert_eq!(a, reordered);
        let changed = fingerprint(
            "POST",
            "/ucp/checkout-sessions",
            Some(
                serde_json::json!({"a": 1, "b": {"c": 2, "d": 4}})
                    .to_string()
                    .into_bytes()
                    .as_slice(),
            ),
        );
        assert_ne!(a, changed);
        assert_ne!(
            a,
            fingerprint(
                "PUT",
                "/ucp/checkout-sessions",
                Some(enc(&serde_json::json!({"a": 1, "b": {"c": 2, "d": 3}})).as_slice())
            )
        );
        assert_ne!(
            a,
            fingerprint(
                "POST",
                "/ucp/x",
                Some(enc(&serde_json::json!({"a": 1, "b": {"c": 2, "d": 3}})).as_slice())
            )
        );
    }

    #[test]
    fn keys_are_printable_and_bounded() {
        assert!(valid_key("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!valid_key(""));
        assert!(!valid_key("a b"));
        assert!(!valid_key(&"x".repeat(256)));
    }
}

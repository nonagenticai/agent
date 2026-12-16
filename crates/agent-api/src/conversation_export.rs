//! Web presence: mirror conversations of mapped jobs into the conveyor transcript store.
//!
//! `conversation_export_target` names the agent (tenant, job) pairs exported to a conveyor tenant.
//! `conversations::store::append_client` queues every customer/agent/staff message of a mapped job
//! in the same transaction as the message (migration 0281); this module is the sweeper that
//! claims due rows (`agent_claim_conversation_export`, SECURITY DEFINER, the 0206 claim shape),
//! writes them with `conversations.upsert` + `conversations.import_turns`, and marks each row sent.
//! An export failure never touches the customer turn: the row stays pending and retries with
//! backoff, up to [`MAX_ATTEMPTS`].
use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{FromRow, Row};
use uuid::Uuid;

use crate::conversations::webchat_sessions::WebChatAttribution;
use crate::conveyor::ConveyorClient;
use crate::error::ApiResult;
use crate::state::AppState;

/// How often the sweeper runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(10);
/// How long one claim holds its rows (one batch of conveyor calls).
pub const LEASE_SECS: i32 = 120;
/// Rows claimed per sweep.
pub const BATCH: i32 = 100;
/// Attempts before a message is marked failed.
pub const MAX_ATTEMPTS: i32 = 8;

/// One claimed outbox row, joined with its job's conveyor tenant mapping.
#[derive(Debug, Clone, FromRow)]
pub struct Claimed {
    pub tenant_id: Uuid,
    pub job_id: Uuid,
    pub conversation_id: String,
    pub message_id: Uuid,
    pub seq: i64,
    pub role: String,
    pub body: String,
    pub at_ms: i64,
    pub conveyor_tenant_id: Uuid,
    pub claim: Uuid,
    pub attempts: i32,
}

/// Spawn the per-replica sweeper:
pub fn spawn(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(e) = sweep_once(&st).await {
                tracing::warn!(error = %format!("{e:#}"), "conversation_export_sweep_failed");
            }
        }
    })
}

/// Claim one batch of due messages and export them; how many rows were processed.
pub async fn sweep_once(st: &AppState) -> ApiResult<usize> {
    let rows: Vec<Claimed> = sqlx::query_as(
        "SELECT tenant_id, job_id, conversation_id, message_id, seq, role, body, at_ms, \
                conveyor_tenant_id, claim, attempts \
           FROM agent_claim_conversation_export($1, $2)",
    )
    .bind(BATCH)
    .bind(LEASE_SECS)
    .fetch_all(&st.db)
    .await?;
    let mut groups: BTreeMap<(Uuid, Uuid, String, Uuid), Vec<Claimed>> = BTreeMap::new();
    for row in rows {
        groups
            .entry((
                row.tenant_id,
                row.job_id,
                row.conversation_id.clone(),
                row.conveyor_tenant_id,
            ))
            .or_default()
            .push(row);
    }
    let mut processed = 0;
    for ((tenant, job, conversation, conveyor_tenant), mut messages) in groups {
        messages.sort_by_key(|m| m.seq);
        match export_group(st, tenant, job, &conversation, conveyor_tenant, &messages).await {
            Ok(()) => mark_sent(st, tenant, job, &conversation, &messages).await,
            Err(e) => {
                let error = e.to_string();
                tracing::warn!(
                    tenant = %tenant,
                    conversation = %conversation,
                    error = %error,
                    "conversation_export_failed"
                );
                mark_failed(st, tenant, job, &conversation, &messages, &error).await;
            }
        }
        processed += messages.len();
    }
    Ok(processed)
}

async fn export_group(
    st: &AppState,
    tenant: Uuid,
    job: Uuid,
    conversation: &str,
    conveyor_tenant: Uuid,
    messages: &[Claimed],
) -> Result<(), String> {
    let mut tx = crate::conversations::store::begin_job(&st.db, tenant, job)
        .await
        .map_err(|e| e.to_string())?;
    let meta = sqlx::query(
        "SELECT c.channel, c.customer_id, s.origin, s.landing_url, s.referrer_url, \
                s.utm_source, s.utm_medium, s.utm_campaign, s.utm_term, s.utm_content \
           FROM conversation c \
           LEFT JOIN LATERAL ( \
                SELECT origin, landing_url, referrer_url, utm_source, utm_medium, utm_campaign, utm_term, utm_content \
                  FROM web_chat_session s \
                 WHERE s.tenant_id = c.tenant_id AND s.job_id = c.job_id \
                   AND s.conversation_id = c.conversation_id \
                 ORDER BY s.created_at LIMIT 1 \
           ) s ON true \
          WHERE c.job_id = $1 AND c.conversation_id = $2",
    )
    .bind(job)
    .bind(conversation)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let (channel, customer_id, attribution) = match meta {
        Some(row) => {
            let text = |col: &str| -> Option<String> {
                row.try_get::<Option<String>, _>(col).ok().flatten()
            };
            let channel = row
                .try_get::<Option<String>, _>("channel")
                .ok()
                .flatten()
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| "web_chat".to_owned());
            let customer_id = row
                .try_get::<Option<String>, _>("customer_id")
                .ok()
                .flatten();
            let attribution = WebChatAttribution {
                landing_url: text("landing_url"),
                referrer_url: text("referrer_url"),
                utm_source: text("utm_source"),
                utm_medium: text("utm_medium"),
                utm_campaign: text("utm_campaign"),
                utm_term: text("utm_term"),
                utm_content: text("utm_content"),
            };
            (channel, customer_id, Some((text("origin"), attribution)))
        }
        None => ("web_chat".to_owned(), None, None),
    };
    let token_map = std::env::var("CONVERSATION_EXPORT_CONVEYOR_TOKENS").ok();
    let legacy_token = std::env::var("CONVERSATION_EXPORT_CONVEYOR_TOKEN").ok();
    let client = match select_export_token(
        conveyor_tenant,
        token_map.as_deref(),
        legacy_token.as_deref(),
    ) {
        Some(token) => ConveyorClient::for_tenant_with_token(st, conveyor_tenant, token)
            .map_err(|e| e.to_string())?,
        None => ConveyorClient::for_tenant(st, conveyor_tenant)
            .await
            .map_err(|e| e.to_string())?,
    };
    let mut export_meta = json!({
        "source": "agent",
        "agent_tenant_id": tenant.to_string(),
        "agent_job_id": job.to_string(),
    });
    if let Some((origin, attribution)) = attribution.as_ref() {
        session_meta_mut(&mut export_meta, origin.as_deref(), attribution);
    }
    let upsert = json!({
        "external_id": conversation,
        "channel": channel,
        "external_customer_ref": customer_id,
        "meta": export_meta,
    });
    client
        .invoke_action(
            "conversations.upsert",
            upsert,
            Some(&format!("agent-export:{conversation}")),
        )
        .await
        .map_err(|e| format!("upsert: {e}"))?;
    let turns: Vec<Value> = messages
        .iter()
        .map(|m| {
            json!({
                "seq": m.seq,
                "role": conveyor_role(&m.role),
                "body": m.body,
                "meta": {
                    "agent_message_id": m.message_id.to_string(),
                    "agent_role": m.role,
                    "at_ms": m.at_ms,
                },
            })
        })
        .collect();
    let highest = messages.last().map(|m| m.seq).unwrap_or(0);
    client
        .invoke_action(
            "conversations.import_turns",
            json!({ "external_id": conversation, "turns": turns }),
            Some(&format!("agent-export-turns:{conversation}:{highest}")),
        )
        .await
        .map_err(|e| format!("import_turns: {e}"))?;
    Ok(())
}

/// Add the web session's origin and attribution to a conversation upsert's `meta`. Only non-blank values
/// are written; a conversation with no web chat session keeps the base meta.
fn session_meta_mut(meta: &mut Value, origin: Option<&str>, attribution: &WebChatAttribution) {
    if let Some(origin) = origin.map(str::trim).filter(|o| !o.is_empty()) {
        meta["origin"] = json!(origin);
    }
    for (key, value) in [
        ("landing_url", &attribution.landing_url),
        ("referrer_url", &attribution.referrer_url),
        ("utm_source", &attribution.utm_source),
        ("utm_medium", &attribution.utm_medium),
        ("utm_campaign", &attribution.utm_campaign),
        ("utm_term", &attribution.utm_term),
        ("utm_content", &attribution.utm_content),
    ] {
        if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            meta[key] = json!(v);
        }
    }
}

/// The Conveyor bearer for `conveyor_tenant`: a per-tenant JSON map (`CONVERSATION_EXPORT_CONVEYOR_TOKENS`,
/// keyed by conveyor tenant UUID) when configured, else the legacy single `CONVERSATION_EXPORT_CONVEYOR_TOKEN`.
/// Conveyor resolves a licence bearer's tenant from the token, never the header, so one token cannot export to
/// another tenant's header; a map that is set but has no entry for the tenant returns `None` (the caller falls
/// back to minting, never to another tenant's token).
fn select_export_token(
    conveyor_tenant: Uuid,
    tokens_json: Option<&str>,
    legacy: Option<&str>,
) -> Option<String> {
    if let Some(raw) = tokens_json.map(str::trim).filter(|s| !s.is_empty()) {
        let map: BTreeMap<String, String> = match serde_json::from_str(raw) {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(error = %e, "CONVERSATION_EXPORT_CONVEYOR_TOKENS is not a JSON map");
                return None;
            }
        };
        let want = conveyor_tenant.to_string();
        return map
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&want))
            .map(|(_, v)| v.trim().to_owned())
            .filter(|t| !t.is_empty());
    }
    legacy
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

fn conveyor_role(role: &str) -> &'static str {
    match role {
        "customer" => "user",
        "agent" | "staff" => "assistant",
        "system" => "system",
        _ => "user",
    }
}

async fn mark_sent(
    st: &AppState,
    tenant: Uuid,
    job: Uuid,
    conversation: &str,
    messages: &[Claimed],
) {
    let Ok(mut tx) = crate::conversations::store::begin_job(&st.db, tenant, job).await else {
        return;
    };
    for m in messages {
        let _ = sqlx::query(
            "UPDATE conversation_export_outbox \
                SET state = 'sent', sent_at = now(), claim = NULL, last_error = NULL \
              WHERE job_id = $1 AND conversation_id = $2 AND message_id = $3 AND claim = $4",
        )
        .bind(job)
        .bind(conversation)
        .bind(m.message_id)
        .bind(m.claim)
        .execute(&mut *tx)
        .await;
    }
    let _ = tx.commit().await;
}

async fn mark_failed(
    st: &AppState,
    tenant: Uuid,
    job: Uuid,
    conversation: &str,
    messages: &[Claimed],
    error: &str,
) {
    let Ok(mut tx) = crate::conversations::store::begin_job(&st.db, tenant, job).await else {
        return;
    };
    for m in messages {
        let failed = m.attempts >= MAX_ATTEMPTS;
        let backoff = 30i64
            .saturating_mul(1i64 << (m.attempts.clamp(1, 7) - 1))
            .min(3600);
        let _ = sqlx::query(
            "UPDATE conversation_export_outbox \
                SET state = CASE WHEN $5 THEN 'failed' ELSE 'pending' END, \
                    claim = NULL, \
                    due_at = CASE WHEN $5 THEN due_at ELSE now() + make_interval(secs => $6) END, \
                    last_error = $7 \
              WHERE job_id = $1 AND conversation_id = $2 AND message_id = $3 AND claim = $4",
        )
        .bind(job)
        .bind(conversation)
        .bind(m.message_id)
        .bind(m.claim)
        .bind(failed)
        .bind(backoff as f64)
        .bind(error.chars().take(500).collect::<String>())
        .execute(&mut *tx)
        .await;
    }
    let _ = tx.commit().await;
}

#[cfg(test)]
mod tests {
    use super::{WebChatAttribution, select_export_token, session_meta_mut};
    use serde_json::json;

    #[test]
    fn per_tenant_token_map_selects_the_matching_tenant_and_never_legacy() {
        let a = uuid::Uuid::from_u128(1);
        let b = uuid::Uuid::from_u128(2);
        let map = format!(r#"{{"{}":"token-a","{}":"token-b"}}"#, a, b);
        assert_eq!(
            select_export_token(a, Some(&map), Some("legacy")),
            Some("token-a".into())
        );
        assert_eq!(
            select_export_token(b, Some(&map), Some("legacy")),
            Some("token-b".into())
        );
        let only_a = format!(r#"{{"{}":"token-a"}}"#, a);
        assert_eq!(select_export_token(b, Some(&only_a), Some("legacy")), None);
        assert_eq!(
            select_export_token(a, Some("not json"), Some("legacy")),
            None
        );
    }

    #[test]
    fn legacy_token_is_used_only_without_a_map() {
        let a = uuid::Uuid::from_u128(1);
        assert_eq!(
            select_export_token(a, None, Some(" legacy ")),
            Some("legacy".into())
        );
        assert_eq!(
            select_export_token(a, Some("  "), Some("legacy")),
            Some("legacy".into())
        );
        assert_eq!(select_export_token(a, None, Some("  ")), None);
    }

    #[test]
    fn export_meta_carries_origin_and_attribution_and_omits_blanks() {
        let mut meta = json!({"source": "agent"});
        let attr = WebChatAttribution {
            landing_url: Some("https://nonagentic.ai/pricing".into()),
            referrer_url: None,
            utm_source: Some("newsletter".into()),
            utm_medium: None,
            utm_campaign: Some("launch".into()),
            utm_term: Some("  ".into()),
            utm_content: None,
        };
        session_meta_mut(&mut meta, Some("https://nonagentic.ai"), &attr);
        assert_eq!(meta["origin"], "https://nonagentic.ai");
        assert_eq!(meta["landing_url"], "https://nonagentic.ai/pricing");
        assert_eq!(meta["utm_source"], "newsletter");
        assert_eq!(meta["utm_campaign"], "launch");
        assert!(meta.get("referrer_url").is_none());
        assert!(meta.get("utm_term").is_none());
        let mut bare = json!({"source": "agent"});
        session_meta_mut(&mut bare, Some("  "), &WebChatAttribution::default());
        assert_eq!(bare, json!({"source": "agent"}));
    }
}

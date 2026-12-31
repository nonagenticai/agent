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
use sha2::{Digest, Sha256};
use sqlx::{FromRow, Row};
use uuid::Uuid;

use crate::conversations::surface;
use crate::conversations::webchat_sessions::WebChatAttribution;
use crate::conveyor::ConveyorClient;
use crate::error::ApiResult;
use crate::interaction::a2ui::SurfaceSnapshot;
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
    // Stored A2UI surfaces (validated/live only, same caps as replay), per-message grounding citations and
    // attachment references: extra export material only; the base meta fields stay unchanged.
    let surfaces = surface::load_conn(&mut tx, conversation)
        .await
        .map_err(|e| e.to_string())?;
    let message_ids: Vec<Uuid> = messages.iter().map(|m| m.message_id).collect();
    let mut citations: BTreeMap<Uuid, Value> = BTreeMap::new();
    if !message_ids.is_empty() {
        let rows = sqlx::query(
            "SELECT message_id, sources FROM answer_grounding WHERE message_id = ANY($1)",
        )
        .bind(&message_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        for row in rows {
            let message_id: Uuid = row.try_get("message_id").map_err(|e| e.to_string())?;
            let sources: Value = row.try_get("sources").map_err(|e| e.to_string())?;
            if sources.as_array().is_some_and(|items| !items.is_empty()) {
                citations.insert(message_id, sources);
            }
        }
    }
    let mut attachments: BTreeMap<Uuid, Vec<Value>> = BTreeMap::new();
    if !message_ids.is_empty() {
        let rows = sqlx::query(
            "SELECT id, message_id, media_type, display_name, byte_size, width, height \
               FROM conversation_attachment \
              WHERE message_id = ANY($1) AND deleted_at IS NULL \
              ORDER BY created_at, id",
        )
        .bind(&message_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        for row in rows {
            let message_id: Uuid = row.try_get("message_id").map_err(|e| e.to_string())?;
            let width: Option<i32> = row.try_get("width").map_err(|e| e.to_string())?;
            let height: Option<i32> = row.try_get("height").map_err(|e| e.to_string())?;
            let reference = crate::attachments::AttachmentRef {
                id: row.try_get("id").map_err(|e| e.to_string())?,
                media_type: row.try_get("media_type").map_err(|e| e.to_string())?,
                display_name: row.try_get("display_name").map_err(|e| e.to_string())?,
                byte_size: row.try_get("byte_size").map_err(|e| e.to_string())?,
                width,
                height,
            };
            let value = serde_json::to_value(&reference).map_err(|e| e.to_string())?;
            attachments.entry(message_id).or_default().push(value);
        }
    }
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
    surfaces_meta_mut(&mut export_meta, &surfaces);
    let upsert = json!({
        "external_id": conversation,
        "channel": channel,
        "external_customer_ref": customer_id,
        "meta": export_meta,
    });
    let upsert_key = upsert_idempotency_key(conversation, &upsert);
    client
        .invoke_action("conversations.upsert", upsert, Some(&upsert_key))
        .await
        .map_err(|e| format!("upsert: {e}"))?;
    let turns: Vec<Value> = messages
        .iter()
        .map(|m| {
            let meta = turn_meta(
                m,
                citations.get(&m.message_id),
                attachments
                    .get(&m.message_id)
                    .map_or(&[][..], Vec::as_slice),
            );
            json!({
                "seq": m.seq,
                "role": conveyor_role(&m.role),
                "body": m.body,
                "meta": meta,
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

/// The idempotency key of one conversation upsert. A conversation's payload changes when a later
/// message exports it again with new `meta` (for example a `contact_card` surface stored after the
/// first turn); a key fixed to the conversation alone makes the Conveyor action refuse the changed
/// payload (`conveyor_action_refused`). Hashing the serialized payload keeps an identical retry
/// deduplicated while a changed payload gets its own key.
fn upsert_idempotency_key(conversation: &str, upsert: &Value) -> String {
    let bytes = serde_json::to_vec(upsert).unwrap_or_default();
    let hash = hex::encode(Sha256::digest(&bytes));
    format!("agent-export:{conversation}:{}", &hash[..16])
}

/// Add the conversation's stored A2UI surfaces to an upsert's `meta` (`surfaces: [{surfaceId, operations}]`),
/// only when any exist; the base meta keys are unchanged.
fn surfaces_meta_mut(meta: &mut Value, surfaces: &[SurfaceSnapshot]) {
    if surfaces.is_empty() {
        return;
    }
    meta["surfaces"] = Value::Array(
        surfaces
            .iter()
            .map(|s| json!({"surfaceId": s.surface_id, "operations": s.operations}))
            .collect(),
    );
}

/// One exported turn's `meta`: the base message fields plus, when present, the reply's grounding citations and
/// the message's live attachment references. Existing fields keep their exact shape.
fn turn_meta(m: &Claimed, citations: Option<&Value>, attachments: &[Value]) -> Value {
    let mut meta = json!({
        "agent_message_id": m.message_id.to_string(),
        "agent_role": m.role,
        "at_ms": m.at_ms,
    });
    if let Some(citations) = citations {
        meta["citations"] = citations.clone();
    }
    if !attachments.is_empty() {
        meta["attachments"] = Value::Array(attachments.to_vec());
    }
    meta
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
    use super::{
        Claimed, WebChatAttribution, select_export_token, session_meta_mut, surfaces_meta_mut,
        turn_meta, upsert_idempotency_key,
    };
    use crate::interaction::a2ui::SurfaceSnapshot;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn upsert_key_tracks_the_payload_not_only_the_conversation() {
        let base = json!({"external_id": "conv-1", "meta": {"source": "agent"}});
        let same = json!({"external_id": "conv-1", "meta": {"source": "agent"}});
        let with_surface = json!({"external_id": "conv-1", "meta": {"source": "agent", "surfaces": [{"surfaceId": "contact_card"}]}});
        assert_eq!(
            upsert_idempotency_key("conv-1", &base),
            upsert_idempotency_key("conv-1", &same)
        );
        assert_ne!(
            upsert_idempotency_key("conv-1", &base),
            upsert_idempotency_key("conv-1", &with_surface)
        );
    }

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

    /// @verify=WSA-EXPORT.1: the conversation transcript exports to the site's own Conveyor tenant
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

    #[test]
    fn conversation_meta_carries_stored_surfaces_only_when_present() {
        let mut meta = json!({"source": "agent"});
        surfaces_meta_mut(&mut meta, &[]);
        assert_eq!(meta, json!({"source": "agent"}));
        let surfaces = vec![SurfaceSnapshot {
            surface_id: "contact_card".into(),
            operations: vec![json!({"createSurface": {"surfaceId": "contact_card"}})],
        }];
        surfaces_meta_mut(&mut meta, &surfaces);
        assert_eq!(meta["source"], "agent");
        assert_eq!(meta["surfaces"][0]["surfaceId"], "contact_card");
        assert_eq!(
            meta["surfaces"][0]["operations"][0]["createSurface"]["surfaceId"],
            "contact_card"
        );
    }

    #[test]
    fn turn_meta_adds_citations_and_attachments_and_keeps_the_base_fields() {
        let m = Claimed {
            tenant_id: Uuid::from_u128(1),
            job_id: Uuid::from_u128(2),
            conversation_id: "conv-1".into(),
            message_id: Uuid::from_u128(3),
            seq: 7,
            role: "agent".into(),
            body: "hello".into(),
            at_ms: 1234,
            conveyor_tenant_id: Uuid::from_u128(4),
            claim: Uuid::from_u128(5),
            attempts: 1,
        };
        let base = turn_meta(&m, None, &[]);
        assert_eq!(
            base,
            json!({
                "agent_message_id": m.message_id.to_string(),
                "agent_role": "agent",
                "at_ms": 1234,
            })
        );
        let cites = json!([{"title": "Remote access troubleshooting"}]);
        let attachments = vec![json!({
            "id": Uuid::from_u128(9).to_string(),
            "media_type": "image/png",
            "display_name": "photo.png",
            "byte_size": 128,
        })];
        let enriched = turn_meta(&m, Some(&cites), &attachments);
        assert_eq!(enriched["agent_message_id"], base["agent_message_id"]);
        assert_eq!(enriched["agent_role"], "agent");
        assert_eq!(enriched["at_ms"], 1234);
        assert_eq!(enriched["citations"], cites);
        assert_eq!(enriched["attachments"][0]["display_name"], "photo.png");
    }
}

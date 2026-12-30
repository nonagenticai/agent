//! Provider slots backed by the BYO tenant service registry (tenant-services v1; issue #198): the six rag/ingest
//! capabilities (`embed`, `rerank`, `chat` in strata_rag; `ocr`, `vision`, `transcribe` in strata_ingest) each map to
//! one canonical `tenant_service_endpoint` key (`embedding`, `reranker`, `llm_medium`, `ocr`, `vlm`, `asr`).
//!
//! - A save or delete of a slot service queues outbox op `connections_put` ([`enqueue_push`] /
//!   [`enqueue_push_omitting_key`]); the sender (crate::provision::senders::connections) replaces the service's whole
//!   provider set in strata with the registration and opens the sealed token from `tenant_service_endpoint` (using
//!   the exact `token_aad` scope, so backfilled legacy tokens still open).
//! - A push carries every entry of the service strata has not confirmed yet (`unsent`, review I2): the pending
//!   row's, an in-flight row's, failed / dead rows' and the entries the last successful push withheld; an entry
//!   strata confirmed is kept as strata reports it (a later drift is never overwritten). One pending row per
//!   service: a new save UPDATEs its payload (crate::provision::enqueue).
//! - A withheld embed entry (crate::provision::senders::connections) shows on the embed slot (`withheld`, [`withheld`])
//!   and as a readiness warning; [`requeue_withheld`] queues it again (a published or accepted model change, the
//!   model-change sweeper).
//! - The read-only slot views (`views`, `view`) and the footprint derive their configured state from
//!   `tenant_service_endpoint`; the surviving push/observation baseline lives in `tenant_service_slot_state`
//!   (migrated from `provider_slot_remote` in 0302) and feeds the reconciler, `held_key` and `effective_models`.
//!
//! Tokens are write-only in `tenant_service_endpoint` (`v2:` sealed); a value, a view, an outbox payload and an
//! audit row carry `{set, fingerprint}` or the service endpoint row id only.
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::kinds::{self, Slot};
use crate::audit::Actor;
use crate::error::{ApiError, ApiResult};
use crate::provision::{self, NewRow, Target};
use crate::services::EndpointRow;
use crate::state::AppState;
use crate::strata::{self, Service, ingest, rag};

/// The outbox op that pushes slots to strata (plan §0 R5).
pub const OP: &str = "connections_put";
/// The fingerprint of "no tenant registration" (strata `source` `default` / `unconfigured`).
pub const NONE_FPR: &str = "none";
/// Who queues a push when a job publishes (the audit actor of `provision.enqueued`).
pub const PUBLISHER: &str = "service:agent-api-release";
/// `changed_by` of a drift until W5 A2 names the writer.
pub const ANOTHER_APP: &str = "another app";

/// The design value of a configured slot (kept for the push payload and the model-change machinery).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotDesign {
    pub kind: String,
    pub base_url: Option<String>,
    pub model: String,
    /// Embed slot vector size (`embedding.settings.dimensions`, default 1024); `None` for other slots.
    pub dims: Option<i64>,
    /// The `tenant_service_endpoint` row whose sealed token the slot uses (`key_ref` in a push).
    pub secret_id: Option<Uuid>,
    /// strata holds a key agent never saw (an adopted drift): pushes send no `api_key` and strata keeps its own.
    pub key_kept: bool,
    /// The fingerprint of the stored token (read from the endpoint row; never written from a value).
    pub fingerprint: Option<String>,
    /// The slot uses the deployment default (F-08 "Use default"): no kind, endpoint, model or key of the tenant's.
    pub default: bool,
}

impl SlotDesign {
    /// The value of a slot reset to the deployment default.
    pub fn deployment_default() -> Self {
        SlotDesign {
            kind: String::new(),
            base_url: None,
            model: String::new(),
            dims: None,
            secret_id: None,
            key_kept: false,
            fingerprint: None,
            default: true,
        }
    }

    pub fn key_set(&self) -> bool {
        self.secret_id.is_some() || self.key_kept
    }

    /// The tenant's own model, `None` for the deployment default.
    pub fn model(&self) -> Option<&str> {
        (!self.default).then_some(self.model.as_str())
    }

    /// `{configured, kind, base_url, model, secret: {set, fingerprint}, secret_id}`; the deployment default is
    /// `{configured: true, source: "default"}` with every registration field null.
    pub fn to_value(&self) -> Value {
        if self.default {
            return json!({
                "configured": true,
                "source": "default",
                "kind": null,
                "base_url": null,
                "model": null,
                "secret": {"set": false, "fingerprint": null},
                "secret_id": null,
            });
        }
        let mut v = json!({
            "configured": true,
            "kind": self.kind,
            "base_url": self.base_url,
            "model": self.model,
            "secret": {"set": self.key_set(), "fingerprint": self.fingerprint},
            "secret_id": self.secret_id.map(|u| u.to_string()),
        });
        if let Some(dims) = self.dims {
            v["dims"] = json!(dims);
        }
        v
    }

    /// The inverse of [`SlotDesign::to_value`]; `null`, an absent value or `configured: false` is `None` (nothing at
    /// the place). A value of another shape is a corrupt snapshot (500).
    pub fn from_value(v: Option<&Value>) -> ApiResult<Option<Self>> {
        let Some(v) = v.filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        if v.get("configured").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        if v.get("source").and_then(Value::as_str) == Some("default") {
            return Ok(Some(SlotDesign::deployment_default()));
        }
        let bad = |f: &str| internal(format!("slot value: {f} is missing or not valid"));
        let text = |f: &str| v.get(f).and_then(Value::as_str).map(str::to_string);
        let kind = text("kind").ok_or_else(|| bad("kind"))?;
        let model = text("model").ok_or_else(|| bad("model"))?;
        let base_url = match v.get("base_url") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(bad("base_url")),
        };
        let secret_id = match v.get("secret_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(Uuid::parse_str(s).map_err(|_| bad("secret_id"))?),
            Some(_) => return Err(bad("secret_id")),
        };
        let set = v
            .pointer("/secret/set")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fingerprint = v
            .pointer("/secret/fingerprint")
            .and_then(Value::as_str)
            .map(str::to_string);
        let dims = match v.get("dims") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(n.as_i64().ok_or_else(|| bad("dims"))?),
            Some(_) => return Err(bad("dims")),
        };
        Ok(Some(SlotDesign {
            kind,
            base_url,
            model,
            dims,
            key_kept: set && secret_id.is_none(),
            secret_id,
            fingerprint,
            default: false,
        }))
    }
}

fn internal(what: String) -> ApiError {
    ApiError::Internal(anyhow::anyhow!(what))
}

/// One surviving slot push/observation row (`tenant_service_slot_state`, the successor of `provider_slot_remote`).
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct SlotState {
    pub slot: String,
    pub pushed_version: i32,
    pub pushed_fpr: String,
    pub pushed_at: Option<DateTime<Utc>>,
    pub pushed_release: Option<String>,
    /// The endpoint row that was current when the baseline was recorded (informational; sealed/aad carry identity).
    pub pushed_key_ref: Option<Uuid>,
    /// The exact sealed key the last successful push sent (kept across later endpoint token rotation).
    pub pushed_key_sealed: Option<String>,
    /// The exact AAD scope that opens `pushed_key_sealed`.
    pub pushed_key_aad: Option<String>,
    pub observed_fpr: Option<String>,
    pub observed: Option<Value>,
    pub observed_at: Option<DateTime<Utc>>,
}

const STATE_COLUMNS: &str = "slot, pushed_version, pushed_fpr, pushed_at, pushed_release, pushed_key_ref, \
    pushed_key_sealed, pushed_key_aad, observed_fpr, observed, observed_at";

/// The surviving push/observation state of one slot, if any.
pub async fn state(c: &mut PgConnection, tenant: Uuid, slot: Slot) -> ApiResult<Option<SlotState>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {STATE_COLUMNS} FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = $2"
    )))
    .bind(tenant)
    .bind(slot.as_str())
    .fetch_optional(&mut *c)
    .await?)
}

/// Every surviving slot push/observation row of `tenant`.
pub async fn states(c: &mut PgConnection, tenant: Uuid) -> ApiResult<Vec<SlotState>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {STATE_COLUMNS} FROM tenant_service_slot_state WHERE tenant_id = $1"
    )))
    .bind(tenant)
    .fetch_all(&mut *c)
    .await?)
}

/// Record what strata reports for `slot` (`cap` = the capability object of its service's view). `observed_at` moves
/// only when the fingerprint changes.
pub async fn record_observed(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: Slot,
    cap: Option<&Value>,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO tenant_service_slot_state (tenant_id, slot, observed_fpr, observed, observed_at) \
         VALUES ($1, $2, $3, $4, clock_timestamp()) \
         ON CONFLICT (tenant_id, slot) DO UPDATE \
            SET observed = EXCLUDED.observed, \
                observed_at = CASE WHEN tenant_service_slot_state.observed_fpr IS NOT DISTINCT FROM EXCLUDED.observed_fpr \
                                   THEN tenant_service_slot_state.observed_at ELSE EXCLUDED.observed_at END, \
                observed_fpr = EXCLUDED.observed_fpr",
    )
    .bind(tenant)
    .bind(slot.as_str())
    .bind(remote_fpr(cap))
    .bind(observed_of(cap))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The exact token/version identity the `connections_put` sender used for one slot entry. For an
/// entry that sent `api_key` this is the endpoint row whose sealed token was opened; for a model-only
/// entry it is the confirmed baseline token identity (matching the endpoint token, or the endpoint key
/// included when they differ). When `clear_token` removed the endpoint token, `preserve_existing_key`
/// tells [`record_pushed`] to copy the confirmed baseline key in the finishing transaction. Captured
/// by the sender before the PUT and passed to [`record_pushed`] on success, because the endpoint row
/// may change while the PUT is in flight.
#[derive(Clone, PartialEq, Eq)]
pub struct PushedKey {
    pub slot: String,
    pub version: i32,
    /// The endpoint row (or legacy baseline key id) that names the sealed token.
    pub key_ref: Option<Uuid>,
    pub key_sealed: Option<String>,
    pub key_aad: Option<String>,
    /// No token was sent and the endpoint token is gone (for example `clear_token`): preserve the
    /// confirmed baseline's key identity while recording this push's response fingerprint/version.
    pub preserve_existing_key: bool,
}

impl std::fmt::Debug for PushedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushedKey")
            .field("slot", &self.slot)
            .field("version", &self.version)
            .field("key_ref", &self.key_ref)
            .field("key_sealed", &self.key_sealed.as_ref().map(|_| "<sealed>"))
            .field("key_aad", &self.key_aad.as_ref().map(|_| "<aad>"))
            .field("preserve_existing_key", &self.preserve_existing_key)
            .finish()
    }
}

/// Record a successful push of `entry`: `cap` = the capability as strata stored it (the PUT's answer),
/// and `key` = the exact token/version identity the sender captured for this entry. The baseline keeps
/// that identity and the response fingerprint together; it never re-reads the current endpoint row
/// (which may have moved while the PUT was in flight) or returns early leaving an unpaired baseline.
pub async fn record_pushed(
    c: &mut PgConnection,
    tenant: Uuid,
    entry: &PushSlot,
    key: &PushedKey,
    cap: Option<&Value>,
) -> ApiResult<()> {
    let Some(slot) = Slot::parse(&entry.slot) else {
        return Ok(());
    };
    // Serialise baseline updates with the sender's push lock and with other finish transactions.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(push_lock(tenant, target_of(slot)))
        .execute(&mut *c)
        .await?;
    let (key_ref, key_sealed, key_aad) = if !entry.configured {
        // A removal leaves strata no registration; there is no key to pin later.
        (None, None, None)
    } else if key.preserve_existing_key {
        // No token was sent and the endpoint token is gone (token cleared): strata keeps the key
        // the confirmed baseline recorded before this push. Resolve it here, in the finishing
        // transaction, rather than capturing a possibly uncommitted baseline while sending.
        let previous: Option<(Option<Uuid>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT pushed_key_ref, pushed_key_sealed, pushed_key_aad \
               FROM tenant_service_slot_state WHERE tenant_id = $1 AND slot = $2",
        )
        .bind(tenant)
        .bind(slot.as_str())
        .fetch_optional(&mut *c)
        .await?;
        match previous {
            Some((r, Some(s), Some(a))) => (r, Some(s), Some(a)),
            _ => (None, None, None),
        }
    } else if key.key_sealed.is_some() {
        (key.key_ref, key.key_sealed.clone(), key.key_aad.clone())
    } else {
        (None, None, None)
    };
    sqlx::query(
        "INSERT INTO tenant_service_slot_state (tenant_id, slot, pushed_version, pushed_fpr, pushed_at, \
              pushed_release, pushed_key_ref, pushed_key_sealed, pushed_key_aad, \
              observed_fpr, observed, observed_at) \
         VALUES ($1, $2, $3, $4, clock_timestamp(), $5, $6, $7, $8, $4, $9, clock_timestamp()) \
         ON CONFLICT (tenant_id, slot) DO UPDATE \
            SET pushed_version = EXCLUDED.pushed_version, pushed_fpr = EXCLUDED.pushed_fpr, \
                pushed_at = EXCLUDED.pushed_at, pushed_release = EXCLUDED.pushed_release, \
                pushed_key_ref = EXCLUDED.pushed_key_ref, pushed_key_sealed = EXCLUDED.pushed_key_sealed, \
                pushed_key_aad = EXCLUDED.pushed_key_aad, observed_fpr = EXCLUDED.observed_fpr, \
                observed = EXCLUDED.observed, observed_at = EXCLUDED.observed_at",
    )
    .bind(tenant)
    .bind(slot.as_str())
    .bind(key.version)
    .bind(remote_fpr(cap))
    .bind(&entry.release)
    .bind(key_ref)
    .bind(key_sealed)
    .bind(key_aad)
    .bind(observed_of(cap))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// 404 `slot_not_found`.
pub fn parse_slot(s: &str) -> ApiResult<Slot> {
    Slot::parse(s)
        .ok_or_else(|| ApiError::Missing("slot_not_found", "No such provider slot.".into()))
}

/// The strata service that holds a slot (outbox row's target).
pub fn target_of(slot: Slot) -> Target {
    slot.service().target()
}

/// The UI kind for a canonical slot service registration: the stored provider when it names a supported kind of the
/// slot, otherwise the slot's default kind.
pub fn kind_for_slot(slot: Slot, provider: Option<&str>) -> &'static str {
    provider
        .and_then(|p| slot.external_kinds().iter().copied().find(|k| *k == p))
        .unwrap_or_else(|| slot.default_kind())
}

/// The default UI kind for a canonical slot service, `None` for a non-slot service.
pub fn kind_for_service(service: &str) -> Option<&'static str> {
    Slot::for_service(service).map(|slot| kind_for_slot(slot, None))
}

/// A strata registration's fingerprint: SHA-256 of `base_url|dialect|model|has_api_key` (first 16 hex), or
/// [`NONE_FPR`] when the capability is not a tenant registration (`default`, `unconfigured`, absent).
pub fn remote_fpr(cap: Option<&Value>) -> String {
    let Some(c) = cap.filter(|c| c.get("source").and_then(Value::as_str) == Some("tenant")) else {
        return NONE_FPR.to_string();
    };
    let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let base = s("base_url");
    let has_key = c
        .get("has_api_key")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut h = Sha256::new();
    h.update(
        format!(
            "{}|{}|{}|{has_key}",
            base.trim_end_matches('/'),
            s("dialect"),
            s("model")
        )
        .as_bytes(),
    );
    let mut hex = hex::encode(h.finalize());
    hex.truncate(16);
    hex
}

/// What is kept of a reported capability: where it comes from and the registration (strata never reports a key).
pub fn observed_of(cap: Option<&Value>) -> Value {
    let Some(c) = cap else {
        return json!({"source": "unconfigured"});
    };
    let mut out = serde_json::Map::new();
    for k in ["source", "base_url", "dialect", "model", "has_api_key"] {
        if let Some(v) = c.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// The value `cap` strata reports for the canonical registration of `slot` (what the reconciler compares against).
/// A registration whose slot sync is blocked (internal/non-public destination, or a chat format strata's
/// OpenAI chat dialect cannot speak) is never pushed to strata, so its expected value is the deployment default and
/// the reconciler reports no drift against it. `blocked` is the slot-sync block reason precomputed OUTSIDE any DB
/// connection/transaction (`crate::services::load_slot_blocks` / `slot_blocks_for_rows`).
pub fn expected_cap_with(
    slot: Slot,
    row: Option<&EndpointRow>,
    blocked: Option<&'static str>,
) -> Value {
    let row_ok = match row {
        Some(r) => r.destination_url.is_some() && r.model.is_some() && blocked.is_none(),
        None => false,
    };
    match row {
        Some(r) if row_ok => {
            let kind = kind_for_slot(slot, r.provider.as_deref());
            let dialect = slot.dialect(kind).unwrap_or(kind);
            let mut cap = json!({
                "source": "tenant",
                "base_url": r.destination_url.as_deref().map(canonical_base_url),
                "dialect": dialect,
                "model": r.model,
                "has_api_key": r.token_sealed.is_some(),
            });
            if let Some(dims) = slot.dims_for(&r.settings) {
                cap["dims"] = json!(dims);
            }
            cap
        }
        _ => json!({"source": "default"}),
    }
}

/// The `drift` of a slot view, or null: strata's observed fingerprint moved away from what the
/// last successful push recorded (`tenant_service_slot_state`).
fn drift_json(slot: Slot, state: Option<&SlotState>) -> Value {
    let Some(r) = state.filter(|r| r.observed_fpr.as_deref().is_some_and(|o| o != r.pushed_fpr))
    else {
        return Value::Null;
    };
    let mut d = json!({
        "remote_version": r.pushed_version + 1,
        "changed_by": ANOTHER_APP,
        "at": r.observed_at,
    });
    if let Some(o) = r
        .observed
        .as_ref()
        .filter(|o| o.get("source").and_then(Value::as_str) == Some("tenant"))
    {
        let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
        d["remote"] = json!({
            "kind": slot.kind_of_dialect(&s("dialect").unwrap_or_default()),
            "base_url": s("base_url"),
            "model": s("model"),
        });
    }
    d
}

/// The web `ProviderSlot` of a customer tenant's slot, from its `tenant_service_endpoint` row. `withheld` (embed
/// only): the published embed model strata does not run yet, and the roots that hold it back. `blocked` is the
/// slot-sync block reason precomputed outside any DB connection/transaction.
pub fn slot_json_with(
    slot: Slot,
    row: Option<&EndpointRow>,
    state: Option<&SlotState>,
    withheld: Option<&Value>,
    blocked: Option<&'static str>,
) -> Value {
    // A row whose slot sync is blocked is never pushed to strata (the deployment default governs).
    let configured = match row {
        Some(r) => r.model.is_some() && r.destination_url.is_some() && blocked.is_none(),
        None => false,
    };
    let own = row.filter(|_| configured);
    let source = if configured { "tenant" } else { "default" };
    json!({
        "slot": slot.as_str(),
        "service": target_of(slot).as_str(),
        "label": slot.label(),
        "purpose": slot.purpose(),
        "kinds": slot.external_kinds(),
        "source": source,
        "configured": configured,
        "kind": own.map(|r| kind_for_slot(slot, r.provider.as_deref())),
        "base_url": own.and_then(|r| r.destination_url.clone()),
        "model": own.and_then(|r| r.model.clone()),
        "version": row.map_or(0, |r| r.version),
        "secret": {
            "set": row.is_some_and(|r| r.token_sealed.is_some()),
            "updated_at": row.filter(|r| r.token_sealed.is_some()).map(|r| r.updated_at),
            "fingerprint": row.and_then(|r| r.token_fpr.clone()),
        },
        "updated_at": row.map(|r| r.updated_at),
        "drift": drift_json(slot, state),
        "used_by": slot.used_by(),
        "region": Value::Null,
        "withheld": withheld.cloned().unwrap_or(Value::Null),
    })
}

/// Every slot of a customer tenant, in slot order, from its `tenant_service_endpoint` rows. `blocks` are the
/// precomputed slot-sync block reasons (computed outside any DB connection/transaction; see
/// `crate::services::load_slot_blocks`).
pub async fn views(
    c: &mut PgConnection,
    tenant: Uuid,
    blocks: &crate::services::SlotBlocks,
) -> ApiResult<Vec<Value>> {
    let rows = crate::services::rows(&mut *c, tenant).await?;
    let states = states(&mut *c, tenant).await?;
    let held = withheld(&mut *c, tenant).await?;
    let mut out = Vec::with_capacity(Slot::ALL.len());
    for slot in Slot::ALL {
        let row = rows.iter().find(|r| r.service == slot.service_key());
        let state = states.iter().find(|r| r.slot == slot.as_str());
        let blocked = row.and_then(|r| blocks.get(&r.service).copied().flatten());
        out.push(slot_json_with(
            slot,
            row,
            state,
            held.as_ref().filter(|_| slot == Slot::Embed),
            blocked,
        ));
    }
    Ok(out)
}

/// One slot's view, with the precomputed slot-sync block reasons.
pub async fn view(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: Slot,
    blocks: &crate::services::SlotBlocks,
) -> ApiResult<Value> {
    let row = crate::services::row(&mut *c, tenant, slot.service_key()).await?;
    let state = state(&mut *c, tenant, slot).await?;
    let held = if slot == Slot::Embed {
        withheld(&mut *c, tenant).await?
    } else {
        None
    };
    let blocked = row
        .as_ref()
        .and_then(|r| blocks.get(&r.service).copied().flatten());
    Ok(slot_json_with(
        slot,
        row.as_ref(),
        state.as_ref(),
        held.as_ref(),
        blocked,
    ))
}

/// strata's `GET /api/tenant/providers` of `service` for `tenant`, or `None` (not configured here, no token pair,
/// unreachable, refused): a slot view never fails because one service is down.
pub async fn fetch_remote(st: &AppState, tenant: Uuid, service: Service) -> Option<Value> {
    let p = strata::plane(st, tenant, service).await.ok()?;
    let r = match service {
        Service::Rag => rag::providers_get(&st.http, &p).await,
        Service::Ingest => ingest::providers_get(&st.http, &p).await,
    };
    match r {
        Ok(v) if v.is_object() => Some(v),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(
                upstream = service.name(),
                code = e.code(),
                "slot drift refresh skipped"
            );
            None
        }
    }
}

/// strata's `stores.embed_model` identity of a reported embed capability that names a model (`tenant`, `store` or
/// `default` source): its `model_id`, else `<model>@<dims>` (strata `ProviderSpec::embed_model_id`).
pub fn embed_id(cap: Option<&Value>) -> Option<String> {
    let c = cap.filter(|c| {
        matches!(
            c.get("source").and_then(Value::as_str),
            Some("tenant" | "store" | "default")
        )
    })?;
    if let Some(id) = c
        .get("model_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }
    let model = c.get("model").and_then(Value::as_str)?;
    let dims = c
        .get("dims")
        .and_then(Value::as_i64)
        .unwrap_or(kinds::EMBED_DIMS);
    Some(format!("{model}@{dims}"))
}

/// The embed model the tenant row runs now (`cap` = the `embed` of strata's tenant view): [`embed_id`], and for a
/// `default` source that names no model, the deployment default's.
pub fn current_embed_id(cap: Option<&Value>) -> Option<String> {
    embed_id(cap).or_else(|| {
        cap.filter(|c| c.get("source").and_then(Value::as_str) == Some("default"))
            .and(Slot::Embed.deployment_default())
            .map(Slot::embed_model_id)
    })
}

/// The tenant embed follows strata's deployment default (`source: default`, no tenant registration).
pub fn follows_default(cap: Option<&Value>) -> bool {
    cap.and_then(|c| c.get("source"))
        .and_then(Value::as_str)
        .is_some_and(|s| s == "default")
}

/// The host of a URL, for messages (never the path, never a credential).
pub fn host_of(u: &str) -> String {
    Url::parse(u)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "the provider".to_string())
}

/// One slot of a `connections_put` payload: the published value, never a key (`key_ref` names the sealed token's
/// `tenant_service_endpoint` row id).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSlot {
    pub slot: String,
    /// `false` = remove the tenant registration (strata falls back to its default).
    pub configured: bool,
    pub kind: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// The `tenant_service_endpoint` row whose sealed token is sent as `api_key`; `None` = no `api_key` (strata keeps
    /// the key it holds for the same `base_url`).
    pub key_ref: Option<Uuid>,
    /// The endpoint row's working version when it was pushed.
    pub version: i32,
    /// The release that published it.
    pub release: Option<String>,
    /// Embed vector size from `embedding.settings.dimensions` (default 1024); absent for other slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dims: Option<i64>,
}

/// The payload of a `connections_put` row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPayload {
    pub slots: Vec<PushSlot>,
}

/// `raw` as strata takes a `base_url`. Strata refuses a URL that is not written as it serialises (`parse_base_url`,
/// trailing slashes aside): an upper-case host, a spelled-out default port. Such a URL becomes its serialised form;
/// one that is in that form already, or does not parse, is left as it is.
pub fn canonical_base_url(raw: &str) -> String {
    let bare = |s: &str| s.trim_end_matches('/').to_string();
    match reqwest::Url::parse(raw.trim()) {
        Ok(u) if bare(u.as_str()) != bare(raw) => bare(u.as_str()),
        _ => raw.to_string(),
    }
}

/// The outbox dedupe key of a service's pushes.
pub fn dedupe_key(target: Target) -> String {
    format!("{}:{OP}", target.as_str())
}

/// The advisory-lock name the sender holds while it reads and replaces a service's provider set.
pub fn push_lock(tenant: Uuid, target: Target) -> String {
    format!("{OP}:{tenant}:{}", target.as_str())
}

/// Queue the push of `slot`'s registration `design` in the caller's transaction: `None` (not configured) and the
/// deployment default remove the tenant registration (no `api_key`). The row carries every other entry of the
/// service strata has not confirmed yet (`unsent`); this entry replaces one of its slot. `release` = the release that
/// published it (`None`: a reset, pushed at once).
pub async fn enqueue_push(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: Slot,
    design: Option<&SlotDesign>,
    version: i32,
    release: Option<&str>,
) -> ApiResult<Uuid> {
    enqueue_push_inner(c, tenant, slot, design, version, release, KeyMode::Include).await
}

/// Like [`enqueue_push`], but the entry carries no `key_ref`: `api_key` is omitted and strata keeps
/// the stored key for the same base URL (contract `slot_sync.omit_secret: preserve_existing`). A
/// still-unsent `key_ref` for this slot (a pending token rotation) is carried onto the new payload so
/// the token reaches strata before the omitted-key update.
pub async fn enqueue_push_omitting_key(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: Slot,
    design: Option<&SlotDesign>,
    version: i32,
    release: Option<&str>,
) -> ApiResult<Uuid> {
    enqueue_push_inner(
        c,
        tenant,
        slot,
        design,
        version,
        release,
        KeyMode::OmitPreservingPending,
    )
    .await
}

/// Omit `api_key` after `clear_token`: the removed token must not be carried over from an earlier
/// unsent rotation; the sender preserves the confirmed baseline key while recording the push.
pub async fn enqueue_push_cleared(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: Slot,
    design: Option<&SlotDesign>,
    version: i32,
    release: Option<&str>,
) -> ApiResult<Uuid> {
    enqueue_push_inner(
        c,
        tenant,
        slot,
        design,
        version,
        release,
        KeyMode::OmitAfterClear,
    )
    .await
}

#[derive(Clone, Copy)]
enum KeyMode {
    /// Carry the slot's key_ref (the usual save with a token).
    Include,
    /// Omit api_key, but preserve a still-unsent key_ref for the same slot.
    OmitPreservingPending,
    /// Omit api_key after clear_token, never reviving a pending key_ref.
    OmitAfterClear,
}

async fn enqueue_push_inner(
    c: &mut PgConnection,
    tenant: Uuid,
    slot: Slot,
    design: Option<&SlotDesign>,
    version: i32,
    release: Option<&str>,
    key_mode: KeyMode,
) -> ApiResult<Uuid> {
    let design = design.filter(|d| !d.default);
    let entry = PushSlot {
        slot: slot.as_str().to_string(),
        configured: design.is_some(),
        kind: design.map(|d| d.kind.clone()),
        base_url: design
            .and_then(|d| d.base_url.as_deref())
            .map(canonical_base_url),
        model: design.map(|d| d.model.clone()),
        key_ref: match key_mode {
            KeyMode::Include => design.and_then(|d| d.secret_id),
            KeyMode::OmitPreservingPending | KeyMode::OmitAfterClear => None,
        },
        version,
        release: release.map(str::to_string),
        dims: design.and_then(|d| d.dims),
    };
    enqueue_entry(
        c,
        tenant,
        target_of(slot),
        Some(entry),
        matches!(key_mode, KeyMode::OmitPreservingPending),
    )
    .await?
    .ok_or_else(|| internal("a push with an entry queued nothing".to_string()))
}

/// The result field of a push naming the entries it withheld (crate::provision::senders::connections).
pub const WITHHELD: &str = "withheld";
/// The result field naming the strata roots that held a withheld entry back.
pub const WITHHELD_ROOTS: &str = "withheld_roots";

fn payload_of(v: &Value) -> ApiResult<PushPayload> {
    serde_json::from_value(v.clone())
        .map_err(|e| internal(format!("connections_put payload is not valid: {e}")))
}

/// The entries a push result withheld (none when it withheld nothing).
fn withheld_entries(result: Option<&Value>) -> ApiResult<Vec<PushSlot>> {
    match result.and_then(|r| r.get(WITHHELD)) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            internal(format!(
                "connections_put withheld entries are not valid: {e}"
            ))
        }),
    }
}

/// How far back `unsent` reads a service's rows (each row carries every older unsent entry, so the newest few
/// suffice; the bound keeps a long history cheap).
const UNSENT_DEPTH: i64 = 50;

/// Every entry of `key`'s pushes that strata has not confirmed: newest row first, back to the newest `succeeded` one
/// (only the entries it withheld count there); a cancelled row (offboarding) is skipped. A slot's entry is taken from
/// the newest row naming it. A payload that does not parse fails loud (500), it is never dropped (review M10).
async fn unsent(c: &mut PgConnection, tenant: Uuid, key: &str) -> ApiResult<Vec<PushSlot>> {
    let rows: Vec<(String, Value, Option<Value>)> = sqlx::query_as(
        "SELECT status::text, payload, result FROM provision_outbox \
          WHERE tenant_id = $1 AND dedupe_key = $2 AND status <> 'cancelled' \
          ORDER BY created_at DESC, id DESC LIMIT $3",
    )
    .bind(tenant)
    .bind(key)
    .bind(UNSENT_DEPTH)
    .fetch_all(&mut *c)
    .await?;
    let mut out: Vec<PushSlot> = Vec::new();
    for (status, payload, result) in rows {
        let done = status == "succeeded";
        let entries = if done {
            withheld_entries(result.as_ref())?
        } else {
            payload_of(&payload)?.slots
        };
        for e in entries {
            if !out.iter().any(|o| o.slot == e.slot) {
                out.push(e);
            }
        }
        if done {
            break;
        }
    }
    Ok(out)
}

/// Queue a push of `target` carrying `unsent` plus `entry` (it replaces an entry of its slot): the pending row's
/// payload is replaced (one pending row per service), failed / dead rows are superseded (their entries are in the new
/// payload). `None` = nothing to push.
async fn enqueue_entry(
    c: &mut PgConnection,
    tenant: Uuid,
    target: Target,
    entry: Option<PushSlot>,
    preserve_pending_key: bool,
) -> ApiResult<Option<Uuid>> {
    let key = dedupe_key(target);
    // serialise concurrent saves of one tenant's service, so neither drops the other's slot
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("{OP}_enqueue:{tenant}:{}", target.as_str()))
        .execute(&mut *c)
        .await?;
    let mut slots = unsent(&mut *c, tenant, &key).await?;
    if let Some(mut e) = entry {
        if preserve_pending_key && e.configured && e.key_ref.is_none() {
            // An earlier unsent token rotation for this same slot must not be dropped by a later
            // omit-key (model-only) save: carry its key_ref onto the new payload.
            if let Some(previous) = slots
                .iter()
                .find(|s| s.slot == e.slot && s.configured && s.key_ref.is_some())
            {
                e.key_ref = previous.key_ref;
            }
        }
        slots.retain(|s| s.slot != e.slot);
        slots.push(e);
    }
    if slots.is_empty() {
        return Ok(None);
    }
    slots.sort_by_key(|s| Slot::parse(&s.slot));
    let payload =
        serde_json::to_value(&PushPayload { slots }).map_err(|e| ApiError::Internal(e.into()))?;
    provision::enqueue(
        c,
        tenant,
        NewRow {
            target,
            op: OP,
            dedupe_key: key,
            payload,
        },
        &Actor::system(PUBLISHER),
    )
    .await
    .map(Some)
}

/// Queue again what strata has not confirmed for `target` (`unsent`): the retry of a failed, dead or withheld push.
/// The row id, `None` = nothing is waiting.
pub async fn requeue(
    c: &mut PgConnection,
    tenant: Uuid,
    target: Target,
) -> ApiResult<Option<Uuid>> {
    enqueue_entry(c, tenant, target, None, false).await
}

/// A succeeded push: its result and when it completed.
type PushDone = (Option<Value>, Option<DateTime<Utc>>);

/// The newest succeeded strata_rag push.
async fn last_rag_push(c: &mut PgConnection, tenant: Uuid) -> ApiResult<Option<PushDone>> {
    Ok(sqlx::query_as(
        "SELECT result, completed_at FROM provision_outbox \
          WHERE tenant_id = $1 AND dedupe_key = $2 AND status = 'succeeded' \
          ORDER BY completed_at DESC NULLS LAST, created_at DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(dedupe_key(target_of(Slot::Embed)))
    .fetch_optional(&mut *c)
    .await?)
}

/// The embed entry the newest successful push withheld (review I4): `{model, version, release, roots, at}` — the
/// published model strata does not run yet and the strata roots (names) that hold it back. `None` = nothing withheld.
pub async fn withheld(c: &mut PgConnection, tenant: Uuid) -> ApiResult<Option<Value>> {
    let Some((result, at)) = last_rag_push(&mut *c, tenant).await? else {
        return Ok(None);
    };
    let Some(e) = withheld_entries(result.as_ref())?
        .into_iter()
        .find(|e| e.slot == Slot::Embed.as_str())
    else {
        return Ok(None);
    };
    let roots = result
        .as_ref()
        .and_then(|r| r.get(WITHHELD_ROOTS))
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(Some(json!({
        "model": e.model,
        "configured": e.configured,
        "version": e.version,
        "release": e.release,
        "roots": roots,
        "at": at,
    })))
}

/// Queue again the embed entry the newest successful push withheld (ruling 2026-10-21, revised;
/// crate::provision::senders::connections), with everything else strata has not confirmed: when a job publishes or
/// accepts a model change (crate::knowledge::model_changes) and on every model-change sweep (a blocking root or job
/// deleted). The sender withholds it again while a job still reads a root on the deployment default. The row id,
/// `None` = nothing was withheld.
pub async fn requeue_withheld(c: &mut PgConnection, tenant: Uuid) -> ApiResult<Option<Uuid>> {
    if withheld(&mut *c, tenant).await?.is_none() {
        return Ok(None);
    }
    enqueue_entry(c, tenant, target_of(Slot::Embed), None, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_base_url_is_pushed_as_strata_serialises_it() {
        let gateway = "https://api.nonagentic.ai/embedding/v1";
        for raw in [
            "https://api.nonagentic.ai:443/embedding/v1",
            "https://API.Nonagentic.ai/embedding/v1",
            "HTTPS://api.nonagentic.ai:443/embedding/v1/",
            " https://api.nonagentic.ai/embedding/v1 ",
        ] {
            assert_eq!(canonical_base_url(raw), gateway, "{raw}");
        }
        for same in [
            gateway,
            "https://api.nonagentic.ai/embedding/v1/",
            "https://provider.example",
            "https://provider.example:8443/v1",
            "not a url",
        ] {
            assert_eq!(canonical_base_url(same), same);
        }
    }

    #[test]
    fn design_value_round_trips() {
        let id = Uuid::new_v4();
        let d = SlotDesign {
            kind: "voyage".into(),
            base_url: Some("https://api.voyageai.com/v1".into()),
            model: "voyage-3.5".into(),
            dims: Some(512),
            secret_id: Some(id),
            key_kept: false,
            fingerprint: Some("0a1b2c3d".into()),
            default: false,
        };
        let v = d.to_value();
        assert_eq!(v["secret"], json!({"set": true, "fingerprint": "0a1b2c3d"}));
        assert_eq!(SlotDesign::from_value(Some(&v)).unwrap(), Some(d));
        let kept = json!({"configured": true, "kind": "cohere", "base_url": null, "model": "rerank-v3.5",
                          "secret": {"set": true, "fingerprint": null}, "secret_id": null});
        let k = SlotDesign::from_value(Some(&kept)).unwrap().unwrap();
        assert!(k.key_kept && k.key_set() && k.secret_id.is_none());
        assert_eq!(k.to_value(), kept);
        assert_eq!(SlotDesign::from_value(None).unwrap(), None);
        assert_eq!(
            SlotDesign::from_value(Some(&json!({"configured": false}))).unwrap(),
            None
        );
        assert!(SlotDesign::from_value(Some(&json!({"configured": true}))).is_err());
        let def = SlotDesign::deployment_default();
        let dv = def.to_value();
        assert_eq!(dv["source"], "default");
        assert_eq!(dv["model"], Value::Null);
        assert_eq!(
            SlotDesign::from_value(Some(&dv)).unwrap(),
            Some(def.clone())
        );
        assert_eq!(def.model(), None);
        assert!(!def.key_set());
    }

    #[test]
    fn fingerprint_ignores_everything_but_the_registration() {
        let a = json!({"source": "tenant", "base_url": "https://x.example/v1/", "dialect": "openai",
                       "model": "m", "has_api_key": true, "updated_at": "t1"});
        let b = json!({"source": "tenant", "base_url": "https://x.example/v1", "dialect": "openai",
                       "model": "m", "has_api_key": true, "updated_at": "t2", "regions": ["eu"]});
        assert_eq!(remote_fpr(Some(&a)), remote_fpr(Some(&b)));
        let c = json!({"source": "tenant", "base_url": "https://x.example/v1", "dialect": "openai",
                       "model": "m2", "has_api_key": true});
        assert_ne!(remote_fpr(Some(&a)), remote_fpr(Some(&c)));
        assert_eq!(
            remote_fpr(Some(&json!({"source": "default", "model": "m"}))),
            NONE_FPR
        );
        assert_eq!(remote_fpr(None), NONE_FPR);
        assert_eq!(remote_fpr(Some(&a)).len(), 16);
    }
}

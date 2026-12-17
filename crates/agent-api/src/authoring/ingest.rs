//! Slice S2 — chat file upload and strata_ingest wiring: 21 inline document/image types,
//! 7 media types recorded `queued`, lazy passage refresh on read (DESIGN.md §5.3).
//!
//! The single source of truth for file types is [`crate::knowledge::runs::ingestible`] (28
//! extensions). [`super::types::MEDIA_EXTENSIONS`] are the 7 that need an OCR/vision/transcribe
//! slot and are only recorded `queued`; every other ingestible type is ingested inline through
//! `strata_ingest` into the session's tenant leaf store.
//!
//! Status and passages are refreshed lazily on read ([`refresh_session_artifacts`]): no
//! background worker (D82). No database transaction is ever held across a strata call.
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::store;
use super::types::{AuthoringArtifact, Evidence, MEDIA_EXTENSIONS};
use crate::error::ApiResult;
use crate::knowledge::stores::StoreRow;
use crate::state::AppState;
use crate::strata::{self, Service, ingest, rag};
use crate::tenancy;

/// Longest quote kept per passage in [`evidence_from_artifacts`].
const QUOTE_CHARS: usize = 400;
/// Passages kept per artifact in `authoring_artifact.passages` (40 × 2000 chars keeps the column
/// compact while preserving the document's opening context for classification).
const MAX_PASSAGES: usize = 40;
/// Longest text kept per stored passage.
const MAX_PASSAGE_CHARS: usize = 2000;

/// True iff `ext` (lowercased) is one of the 7 media extensions (`MEDIA_EXTENSIONS`): recorded
/// `queued`, no strata_ingest job.
pub fn is_media(ext: &str) -> bool {
    let e = ext.to_ascii_lowercase();
    MEDIA_EXTENSIONS.contains(&e.as_str())
}

/// True iff `ext` is one of the 21 inline document/image types: `knowledge::runs::ingestible`
/// accepts it and it is not media. `ingestible` takes a file name, so a dummy name is passed.
pub fn is_inline(ext: &str) -> bool {
    let e = ext.trim_start_matches('.').to_ascii_lowercase();
    !is_media(&e) && crate::knowledge::runs::ingestible(&format!("x.{e}"))
}

/// Quoted passages from every artifact of a session, as classification evidence (`kind:
/// "passage"`, quote truncated to ~400 chars, source = the artifact's file name). Empty passages
/// and blank text are skipped.
pub fn evidence_from_artifacts(artifacts: &[AuthoringArtifact]) -> Vec<Evidence> {
    let mut out = Vec::new();
    for a in artifacts {
        let Some(items) = a.passages.as_array() else {
            continue;
        };
        for item in items {
            let text = match item {
                Value::String(s) => s.as_str(),
                Value::Object(o) => match o.get("text").and_then(Value::as_str) {
                    Some(s) => s,
                    None => continue,
                },
                _ => continue,
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let quote: String = trimmed.chars().take(QUOTE_CHARS).collect();
            out.push(Evidence {
                kind: "passage".into(),
                quote,
                source: Some(a.file_name.clone()),
            });
        }
    }
    out
}

/// Binds a session's `knowledge_store` leaf in strata_rag synchronously when its `strata_store_id`
/// is still NULL (fresh session: created by `ensure_leaf_store` with its `store_ensure` outbox row,
/// which the drainer binds only later). A row already bound is returned unchanged without a call.
///
/// Creates the leaf store at the root of the tenant's tree (strata `name` = store key, `description`
/// = store label) on the tenant's strata_rag plane; a 409 `duplicate_name` (an earlier attempt or
/// the drainer created it meanwhile) binds the existing root store of that name. The binding is
/// persisted on the `knowledge_store` row in its own short tenant-scoped transaction; no transaction
/// is held across the strata call. The outbox row stays and its drainer send then finds the store
/// bound and finishes without a call.
///
/// strata unreachable or refusing the call answers 503 `unavailable` (never a silent queue or 409);
/// the outbox row remains for retries.
pub async fn bind_leaf_store(
    st: &AppState,
    tenant: Uuid,
    sub: &str,
    row: &StoreRow,
) -> ApiResult<StoreRow> {
    if row.strata().is_some() {
        return Ok(row.clone());
    }
    // strata_rag's data plane in its own short transaction (never held across the call). The
    // provisioning gate is skipped on purpose: the leaf's own `store_ensure` row was just queued
    // and its pending state would make `gate` answer 409 `provision_pending` until it drains.
    let p = {
        let mut tx = tenancy::begin_scoped(&st.db, tenant).await?;
        let p = strata::plane_in(st, &mut tx, tenant, Service::Rag)
            .await?
            .with_actor(sub);
        tx.commit().await?;
        p
    };
    let new = rag::NewStore {
        parent_id: None,
        kind: rag::StoreKind::Leaf,
        name: row.key.clone(),
        description: row.label.clone(),
    };
    let sid = match rag::create_store(&st.http, &p, &new).await {
        Ok(v) => v.id,
        Err(e) if e.code() == "duplicate_name" => {
            let stores = match rag::stores(&st.http, &p).await {
                Ok(stores) => stores,
                Err(e) => {
                    tracing::warn!(
                        store = %row.id,
                        key = %row.key,
                        error = %e,
                        "listing strata_rag stores after duplicate_name failed"
                    );
                    return Err(crate::upstream::unavailable(Service::Rag.name()));
                }
            };
            let found = stores
                .iter()
                .find(|s| s.parent_id.is_none() && s.name == row.key)
                .map(|s| s.id);
            match found {
                Some(sid) => sid,
                None => {
                    tracing::warn!(
                        store = %row.id,
                        key = %row.key,
                        "strata_rag refused duplicate_name but lists no matching root store"
                    );
                    return Err(crate::upstream::unavailable(Service::Rag.name()));
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                store = %row.id,
                key = %row.key,
                error = %e,
                "creating the authoring leaf store in strata_rag failed"
            );
            return Err(crate::upstream::unavailable(Service::Rag.name()));
        }
    };
    let mut tx = tenancy::begin_scoped(&st.db, tenant).await?;
    sqlx::query(
        "UPDATE knowledge_store SET strata_store_id = $2, updated_at = clock_timestamp() \
          WHERE id = $1 AND strata_store_id IS NULL",
    )
    .bind(row.id)
    .bind(sid.0)
    .execute(&mut *tx)
    .await?;
    let bound = crate::knowledge::stores::by_id(&mut tx, row.id, false)
        .await?
        .ok_or_else(crate::knowledge::stores::store_not_found)?;
    tx.commit().await?;
    Ok(bound)
}

/// `authoring_artifact.document_ids` of a strata_ingest job view.
fn document_ids(job: &Value) -> Vec<Uuid> {
    let mut out = Vec::new();
    if let Some(arr) = job.get("document_ids").and_then(Value::as_array) {
        for v in arr {
            if let Some(id) = v.as_str().and_then(|s| Uuid::parse_str(s).ok())
                && !out.contains(&id)
            {
                out.push(id);
            }
        }
    }
    out
}

/// `authoring_artifact.topic_keys`: the job's `meta.topic_keys` when strata reports them, else
/// the artifact's stored keys.
fn topic_keys(job: &Value, existing: &[String]) -> Vec<String> {
    match job
        .get("meta")
        .and_then(|m| m.get("topic_keys"))
        .and_then(Value::as_array)
    {
        Some(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        None => existing.to_vec(),
    }
}

/// A failed job's error text: strata's `error.message`, else its `error.code`, else a neutral
/// description of the terminal state.
fn error_text(job: &Value, status: &str) -> String {
    match job.get("error") {
        Some(Value::Object(o)) => {
            let msg = o.get("message").and_then(Value::as_str).unwrap_or("");
            let code = o.get("code").and_then(Value::as_str).unwrap_or("");
            if !msg.is_empty() {
                msg.to_string()
            } else if !code.is_empty() {
                code.to_string()
            } else {
                format!("the ingest job ended {status}")
            }
        }
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => format!("the ingest job ended {status}"),
    }
}

/// Passages of `docs` from strata_rag (`GET /api/documents/{id}`), in document and reading order:
/// `[{"text": ...}]`, capped at [`MAX_PASSAGES`] × [`MAX_PASSAGE_CHARS`]. A document strata_rag no
/// longer knows (404 `not_found`) is skipped; any other error fails the refresh.
async fn passages_of(st: &AppState, p: &strata::Plane<'_>, docs: &[Uuid]) -> ApiResult<Value> {
    let mut out: Vec<Value> = Vec::new();
    for doc in docs {
        if out.len() >= MAX_PASSAGES {
            break;
        }
        match rag::document_detail(&st.http, p, *doc).await {
            Ok(detail) => {
                let mut passages = detail.passages;
                passages.sort_by_key(|p| p.ord);
                for p in passages {
                    if out.len() >= MAX_PASSAGES {
                        break;
                    }
                    let text = p.text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    let text: String = text.chars().take(MAX_PASSAGE_CHARS).collect();
                    out.push(json!({"text": text}));
                }
            }
            Err(e) if e.status_and_code() == (axum::http::StatusCode::NOT_FOUND, "not_found") => {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Value::Array(out))
}

#[allow(clippy::too_many_arguments)]
async fn persist(
    db: &PgPool,
    tenant: Uuid,
    id: Uuid,
    state: &str,
    job_id: Option<Uuid>,
    docs: &[Uuid],
    topics: &[String],
    passages: &Value,
    error: Option<&str>,
) -> ApiResult<AuthoringArtifact> {
    let mut tx = tenancy::begin_scoped(db, tenant).await?;
    let row =
        store::update_artifact(&mut tx, id, state, job_id, docs, topics, passages, error).await?;
    tx.commit().await?;
    Ok(row)
}

/// Loads the session's artifacts and refreshes every `ingesting` artifact that carries a
/// strata_ingest job id: a `completed` job's document ids and passages are stored (`stored`); a
/// failed/rejected/cancelled/deleting job becomes `failed` with its error message; a still-running
/// job stays `ingesting`. Returns all artifacts of the session in creation order.
///
/// Each database step opens its own short tenant-scoped transaction; none is held across a strata
/// call. strata unreachable propagates `Err` so callers fall back to the stored rows.
pub async fn refresh_session_artifacts(
    db: &PgPool,
    st: &AppState,
    tenant: Uuid,
    session_id: Uuid,
) -> ApiResult<Vec<AuthoringArtifact>> {
    let rows = {
        let mut tx = tenancy::begin_scoped(db, tenant).await?;
        let rows = store::list_artifacts(&mut tx, session_id).await?;
        tx.commit().await?;
        rows
    };
    let any_pending = rows
        .iter()
        .any(|a| a.state == "ingesting" && a.strata_ingest_job_id.is_some());
    if !any_pending {
        return Ok(rows);
    }
    let p_ingest = strata::plane(st, tenant, Service::Ingest).await?;
    let mut p_rag: Option<strata::Plane<'_>> = None;
    let mut out = Vec::with_capacity(rows.len());
    for art in rows {
        let state = art.state.clone();
        let job_id = match (state.as_str(), art.strata_ingest_job_id) {
            ("ingesting", Some(j)) => j,
            _ => {
                out.push(art);
                continue;
            }
        };
        let job = match ingest::get(&st.http, &p_ingest, job_id).await {
            Ok(v) => v,
            // strata_ingest no longer knows the job: leave the row as stored
            Err(e) if e.code() == "not_found" => {
                out.push(art);
                continue;
            }
            Err(e) => return Err(e),
        };
        let status = job
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match status.as_str() {
            "completed" => {
                let docs = document_ids(&job);
                let passages = if docs.is_empty() {
                    Value::Array(Vec::new())
                } else {
                    if p_rag.is_none() {
                        p_rag = Some(strata::plane(st, tenant, Service::Rag).await?);
                    }
                    let p = p_rag.as_ref().expect("rag plane resolved");
                    passages_of(st, p, &docs).await?
                };
                let topics = topic_keys(&job, &art.topic_keys);
                let updated = persist(
                    db,
                    tenant,
                    art.id,
                    "stored",
                    Some(job_id),
                    &docs,
                    &topics,
                    &passages,
                    None,
                )
                .await?;
                out.push(updated);
            }
            "failed" | "rejected" | "cancelled" | "deleting" => {
                let msg = error_text(&job, &status);
                let docs = document_ids(&job);
                let updated = persist(
                    db,
                    tenant,
                    art.id,
                    "failed",
                    Some(job_id),
                    &docs,
                    &art.topic_keys,
                    &art.passages,
                    Some(msg.as_str()),
                )
                .await?;
                out.push(updated);
            }
            // queued / running / cancelling (or a status strata adds later): still ingesting
            _ => out.push(art),
        }
    }
    Ok(out)
}

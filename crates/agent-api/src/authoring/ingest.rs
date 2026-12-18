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
/// Most evidence entries kept from one session's artifacts in [`evidence_from_artifacts`].
pub(crate) const MAX_PROPOSAL_EVIDENCE: usize = 30;
/// Passages kept per artifact in `authoring_artifact.passages` (40 × 2000 chars keeps the column
/// compact while preserving the document's opening context for classification).
const MAX_PASSAGES: usize = 40;
/// Longest text kept per stored passage.
const MAX_PASSAGE_CHARS: usize = 2000;
/// An `ingesting` artifact still without a strata_ingest job id after this long is an interrupted
/// upload: refresh marks it `failed` rather than leaving it `ingesting` forever.
const STALE_INGEST_MINUTES: i64 = 10;
/// Error recorded for an interrupted upload (no strata_ingest job was ever recorded).
const INTERRUPTED_ERROR: &str = "the upload was interrupted";
/// Error recorded when strata_ingest no longer knows the artifact's job (404 `not_found`).
const JOB_GONE_ERROR: &str = "the ingest job is no longer known to strata_ingest";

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
/// and blank text are skipped. Capped at [`MAX_PROPOSAL_EVIDENCE`] entries, taken round-robin
/// across artifacts (every artifact's first passage before any artifact's second, ...) so one
/// large upload cannot crowd out the others.
pub fn evidence_from_artifacts(artifacts: &[AuthoringArtifact]) -> Vec<Evidence> {
    let mut per_artifact: Vec<Vec<Evidence>> = Vec::with_capacity(artifacts.len());
    for a in artifacts {
        let mut list = Vec::new();
        let Some(items) = a.passages.as_array() else {
            per_artifact.push(list);
            continue;
        };
        for item in items {
            if list.len() >= MAX_PROPOSAL_EVIDENCE {
                break;
            }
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
            list.push(Evidence {
                kind: "passage".into(),
                quote,
                source: Some(a.file_name.clone()),
            });
        }
        per_artifact.push(list);
    }
    let mut out = Vec::new();
    let mut round = 0usize;
    while out.len() < MAX_PROPOSAL_EVIDENCE && per_artifact.iter().any(|list| list.len() > round) {
        for list in &per_artifact {
            if out.len() >= MAX_PROPOSAL_EVIDENCE {
                break;
            }
            if let Some(ev) = list.get(round) {
                out.push(ev.clone());
            }
        }
        round += 1;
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

/// Marks the file entry of `job_id` in `store_id`'s `knowledge_upload` row with `error`, so
/// knowledge coverage (`coverage::leaf_languages` / `upload_docs`) no longer counts a failed
/// authoring upload as a readable document. Runs inside the caller's tenant-scoped transaction.
async fn record_upload_error(
    c: &mut sqlx::PgConnection,
    store_id: Option<Uuid>,
    job_id: Uuid,
    error: &str,
) -> ApiResult<()> {
    let Some(store_id) = store_id else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE knowledge_upload \
            SET files = ( \
                SELECT COALESCE(jsonb_agg( \
                    CASE WHEN f.file ->> 'ingest_job_id' = $2 \
                         THEN f.file || jsonb_build_object('error', $3::text) \
                         ELSE f.file END ORDER BY f.ord), '[]'::jsonb) \
                  FROM jsonb_array_elements(files) WITH ORDINALITY AS f(file, ord)) \
          WHERE store_id = $1 AND $2 = ANY(ingest_job_ids)",
    )
    .bind(store_id)
    .bind(job_id.to_string())
    .bind(error)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Removes `error` from the file entry of `job_id` in `store_id`'s `knowledge_upload` row once the
/// ingest is `stored`, so a transient failure recorded earlier (or a retry that succeeded) is not
/// counted as a failed upload forever.
async fn clear_upload_error(
    c: &mut sqlx::PgConnection,
    store_id: Option<Uuid>,
    job_id: Uuid,
) -> ApiResult<()> {
    let Some(store_id) = store_id else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE knowledge_upload \
            SET files = ( \
                SELECT COALESCE(jsonb_agg( \
                    CASE WHEN f.file ->> 'ingest_job_id' = $2 \
                         THEN f.file - 'error' \
                         ELSE f.file END ORDER BY f.ord), '[]'::jsonb) \
                  FROM jsonb_array_elements(files) WITH ORDINALITY AS f(file, ord)) \
          WHERE store_id = $1 AND $2 = ANY(ingest_job_ids)",
    )
    .bind(store_id)
    .bind(job_id.to_string())
    .execute(&mut *c)
    .await?;
    Ok(())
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
    leaf_store_id: Option<Uuid>,
) -> ApiResult<AuthoringArtifact> {
    let mut tx = tenancy::begin_scoped(db, tenant).await?;
    let row =
        store::update_artifact(&mut tx, id, state, job_id, docs, topics, passages, error).await?;
    if let Some(job_id) = job_id {
        if state == "failed" {
            record_upload_error(
                &mut tx,
                leaf_store_id,
                job_id,
                error.unwrap_or("the ingest failed"),
            )
            .await?;
        } else if state == "stored" {
            clear_upload_error(&mut tx, leaf_store_id, job_id).await?;
        }
    }
    tx.commit().await?;
    Ok(row)
}

/// Loads the session's artifacts and refreshes every `ingesting` artifact: one carrying a
/// strata_ingest job id is looked up — a `completed` job's document ids and passages are stored
/// (`stored`); a failed/rejected/cancelled/deleting job becomes `failed` with its error message;
/// a job strata_ingest no longer knows (404 `not_found`) becomes `failed`; a still-running job
/// stays `ingesting`. A stale `ingesting` row with no job id (an interrupted upload older than
/// [`STALE_INGEST_MINUTES`]) becomes `failed` with a clear error; a fresh one is left alone.
/// Returns all artifacts of the session in creation order.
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
    if !rows.iter().any(|a| a.state == "ingesting") {
        return Ok(rows);
    }
    let stale_before = chrono::Utc::now() - chrono::Duration::minutes(STALE_INGEST_MINUTES);
    let mut p_ingest: Option<strata::Plane<'_>> = None;
    let mut p_rag: Option<strata::Plane<'_>> = None;
    let mut out = Vec::with_capacity(rows.len());
    for art in rows {
        if art.state != "ingesting" {
            out.push(art);
            continue;
        }
        let Some(job_id) = art.strata_ingest_job_id else {
            if art.created_at < stale_before {
                let updated = persist(
                    db,
                    tenant,
                    art.id,
                    "failed",
                    None,
                    &art.document_ids,
                    &art.topic_keys,
                    &art.passages,
                    Some(INTERRUPTED_ERROR),
                    art.leaf_store_id,
                )
                .await?;
                out.push(updated);
            } else {
                out.push(art);
            }
            continue;
        };
        if p_ingest.is_none() {
            p_ingest = Some(strata::plane(st, tenant, Service::Ingest).await?);
        }
        let p = p_ingest.as_ref().expect("ingest plane resolved");
        let job = match ingest::get(&st.http, p, job_id).await {
            Ok(v) => v,
            // strata_ingest no longer knows the job: the upload will never complete
            Err(e) if e.code() == "not_found" => {
                let updated = persist(
                    db,
                    tenant,
                    art.id,
                    "failed",
                    Some(job_id),
                    &art.document_ids,
                    &art.topic_keys,
                    &art.passages,
                    Some(JOB_GONE_ERROR),
                    art.leaf_store_id,
                )
                .await?;
                out.push(updated);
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
                    art.leaf_store_id,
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
                    art.leaf_store_id,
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

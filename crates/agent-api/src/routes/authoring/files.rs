//! Slice S2 — chat attachment upload route (`POST /api/authoring/sessions/{id}/attachments`,
//! DESIGN.md §5.3/§5.5).
//!
//! Accepts any file type strata_ingest reads (`knowledge::runs::ingestible`, 28 extensions):
//! - media (7 audio/video types): recorded `queued` with no strata_ingest job and no strata call;
//! - inline documents/images (21 types): uploaded into the session's tenant leaf store through
//!   `strata_ingest` (`source_id = authoring_artifact:<id>`); the leaf store is created lazily
//!   (kind `leaf`, `store_ensure` outbox row) and bound in strata_rag synchronously on first
//!   inline upload (`ingest::bind_leaf_store`) before any strata_ingest call; if it still cannot
//!   be bound the answer is 409 `store_not_bound` — strata is never called with a null store.
//!
//! No database transaction is held across the strata call.
use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::authoring::ingest::is_inline;
use crate::authoring::store;
use crate::authoring::types::AuthoringArtifact;
use crate::error::{ApiError, ApiPath, ApiResult};
use crate::knowledge::stores::{self, StoreRow};
use crate::routes::knowledge::{
    UPLOAD_BODY_LIMIT, UPLOAD_MAX_BYTES, UPLOAD_MAX_FILES, extension, too_large, upload_error,
};
use crate::state::AppState;
use crate::strata::{self, Service, ingest};
use crate::tenancy::{self, Requires, role};

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/authoring/sessions/{id}/attachments",
        post(upload).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
    )
}

/// One uploaded `file` part read into memory.
struct FilePart {
    name: String,
    ext: String,
    content_type: Option<String>,
    data: Vec<u8>,
}

/// Reads the multipart form's `file` parts under the same limits as the knowledge upload (20
/// files, 50 MB in all, ingestible types only). Other fields are drained and ignored.
async fn read_form(mut form: Multipart) -> ApiResult<Vec<FilePart>> {
    let mut files: Vec<FilePart> = Vec::new();
    let mut total = 0usize;
    while let Some(mut field) = form.next_field().await.map_err(upload_error)? {
        let field_name = field.name().unwrap_or_default().to_string();
        if field_name != "file" {
            while field.chunk().await.map_err(upload_error)?.is_some() {}
            continue;
        }
        if files.len() == UPLOAD_MAX_FILES {
            return Err(ApiError::Unprocessable(
                "too_many_files",
                format!("One upload takes at most {UPLOAD_MAX_FILES} files."),
            ));
        }
        let name = field.file_name().unwrap_or_default().trim().to_string();
        let ext = extension(&name);
        if !crate::knowledge::runs::ingestible(&name) || ext.is_empty() || ext.chars().count() > 16
        {
            return Err(ApiError::Unsupported(
                "unsupported_type",
                format!("{name}: not a type strata_ingest reads."),
            ));
        }
        if name.chars().count() > 255 {
            return Err(ApiError::Unprocessable(
                "invalid_file_name",
                "A file name must be at most 255 characters.".into(),
            ));
        }
        let content_type = field
            .content_type()
            .map(str::to_string)
            .filter(|c| !c.is_empty());
        let mut data = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(upload_error)? {
            total += chunk.len();
            if total > UPLOAD_MAX_BYTES {
                return Err(too_large());
            }
            data.extend_from_slice(&chunk);
        }
        files.push(FilePart {
            name,
            ext,
            content_type,
            data,
        });
    }
    if files.is_empty() {
        return Err(ApiError::Unprocessable(
            "no_file",
            "Pick at least one file.".into(),
        ));
    }
    Ok(files)
}

/// The session's tenant leaf store, created on first inline upload: a `knowledge_store` leaf
/// row (`key = authoring_<first 8 hex of the session id>`) plus its `store_ensure` outbox row,
/// recorded on `authoring_session.leaf_store_id`, all in one transaction. Returns the store row
/// (its `strata_store_id` may still be NULL; the caller binds it via `ingest::bind_leaf_store`).
async fn ensure_leaf_store(
    t: &tenancy::TenantCtx,
    st: &AppState,
    session_id: Uuid,
) -> ApiResult<StoreRow> {
    let mut tx = t.begin(&st.db).await?;
    tenancy::lock_tenant_row(&mut tx, t.tenant).await?;
    // serialise first-upload creation per session: two concurrent uploads on one fresh session
    // would both see leaf_store_id NULL and insert the same store key
    sqlx::query("SELECT 1 FROM authoring_session WHERE id = $1 FOR UPDATE")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    let session = store::get_session(&mut tx, session_id).await?;
    let leaf_id = match session.leaf_store_id {
        Some(id) => id,
        None => {
            let region: String = sqlx::query_scalar("SELECT residency FROM tenants WHERE id = $1")
                .bind(t.tenant)
                .fetch_one(&mut *tx)
                .await?;
            let hex = session.id.simple().to_string();
            // Atomic candidate allocation: two sessions in the same UUIDv7 timestamp window can
            // pick the same key, so each candidate is inserted with ON CONFLICT DO NOTHING and
            // only the winning insert proceeds.
            let mut allocated: Option<(Uuid, String)> = None;
            for n in [8usize, 16, 32] {
                let candidate = format!("authoring_{}", &hex[..n.min(hex.len())]);
                let id = Uuid::new_v4();
                let inserted: Option<Uuid> = sqlx::query_scalar(
                    "INSERT INTO knowledge_store (id, key, label, parent_id, kind, region, updated_by) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) \
                     ON CONFLICT (tenant_id, key) DO NOTHING RETURNING id",
                )
                .bind(id)
                .bind(&candidate)
                .bind("Authoring files")
                .bind(None::<Uuid>)
                .bind("leaf")
                .bind(&region)
                .bind(&t.caller.sub)
                .fetch_optional(&mut *tx)
                .await?;
                if inserted.is_some() {
                    allocated = Some((id, candidate));
                    break;
                }
            }
            let Some((id, key)) = allocated else {
                return Err(ApiError::Conflict(
                    "store_exists",
                    "Could not allocate a store key for this session.".into(),
                ));
            };
            stores::enqueue_ensure(&mut tx, t.tenant, id, &key, &t.actor()).await?;
            store::set_session_leaf_store(&mut tx, session_id, id).await?;
            id
        }
    };
    let row = stores::by_id(&mut tx, leaf_id, false)
        .await?
        .ok_or_else(stores::store_not_found)?;
    tx.commit().await?;
    Ok(row)
}

/// The `knowledge_upload.language` check: `^[a-z]{2,3}(-[A-Za-z0-9]{2,8})*$` (same validation as
/// `routes/knowledge.rs::valid_language`, which is private to that module).
fn valid_language(l: &str) -> bool {
    let mut parts = l.split('-');
    let head = parts.next().unwrap_or_default();
    (2..=3).contains(&head.len())
        && head.bytes().all(|b| b.is_ascii_lowercase())
        && parts.all(|p| (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// One multipart `file` part: file name, bytes and (when the client sent a valid one) content type.
fn file_part(f: FilePart) -> reqwest::multipart::Part {
    let FilePart {
        name,
        content_type,
        data,
        ..
    } = f;
    let mut part = reqwest::multipart::Part::bytes(data).file_name(name);
    if let Some(ct) = content_type.as_deref()
        && reqwest::multipart::Part::bytes(Vec::new())
            .mime_str(ct)
            .is_ok()
    {
        part = part.mime_str(ct).expect("content type validated above");
    }
    part
}

/// Mark an artifact `failed` with `msg` in its own short transaction (never across a strata call).
async fn mark_failed(t: &tenancy::TenantCtx, st: &AppState, id: Uuid, msg: &str) {
    let saved: ApiResult<()> = async {
        let mut tx = t.begin(&st.db).await?;
        store::update_artifact(&mut tx, id, "failed", None, &[], &[], &json!([]), Some(msg))
            .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    if let Err(e) = saved {
        tracing::warn!(code = e.code(), "authoring_artifact_failed_state_not_saved");
    }
}

/// `POST /api/authoring/sessions/{id}/attachments` (tenant_admin, multipart `file` parts) → 202
/// `{"artifacts": [...]}`. 404 `authoring_session_not_found`; 415 `unsupported_type`;
/// 422 `no_file`, `too_many_files`, `invalid_file_name`; 413 `too_large`; 409 `store_not_bound`
/// (fallback: the leaf is still unbound after the synchronous strata_rag bind); 503 `unavailable`
/// (strata_rag unreachable/refusing the bind).
async fn upload(
    Requires(t, _): Requires<role::TenantAdmin>,
    State(st): State<AppState>,
    ApiPath(id): ApiPath<Uuid>,
    form: Result<Multipart, MultipartRejection>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    // The session must exist; the tenant's first language is the ingest default when valid ("en" otherwise).
    let language = {
        let mut tx = t.begin(&st.db).await?;
        store::get_session(&mut tx, id).await?;
        let lang: Option<String> =
            sqlx::query_scalar("SELECT languages[1] FROM tenants WHERE id = $1")
                .bind(t.tenant)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        lang.filter(|l| valid_language(l))
            .unwrap_or_else(|| "en".to_string())
    };
    let form = form.map_err(|_| {
        ApiError::BadRequest(
            "invalid_body",
            "the body must be multipart/form-data".into(),
        )
    })?;
    let files = read_form(form).await?;
    let has_inline = files.iter().any(|f| is_inline(&f.ext));
    let inline = if has_inline {
        let row = ensure_leaf_store(&t, &st, id).await?;
        // First upload on a fresh session: bind the leaf in strata_rag now (the outbox drainer
        // binds only later), outside any transaction; strata unreachable is a 5xx, never a 409.
        let row =
            crate::authoring::ingest::bind_leaf_store(&st, t.tenant, &t.caller.sub, &row).await?;
        let Some(sid) = row.strata() else {
            return Err(ApiError::Conflict(
                "store_not_bound",
                format!(
                    "{} is not created in strata_rag yet; create missing stores first.",
                    row.key
                ),
            ));
        };
        // strata_ingest's data-plane gate in its own short transaction (never held across the call)
        let p = {
            let mut tx = t.begin(&st.db).await?;
            let b = strata::bind_gate(&st, &mut tx, t.tenant, Service::Ingest).await?;
            tx.commit().await?;
            b.into_plane(&st).await?
        };
        Some((row.id, sid, p))
    } else {
        None
    };

    let mut artifacts: Vec<AuthoringArtifact> = Vec::with_capacity(files.len());
    for f in files {
        let bytes = i64::try_from(f.data.len()).unwrap_or(i64::MAX);
        if is_inline(&f.ext) {
            let (leaf_id, sid, p_ingest) = match &inline {
                Some((leaf, sid, p)) => (*leaf, *sid, p),
                None => {
                    return Err(ApiError::Internal(anyhow::anyhow!(
                        "inline leaf store was not resolved"
                    )));
                }
            };
            let artifact = {
                let mut tx = t.begin(&st.db).await?;
                let a = store::insert_artifact(
                    &mut tx,
                    id,
                    &f.name,
                    &f.ext,
                    bytes,
                    f.content_type.as_deref(),
                    "ingesting",
                    Some(leaf_id),
                )
                .await?;
                tx.commit().await?;
                a
            };
            let file_name = f.name.clone();
            let file_bytes = f.data.len();
            let content_type = f.content_type.clone();
            let req = reqwest::multipart::Form::new()
                .text("store_id", sid.to_string())
                .text("source_id", format!("authoring_artifact:{}", artifact.id))
                .text("options", json!({"language": language}).to_string())
                .part("file", file_part(f));
            match ingest::create_multipart(&st.http, p_ingest, req).await {
                Ok(created) => {
                    let Some(job) = created.jobs.first() else {
                        mark_failed(&t, &st, artifact.id, "strata_ingest answered no ingest job")
                            .await;
                        return Err(crate::upstream::unavailable(Service::Ingest.name()));
                    };
                    // The same file record a knowledge-store upload writes, so `knowledge_upload`
                    // reflects authoring uploads too: knowledge coverage (leaf_languages,
                    // upload_docs), portfolio `unbound_knowledge` and usage ingest-job counts see
                    // the leaf as fed. Only a terminal failure status carries `error` from the
                    // start; a running/completed job's later failure or success is recorded by the
                    // lazy refresh (`ingest::persist` sets or clears `error`).
                    let terminal_failure = matches!(
                        job.status.as_str(),
                        "failed" | "rejected" | "cancelled" | "deleting"
                    );
                    let mut record = json!({
                        "name": file_name,
                        "bytes": file_bytes,
                        "content_type": content_type,
                        "ingest_job_id": job.job_id,
                        "error": null,
                    });
                    if terminal_failure {
                        record["error"] = json!(job.status);
                    }
                    let upload_id = Uuid::new_v4();
                    let job_ids = vec![job.job_id.to_string()];
                    let supersedes: Vec<String> = Vec::new();
                    let updated = {
                        let mut tx = t.begin(&st.db).await?;
                        let a = store::update_artifact(
                            &mut tx,
                            artifact.id,
                            "ingesting",
                            Some(job.job_id),
                            &[],
                            &[],
                            &json!([]),
                            None,
                        )
                        .await?;
                        sqlx::query(
                            "INSERT INTO knowledge_upload \
                                (id, store_id, language, files, ingest_job_ids, created_by, supersedes) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7)",
                        )
                        .bind(upload_id)
                        .bind(leaf_id)
                        .bind(&language)
                        .bind(Value::Array(vec![record]))
                        .bind(&job_ids)
                        .bind(&t.caller.actor)
                        .bind(&supersedes)
                        .execute(&mut *tx)
                        .await?;
                        tx.commit().await?;
                        a
                    };
                    artifacts.push(updated);
                }
                Err(e) => {
                    let msg = e.to_string();
                    mark_failed(&t, &st, artifact.id, &msg).await;
                    return Err(e);
                }
            }
        } else {
            // Media (or any type not ingested inline): recorded `queued`, no strata call.
            let mut tx = t.begin(&st.db).await?;
            let a = store::insert_artifact(
                &mut tx,
                id,
                &f.name,
                &f.ext,
                bytes,
                f.content_type.as_deref(),
                "queued",
                None,
            )
            .await?;
            tx.commit().await?;
            artifacts.push(a);
        }
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"artifacts": artifacts}))))
}

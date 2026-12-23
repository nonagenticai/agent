//! In-process artifact_service (axum on 127.0.0.1:0) for the SW-9 attachment store, mirroring the routes and error
//! shapes of artifact_service origin/main + fix d175304 (`src/routes/artifacts.py`, `src/auth/middleware.py`):
//!
//! - `POST /projects/{p}/artifacts/upload` (multipart `file`, `filename`, `content_type`, `kind`, `sensitivity`,
//!   `tags`), `GET …/artifacts/{id}/download`, `DELETE …/artifacts/{id}` (204; unknown → 404).
//! - `GET /projects/{p}/artifacts?tags=<tag>&limit=<n>` (artifact_service `list_artifacts`): a JSON array of the
//!   stored artifacts carrying that tag, each `{"id", "tags", ...}` (the sweep of upload intents finds orphans by
//!   `att:<id>`); counted in [`Artifacts::lists`].
//! - Auth: `Authorization: Bearer <a known licence>` AND `X-Tenant-Id: <that licence's tenant uuid>`; anything else
//!   is 401 (bad token) / 403 (another tenant) and counted in [`Artifacts::bad_auth`] (a test asserts it is 0 on the
//!   happy paths). The project must be the fixed attachments project. Each known licence has a subject, exactly as
//!   artifact_service's introspected licence does: a `visibility=user` artifact is readable/deletable only by the
//!   subject that uploaded it, and visible/listable only inside its own tenant (a non-visible row is the uniform 404).
//! - [`Mode`]: how the next uploads answer (infected 422 `detail.code=malware`, scanner down 503
//!   `detail.code=scan_unavailable`, a bare 422 / 503 / 500).
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::json;
use uuid::Uuid;

/// The project every attachment lives in (crate::attachments::artifacts::PROJECT_ID).
pub const PROJECT: &str = "1ccdade5-c58a-5505-bd5d-20eea03d49eb";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Ok,
    /// 422 `{"detail": {"code": "malware"}, "error": {...}}`.
    Malware,
    /// 503 `{"detail": {"code": "scan_unavailable"}}`.
    ScanDown,
    /// 422 without a code (a validation error is not a conviction).
    Plain422,
    /// 503 without a code (an outage is not a scanner outage).
    Plain503,
    /// 500 `{"detail": "Failed to upload file"}`.
    Fail500,
}

/// One accepted upload as the fake saw it.
#[derive(Clone, Debug, Default)]
pub struct Upload {
    pub artifact: Uuid,
    pub filename: String,
    pub content_type: String,
    pub kind: String,
    pub sensitivity: String,
    pub tags: String,
    pub visibility: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone)]
struct Token {
    tenant: Uuid,
    token: String,
    subject: String,
}

#[derive(Clone)]
struct Stored {
    content_type: String,
    bytes: Vec<u8>,
    /// `None` for fixtures inserted with [`Artifacts::put`]: visible to any tenant (a `visibility=tenant` row).
    tenant: Option<Uuid>,
    visibility: String,
    /// The licence subject that created a `visibility=user` row.
    subject: String,
}

impl Stored {
    fn visible_to(&self, tenant: Uuid, subject: &str) -> bool {
        self.tenant.is_none_or(|t| t == tenant)
            && (self.visibility != "user" || self.subject == subject)
    }
}

#[derive(Default)]
struct Inner {
    /// artifact id → the stored bytes and their visibility scope
    store: HashMap<Uuid, Stored>,
    uploads: Vec<Upload>,
    deletes: Vec<Uuid>,
    /// Every authenticated `DELETE` attempt as `(artifact id, licence subject)`, whatever its answer.
    delete_attempts: Vec<(Uuid, String)>,
    /// Licence subjects whose `DELETE` answers 500 (a subject-specific fault; other credentials still work).
    delete_fail_subjects: HashSet<String>,
    /// Artifact ids whose `DELETE` answers 500 (a per-artifact fault for partial-delete intent tests).
    delete_fail_artifacts: HashSet<Uuid>,
    /// Every licence token the fake accepts, with its tenant and licence subject.
    tokens: Vec<Token>,
}

#[derive(Clone, Default)]
pub struct Artifacts {
    pub url: String,
    inner: Arc<Mutex<Inner>>,
    mode: Arc<Mutex<Mode>>,
    /// Requests refused for their credentials (or project).
    pub bad_auth: Arc<AtomicUsize>,
    /// Every upload attempt, whatever its answer.
    pub upload_attempts: Arc<AtomicUsize>,
    /// Answer `DELETE` with 500.
    pub delete_fails: Arc<AtomicBool>,
    /// Answer the list with 500.
    pub list_fails: Arc<AtomicBool>,
    /// Every list request that passed authentication.
    pub lists: Arc<AtomicUsize>,
    /// Tenant purges executed (`DELETE /api/artifact-purge`).
    pub purges: Arc<AtomicUsize>,
}

impl Artifacts {
    /// Accept only `token` for `tenant` (a fresh standalone licence). Its subject is stable per token.
    pub fn pin(&self, tenant: Uuid, token: &str) {
        let mut g = self.inner.lock().unwrap();
        g.tokens.clear();
        g.tokens.push(Token {
            tenant,
            token: token.to_string(),
            subject: format!("subject:{token}"),
        });
    }
    /// Accept an additional `token` of `tenant` with licence subject `subject`, keeping the pinned ones (a tenant's
    /// minted bundle bearer sits beside its standalone stored licence with a different subject).
    pub fn allow(&self, tenant: Uuid, token: &str, subject: &str) {
        let mut g = self.inner.lock().unwrap();
        g.tokens.retain(|t| t.token != token);
        g.tokens.push(Token {
            tenant,
            token: token.to_string(),
            subject: subject.to_string(),
        });
    }
    pub fn set_mode(&self, m: Mode) {
        *self.mode.lock().unwrap() = m;
    }
    pub fn uploads(&self) -> Vec<Upload> {
        self.inner.lock().unwrap().uploads.clone()
    }
    pub fn deletes(&self) -> Vec<Uuid> {
        self.inner.lock().unwrap().deletes.clone()
    }
    /// Every authenticated `DELETE` attempt as `(artifact id, licence subject)`, whatever its answer.
    pub fn delete_attempts(&self) -> Vec<(Uuid, String)> {
        self.inner.lock().unwrap().delete_attempts.clone()
    }
    /// Answer `DELETE` with 500 only for requests authenticated as `subject`; other credentials still work.
    pub fn fail_delete_for_subject(&self, subject: &str) {
        self.inner
            .lock()
            .unwrap()
            .delete_fail_subjects
            .insert(subject.to_string());
    }
    /// Clear every `DELETE` fault: the global flag and all per-subject ones.
    /// Answer `DELETE` with 500 for one artifact id; other artifacts/credentials still work.
    pub fn fail_delete_for_artifact(&self, artifact: Uuid) {
        self.inner
            .lock()
            .unwrap()
            .delete_fail_artifacts
            .insert(artifact);
    }
    pub fn clear_delete_failures(&self) {
        self.delete_fails.store(false, Ordering::SeqCst);
        let mut g = self.inner.lock().unwrap();
        g.delete_fail_subjects.clear();
        g.delete_fail_artifacts.clear();
    }
    pub fn bytes_of(&self, artifact: Uuid) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .unwrap()
            .store
            .get(&artifact)
            .map(|s| s.bytes.clone())
    }
    pub fn holds(&self, artifact: Uuid) -> bool {
        self.inner.lock().unwrap().store.contains_key(&artifact)
    }
    /// Put bytes in as if an earlier upload had stored them (tenant-visible).
    pub fn put(&self, artifact: Uuid, content_type: &str, bytes: &[u8]) {
        self.inner.lock().unwrap().store.insert(
            artifact,
            Stored {
                content_type: content_type.to_string(),
                bytes: bytes.to_vec(),
                tenant: None,
                visibility: "tenant".to_string(),
                subject: String::new(),
            },
        );
    }
    /// Put bytes in as if an earlier upload had stored them, tagged like the real one (`tags` comma-separated).
    pub fn put_tagged(&self, artifact: Uuid, content_type: &str, bytes: &[u8], tags: &str) {
        let mut g = self.inner.lock().unwrap();
        g.store.insert(
            artifact,
            Stored {
                content_type: content_type.to_string(),
                bytes: bytes.to_vec(),
                tenant: None,
                visibility: "tenant".to_string(),
                subject: String::new(),
            },
        );
        g.uploads.push(Upload {
            artifact,
            content_type: content_type.to_string(),
            tags: tags.to_string(),
            bytes: bytes.to_vec(),
            ..Upload::default()
        });
    }
    pub fn stored(&self) -> usize {
        self.inner.lock().unwrap().store.len()
    }

    /// The caller's `(tenant, licence subject)` for an authenticated request, or the 401/403 answer.
    #[allow(clippy::result_large_err)]
    fn caller(&self, h: &HeaderMap, project: &str) -> Result<(Uuid, String), Response> {
        let auth = h
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));
        let tenant_hdr = h
            .get("x-tenant-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| Uuid::parse_str(s).ok());
        let found = {
            let g = self.inner.lock().unwrap();
            auth.and_then(|tok| {
                g.tokens
                    .iter()
                    .find(|t| t.token == tok)
                    .map(|t| (t.tenant, t.subject.clone()))
            })
        };
        match found {
            Some((tenant, subject)) if project == PROJECT && tenant_hdr == Some(tenant) => {
                Ok((tenant, subject))
            }
            Some(_) => {
                self.bad_auth.fetch_add(1, Ordering::SeqCst);
                Err((
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({"error": {"code": "TENANT_PROOF_MISMATCH", "status": 403}})),
                )
                    .into_response())
            }
            None => {
                self.bad_auth.fetch_add(1, Ordering::SeqCst);
                Err((
                    StatusCode::UNAUTHORIZED,
                    axum::Json(json!({"error": {"code": "TENANT_PROOF_REQUIRED", "status": 401}})),
                )
                    .into_response())
            }
        }
    }
}

async fn upload(
    State(a): State<Artifacts>,
    Path(project): Path<String>,
    h: HeaderMap,
    mut mp: Multipart,
) -> Response {
    a.upload_attempts.fetch_add(1, Ordering::SeqCst);
    let (tenant, subject) = match a.caller(&h, &project) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let raw_visibility = h
        .get("x-visibility")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("tenant")
        .trim()
        .to_lowercase();
    let mut up = Upload {
        artifact: Uuid::new_v4(),
        visibility: if raw_visibility == "user" {
            "user".to_string()
        } else {
            "tenant".to_string()
        },
        ..Upload::default()
    };
    while let Ok(Some(field)) = mp.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" {
            up.bytes = field.bytes().await.unwrap_or_default().to_vec();
            continue;
        }
        let text = field.text().await.unwrap_or_default();
        match name.as_str() {
            "filename" => up.filename = text,
            "content_type" => up.content_type = text,
            "kind" => up.kind = text,
            "sensitivity" => up.sensitivity = text,
            "tags" => up.tags = text,
            _ => {}
        }
    }
    let mode = *a.mode.lock().unwrap();
    match mode {
        Mode::Malware => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({
                    "detail": {"code": "malware", "message": "File rejected: malware detected"},
                    "error": {"code": "malware", "message": "File rejected: malware detected", "status": 422},
                })),
            )
                .into_response();
        }
        Mode::ScanDown => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({
                    "detail": {"code": "scan_unavailable", "message": "Virus scan unavailable"},
                    "error": {"code": "scan_unavailable", "message": "Virus scan unavailable", "status": 503},
                })),
            )
                .into_response();
        }
        Mode::Plain422 => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({"detail": [{"type": "missing", "loc": ["body", "kind"]}]})),
            )
                .into_response();
        }
        Mode::Plain503 => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"detail": "upstream connect error"})),
            )
                .into_response();
        }
        Mode::Fail500 => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"detail": "Failed to upload file"})),
            )
                .into_response();
        }
        Mode::Ok => {}
    }
    let id = up.artifact;
    {
        let mut g = a.inner.lock().unwrap();
        g.store.insert(
            id,
            Stored {
                content_type: up.content_type.clone(),
                bytes: up.bytes.clone(),
                tenant: Some(tenant),
                visibility: up.visibility.clone(),
                subject,
            },
        );
        g.uploads.push(up.clone());
    }
    axum::Json(json!({
        "artifact_id": id, "version": 1, "storage_key": format!("k/{id}"), "size": up.bytes.len(),
        "sha256": "x", "origin_kind": "tenant", "publish_status": "draft",
    }))
    .into_response()
}

async fn download(
    State(a): State<Artifacts>,
    Path((project, id)): Path<(String, Uuid)>,
    h: HeaderMap,
) -> Response {
    let (tenant, subject) = match a.caller(&h, &project) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let found = {
        let g = a.inner.lock().unwrap();
        g.store
            .get(&id)
            .filter(|s| s.visible_to(tenant, &subject))
            .map(|s| (s.content_type.clone(), s.bytes.clone()))
    };
    match found {
        Some((ct, bytes)) => ([(header::CONTENT_TYPE, ct)], bytes).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"detail": "Artifact not found"})),
        )
            .into_response(),
    }
}

async fn list(
    State(a): State<Artifacts>,
    Path(project): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    let (tenant, subject) = match a.caller(&h, &project) {
        Ok(c) => c,
        Err(r) => return r,
    };
    a.lists.fetch_add(1, Ordering::SeqCst);
    if a.list_fails.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let want = q.get("tags").cloned().unwrap_or_default();
    let g = a.inner.lock().unwrap();
    let found: Vec<serde_json::Value> = g
        .uploads
        .iter()
        .filter(|u| {
            g.store
                .get(&u.artifact)
                .is_some_and(|s| s.visible_to(tenant, &subject))
        })
        .filter(|u| want.is_empty() || u.tags.split(',').any(|t| t.trim() == want))
        .map(|u| {
            let tags: Vec<&str> = u.tags.split(',').map(str::trim).collect();
            json!({"id": u.artifact, "filename": u.filename, "tags": tags})
        })
        .collect();
    axum::Json(found).into_response()
}

async fn remove(
    State(a): State<Artifacts>,
    Path((project, id)): Path<(String, Uuid)>,
    h: HeaderMap,
) -> Response {
    let (tenant, subject) = match a.caller(&h, &project) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let failed_global = a.delete_fails.load(Ordering::SeqCst);
    let mut g = a.inner.lock().unwrap();
    g.delete_attempts.push((id, subject.clone()));
    if failed_global
        || g.delete_fail_subjects.contains(&subject)
        || g.delete_fail_artifacts.contains(&id)
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    g.deletes.push(id);
    let visible = g
        .store
        .get(&id)
        .is_some_and(|s| s.visible_to(tenant, &subject));
    if visible && g.store.remove(&id).is_some() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"detail": "Artifact not found"})),
        )
            .into_response()
    }
}

/// `GET /api/artifact-purge`: the tenant's stored artifacts (the fake IS one tenant's store).
async fn purge_plan(State(a): State<Artifacts>) -> Response {
    let n = a.inner.lock().unwrap().store.len();
    axum::Json(json!({
        "tenant_id": "",
        "artifacts": n,
        "bytes": 0,
        "projects": [],
        "already_erased": n == 0,
    }))
    .into_response()
}

/// `DELETE /api/artifact-purge`: drop every stored artifact; an empty store is already erased.
async fn purge_execute(State(a): State<Artifacts>) -> Response {
    let n = {
        let mut g = a.inner.lock().unwrap();
        let n = g.store.len();
        g.store.clear();
        n
    };
    a.purges.fetch_add(1, Ordering::SeqCst);
    axum::Json(json!({"rows_deleted": n, "blobs_deleted": n, "already_erased": n == 0}))
        .into_response()
}

/// Start the fake.
pub async fn artifacts() -> Artifacts {
    let mut a = Artifacts::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    a.url = format!("http://{}", l.local_addr().unwrap());
    let app = Router::new()
        .route("/projects/{project}/artifacts", get(list))
        .route("/projects/{project}/artifacts/upload", post(upload))
        .route("/projects/{project}/artifacts/{id}/download", get(download))
        .route("/projects/{project}/artifacts/{id}", delete(remove))
        .route("/api/artifact-purge", get(purge_plan).delete(purge_execute))
        .with_state(a.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    a
}

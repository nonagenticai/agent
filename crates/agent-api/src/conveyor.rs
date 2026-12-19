//! The conveyor client and the `drawing.vectorise` built-in (the customer's image → SVG).
//!
//! Two conveyor actions, both `POST {CONVEYOR_URL}/api/actions/<action>/invocations`:
//! - `documents.create` `{"input": {"title", "content_type", "content_base64"}}` → `201 {"output": {"id": "<uuid>"}}`;
//!   the uploaded image is kept as a conveyor document.
//! - `media.generate_svg` `{"input": {"document": "<uuid>"}}` → `200 {"output": {"svg", "bytes", "seconds",
//!   "document"}}`; it renders the document to SVG, taking about 85 s, and the host renders one document at a time,
//!   so the action's timeout must exceed that ([`DEFAULT_TIMEOUT_SECS`]).
//!
//! Auth is the run tenant's own conveyor licence bearer ([`crate::tenants::app_licence::App::Conveyor`], minted on
//! demand, never stored) sent as `Authorization: Bearer` with `X-Tenant-Id: <tenant uuid>`, exactly the shape
//! [`crate::attachments::artifacts`] uses (the conveyor also accepts a licence bearer through its `RequireLicence`).
//!
//! The image bytes for the current turn come from artifact_service. The runner's `agent_runtime` role may not read
//! `tenants.licence_token_encrypted` (0065 revokes it), so the tenant's stored licence cannot be opened there; the
//! download instead presents a per-tenant [`App::Agent`] bearer — the bearer the tenant erasure itself presents to
//! artifact_service ([`crate::tenants::app_licence::App::Agent`]) — which artifact_service accepts as any active
//! licence for the tenant. The bearer is minted per call and never stored or logged.
//!
//! Refusals are clean and coded: [`NO_CUSTOMER_IMAGE`] when the conversation has no customer image and
//! [`IMAGE_TOO_LARGE`] when it exceeds [`MAX_IMAGE_BYTES`]; every transport or answer failure is a coded
//! `conveyor_*` error, never a guessed success.
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::artifacts::Licence;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::tenants::app_licence::App;
use crate::upstream::Auth;

/// `CONVEYOR_TIMEOUT_SECS` default. It matches `media.generate_svg`'s own budget
/// (1_200_000 ms): a render is ~85 s, and the host serves one at a time for the
/// whole estate, so the budget must cover the queue ahead of this call as well.
pub const DEFAULT_TIMEOUT_SECS: u64 = 1200;
/// A generic conveyor action call timeout (the transcript export actions answer quickly).
const CONVEYOR_ACTION_TIMEOUT: Duration = Duration::from_secs(20);

/// The `documents.create` timeout: an upload, comfortably shorter than a render (but not tiny for a 10 MiB body).
pub const DOCUMENTS_TIMEOUT: Duration = Duration::from_secs(120);
/// The largest image the conveyor accepts (decoded bytes), matching the action's own cap.
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// The refusal code when the conversation has no customer image.
pub const NO_CUSTOMER_IMAGE: &str = "no_customer_image";
/// The refusal code when the image exceeds [`MAX_IMAGE_BYTES`].
pub const IMAGE_TOO_LARGE: &str = "image_too_large";

/// The upstream name of the metrics and logs.
const NAME: &str = "conveyor";

/// `CONVEYOR_URL` and `CONVEYOR_TIMEOUT_SECS`. Unset URL = the capability is a `conveyor_unconfigured` refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConveyorConfig {
    /// No trailing slash.
    pub base_url: String,
    /// One `media.generate_svg` call (must exceed the render).
    pub timeout: Duration,
}

impl ConveyorConfig {
    /// Read the variables (`trimmed`: blank = unset). `None` when `CONVEYOR_URL` is unset.
    pub fn from_lookup(trimmed: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let Some(url) = trimmed("CONVEYOR_URL") else {
            return Ok(None);
        };
        let base_url = crate::config::base_url("CONVEYOR_URL", url)?;
        let secs: u64 =
            crate::config::number(trimmed, "CONVEYOR_TIMEOUT_SECS", DEFAULT_TIMEOUT_SECS)?;
        // The action itself budgets 1200 s (a full render plus the queue behind it on a
        // host that serves one render at a time); a cap below that turns ordinary contention
        // into a spurious `conveyor_unavailable`.
        if !(1..=1_200).contains(&secs) {
            anyhow::bail!("CONVEYOR_TIMEOUT_SECS must be between 1 and 1200");
        }
        Ok(Some(Self {
            base_url,
            timeout: Duration::from_secs(secs),
        }))
    }
}

/// The answer of `media.generate_svg`.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedSvg {
    /// The SVG text.
    pub svg: String,
    /// The rendered byte count the conveyor reports.
    pub bytes: u64,
    /// The render time the conveyor reports.
    pub seconds: f64,
    /// The conveyor's document object (kept as-is; the caller exposes only its id from `vectorise`).
    pub document: Value,
}

/// What a successful vectorise returns.
#[derive(Clone, Debug, PartialEq)]
pub struct Vectorised {
    pub svg: String,
    /// The stored conveyor document id (the uploaded image).
    pub document: Uuid,
    pub bytes: u64,
    pub seconds: f64,
}

/// The image to vectorise: its bytes and media type.
pub struct Image<'a> {
    pub bytes: &'a [u8],
    pub content_type: &'a str,
}

/// The conveyor client for one tenant. No `Debug`: the bearer is a secret.
pub struct ConveyorClient {
    http: reqwest::Client,
    cfg: ConveyorConfig,
    tenant: Uuid,
    bearer: String,
}

impl std::fmt::Debug for ConveyorClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConveyorClient")
            .field("url", &self.cfg.base_url)
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

impl ConveyorClient {
    pub(crate) fn new(
        http: reqwest::Client,
        cfg: ConveyorConfig,
        tenant: Uuid,
        bearer: String,
    ) -> Self {
        Self {
            http,
            cfg,
            tenant,
            bearer,
        }
    }

    /// The client of `tenant`, minting its conveyor licence bearer. Unset `CONVEYOR_URL` is `conveyor_unconfigured`.
    pub async fn for_tenant(st: &AppState, tenant: Uuid) -> ApiResult<Self> {
        let cfg = st.cfg.conveyor.clone().ok_or_else(|| {
            ApiError::Unavailable(
                "conveyor_unconfigured",
                "the conveyor is not configured".into(),
                None,
            )
        })?;
        let bearer = st
            .bundle_minter
            .mint(tenant, App::Conveyor)
            .await
            .map(|m| m.token.expose().to_owned())
            .map_err(|e| {
                tracing::warn!(error = ?e, "the conveyor licence cannot be minted");
                ApiError::Unavailable(
                    "conveyor_unavailable",
                    "the conveyor licence cannot be minted".into(),
                    None,
                )
            })?;
        Ok(Self::new(st.http.clone(), cfg, tenant, bearer))
    }

    /// The client of `tenant` presenting a token already minted for that tenant's conveyor licence
    /// (the conversation export target's dedicated tenant). Unset `CONVEYOR_URL` is `conveyor_unconfigured`.
    pub fn for_tenant_with_token(st: &AppState, tenant: Uuid, bearer: String) -> ApiResult<Self> {
        let cfg = st.cfg.conveyor.clone().ok_or_else(|| {
            ApiError::Unavailable(
                "conveyor_unconfigured",
                "the conveyor is not configured".into(),
                None,
            )
        })?;
        Ok(Self::new(st.http.clone(), cfg, tenant, bearer))
    }

    fn auth(&self) -> Auth<'_> {
        Auth {
            token: Some(&self.bearer),
            tenant: Some(self.tenant),
            actor: None,
            app: None,
            licence_id: None,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.base_url)
    }

    /// One POST, answering the parsed JSON body. Any non-2xx, timeout or unreadable answer is a coded error.
    async fn post(
        &self,
        op: &'static str,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> ApiResult<Value> {
        let req = self
            .auth()
            .apply(self.http.post(self.url(path)))
            .timeout(timeout)
            .json(body);
        let resp = crate::observability::upstream_http(NAME, op.into(), req.send())
            .await
            .map_err(|e| {
                tracing::warn!(
                    upstream = NAME,
                    op,
                    timeout = e.is_timeout(),
                    connect = e.is_connect(),
                    "upstream unreachable"
                );
                ApiError::Unavailable(
                    "conveyor_unavailable",
                    "the conveyor is unreachable".into(),
                    None,
                )
            })?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|_| {
            ApiError::Unavailable(
                "conveyor_unavailable",
                "the conveyor's answer could not be read".into(),
                None,
            )
        })?;
        if !status.is_success() {
            tracing::warn!(op, status = status.as_u16(), "conveyor_refused");
            return Err(ApiError::BadGateway(
                "conveyor_refused",
                format!("the conveyor refused {op} (HTTP {})", status.as_u16()),
            ));
        }
        serde_json::from_slice::<Value>(&bytes).map_err(|_| {
            ApiError::BadGateway(
                "conveyor_bad_answer",
                format!("the conveyor's {op} answer was not JSON"),
            )
        })
    }

    /// Upload `bytes` as a conveyor document (max [`MAX_IMAGE_BYTES`]) and answer its id.
    pub async fn create_document(
        &self,
        bytes: &[u8],
        content_type: &str,
        title: &str,
    ) -> ApiResult<Uuid> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(ApiError::TooLarge(
                IMAGE_TOO_LARGE,
                format!(
                    "the image is {} bytes; at most {MAX_IMAGE_BYTES} are accepted",
                    bytes.len()
                ),
            ));
        }
        use base64::Engine as _;
        let content_base64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let body = json!({
            "input": {
                "title": title,
                "content_type": content_type,
                "content_base64": content_base64,
            }
        });
        let v = self
            .post(
                "documents.create",
                "/api/actions/documents.create/invocations",
                &body,
                DOCUMENTS_TIMEOUT,
            )
            .await?;
        v.pointer("/output/id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| {
                ApiError::BadGateway(
                    "conveyor_bad_answer",
                    "the conveyor answered no readable document id".into(),
                )
            })
    }

    /// Invoke one registered conveyor action with this tenant's licence bearer. The answer is the
    /// action's JSON body (`{"output": ...}`); an `Idempotency-Key` is sent when given.
    pub async fn invoke_action(
        &self,
        action: &str,
        input: Value,
        idempotency_key: Option<&str>,
    ) -> ApiResult<Value> {
        let mut req = self
            .auth()
            .apply(
                self.http
                    .post(self.url(&format!("/api/actions/{action}/invocations"))),
            )
            .timeout(CONVEYOR_ACTION_TIMEOUT)
            .json(&json!({ "input": input }));
        if let Some(key) = idempotency_key {
            req = req.header("idempotency-key", key);
        }
        let resp = crate::observability::upstream_http(NAME, "action".into(), req.send())
            .await
            .map_err(|e| {
                tracing::warn!(
                    upstream = NAME,
                    action,
                    timeout = e.is_timeout(),
                    connect = e.is_connect(),
                    "conveyor action call failed"
                );
                ApiError::BadGateway(
                    "conveyor_unavailable",
                    "The conveyor could not be reached.".into(),
                )
            })?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let code = body
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("conveyor_action_refused");
            let detail = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the conveyor refused the action");
            return Err(ApiError::BadGateway(
                "conveyor_action_refused",
                format!("{detail} ({code})"),
            ));
        }
        Ok(body)
    }

    /// Render document `document` to SVG.
    pub async fn generate_svg(&self, document: Uuid) -> ApiResult<GeneratedSvg> {
        let body = json!({ "input": { "document": document } });
        let v = self
            .post(
                "media.generate_svg",
                "/api/actions/media.generate_svg/invocations",
                &body,
                self.cfg.timeout,
            )
            .await?;
        let out = v.get("output").ok_or_else(|| {
            ApiError::BadGateway(
                "conveyor_bad_answer",
                "the conveyor's media.generate_svg answer carried no output".into(),
            )
        })?;
        let svg = out
            .get("svg")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                ApiError::BadGateway(
                    "conveyor_bad_answer",
                    "the conveyor's media.generate_svg answer carried no SVG".into(),
                )
            })?;
        let bytes = out.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let seconds = out.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
        let document = out.get("document").cloned().unwrap_or(Value::Null);
        Ok(GeneratedSvg {
            svg,
            bytes,
            seconds,
            document,
        })
    }

    /// Upload `image` and vectorise it. No image → [`NO_CUSTOMER_IMAGE`]; over [`MAX_IMAGE_BYTES`] →
    /// [`IMAGE_TOO_LARGE`]; otherwise the SVG plus the stored document id.
    pub async fn vectorise(&self, image: Option<Image<'_>>) -> ApiResult<Vectorised> {
        let Some(image) = image else {
            return Err(ApiError::Unprocessable(
                NO_CUSTOMER_IMAGE,
                "the conversation has no customer image to vectorise".into(),
            ));
        };
        if image.bytes.len() > MAX_IMAGE_BYTES {
            return Err(ApiError::TooLarge(
                IMAGE_TOO_LARGE,
                format!(
                    "the image is {} bytes; at most {MAX_IMAGE_BYTES} are accepted",
                    image.bytes.len()
                ),
            ));
        }
        let document = self
            .create_document(image.bytes, image.content_type, "vectorise")
            .await?;
        let out = self.generate_svg(document).await?;
        Ok(Vectorised {
            svg: out.svg,
            document,
            bytes: out.bytes,
            seconds: out.seconds,
        })
    }
}

/// The per-tenant licence bearer artifact_service accepts, minted on demand: [`App::Agent`] is the bearer the
/// tenant erasure presents to artifact_service, accepted as any active licence for the tenant. The runner's role
/// cannot read `tenants.licence_token_encrypted`, so this is how it fetches the conversation image.
pub async fn artifacts_licence(st: &AppState, tenant: Uuid) -> ApiResult<Licence> {
    let token = st
        .bundle_minter
        .mint(tenant, App::Agent)
        .await
        .map(|m| m.token.expose().to_owned())
        .map_err(|e| {
            tracing::warn!(error = ?e, "the artifact bearer cannot be minted");
            ApiError::Unavailable(
                "conveyor_unavailable",
                "the tenant's artifact licence cannot be minted".into(),
                None,
            )
        })?;
    Ok(Licence::from_token(tenant, token))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use super::*;

    const DOC: Uuid = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
    const TENANT: Uuid = Uuid::from_u128(0xfeed_face_0000_0000_0000_0000_0000_0001);

    /// One recorded call.
    #[derive(Clone, Debug)]
    struct Call {
        auth: Option<String>,
        tenant: Option<String>,
        body: Value,
    }

    type Log = Arc<Mutex<Vec<Call>>>;

    fn record(log: &Log, headers: &HeaderMap, body: Value) {
        let h = |k: &str| {
            headers
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        log.lock().unwrap().push(Call {
            auth: h("authorization"),
            tenant: h("x-tenant-id"),
            body,
        });
    }

    async fn documents(
        State(log): State<Log>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (axum::http::StatusCode, Json<Value>) {
        record(&log, &headers, body);
        (
            axum::http::StatusCode::CREATED,
            Json(json!({"output": {"id": DOC.to_string()}})),
        )
    }

    async fn generate(
        State(log): State<Log>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (axum::http::StatusCode, Json<Value>) {
        record(&log, &headers, body);
        (
            axum::http::StatusCode::OK,
            Json(
                json!({"output": {"svg": "<svg/>", "bytes": 5, "seconds": 1.5,
                                   "document": {"id": DOC.to_string()}}}),
            ),
        )
    }

    /// A stub conveyor on 127.0.0.1:0, and the log it fills.
    async fn stub() -> (String, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/api/actions/documents.create/invocations", post(documents))
            .route(
                "/api/actions/media.generate_svg/invocations",
                post(generate),
            )
            .with_state(log.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), log)
    }

    fn client(base_url: String) -> ConveyorClient {
        ConveyorClient::new(
            reqwest::Client::new(),
            ConveyorConfig {
                base_url,
                timeout: Duration::from_secs(5),
            },
            TENANT,
            "test-token".to_owned(),
        )
    }

    #[tokio::test]
    async fn vectorise_uploads_then_renders_with_the_tenant_headers() {
        let (base, log) = stub().await;
        let out = client(base)
            .vectorise(Some(Image {
                bytes: b"png-bytes",
                content_type: "image/png",
            }))
            .await
            .unwrap();
        assert_eq!(out.document, DOC);
        assert_eq!(out.svg, "<svg/>");
        assert_eq!(out.bytes, 5);
        assert_eq!(out.seconds, 1.5);
        let calls = log.lock().unwrap().clone();
        assert_eq!(
            calls.len(),
            2,
            "one documents.create and one media.generate_svg"
        );
        for c in &calls {
            assert_eq!(c.auth.as_deref(), Some("Bearer test-token"));
            assert_eq!(c.tenant.as_deref(), Some(&TENANT.to_string()[..]));
        }
        // documents.create: the base64 of the bytes and the media type
        let create = &calls[0].body["input"];
        assert_eq!(create["content_type"], json!("image/png"));
        assert_eq!(create["title"], json!("vectorise"));
        assert_eq!(create["content_base64"], json!("cG5nLWJ5dGVz"));
        // media.generate_svg: the document id
        assert_eq!(calls[1].body["input"]["document"], json!(DOC.to_string()));
    }

    #[tokio::test]
    async fn no_image_is_a_clean_refusal_without_a_call() {
        let (base, log) = stub().await;
        let e = client(base).vectorise(None).await.unwrap_err();
        assert_eq!(e.code(), NO_CUSTOMER_IMAGE);
        assert!(log.lock().unwrap().is_empty(), "no image: no conveyor call");
    }

    #[tokio::test]
    async fn an_image_over_the_cap_is_refused_without_a_call() {
        let (base, log) = stub().await;
        let too_big = vec![0u8; MAX_IMAGE_BYTES + 1];
        let e = client(base)
            .vectorise(Some(Image {
                bytes: &too_big,
                content_type: "image/png",
            }))
            .await
            .unwrap_err();
        assert_eq!(e.code(), IMAGE_TOO_LARGE);
        assert!(
            log.lock().unwrap().is_empty(),
            "over the cap: no conveyor call"
        );
    }

    #[test]
    fn config_is_unset_without_the_url_and_validates_the_timeout() {
        let none = |_: &str| None::<String>;
        assert!(ConveyorConfig::from_lookup(&none).unwrap().is_none());

        let bad = |k: &str| match k {
            "CONVEYOR_URL" => Some("http://x:1/".to_string()),
            "CONVEYOR_TIMEOUT_SECS" => Some("0".to_string()),
            _ => None,
        };
        assert!(ConveyorConfig::from_lookup(&bad).is_err());

        let good = |k: &str| (k == "CONVEYOR_URL").then(|| "http://x:1/".to_string());
        let cfg = ConveyorConfig::from_lookup(&good).unwrap().unwrap();
        assert_eq!(cfg.base_url, "http://x:1");
        assert_eq!(cfg.timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
    }

    #[tokio::test]
    async fn a_refused_render_is_a_coded_error() {
        // a stub that answers 500 on the render
        let app = Router::new()
            .route(
                "/api/actions/documents.create/invocations",
                post(|| async {
                    (
                        axum::http::StatusCode::CREATED,
                        Json(json!({"output": {"id": DOC.to_string()}})),
                    )
                }),
            )
            .route(
                "/api/actions/media.generate_svg/invocations",
                post(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({})),
                    )
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let e = client(format!("http://{addr}"))
            .vectorise(Some(Image {
                bytes: b"x",
                content_type: "image/png",
            }))
            .await
            .unwrap_err();
        assert_eq!(e.code(), "conveyor_refused");
    }
}

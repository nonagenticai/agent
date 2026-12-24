//! The conveyor client and its built-ins: `drawing.vectorise` (the customer's image → SVG) and the Jeveration
//! text-to-image action behind `image.generate`.
//!
//! Conveyor actions, all `POST {CONVEYOR_URL}/api/actions/<action>/invocations`:
//! - `documents.create` `{"input": {"title", "content_type", "content_base64"}}` → `201 {"output": {"id": "<uuid>"}}`;
//!   the uploaded image is kept as a conveyor document.
//! - `media.generate_svg` `{"input": {"document": "<uuid>"}}` → `200 {"output": {"svg", "bytes", "seconds",
//!   "document"}}`; it renders the document to SVG, taking about 85 s, and the host renders one document at a time,
//!   so the action's timeout must exceed that ([`DEFAULT_TIMEOUT_SECS`]).
//! - `media.jeveration_text_to_image` `{"input": {"prompt": "...", "seed"?: <int>}}` → `200 {"output": {"image_b64",
//!   "width", "height", "seed", "elapsed_ms", "cuda", "document"}}`; the conveyor stores the 512×512 PNG as a tenant
//!   document (`document.id`) and the bytes are fetched from `GET /api/documents/{id}/content`
//!   ([`ConveyorClient::jeveration_text_to_image`]). The action's timeout is 120 s and the host is single-flight with
//!   a 5 s cooldown; a host 429 arrives as `503 action-upstream-throttled` and is never auto-retried here.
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

/// `CONVEYOR_TIMEOUT_SECS` default. It sits 60 s above `media.generate_svg`'s own
/// 1200 s action budget (itself above the 900 s Unlimited-SVG host ceiling): a
/// render is ~85 s (a hard one measured 482 s) and the host serves one at a time
/// for the whole estate, so the budget covers the queue ahead of this call and
/// still lets conveyor's typed timeout answer first.
pub const DEFAULT_TIMEOUT_SECS: u64 = 1260;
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

/// `media.jeveration_text_to_image`'s timeout: the conveyor action budgets 120 s (warm render ~0.15–1.3 s, a cold
/// model load up to ~120 s) inside the host's 180 s bridge ceiling. Slightly above the action so the conveyor's own
/// typed `504 action-timeout` reaches us instead of a client-side timeout.
pub const JEVERATION_TIMEOUT: Duration = Duration::from_secs(130);
/// The Jeveration host's prompt cap, in characters (the action's schema refuses a longer prompt).
pub const PROMPT_MAX_CHARS: usize = 4000;
/// The refusal code when the image host is busy or in its cooldown (`429`, or the conveyor's
/// `503 action-upstream-throttled`): the caller may try again in a few seconds; nothing retries automatically.
pub const IMAGE_THROTTLED: &str = "image_throttled";
/// The longest `Retry-After` (seconds) a throttled image action passes on to the caller. The conveyor's problem
/// response carries the host cooldown; a larger (or malformed) value is clamped so a caller is never told to wait
/// unboundedly.
pub const MAX_RETRY_AFTER_SECS: u64 = 300;
/// The refusal code when the image host is not configured for the tenant.
pub const IMAGE_UNCONFIGURED: &str = "image_unconfigured";
/// The refusal code when the image host refused the request.
pub const IMAGE_REFUSED: &str = "image_refused";
/// The refusal code when the image host could not be reached or answered with an error.
pub const IMAGE_UNAVAILABLE: &str = "image_unavailable";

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
        // host that serves one render at a time); the cap is 1260 s (action + 60 s margin)
        // so this client receives conveyor's typed timeout instead of racing it.
        if !(1..=1_260).contains(&secs) {
            anyhow::bail!("CONVEYOR_TIMEOUT_SECS must be between 1 and 1260");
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

/// A Jeveration text-to-image render: the PNG bytes fetched from the conveyor document it was stored as, and the
/// render metadata. The host's passthrough `image_b64` and `cuda` fields are never read or exposed.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedImage {
    /// The rendered PNG bytes (the conveyor document's content).
    pub bytes: Vec<u8>,
    /// The conveyor document the PNG was stored as.
    pub document: Uuid,
    /// The width the host reported (512 for Jeveration).
    pub width: Option<u32>,
    /// The height the host reported (512 for Jeveration).
    pub height: Option<u32>,
    /// The seed the host used.
    pub seed: Option<u64>,
    /// What the host measured for the render, in milliseconds.
    pub elapsed_ms: Option<f64>,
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

    /// `media.jeveration_text_to_image`: a prompt (1..=[`PROMPT_MAX_CHARS`] characters) and an optional seed. The
    /// conveyor calls the tenant's Jeveration host, stores the 512×512 PNG as a tenant document and answers its id;
    /// the bytes are then fetched from the conveyor's document route on the same tenant bearer. The action's
    /// passthrough `image_b64` and `cuda` are never read or returned. A busy/cooldown host (`503
    /// action-upstream-throttled`, or `429`) is [`IMAGE_THROTTLED`]; nothing is retried here.
    pub async fn jeveration_text_to_image(
        &self,
        prompt: &str,
        seed: Option<u64>,
    ) -> ApiResult<GeneratedImage> {
        let prompt = prompt.trim();
        let chars = prompt.chars().count();
        if chars == 0 || chars > PROMPT_MAX_CHARS {
            return Err(ApiError::Unprocessable(
                "invalid_input",
                format!("the prompt must be 1 to {PROMPT_MAX_CHARS} characters"),
            ));
        }
        // `seed` is omitted when absent: the action's schema refuses an unknown field, and `null` is not an integer.
        let mut input = serde_json::Map::new();
        input.insert("prompt".into(), Value::String(prompt.to_owned()));
        if let Some(seed) = seed {
            input.insert("seed".into(), json!(seed));
        }
        let body = json!({ "input": Value::Object(input) });
        let req = self
            .auth()
            .apply(
                self.http
                    .post(self.url("/api/actions/media.jeveration_text_to_image/invocations")),
            )
            .timeout(JEVERATION_TIMEOUT)
            .json(&body);
        let resp = crate::observability::upstream_http(
            NAME,
            "media.jeveration_text_to_image".into(),
            req.send(),
        )
        .await
        .map_err(|e| {
            tracing::warn!(
                upstream = NAME,
                timeout = e.is_timeout(),
                connect = e.is_connect(),
                "upstream unreachable"
            );
            ApiError::Unavailable(
                IMAGE_UNAVAILABLE,
                "The image service could not be reached. Please try again shortly.".into(),
                None,
            )
        })?;
        let status = resp.status();
        let retry_after = retry_after_secs(resp.headers());
        let bytes = resp.bytes().await.map_err(|_| {
            ApiError::Unavailable(
                IMAGE_UNAVAILABLE,
                "The image service's answer could not be read. Please try again shortly.".into(),
                None,
            )
        })?;
        if !status.is_success() {
            return Err(image_action_error(status.as_u16(), &bytes, retry_after));
        }
        let answer: Value = serde_json::from_slice(&bytes).map_err(|_| {
            ApiError::BadGateway(
                "conveyor_bad_answer",
                "the conveyor's image answer was not JSON".into(),
            )
        })?;
        let out = answer.get("output").ok_or_else(|| {
            ApiError::BadGateway(
                "conveyor_bad_answer",
                "the conveyor's image answer carried no output".into(),
            )
        })?;
        let document = out
            .pointer("/document/id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| {
                ApiError::BadGateway(
                    "conveyor_bad_answer",
                    "the conveyor's image answer carried no readable document id".into(),
                )
            })?;
        let width = out
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let height = out
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let seed = out.get("seed").and_then(Value::as_u64);
        let elapsed_ms = out.get("elapsed_ms").and_then(Value::as_f64);
        // The rendered bytes: the tenant document the conveyor stored them as, read back on the same bearer.
        let req = self
            .auth()
            .apply(
                self.http
                    .get(self.url(&format!("/api/documents/{document}/content"))),
            )
            .timeout(DOCUMENTS_TIMEOUT);
        let resp =
            crate::observability::upstream_http(NAME, "documents.content".into(), req.send())
                .await
                .map_err(|e| {
                    tracing::warn!(
                        upstream = NAME,
                        timeout = e.is_timeout(),
                        connect = e.is_connect(),
                        "upstream unreachable"
                    );
                    ApiError::Unavailable(
                        IMAGE_UNAVAILABLE,
                        "The image service's document could not be read. Please try again shortly."
                            .into(),
                        None,
                    )
                })?;
        let status = resp.status();
        if !status.is_success() {
            tracing::warn!(status = status.as_u16(), "conveyor_document_fetch_refused");
            return Err(match status.as_u16() {
                404 => ApiError::BadGateway(
                    "conveyor_bad_answer",
                    "the conveyor's stored image document was not found".into(),
                ),
                503 => ApiError::Unavailable(
                    IMAGE_UNAVAILABLE,
                    "The image service is temporarily unavailable. Please try again shortly."
                        .into(),
                    None,
                ),
                s => ApiError::BadGateway(
                    "conveyor_refused",
                    format!("the conveyor refused the image document read (HTTP {s})"),
                ),
            });
        }
        let bytes = resp.bytes().await.map_err(|_| {
            ApiError::Unavailable(
                IMAGE_UNAVAILABLE,
                "The image service's document could not be read. Please try again shortly.".into(),
                None,
            )
        })?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(ApiError::TooLarge(
                IMAGE_TOO_LARGE,
                format!(
                    "the image is {} bytes; at most {MAX_IMAGE_BYTES} are accepted",
                    bytes.len()
                ),
            ));
        }
        Ok(GeneratedImage {
            bytes: bytes.to_vec(),
            document,
            width,
            height,
            seed,
            elapsed_ms,
        })
    }
}

/// The action response's `Retry-After` header in seconds, clamped to [`MAX_RETRY_AFTER_SECS`]. Accepts delay-seconds
/// (`5`, trimmed) or an IMF-fixdate (`Wed, 23 Dec 2026 16:00:05 GMT`, converted to a delay; a date in the past is
/// `0`). A missing, non-UTF-8 or otherwise invalid value is `None`.
fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs.min(MAX_RETRY_AFTER_SECS));
    }
    let when = chrono::DateTime::parse_from_rfc2822(raw).ok()?;
    let wait = when.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some((wait.num_seconds().max(0) as u64).min(MAX_RETRY_AFTER_SECS))
}

/// A non-2xx conveyor action answer as the image op's coded refusal. The conveyor answers RFC 9457 problem JSON
/// (`type` is the code, `detail` the message); the older `{error: {code, message}}` shape is read too. The
/// upstream's own body is never echoed. A busy/cooldown host (`503 action-upstream-throttled`, `429`) is
/// [`IMAGE_THROTTLED`], a retryable refusal the caller may repeat after a few seconds (the response's `Retry-After`
/// seconds, clamped, when the conveyor sent one; `ApiError::Unavailable` carries it to the API response header);
/// nothing retries it here.
fn image_action_error(status: u16, body: &[u8], retry_after: Option<u64>) -> ApiError {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let code = v
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/error/code").and_then(Value::as_str))
        .unwrap_or("");
    tracing::warn!(status, code, "conveyor_image_action_refused");
    match (status, code) {
        (503, "action-upstream-throttled") | (429, _) => ApiError::Unavailable(
            IMAGE_THROTTLED,
            "The image service is busy right now. Please try again in a few seconds.".into(),
            retry_after,
        ),
        (503, "action-service-unconfigured") | (_, "service_unconfigured") => {
            ApiError::Unavailable(
                IMAGE_UNCONFIGURED,
                "The image service is not configured for this workspace.".into(),
                None,
            )
        }
        (503, "action-circuit-open") | (502, _) | (503, _) | (504, _) => ApiError::Unavailable(
            IMAGE_UNAVAILABLE,
            "The image service is temporarily unavailable. Please try again shortly.".into(),
            None,
        ),
        (422, "action-external-refused") => ApiError::BadGateway(
            IMAGE_REFUSED,
            "The image service refused the request.".into(),
        ),
        (422, "action-invalid-input") => {
            ApiError::Unprocessable("invalid_input", "the image request is not valid".into())
        }
        (401 | 403, _) => ApiError::Unavailable(
            "conveyor_refused",
            "The conveyor refused this workspace's licence.".into(),
            None,
        ),
        _ => ApiError::BadGateway(
            "conveyor_action_refused",
            format!(
                "the conveyor refused the image action (HTTP {status}{})",
                if code.is_empty() {
                    String::new()
                } else {
                    format!(", {code}")
                }
            ),
        ),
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

    // ---- media.jeveration_text_to_image --------------------------------------------------------------------------

    const JEVERATION_ACTION: &str = "/api/actions/media.jeveration_text_to_image/invocations";

    async fn serve(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// The action's answer. `image_b64` is deliberately NOT base64: the client must read the stored document's
    /// bytes, never the passthrough field; `cuda` is host detail the client must ignore.
    fn jeveration_output() -> Value {
        json!({"output": {
            "image_b64": "!!not-base64!!",
            "width": 512, "height": 512, "seed": 42, "elapsed_ms": 145.6,
            "cuda": {"allocated": 123},
            "document": {"id": DOC.to_string(), "kind": "document", "title": "Generated image"}
        }})
    }

    async fn jeveration_action(
        State(log): State<Log>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (axum::http::StatusCode, Json<Value>) {
        record(&log, &headers, body);
        (axum::http::StatusCode::OK, Json(jeveration_output()))
    }

    async fn jeveration_document(
        State(log): State<Log>,
        headers: HeaderMap,
        axum::extract::Path(id): axum::extract::Path<String>,
    ) -> ([(axum::http::header::HeaderName, &'static str); 1], Vec<u8>) {
        record(&log, &headers, json!({"document": id}));
        (
            [(axum::http::header::CONTENT_TYPE, "image/png")],
            b"\x89PNG-render".to_vec(),
        )
    }

    #[tokio::test]
    async fn jeveration_calls_the_action_then_reads_the_stored_document() {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(JEVERATION_ACTION, post(jeveration_action))
            .route(
                "/api/documents/{id}/content",
                axum::routing::get(jeveration_document),
            )
            .with_state(log.clone());
        let base = serve(app).await;
        let out = client(base)
            .jeveration_text_to_image("  a red fox  ", Some(42))
            .await
            .unwrap();
        assert_eq!(
            out.bytes.as_slice(),
            b"\x89PNG-render",
            "the document's bytes, not image_b64"
        );
        assert_eq!(out.document, DOC);
        assert_eq!((out.width, out.height), (Some(512), Some(512)));
        assert_eq!(out.seed, Some(42));
        assert_eq!(out.elapsed_ms, Some(145.6));
        let calls = log.lock().unwrap().clone();
        assert_eq!(
            calls.len(),
            2,
            "one action invocation and one document read"
        );
        for c in &calls {
            assert_eq!(c.auth.as_deref(), Some("Bearer test-token"));
            assert_eq!(c.tenant.as_deref(), Some(&TENANT.to_string()[..]));
        }
        assert_eq!(
            calls[0].body,
            json!({"input": {"prompt": "a red fox", "seed": 42}}),
            "the action gets the trimmed prompt and the seed only"
        );
        assert_eq!(calls[1].body, json!({"document": DOC.to_string()}));
    }

    #[tokio::test]
    async fn jeveration_omits_an_absent_seed() {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(JEVERATION_ACTION, post(jeveration_action))
            .route(
                "/api/documents/{id}/content",
                axum::routing::get(jeveration_document),
            )
            .with_state(log.clone());
        let base = serve(app).await;
        let out = client(base)
            .jeveration_text_to_image("a red fox", None)
            .await
            .unwrap();
        assert_eq!(out.bytes.as_slice(), b"\x89PNG-render");
        assert_eq!(
            log.lock().unwrap()[0].body,
            json!({"input": {"prompt": "a red fox"}}),
            "no seed field when none was given"
        );
    }

    #[tokio::test]
    async fn jeveration_refuses_a_bad_prompt_without_a_call() {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(JEVERATION_ACTION, post(jeveration_action))
            .with_state(log.clone());
        let base = serve(app).await;
        let e = client(base.clone())
            .jeveration_text_to_image("   ", None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "invalid_input");
        let too_long = "a".repeat(PROMPT_MAX_CHARS + 1);
        let e = client(base)
            .jeveration_text_to_image(&too_long, None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "invalid_input");
        assert!(
            log.lock().unwrap().is_empty(),
            "no call for an invalid prompt"
        );
        // the cap itself is accepted (the action's schema enforces the same bound)
        let log2: Log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(JEVERATION_ACTION, post(jeveration_action))
            .route(
                "/api/documents/{id}/content",
                axum::routing::get(jeveration_document),
            )
            .with_state(log2.clone());
        let base = serve(app).await;
        client(base)
            .jeveration_text_to_image(&"a".repeat(PROMPT_MAX_CHARS), None)
            .await
            .unwrap();
        assert_eq!(log2.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn jeveration_throttled_is_a_clear_retryable_refusal_without_retry() {
        for (status, body) in [
            (
                503u16,
                json!({"type": "action-upstream-throttled", "title": "Service Unavailable",
                       "status": 503, "detail": "jeveration is throttled with 429"}),
            ),
            (
                429,
                json!({"type": "usage_quota_exceeded", "detail": "cap reached"}),
            ),
        ] {
            let hits = Arc::new(Mutex::new(0usize));
            let h = hits.clone();
            let st = axum::http::StatusCode::from_u16(status).unwrap();
            let app = Router::new().route(
                JEVERATION_ACTION,
                post(move || {
                    let h = h.clone();
                    let body = body.clone();
                    async move {
                        *h.lock().unwrap() += 1;
                        (st, Json(body))
                    }
                }),
            );
            let base = serve(app).await;
            let e = client(base)
                .jeveration_text_to_image("a red fox", None)
                .await
                .unwrap_err();
            assert_eq!(e.code(), IMAGE_THROTTLED);
            let (s, code) = e.status_and_code();
            assert_eq!((s.as_u16(), code), (503, IMAGE_THROTTLED));
            assert!(e.to_string().contains("try again"), "{e}");
            assert_eq!(*hits.lock().unwrap(), 1, "no automatic retry");
        }
    }

    #[tokio::test]
    async fn jeveration_throttled_carries_a_clamped_retry_after_header_when_present() {
        use axum::response::IntoResponse;

        for (status, body, header, want) in [
            (
                503u16,
                json!({"type": "action-upstream-throttled", "title": "Service Unavailable",
                       "status": 503, "detail": "jeveration is throttled with 429"}),
                Some("5"),
                Some(5u64),
            ),
            (
                429,
                json!({"type": "usage_quota_exceeded", "detail": "cap reached"}),
                Some(" 7 "),
                Some(7),
            ),
            (
                503,
                json!({"type": "action-upstream-throttled", "detail": "busy"}),
                Some("99999"),
                Some(MAX_RETRY_AFTER_SECS),
            ),
            (
                503,
                json!({"type": "action-upstream-throttled", "detail": "busy"}),
                Some("soon"),
                None,
            ),
            (
                503,
                json!({"type": "action-upstream-throttled", "detail": "busy"}),
                Some("-1"),
                None,
            ),
            (
                503,
                json!({"type": "action-upstream-throttled", "detail": "busy"}),
                None,
                None,
            ),
            (
                503,
                json!({"type": "action-upstream-throttled", "detail": "busy"}),
                Some("Wed, 23 Dec 2099 16:00:05 GMT"),
                Some(MAX_RETRY_AFTER_SECS),
            ),
        ] {
            let st = axum::http::StatusCode::from_u16(status).unwrap();
            let app = Router::new().route(
                JEVERATION_ACTION,
                post(move || {
                    let body = body.clone();
                    async move {
                        let mut resp = (st, Json(body)).into_response();
                        if let Some(v) = header {
                            resp.headers_mut().insert(
                                axum::http::header::RETRY_AFTER,
                                axum::http::HeaderValue::from_static(v),
                            );
                        }
                        resp
                    }
                }),
            );
            let base = serve(app).await;
            let e = client(base)
                .jeveration_text_to_image("a red fox", None)
                .await
                .unwrap_err();
            assert_eq!(e.code(), IMAGE_THROTTLED);
            assert!(
                matches!(&e, ApiError::Unavailable(_, _, retry) if *retry == want),
                "HTTP {status} with Retry-After {header:?}: expected {want:?}, got {e:?}"
            );
            let resp = e.into_response();
            let sent = resp
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            assert_eq!(
                sent.as_deref(),
                want.map(|s| s.to_string()).as_deref(),
                "the API response carries Retry-After as other Unavailable errors do"
            );
        }
    }

    #[tokio::test]
    async fn jeveration_non_throttle_refusals_ignore_retry_after() {
        use axum::response::IntoResponse;

        // A past HTTP-date parses as an immediate retry (0 s), not an error.
        let past = chrono::DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            reqwest::header::HeaderValue::from_str(&past.to_rfc2822()).unwrap(),
        );
        assert_eq!(retry_after_secs(&headers), Some(0));

        for (status, body, code) in [
            (
                503u16,
                json!({"type": "action-circuit-open", "detail": "circuit open"}),
                IMAGE_UNAVAILABLE,
            ),
            (
                422,
                json!({"type": "action-external-refused", "detail": "refused"}),
                IMAGE_REFUSED,
            ),
        ] {
            let st = axum::http::StatusCode::from_u16(status).unwrap();
            let app = Router::new().route(
                JEVERATION_ACTION,
                post(move || {
                    let body = body.clone();
                    async move {
                        let mut resp = (st, Json(body)).into_response();
                        resp.headers_mut().insert(
                            axum::http::header::RETRY_AFTER,
                            axum::http::HeaderValue::from_static("9"),
                        );
                        resp
                    }
                }),
            );
            let base = serve(app).await;
            let e = client(base)
                .jeveration_text_to_image("a red fox", None)
                .await
                .unwrap_err();
            assert_eq!(e.code(), code, "HTTP {status}: {e}");
            if let ApiError::Unavailable(_, _, retry) = &e {
                assert!(
                    retry.is_none(),
                    "only the throttled mapping carries Retry-After"
                );
            }
            let resp = e.into_response();
            assert!(
                resp.headers()
                    .get(axum::http::header::RETRY_AFTER)
                    .is_none(),
                "HTTP {status} does not set Retry-After for {code}"
            );
        }
    }

    #[tokio::test]
    async fn jeveration_other_failures_map_cleanly() {
        for (status, body, code) in [
            (
                422,
                json!({"type": "action-external-refused", "detail": "jeveration refused the call with 401"}),
                IMAGE_REFUSED,
            ),
            (
                503,
                json!({"type": "action-service-unconfigured", "detail": "no endpoint"}),
                IMAGE_UNCONFIGURED,
            ),
            (
                502,
                json!({"type": "action-upstream-failed", "detail": "jeveration answered 500"}),
                IMAGE_UNAVAILABLE,
            ),
            (
                504,
                json!({"type": "action-timeout", "detail": "timed out"}),
                IMAGE_UNAVAILABLE,
            ),
            (
                422,
                json!({"type": "action-invalid-input", "detail": "schema"}),
                "invalid_input",
            ),
        ] {
            let st = axum::http::StatusCode::from_u16(status).unwrap();
            let app = Router::new().route(
                JEVERATION_ACTION,
                post(move || {
                    let body = body.clone();
                    async move { (st, Json(body)) }
                }),
            );
            let base = serve(app).await;
            let e = client(base)
                .jeveration_text_to_image("a red fox", None)
                .await
                .unwrap_err();
            assert_eq!(e.code(), code, "HTTP {status}: {e}");
            assert!(
                !e.to_string().contains("no endpoint") && !e.to_string().contains("schema"),
                "the upstream detail is not echoed: {e}"
            );
        }
    }

    #[tokio::test]
    async fn jeveration_document_fetch_failures_are_coded() {
        for (status, code) in [
            (404u16, "conveyor_bad_answer"),
            (503, IMAGE_UNAVAILABLE),
            (403, "conveyor_refused"),
        ] {
            let st = axum::http::StatusCode::from_u16(status).unwrap();
            let app = Router::new()
                .route(
                    JEVERATION_ACTION,
                    post(|| async { (axum::http::StatusCode::OK, Json(jeveration_output())) }),
                )
                .route(
                    "/api/documents/{id}/content",
                    axum::routing::get(move || async move { st }),
                );
            let base = serve(app).await;
            let e = client(base)
                .jeveration_text_to_image("a red fox", Some(1))
                .await
                .unwrap_err();
            assert_eq!(e.code(), code, "document read HTTP {status}: {e}");
        }
    }
}

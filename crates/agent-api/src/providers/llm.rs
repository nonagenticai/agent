//! LLM runtime resolution (B3 T3; D70, D69, D89; tenant-services v1): resolves the canonical service row
//! (`tenant_service_endpoint`) serving one use of a tenant.
//!
//! - [`resolve`] (B4 runtime, B5 gates, B3 T4d speech + interaction backend): the service + model + key serving one
//!   use. The platform-owned tenant (D70) resolves the same way through its `llm_medium`/`decision_model` rows; every
//!   canonical model service is BYO and a missing row is the typed 503 `unconfigured`. [`resolve_in`] is the same
//!   with its inputs spelled out ([`ResolveCtx`]), for callers that hold no `AppState` (the interaction backend).
//!   [`resolve_service`] resolves a canonical service by its contract key (the dedicated R1 `gate_judge`) through
//!   the same BYO/estate-router path with no platform fallback.
//! - `live_problems` and the legacy provider CRUD/design helpers were removed with the legacy provider and slot
//!   tables (issue #198). Resolution never reads a platform fallback.
//! - [`LlmKey`]/[`ResolvedLlm`] carry the resolved endpoint; [`send_with_transient_retry`] retries transient
//!   upstream failures; [`router_identity_headers`] names the billed tenant on platform-funded calls.
use std::future::Future;
use std::time::Duration;

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::config::InternalProvidersConfig;
use crate::crypto::keyring::Keyring;
use crate::design::{DesignOf, JobRef, Registry};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::tenants::app_licence::{self, App, BundleMinter};

/// A provider's API dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// OpenAI-compatible (vLLM, …): models at `{base_url}/models`; as a speech provider the OpenAI audio API
    /// (`/audio/transcriptions`, `/audio/speech`).
    Openai,
    /// Laya System-1: models at `{base_url}/v1/models`.
    Laya,
    /// A w2v speech gateway (B3 T4d, D101/D102; crate::voice `w2v` contract): `asr` / `tts` only; probed at
    /// `{base_url}/health`.
    W2v,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Openai => "openai",
            Kind::Laya => "laya",
            Kind::W2v => "w2v",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai" => Some(Kind::Openai),
            "laya" => Some(Kind::Laya),
            "w2v" => Some(Kind::W2v),
            _ => None,
        }
    }
    /// Fixture `LLM_KIND_LABEL`.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Openai => "OpenAI-compatible",
            Kind::Laya => "Laya",
            Kind::W2v => "w2v speech",
        }
    }
    /// What a probe reads: the model list (OpenAI-compatible, Laya), or the w2v gateway's `/health`.
    pub fn models_url(self, base_url: &str) -> String {
        let base = base_url.trim_end_matches('/');
        match self {
            Kind::Openai => format!("{base}/models"),
            Kind::Laya => crate::services::formats::join_url(base, "/v1/models"),
            Kind::W2v => crate::services::formats::join_url(base, "/health"),
        }
    }
}

/// What agent calls a provider for (fixture `LLM_USE_RULES` + D89 `generator`, + the speech uses `asr` / `tts`
/// of B3 T4d, D101/D102: crate::voice::ProviderSpeech).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    Qualify,
    Gates,
    Generator,
    /// Speech to text (a voice turn's transcription).
    Asr,
    /// Text to speech (a voice turn's answer); its binding may carry a `voice`.
    Tts,
}

/// Every use the runtime resolves through a canonical service key.
pub const STORED_USES: [&str; 5] = ["qualify", "gates", "generator", "asr", "tts"];

impl Use {
    pub const ALL: [Use; 5] = [Use::Qualify, Use::Gates, Use::Generator, Use::Asr, Use::Tts];
    pub fn as_str(self) -> &'static str {
        match self {
            Use::Qualify => "qualify",
            Use::Gates => "gates",
            Use::Generator => "generator",
            Use::Asr => "asr",
            Use::Tts => "tts",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Use::ALL.into_iter().find(|u| u.as_str() == s)
    }
    pub fn label(self) -> &'static str {
        match self {
            Use::Qualify => "Turn qualification",
            Use::Gates => "Laya gates",
            Use::Generator => "Generator",
            Use::Asr => "Speech to text",
            Use::Tts => "Text to speech",
        }
    }
    /// The provider kinds that may serve this use.
    pub fn kinds(self) -> &'static [Kind] {
        match self {
            Use::Qualify | Use::Generator => &[Kind::Openai],
            Use::Gates => &[Kind::Laya],
            Use::Asr | Use::Tts => &[Kind::W2v, Kind::Openai],
        }
    }
    /// A provider of `kind` may serve this use.
    pub fn accepts(self, kind: Kind) -> bool {
        self.kinds().contains(&kind)
    }
    /// A speech use (`asr`, `tts`): served by crate::voice, never by the LLM runtime.
    pub fn is_speech(self) -> bool {
        matches!(self, Use::Asr | Use::Tts)
    }
    /// The internal pgx vLLM (D70) serves this use for the platform-owned tenant.
    pub fn internal(self) -> bool {
        matches!(self, Use::Qualify | Use::Generator)
    }
    /// Why a provider of `kind` cannot serve this use (fixture `llmUseProblem`), as `(code, message)`, or `None`.
    /// Crossing between speech and LLM (a w2v provider on an LLM use, a Laya provider on a speech use) is 422
    /// `kind_not_valid_for_use` (B3 T4d); a wrong LLM dialect is 422 `provider_kind_mismatch` (T3).
    pub fn refusal(self, kind: Kind) -> Option<(&'static str, String)> {
        if self.accepts(kind) {
            return None;
        }
        if self.is_speech() {
            return Some((
                "kind_not_valid_for_use",
                format!(
                    "{} needs a w2v or OpenAI-compatible speech provider; this one is {}.",
                    self.label(),
                    kind.label()
                ),
            ));
        }
        if kind == Kind::W2v {
            return Some((
                "kind_not_valid_for_use",
                format!(
                    "A w2v provider serves speech (asr, tts) only; {} needs an LLM provider.",
                    self.label()
                ),
            ));
        }
        let why = match self {
            Use::Gates => format!(
                "Only a Laya provider can serve gates; this one is {}.",
                kind.label()
            ),
            _ => format!(
                "{} needs an {} provider; this one is {}.",
                self.label(),
                Kind::Openai.label(),
                kind.label()
            ),
        };
        Some(("provider_kind_mismatch", why))
    }
}

/// A provider key to send. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct LlmKey(String);

impl LlmKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    /// A resolved key for unit tests that construct a [`ResolvedLlm`] directly.
    #[cfg(test)]
    pub(crate) fn for_test(key: &str) -> Self {
        Self(key.to_string())
    }
}

impl std::fmt::Debug for LlmKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LlmKey([redacted])")
    }
}

/// What serves one use (plan §3 `ResolvedLlm`).
#[derive(Clone, Debug)]
pub struct ResolvedLlm {
    /// `None` = the internal pgx vLLM (config, no row).
    pub provider_id: Option<Uuid>,
    pub base_url: String,
    pub model: String,
    pub kind: Kind,
    /// `local_gpu` (internal) or `tenant_byo`.
    pub funding: &'static str,
    pub key: Option<LlmKey>,
    /// A `tts` binding's voice (B3 T4d); `None` = the gateway's default.
    pub voice: Option<String>,
    /// A `tts` binding's language (`tts.settings.language`); `None` = the gateway's default.
    pub language: Option<String>,
    /// The tenant a call is billed to, sent as `X-Effective-Tenant-Id` (the inference-router attributes the cost
    /// to it; vLLM ignores it). `Some` for an estate inference-router destination (`api.nonagentic.ai`'s
    /// `/inference-router` route, the internal ingress host, or the cluster Service; the router also attributes the
    /// project from the same identity headers); `None` for Laya, a third-party BYO `inference_router` destination,
    /// and every other tenant provider, which never see our tenant id.
    pub effective_tenant: Option<Uuid>,
    /// The actor a call is attributed to (`X-Actor-Id`, [`router_identity_headers`]): agent's own service account
    /// (`SERVICE_ACTOR_ID`) until a call site with a human `sub` in scope replaces it ([`caller_actor`]). Like
    /// [`Self::effective_tenant`], `None` for Laya and every other tenant provider.
    pub actor: Option<Uuid>,
    /// `Some` only when `key` is a tenant bundle token: an upstream 401 then drops the cached token, mints a fresh
    /// one and retries once (crate::turn::qualify::extract). `None` for every BYO service token.
    pub tenant_licence: Option<App>,
    /// The contract API format of the registered service (`openai_chat`, `systemone_jev`, ...).
    pub api_format: String,
    /// The canonical service key that served the use (`llm_small`, `llm_medium`, `decision_model`, `asr`, `tts`).
    pub service: String,
    /// True when [`Self::base_url`] is the operator's in-cluster inference-router endpoint
    /// (`INTERNAL_INFERENCE_ROUTER_URL`) rather than the stored tenant destination: calls then use the plain
    /// in-cluster client ([`internal_client`]) instead of the tenant destination policy.
    pub internal_endpoint: bool,
}

impl ResolvedLlm {
    /// The HTTP client for calls to this provider: the operator-config in-cluster client for the internal
    /// inference-router endpoint, else the destination policy's pinned client.
    pub async fn client(&self, timeout: Duration) -> Result<reqwest::Client, ApiError> {
        llm_client(self.internal_endpoint, &self.base_url, timeout).await
    }

    /// The platform call made for the person `sub` (when it is a non-nil uuid): its `X-Actor-Id` is that person,
    /// not agent's service account ([`caller_actor`]). A tenant provider's call gets no actor either way.
    pub fn acting_for(mut self, sub: Option<&str>) -> Self {
        if self.effective_tenant.is_some() {
            self.actor = caller_actor(sub, self.actor);
        }
        self
    }
}

/// The header naming the tenant a platform-funded LLM call is billed to ([`ResolvedLlm::effective_tenant`]).
pub const EFFECTIVE_TENANT_HEADER: &str = "X-Effective-Tenant-Id";
/// The calling app (its licences-registry key) on every inference-router call.
pub const APP_ID_HEADER: &str = "X-App-Id";
/// The tenant-level project of the end tenant ([`tenant_level_project_id`]): agent has no projects.
pub const PROJECT_ID_HEADER: &str = "X-Project-Id";
/// The acting person's Keycloak `sub`, else agent's service account; never a nil or invented id.
pub const ACTOR_ID_HEADER: &str = "X-Actor-Id";
/// agent's key in the licences registry: the `X-App-Id` value.
pub const APP_ID: &str = "agent";

/// The tenant-level project id of a project-less app's tenant: the 32 hex digits of the tenant uuid reversed, as a
/// uuid (the platform convention, strata_rag `metering.rs` `tenant_level_project_id`). Its own inverse.
pub fn tenant_level_project_id(tenant: Uuid) -> Uuid {
    let b = tenant.as_u128().swap_bytes();
    let lo = 0x0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_u128;
    Uuid::from_u128(((b & lo) << 4) | ((b >> 4) & lo))
}

/// The actor of a platform call: the human `sub` when it is a non-nil uuid, else `service` (`SERVICE_ACTOR_ID`),
/// else none (the header is omitted). A nil id never comes out.
pub fn caller_actor(human_sub: Option<&str>, service: Option<Uuid>) -> Option<Uuid> {
    human_sub
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|u| !u.is_nil())
        .or(service.filter(|u| !u.is_nil()))
}

/// The caller-identity headers of one platform (inference-router) call billed to `tenant`: `X-Effective-Tenant-Id`,
/// `X-App-Id: agent`, `X-Project-Id` ([`tenant_level_project_id`]) and, when there is one, `X-Actor-Id`. Only for a
/// call whose [`ResolvedLlm::effective_tenant`] is set: a third-party provider gets none of them.
pub fn router_identity_headers(tenant: Uuid, actor: Option<Uuid>) -> Vec<(&'static str, String)> {
    let mut h = vec![
        (EFFECTIVE_TENANT_HEADER, tenant.to_string()),
        (APP_ID_HEADER, APP_ID.to_string()),
        (
            PROJECT_ID_HEADER,
            tenant_level_project_id(tenant).to_string(),
        ),
    ];
    if let Some(a) = actor.filter(|a| !a.is_nil()) {
        h.push((ACTOR_ID_HEADER, a.to_string()));
    }
    h
}

/// The host of an absolute URL, lower-cased with at most ONE trailing root dot removed. A double trailing dot is
/// kept and therefore never equals an estate host.
fn url_host(url: &reqwest::Url) -> String {
    let mut host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host.ends_with('.') && !host.ends_with("..") {
        host.pop();
    }
    host
}

/// Whether `destination` is an estate inference-router entry point: the public gateway's `/inference-router`
/// route on the estate domain, the internal ingress host, or the SAME host as the operator-configured
/// `INTERNAL_INFERENCE_ROUTER_URL` (validated at boot as an in-cluster Service host). A third-party BYO endpoint
/// registered with the `inference_router` format keeps its own URL and gets no router identity headers.
fn is_estate_router_destination(destination: &str, internal_url: Option<&str>) -> bool {
    let Ok(url) = reqwest::Url::parse(destination) else {
        return false;
    };
    let host = url_host(&url);
    if host == "api.nonagentic.ai" {
        return url.path() == "/inference-router" || url.path().starts_with("/inference-router/");
    }
    if host == "inference-router.internal" {
        return true;
    }
    internal_url
        .and_then(|u| reqwest::Url::parse(u).ok())
        .is_some_and(|internal| url_host(&internal) == host)
}

/// The base URL a resolved `inference_router`-format service should call: the operator's configured in-cluster
/// endpoint when one is set (`INTERNAL_INFERENCE_ROUTER_URL`) and the stored destination is an estate router entry
/// point, else `None` (the stored destination is used unchanged).
///
/// The public gateway deliberately strips the caller identity family (`X-Effective-Tenant-Id`, `X-App-Id`,
/// `X-Actor-Id`), so a router call through it bills the caller's own tenant while the agent's `X-Project-Id`
/// names the END tenant's tenant-level project — which billing refuses as another registered tenant's
/// tenant-level project (`is_tenant_id`), leaving `project_id` NULL. The in-cluster Service preserves the
/// delegation.
pub fn internal_router_base(
    destination: &str,
    api_format: &str,
    internal_url: Option<&str>,
) -> Option<String> {
    let internal = internal_url?;
    (api_format == "inference_router" && is_estate_router_destination(destination, Some(internal)))
        .then(|| internal.to_string())
}

/// Test-only: pin a hostname to a loopback address for [`internal_client`] and admit it as a synthetic
/// `INTERNAL_INFERENCE_ROUTER_URL` host (debug builds only; a no-op in release). Mirrors
/// [`crate::services::policy::allow_test_host_resolution`]: an integration test can configure an internal-router
/// URL on a reserved test host (RFC 2606 `.test`) and reach a local fake.
pub fn allow_test_internal_host(host: &str, ip: std::net::IpAddr) {
    #[cfg(debug_assertions)]
    test_internal_hosts::allow(host, ip);
    #[cfg(not(debug_assertions))]
    let _ = (host, ip);
}

/// Whether `host` is a test host registered by [`allow_test_internal_host`] (debug builds only; always `false`
/// in release). Boot validation consults it so a test may configure a synthetic `.test` internal-router host.
pub(crate) fn is_test_internal_host(host: &str) -> bool {
    #[cfg(debug_assertions)]
    {
        test_internal_hosts::contains(host)
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = host;
        false
    }
}

/// Debug-only host pins for [`internal_client`]; release builds compile this module out.
#[cfg(debug_assertions)]
mod test_internal_hosts {
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::sync::{Mutex, OnceLock};

    fn map() -> &'static Mutex<HashMap<String, IpAddr>> {
        static MAP: OnceLock<Mutex<HashMap<String, IpAddr>>> = OnceLock::new();
        MAP.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn norm(host: &str) -> String {
        host.trim().trim_end_matches('.').to_ascii_lowercase()
    }

    pub fn allow(host: &str, ip: IpAddr) {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(norm(host), ip);
    }

    pub fn contains(host: &str) -> bool {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&norm(host))
    }

    pub fn entries() -> Vec<(String, IpAddr)> {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(host, ip)| (host.clone(), *ip))
            .collect()
    }
}

/// The client for the operator's in-cluster inference-router endpoint (a config URL, not tenant input, so — like
/// [`platform_client`] — it does not pass the tenant destination policy's https-only rule; the URL itself is
/// validated at boot as a plain-http cluster-internal base). No proxy, no redirects, connect 5 s, total
/// `timeout`.
pub fn internal_client(timeout: Duration) -> anyhow::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    // Debug builds only: pin any test-registered in-cluster hostnames (release builds have none). The URL's
    // own port is always used, so the pin address carries port 0.
    #[cfg(debug_assertions)]
    let builder = {
        let mut builder = builder;
        for (host, ip) in test_internal_hosts::entries() {
            builder = builder.resolve(&host, std::net::SocketAddr::new(ip, 0));
        }
        builder
    };
    Ok(builder.build()?)
}

/// The HTTP client of a resolved model: [`internal_client`] for the operator in-cluster router endpoint, else the
/// tenant destination policy's pinned client for `base_url`.
pub async fn llm_client(
    internal_endpoint: bool,
    base_url: &str,
    timeout: Duration,
) -> Result<reqwest::Client, ApiError> {
    if internal_endpoint {
        return internal_client(timeout).map_err(|_| {
            ApiError::Unavailable(
                "unavailable",
                "the service client could not be built".into(),
                None,
            )
        });
    }
    crate::services::pinned_client(base_url, timeout)
        .await
        .map(|(client, _url)| client)
}

/// The client of the platform's own model (config URL, not tenant input, so not through netguard): connect 5 s,
/// `timeout` per call, and, when the call is billed to a tenant, the [`router_identity_headers`] on every request.
pub fn platform_client(
    timeout: Duration,
    tenant: Option<Uuid>,
    actor: Option<Uuid>,
) -> anyhow::Result<reqwest::Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(t) = tenant {
        for (k, v) in router_identity_headers(t, actor) {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes())?,
                reqwest::header::HeaderValue::from_str(&v)?,
            );
        }
    }
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .default_headers(headers)
        .build()?)
}

/// Attempts [`send_with_transient_retry`] makes: the first try plus two retries.
pub const TRANSIENT_ATTEMPTS: u32 = 3;
/// The longest a server's `Retry-After` may make a retry wait.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(2);

/// Send a chat call, retrying a transient failure: HTTP 429/500/502/503/504, or a connection that never opened.
///
/// The inference router sheds a full provider as `503 queue_rejected` and reports an upstream 429/5xx as `502`,
/// so without this a load blip fails the whole turn. A **read timeout is never retried**: the request may already
/// have been served (and paid for), and a second attempt would buy the same answer twice.
///
/// `send` builds a fresh request on every attempt, so each attempt carries the same body, bearer and identity
/// headers, and the caller records each attempt on its own upstream metric.
pub async fn send_with_transient_retry<F, Fut>(
    mut send: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    let mut attempt = 1;
    loop {
        match send().await {
            Ok(response) if attempt >= TRANSIENT_ATTEMPTS || !transient(response.status()) => {
                return Ok(response);
            }
            Ok(response) => {
                let wait = retry_after(&response).unwrap_or_else(|| backoff(attempt));
                tracing::warn!(
                    status = response.status().as_u16(),
                    attempt,
                    "llm_transient_retry"
                );
                tokio::time::sleep(wait).await;
            }
            Err(error)
                if attempt < TRANSIENT_ATTEMPTS && error.is_connect() && !error.is_timeout() =>
            {
                tracing::warn!(attempt, "llm_connect_retry");
                tokio::time::sleep(backoff(attempt)).await;
            }
            Err(error) => return Err(error),
        }
        attempt += 1;
    }
}

/// Whether `status` is one a retry may turn into a success.
fn transient(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

/// The backoff before retry `attempt` (250 ms, then 500 ms).
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(250_u64 << (attempt - 1))
}

/// The server's `Retry-After`, capped at [`RETRY_AFTER_CAP`]. See [`parse_retry_after`].
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    parse_retry_after(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)?
            .to_str()
            .ok()?,
    )
}

/// A `Retry-After` value — delay-seconds or an HTTP-date — capped at [`RETRY_AFTER_CAP`].
fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds).min(RETRY_AFTER_CAP));
    }
    // IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`); a date in the past is "now".
    let when = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let wait = when.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some(Duration::from_secs(wait.num_seconds().max(0) as u64).min(RETRY_AFTER_CAP))
}

/// The canonical service key that serves a runtime use (contract `tier_mappings.agent`).
pub fn service_for_use(use_: Use) -> &'static str {
    match use_ {
        Use::Qualify => "llm_small",
        Use::Generator => "llm_medium",
        Use::Gates => "decision_model",
        Use::Asr => "asr",
        Use::Tts => "tts",
    }
}

/// Map a contract API format to the legacy `Kind` field (kept for compatibility; callers branch on `api_format`).
pub fn kind_for_format(api_format: &str) -> Kind {
    match api_format {
        "systemone_jev" => Kind::Laya,
        "/api/tts/synthesize" => Kind::W2v,
        _ => Kind::Openai,
    }
}

/// D70: the tenant is nonagentic's own (`tenants.platform_owned`). Only the column says so: boot never changes it,
/// and `AGENT_PLATFORM_TENANT_ID` names the platform-scope tenant (knowledge plane, platform generator runs) without
/// making that ordinary registered tenant platform-owned.
pub async fn platform_owned(c: &mut PgConnection, _st: &AppState, tenant: Uuid) -> ApiResult<bool> {
    platform_owned_in(c, tenant).await
}

/// The column read behind [`platform_owned`].
async fn platform_owned_in(c: &mut PgConnection, tenant: Uuid) -> ApiResult<bool> {
    let owned: Option<bool> =
        sqlx::query_scalar("SELECT platform_owned FROM tenants WHERE id = $1")
            .bind(tenant)
            .fetch_optional(&mut *c)
            .await?;
    Ok(owned.unwrap_or(false))
}

async fn resolve_service_with(
    c: &mut PgConnection,
    tenant: Uuid,
    service: &str,
    keyring: Option<&Keyring>,
    internal: &InternalProvidersConfig,
    minter: Option<&BundleMinter>,
) -> ApiResult<Option<ResolvedLlm>> {
    let service_actor = internal.service_actor_id;
    // A token-less row on the estate inference-router lane resolves when the minter will mint the token (#276).
    let router_token = |dest: &str, fmt: &str| {
        fmt == "inference_router"
            && is_estate_router_destination(dest, internal.internal_inference_router_url.as_deref())
            && minter.is_some_and(|m| m.configured())
    };
    let ep =
        crate::services::resolve_endpoint_with(&mut *c, keyring, tenant, service, router_token)
            .await?;
    let voice = if service == "tts" {
        ep.settings
            .get("voice")
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    let language = if service == "tts" {
        ep.settings
            .get("language")
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    // The estate inference-router is registered like any other BYO service, but it attributes the spend's project
    // from the caller-identity headers (`X-App-Id`, `X-Project-Id`, `X-Actor-Id`, `X-Effective-Tenant-Id`). Without
    // them its cost events carry no project (measured 2026-12-22: the agent's inference-router endpoints billed to
    // svc-agent-api with project_id NULL). Every other BYO endpoint keeps the ordinary third-party lane with none.
    let router = ep.api_format == "inference_router";
    // Only the ESTATE router lane carries the caller identity: a third-party BYO endpoint registered with the
    // `inference_router` format gets neither the internal rewrite nor our tenant id / actor / project.
    let estate_router = router
        && is_estate_router_destination(
            &ep.destination_url,
            internal.internal_inference_router_url.as_deref(),
        );
    // An estate inference-router destination is called at the operator's in-cluster endpoint when configured
    // (`INTERNAL_INFERENCE_ROUTER_URL`): the public gateway strips the identity family the router bills the
    // delegated tenant on. A third-party BYO destination and every other format keep their stored URL and
    // the destination policy.
    let (base_url, internal_endpoint) = match internal_router_base(
        &ep.destination_url,
        &ep.api_format,
        internal.internal_inference_router_url.as_deref(),
    ) {
        Some(internal_url) => (internal_url, true),
        None => (ep.destination_url, false),
    };
    // Per-tenant token (issue #276): the estate inference-router lane presents the tenant's OWN inference-router
    // bundle token, minted short-lived through the bundle minter (crate::tenants::app_licence, the licences route
    // for a dependency licence), instead of the shared platform token a row used to store. A third-party BYO
    // destination keeps its stored token. Unconfigured minter (local dev / tests): the stored token stays, never a
    // mint. A configured minter that refuses (no licence for the tenant) fails closed: 503, never the shared token.
    let (key, tenant_licence) = if estate_router
        && let Some(minter) = minter
        && minter.configured()
    {
        match app_licence::token_with(minter, tenant, App::InferenceRouter).await? {
            Some(token) => (
                Some(LlmKey(token.expose().to_string())),
                Some(App::InferenceRouter),
            ),
            None => {
                tracing::warn!(%tenant, service, "llm_app_licence_unavailable");
                return Err(ApiError::Unavailable(
                    "app_licence_unavailable",
                    format!(
                        "the tenant's {} credential cannot be minted",
                        App::InferenceRouter.key()
                    ),
                    None,
                ));
            }
        }
    } else {
        (ep.token.map(LlmKey), None)
    };
    Ok(Some(ResolvedLlm {
        provider_id: Some(ep.id),
        base_url,
        model: ep.model,
        kind: kind_for_format(&ep.api_format),
        funding: "tenant_byo",
        key,
        voice,
        language,
        effective_tenant: estate_router.then_some(tenant),
        actor: if estate_router { service_actor } else { None },
        tenant_licence,
        api_format: ep.api_format,
        service: service.to_string(),
        internal_endpoint,
    }))
}

async fn resolve_with(
    c: &mut PgConnection,
    tenant: Uuid,
    use_: Use,
    keyring: Option<&Keyring>,
    internal: &InternalProvidersConfig,
    minter: Option<&BundleMinter>,
) -> ApiResult<Option<ResolvedLlm>> {
    resolve_service_with(
        &mut *c,
        tenant,
        service_for_use(use_),
        keyring,
        internal,
        minter,
    )
    .await
}

/// Resolve a canonical service by its contract key (the dedicated R1 `gate_judge`) for `tenant`: the same BYO row
/// lookup, estate inference-router rewrite (`INTERNAL_INFERENCE_ROUTER_URL`) and attributed identity headers
/// (`X-Effective-Tenant-Id`, `X-App-Id`, `X-Project-Id`, `X-Actor-Id`), keyring handling and typed 503
/// `unconfigured` refusal as [`resolve`]. No platform fallback and no model override; a missing row stays the
/// typed error and the caller decides whether to fall back to its own alternative.
pub async fn resolve_service(
    c: &mut PgConnection,
    st: &AppState,
    tenant: Uuid,
    service: &str,
) -> ApiResult<Option<ResolvedLlm>> {
    resolve_service_with(
        &mut *c,
        tenant,
        service,
        st.provider_keyring.as_deref(),
        &st.cfg.internal_providers,
        Some(st.bundle_minter.as_ref()),
    )
    .await
}

/// What [`resolve_in`] carries besides the transaction (kept for callers that hold no `AppState`).
#[derive(Clone, Copy)]
pub struct ResolveCtx<'a> {
    pub platform_tenant: Option<Uuid>,
    pub internal: &'a InternalProvidersConfig,
    pub design: &'a Registry,
    pub keyring: Option<&'a Keyring>,
    /// The bundle minter (crate::tenants::app_licence): estate inference-router rows mint the tenant's own
    /// inference-router token through it (issue #276). `None` keeps the stored row token.
    pub minter: Option<&'a BundleMinter>,
}

impl<'a> ResolveCtx<'a> {
    /// The context of the running API.
    pub fn of(st: &'a AppState) -> Self {
        Self {
            platform_tenant: st.cfg.platform_tenant_id,
            internal: &st.cfg.internal_providers,
            design: st.design.as_ref(),
            keyring: st.provider_keyring.as_deref(),
            minter: Some(st.bundle_minter.as_ref()),
        }
    }
}

/// What serves `use_` for `tenant`: the tenant's `tenant_service_endpoint` row for the mapped canonical
/// service. Every canonical model service is BYO: a missing row is the typed 503 `unconfigured`, never a
/// platform fallback. The job/design arguments are retained for call-site compatibility; service
/// registrations are tenant-scoped.
pub async fn resolve(
    c: &mut PgConnection,
    st: &AppState,
    tenant: Uuid,
    _job: &JobRef,
    use_: Use,
    _of: &DesignOf,
) -> ApiResult<Option<ResolvedLlm>> {
    resolve_with(
        &mut *c,
        tenant,
        use_,
        st.provider_keyring.as_deref(),
        &st.cfg.internal_providers,
        Some(st.bundle_minter.as_ref()),
    )
    .await
}

/// [`resolve`] with its inputs spelled out (crate::interaction::ProviderBackend holds no `AppState`).
pub async fn resolve_in(
    c: &mut PgConnection,
    ctx: ResolveCtx<'_>,
    tenant: Uuid,
    _job: &JobRef,
    use_: Use,
    _of: &DesignOf,
) -> ApiResult<Option<ResolvedLlm>> {
    resolve_with(&mut *c, tenant, use_, ctx.keyring, ctx.internal, ctx.minter).await
}

/// Counter of [`resolve`] refusals, by `code`.
pub const RESOLVE_REFUSED_TOTAL: &str = "agent_llm_resolve_refused_total";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_after_delay_is_seconds_capped() {
        assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after(" 30 "), Some(RETRY_AFTER_CAP));
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn a_retry_after_http_date_is_converted_and_capped() {
        let when = chrono::Utc::now() + chrono::Duration::seconds(60);
        assert_eq!(parse_retry_after(&when.to_rfc2822()), Some(RETRY_AFTER_CAP));
        let past = chrono::Utc::now() - chrono::Duration::seconds(60);
        assert_eq!(parse_retry_after(&past.to_rfc2822()), Some(Duration::ZERO));
    }

    const SERVICE_ACTOR: Uuid = Uuid::from_u128(0x0195_f48b_d000_7000_8000_0000_0000_00aa);

    #[test]
    fn the_tenant_level_project_id_reverses_the_hex_digits() {
        let tenant = Uuid::parse_str("0195f48b-d000-7000-8000-000000000100").unwrap();
        let project = tenant_level_project_id(tenant);
        assert_eq!(project.to_string(), "00100000-0000-0008-0007-000db84f5910");
        let hex = tenant.simple().to_string();
        assert_eq!(
            project.simple().to_string(),
            hex.chars().rev().collect::<String>()
        );
        for t in [tenant, Uuid::new_v4(), Uuid::now_v7(), Uuid::max()] {
            assert_eq!(
                tenant_level_project_id(tenant_level_project_id(t)),
                t,
                "{t}"
            );
        }
    }

    #[test]
    fn the_actor_is_the_person_then_the_service_account_then_none() {
        let person = Uuid::new_v4();
        let p = person.to_string();
        assert_eq!(
            caller_actor(Some(p.as_str()), Some(SERVICE_ACTOR)),
            Some(person)
        );
        assert_eq!(caller_actor(Some(p.as_str()), None), Some(person));
        for sub in [
            Some("service-account-agent"),
            Some(""),
            Some("00000000-0000-0000-0000-000000000000"),
            None,
        ] {
            assert_eq!(
                caller_actor(sub, Some(SERVICE_ACTOR)),
                Some(SERVICE_ACTOR),
                "{sub:?}"
            );
            assert_eq!(caller_actor(sub, None), None, "{sub:?}");
        }
        assert_eq!(caller_actor(None, Some(Uuid::nil())), None);
    }

    #[test]
    fn the_router_identity_is_exactly_four_headers() {
        let tenant = Uuid::parse_str("0195f48b-d000-7000-8000-000000000100").unwrap();
        assert_eq!(
            router_identity_headers(tenant, Some(SERVICE_ACTOR)),
            vec![
                ("X-Effective-Tenant-Id", tenant.to_string()),
                ("X-App-Id", "agent".to_string()),
                (
                    "X-Project-Id",
                    "00100000-0000-0008-0007-000db84f5910".to_string()
                ),
                ("X-Actor-Id", SERVICE_ACTOR.to_string()),
            ]
        );
        let without = router_identity_headers(tenant, None);
        assert_eq!(without.len(), 3);
        assert_eq!(router_identity_headers(tenant, Some(Uuid::nil())), without);
    }

    #[test]
    fn uses_map_to_the_contract_service_keys_and_formats_to_kinds() {
        assert_eq!(service_for_use(Use::Qualify), "llm_small");
        assert_eq!(service_for_use(Use::Generator), "llm_medium");
        assert_eq!(service_for_use(Use::Gates), "decision_model");
        assert_eq!(service_for_use(Use::Asr), "asr");
        assert_eq!(service_for_use(Use::Tts), "tts");
        assert_eq!(kind_for_format("openai_chat"), Kind::Openai);
        assert_eq!(kind_for_format("systemone_jev"), Kind::Laya);
        assert_eq!(kind_for_format("/api/tts/synthesize"), Kind::W2v);
        assert_eq!(kind_for_format("/v1/audio/transcriptions"), Kind::Openai);
    }

    type Identity = [Option<String>; 4];

    async fn identity_upstream() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Identity>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let app = axum::Router::new().route(
            "/x",
            axum::routing::get(move |h: axum::http::HeaderMap| {
                let seen = s2.clone();
                async move {
                    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(String::from);
                    seen.lock().unwrap().push([
                        get("x-effective-tenant-id"),
                        get("x-app-id"),
                        get("x-project-id"),
                        get("x-actor-id"),
                    ]);
                    "ok"
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}/x"), seen)
    }

    #[tokio::test]
    async fn the_platform_client_carries_the_identity_only_when_billed_to_a_tenant() {
        let (url, seen) = identity_upstream().await;
        let tenant = Uuid::new_v4();
        let billed =
            platform_client(Duration::from_secs(5), Some(tenant), Some(SERVICE_ACTOR)).unwrap();
        billed.get(&url).send().await.unwrap();
        let bare = platform_client(Duration::from_secs(5), None, Some(SERVICE_ACTOR)).unwrap();
        bare.get(&url).send().await.unwrap();
        let g = seen.lock().unwrap();
        assert_eq!(
            g[0],
            [
                Some(tenant.to_string()),
                Some("agent".to_string()),
                Some(tenant_level_project_id(tenant).to_string()),
                Some(SERVICE_ACTOR.to_string()),
            ]
        );
        assert_eq!(g[1], [None, None, None, None]);
    }

    #[test]
    fn the_internal_router_base_replaces_only_estate_router_destinations() {
        let internal = "http://router.router:8150/api";
        for dest in [
            "https://api.nonagentic.ai/inference-router",
            "https://api.nonagentic.ai/inference-router/",
            "https://inference-router.internal",
            "http://router.router:8150/api",
        ] {
            assert_eq!(
                internal_router_base(dest, "inference_router", Some(internal)).as_deref(),
                Some(internal),
                "{dest}"
            );
        }
        // A third-party BYO endpoint (including an `inference-router`-named host that is NOT an estate host),
        // spoofed/parent-domain names, a double trailing dot, another estate-domain path, another format, or no
        // configured internal URL keeps the stored destination.
        for (dest, format, internal_url) in [
            (
                "https://llm.example.com/inference-router",
                "inference_router",
                Some(internal),
            ),
            (
                "https://inference-router.acme.example/api",
                "inference_router",
                Some(internal),
            ),
            (
                "https://evil.api.nonagentic.ai/inference-router",
                "inference_router",
                Some(internal),
            ),
            (
                "https://api.nonagentic.ai.evil.example/inference-router",
                "inference_router",
                Some(internal),
            ),
            (
                "https://api.nonagentic.ai../inference-router",
                "inference_router",
                Some(internal),
            ),
            (
                "https://api.nonagentic.ai/laya",
                "inference_router",
                Some(internal),
            ),
            (
                "https://api.nonagentic.ai/inference-router",
                "openai_chat",
                Some(internal),
            ),
            (
                "https://api.nonagentic.ai/inference-router",
                "inference_router",
                None,
            ),
        ] {
            assert_eq!(
                internal_router_base(dest, format, internal_url),
                None,
                "{dest} {format}"
            );
        }
    }

    #[tokio::test]
    async fn the_internal_client_calls_an_http_in_cluster_endpoint_with_the_router_identity() {
        let (url, seen) = identity_upstream().await;
        // The tenant destination policy refuses this plain-http loopback URL; the internal router client is a
        // config URL (like platform_client) and must still reach it and carry the identity headers.
        assert!(
            crate::services::policy::pinned_client(&url, Duration::from_secs(5))
                .await
                .is_err()
        );
        let client = llm_client(true, &url, Duration::from_secs(5))
            .await
            .unwrap();
        let tenant = Uuid::parse_str("0195f48b-d000-7000-8000-000000000100").unwrap();
        let mut call = client.get(&url);
        for (k, v) in router_identity_headers(tenant, Some(SERVICE_ACTOR)) {
            call = call.header(k, v);
        }
        call.send().await.unwrap();
        let g = seen.lock().unwrap();
        assert_eq!(
            g[0],
            [
                Some(tenant.to_string()),
                Some("agent".to_string()),
                Some(tenant_level_project_id(tenant).to_string()),
                Some(SERVICE_ACTOR.to_string()),
            ]
        );
    }
}

//! The authoring assistant's LLM client: the tenant's `llm_medium` service (D89, `tenant_byo`),
//! resolved from `tenant_service_endpoint` (no job required — an authoring session may run before any
//! job exists). The platform-owned tenant resolves through the same `providers::llm::resolve` path.
//! Calls are OpenAI-compatible chat completions through the netguard (the internal provider is
//! called directly on a platform client), with the same transient retry and usage accounting as
//! the generator's tenant drafter.
use std::time::Instant;

use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::design::{DesignOf, JobRef};
use crate::error::{ApiError, ApiResult};
use crate::providers::llm::{self, Use};
use crate::state::AppState;
use crate::turn::qualify::LlmUsage;

/// A resolved tenant `generator` provider, ready to call. `Debug` never prints the key.
pub struct AuthoringLlm {
    http: reqwest::Client,
    url: String,
    token: String,
    pub model: String,
    pub provider_id: String,
    pub funding: String,
    api_format: String,
    effective_tenant: Option<Uuid>,
    actor: Option<Uuid>,
}

impl std::fmt::Debug for AuthoringLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthoringLlm")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("provider_id", &self.provider_id)
            .field("funding", &self.funding)
            .finish_non_exhaustive()
    }
}

fn provider_missing() -> ApiError {
    ApiError::Conflict(
        "generator_provider_missing",
        "No provider is bound to the generator use: bind one on Providers.".into(),
    )
}

fn unreachable(code: &'static str) -> ApiError {
    tracing::warn!(code, "authoring_model_refused");
    ApiError::Unavailable(
        "unavailable",
        "The authoring model is unreachable.".into(),
        None,
    )
}

/// The error for a model answer that carried usage but no message content (a refusal or a
/// content filter). Callers meter the usage first, then return this.
pub(crate) fn content_missing() -> ApiError {
    unreachable("content")
}

/// The tenant's `generator` provider resolved from the database only (no network): the caller
/// commits its transaction, then calls [`PendingLlm::finish`] to run the netguard checks and
/// build the client. Keeping DNS/pinning out of the transaction means a slow or unresolvable
/// provider never holds a pool connection.
pub struct PendingLlm {
    provider_id: String,
    model: String,
    funding: String,
    base_url: String,
    key: String,
    api_format: String,
    effective_tenant: Option<Uuid>,
    actor: Option<Uuid>,
    internal_endpoint: bool,
}

impl PendingLlm {
    /// `{provider_id, model, funding}` snapshot stored on the session / turn (never a key).
    pub fn snapshot(&self) -> Value {
        json!({
            "provider_id": self.provider_id,
            "model": self.model,
            "funding": self.funding,
        })
    }

    /// Build the ready client: the operator in-cluster client for the internal inference-router endpoint, else the
    /// tenant-service destination policy's pinned client.
    pub async fn finish(self, st: &AppState, _tenant: Uuid) -> ApiResult<AuthoringLlm> {
        let base = self.base_url.trim().trim_end_matches('/').to_owned();
        let http = crate::providers::llm::llm_client(
            self.internal_endpoint,
            &base,
            st.cfg.generator.draft_timeout,
        )
        .await
        .map_err(|e| unreachable(e.code()))?;
        Ok(AuthoringLlm {
            http,
            url: base,
            token: self.key,
            model: self.model,
            provider_id: self.provider_id,
            funding: self.funding,
            api_format: self.api_format,
            effective_tenant: self.effective_tenant,
            actor: self.actor,
        })
    }
}

impl AuthoringLlm {
    /// Resolve the tenant's `llm_medium` service row (the generator tier), database only (no
    /// network). A missing row propagates the typed 503 `unconfigured`. Unbound or keyless →
    /// 409 `generator_provider_missing`.
    pub async fn resolve_db(
        c: &mut PgConnection,
        st: &AppState,
        tenant: Uuid,
    ) -> ApiResult<PendingLlm> {
        let job = JobRef {
            id: Uuid::nil(),
            key: String::new(),
        };
        let r = llm::resolve(&mut *c, st, tenant, &job, Use::Generator, &DesignOf::Draft)
            .await?
            .ok_or_else(provider_missing)?;
        if !crate::services::formats::is_chat_format(&r.api_format) {
            return Err(provider_missing());
        }
        let Some(key) = r.key.as_ref() else {
            return Err(provider_missing());
        };
        let provider_id = r
            .provider_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| r.service.clone());
        Ok(PendingLlm {
            provider_id,
            model: r.model,
            funding: r.funding.to_owned(),
            base_url: r.base_url,
            key: key.expose().to_owned(),
            api_format: r.api_format,
            effective_tenant: r.effective_tenant,
            actor: r.actor,
            internal_endpoint: r.internal_endpoint,
        })
    }

    /// `{provider_id, model, funding}` snapshot stored on the session / turn (never a key).
    pub fn snapshot(&self) -> Value {
        json!({
            "provider_id": self.provider_id,
            "model": self.model,
            "funding": self.funding,
        })
    }

    /// One JSON-mode chat call. `messages` are the non-system turns (`[{"role":"user"|"assistant",
    /// "content":"..."}]`). Returns the raw answer text (`None` when the response carried usage but
    /// no message content — a refusal or content filter; the caller meters the usage first and then
    /// answers [`content_missing`]) and its metered usage.
    pub async fn chat_raw(
        &self,
        system: &str,
        messages: &[Value],
        max_tokens: u64,
    ) -> ApiResult<(Option<String>, LlmUsage)> {
        let started = Instant::now();
        let mut usage = LlmUsage {
            provider_id: self.provider_id.clone(),
            model: self.model.clone(),
            funding: self.funding.clone(),
            ..LlmUsage::default()
        };
        let mut msgs = Vec::with_capacity(messages.len() + 1);
        msgs.push(json!({"role": "system", "content": system}));
        msgs.extend_from_slice(messages);
        let mut body = json!({
            "model": self.model,
            "messages": msgs,
            "temperature": 0.2,
            "max_tokens": max_tokens,
            "response_format": {"type": "json_object"},
        });
        if self.funding == "local_gpu" {
            body["chat_template_kwargs"] = json!({"enable_thinking": false});
        }
        let encoded = crate::services::formats::encode_chat_body(&self.api_format, &body);
        let url = crate::services::formats::chat_url(&self.url, &self.api_format, &self.model)
            .unwrap_or_else(|| crate::services::formats::join_url(&self.url, "/chat/completions"));
        let r = llm::send_with_transient_retry(|| {
            let mut req = self.http.post(&url).json(&encoded);
            if !self.token.is_empty() {
                req =
                    crate::services::formats::apply_auth(req, &self.api_format, Some(&self.token));
            }
            if let Some(t) = self.effective_tenant {
                for (k, v) in llm::router_identity_headers(t, self.actor) {
                    req = req.header(k, v);
                }
            }
            crate::observability::upstream_http("llm", "authoring".to_string(), req.send())
        })
        .await
        .map_err(|_| unreachable("unreachable"))?;
        if !r.status().is_success() {
            tracing::warn!(status = r.status().as_u16(), "authoring_call_status");
            return Err(unreachable("status"));
        }
        let v: Value = r.json().await.map_err(|_| unreachable("body"))?;
        let v = crate::services::formats::decode_chat_response(&self.api_format, v);
        usage.tokens_in = v["usage"]["prompt_tokens"].as_i64().unwrap_or(0);
        usage.tokens_out = v["usage"]["completion_tokens"].as_i64().unwrap_or(0);
        usage.latency_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_owned);
        Ok((content, usage))
    }
}

/// Parse a model answer as one JSON object, tolerating a ```json fence or surrounding whitespace.
pub fn parse_json_object(content: &str) -> ApiResult<Value> {
    let mut s = content.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        s = rest.trim_start();
        if let Some(stripped) = s.strip_suffix("```") {
            s = stripped.trim_end();
        }
    }
    let v: Value = serde_json::from_str(s).map_err(|e| {
        tracing::warn!(error = %e, "authoring_answer_malformed");
        ApiError::Unavailable(
            "unavailable",
            "The authoring model answered something unusable. Try again.".into(),
            None,
        )
    })?;
    if !v.is_object() {
        return Err(ApiError::Unavailable(
            "unavailable",
            "The authoring model answered something unusable. Try again.".into(),
            None,
        ));
    }
    Ok(v)
}

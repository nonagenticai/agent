//! The authoring assistant's LLM client: the tenant's `generator` provider (D89, `tenant_byo`),
//! resolved at tenant level from `llm_use_binding` (no job required — an authoring session may
//! run before any job exists). Calls are OpenAI-compatible chat completions through the netguard,
//! with the same transient retry and usage accounting as the generator's tenant drafter.
use std::time::Instant;

use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};
use crate::netguard;
use crate::providers::llm::{self, Kind, Use};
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

impl AuthoringLlm {
    /// Resolve the tenant's `generator` use through `llm_use_binding` (tenant-wide, D69). Unbound or
    /// keyless → 409 `generator_provider_missing`; netguard refusal → 503 `unavailable`.
    pub async fn resolve(c: &mut PgConnection, st: &AppState, tenant: Uuid) -> ApiResult<Self> {
        let binding: Option<(Option<Uuid>, Option<String>)> = sqlx::query_as(
            "SELECT provider_id, model FROM llm_use_binding WHERE \"use\" = 'generator'",
        )
        .fetch_optional(&mut *c)
        .await?;
        let Some((Some(pid), bound_model)) = binding else {
            return Err(provider_missing());
        };
        let r = llm::resolve_by_id(&mut *c, st.provider_keyring.as_deref(), tenant, pid)
            .await?
            .ok_or_else(provider_missing)?;
        if !Use::Generator.accepts(r.kind) {
            return Err(provider_missing());
        }
        let Kind::Openai = r.kind else {
            return Err(provider_missing());
        };
        let Some(key) = r.key.as_ref() else {
            return Err(provider_missing());
        };
        let policy = &st.cfg.connector_policy;
        let checked =
            netguard::check_url(&r.base_url, policy, tenant).map_err(|e| unreachable(e.code))?;
        let http =
            netguard::pinned_client(&checked, policy, tenant, st.cfg.generator.draft_timeout)
                .await
                .map_err(|e| unreachable(e.code))?;
        Ok(Self {
            http,
            url: r.base_url.trim().trim_end_matches('/').to_owned(),
            token: key.expose().to_owned(),
            model: bound_model.unwrap_or(r.model),
            provider_id: pid.to_string(),
            funding: r.funding.to_owned(),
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
    /// "content":"..."}]`). Returns the raw answer text (before JSON parsing, so callers can meter
    /// the call even when the answer is unusable) and its metered usage.
    pub async fn chat_raw(
        &self,
        system: &str,
        messages: &[Value],
        max_tokens: u64,
    ) -> ApiResult<(String, LlmUsage)> {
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
        let r = llm::send_with_transient_retry(|| {
            let mut req = self
                .http
                .post(format!("{}/chat/completions", self.url))
                .json(&body);
            if !self.token.is_empty() {
                req = req.bearer_auth(&self.token);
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
        usage.tokens_in = v["usage"]["prompt_tokens"].as_i64().unwrap_or(0);
        usage.tokens_out = v["usage"]["completion_tokens"].as_i64().unwrap_or(0);
        usage.latency_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| unreachable("content"))?;
        Ok((content.to_owned(), usage))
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

//! The Laya System-1 client (B5 T9; contract `gitops-production:scripts/host-configs/pgx/laya/bridge.py`).
//!
//! `POST {base_url}/v1/systemone` with `Authorization: Bearer <key>` (license-authz reads the licence token there)
//! and `{model, state, questions}`: one call per gate point carrying every question asked there. Question mapping:
//! noul → `criteria {true, false}` from the options' descriptions; choice → `criteria {key: description}` of the
//! **visible** options; score → `criteria [level descriptions…]` in option order (an empty description falls back
//! to the label). Answers: noul `{noul: f64 | bool}`; choice `{choice, probabilities, confidence}`; score `{score
//! (0-based), probabilities (0-based keys), confidence}`.
//!
//! Errors ([`LayaError`]) name the failure only: never the URL, the key, the state or an upstream body
//! (`reqwest::Error::without_url`). The internal provider (D70, `provider_id: None`) is called on a plain client
//! without redirects; a tenant's own Laya (B3 binding) only through `netguard::pinned_client`.
use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::Url;
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::job_design::types::{EffGateQuestion, GateType};
use crate::netguard::Policy;
use crate::providers::llm::ResolvedLlm;

/// The default gate-point budget when `GATE_BUDGET_SECS` is unset: 6 s. Laya answers in ~0.7 s p50 and
/// ~3 s p95 from the cluster; a 3 s bound timed a gate point out on live turns (2026-12-17 stats) and a
/// safety gate fails closed on a timeout (spurious handover).
pub const GATE_BUDGET_DEFAULT_SECS: u64 = 6;
/// Bounds of `GATE_BUDGET_SECS`.
pub const GATE_BUDGET_MIN_SECS: u64 = 1;
pub const GATE_BUDGET_MAX_SECS: u64 = 10;
/// A whole gate point's budget, whatever the client's own timeout: `GATE_BUDGET_SECS` (1..=10, default 6),
/// read once per process.
pub fn gate_budget() -> Duration {
    static BUDGET: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let secs = std::env::var("GATE_BUDGET_SECS")
            .ok()
            .and_then(|v| parse_gate_budget_secs(&v))
            .unwrap_or(GATE_BUDGET_DEFAULT_SECS);
        Duration::from_secs(secs)
    })
}

/// Parse `GATE_BUDGET_SECS`: a whole number 1..=10; anything else is `None` (the caller warns and uses the
/// default rather than refusing the boot over a tuning knob).
pub fn parse_gate_budget_secs(raw: &str) -> Option<u64> {
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| (GATE_BUDGET_MIN_SECS..=GATE_BUDGET_MAX_SECS).contains(n))
}
/// Laya's endpoint below the provider's base URL.
pub const SYSTEMONE_PATH: &str = "/v1/systemone";

/// One question as Laya reads it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LayaQuestion {
    #[serde(rename = "type")]
    pub kind: GateType,
    pub instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Value>,
}

/// The `POST /v1/systemone` body.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LayaRequest {
    pub model: String,
    pub state: Value,
    pub questions: BTreeMap<String, LayaQuestion>,
}

fn criterion(o: &crate::job_design::types::EffGateOption) -> String {
    if o.description.trim().is_empty() {
        o.label.clone()
    } else {
        o.description.clone()
    }
}

/// A question's Laya form (criteria per the module doc).
pub fn question(q: &EffGateQuestion) -> LayaQuestion {
    let criteria = match q.kind {
        GateType::Noul => {
            let m: Map<String, Value> = q
                .options
                .iter()
                .filter(|o| {
                    (o.key == "true" || o.key == "false") && !o.description.trim().is_empty()
                })
                .map(|o| (o.key.clone(), Value::String(o.description.clone())))
                .collect();
            (!m.is_empty()).then_some(Value::Object(m))
        }
        GateType::Choice => Some(Value::Object(
            q.options
                .iter()
                .filter(|o| !o.hidden)
                .map(|o| (o.key.clone(), Value::String(criterion(o))))
                .collect(),
        )),
        GateType::Score => Some(Value::Array(
            q.options
                .iter()
                .map(|o| Value::String(criterion(o)))
                .collect(),
        )),
    };
    LayaQuestion {
        kind: q.kind,
        instructions: q.question.clone(),
        criteria,
    }
}

/// The request for `questions` (keyed by question key) on `state`.
pub fn request(model: &str, state: Value, questions: &[&EffGateQuestion]) -> LayaRequest {
    LayaRequest {
        model: model.to_owned(),
        state,
        questions: questions
            .iter()
            .map(|q| (q.key.clone(), question(q)))
            .collect(),
    }
}

/// One decoded answer.
#[derive(Clone, Debug, PartialEq)]
pub enum LayaAnswer {
    /// p(true), 0..=1 (a bool answer is 1.0 / 0.0).
    Noul { p_true: f64 },
    Choice {
        choice: String,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    /// `level` is 1-based (`score + 1`); `probabilities` keyed by 1-based level.
    Score {
        level: f64,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
}

/// A decoded reply: one answer per asked question.
#[derive(Clone, Debug, PartialEq)]
pub struct LayaReply {
    /// The model Laya routed to (`laya-<model>-<version>`), when it said.
    pub model: Option<String>,
    pub answers: BTreeMap<String, LayaAnswer>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Why a call gave no answer. Never carries the URL, the key, the state or an upstream body.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LayaError {
    #[error("laya did not answer in time")]
    Timeout,
    #[error("laya answered HTTP {0}")]
    Status(u16),
    #[error("laya answered an unreadable body: {0}")]
    BadBody(String),
    #[error("laya is unreachable: {0}")]
    Unreachable(String),
}

impl LayaError {
    /// `timeout`, `status`, `bad_body`, `unreachable`.
    pub fn code(&self) -> &'static str {
        match self {
            LayaError::Timeout => "timeout",
            LayaError::Status(_) => "status",
            LayaError::BadBody(_) => "bad_body",
            LayaError::Unreachable(_) => "unreachable",
        }
    }
}

pub(crate) fn transport(e: reqwest::Error) -> LayaError {
    if e.is_timeout() {
        LayaError::Timeout
    } else {
        LayaError::Unreachable(e.without_url().to_string())
    }
}

/// A Laya (or decision-model chat) endpoint with its key.
#[derive(Clone)]
pub struct LayaClient {
    pub(crate) http: reqwest::Client,
    pub(crate) url: Url,
    pub(crate) model: String,
    /// The bearer (a licence token or provider key). Never printed.
    pub(crate) key: Option<String>,
    /// `systemone_jev` or one of the four chat decision formats.
    pub(crate) api_format: String,
    pub(crate) timeout: Duration,
    /// The router identity of an `inference_router` decision-model call (crate::providers::llm::router_identity_headers):
    /// `None` for Laya and every other provider, which never see our tenant id.
    pub(crate) effective_tenant: Option<Uuid>,
    pub(crate) actor: Option<Uuid>,
}

impl std::fmt::Debug for LayaClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayaClient")
            .field("model", &self.model)
            .field("key", &self.key.as_ref().map(|_| "[redacted]"))
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl LayaClient {
    /// A client on `http` for `{base_url}/v1/systemone` (the default Jev format).
    pub fn new(
        http: reqwest::Client,
        base_url: &str,
        model: &str,
        key: Option<String>,
    ) -> Result<Self, LayaError> {
        Self::new_with_format(http, base_url, model, key, "systemone_jev")
    }

    /// A client on `http` for the contract format (`systemone_jev` or a chat decision format).
    pub fn new_with_format(
        http: reqwest::Client,
        base_url: &str,
        model: &str,
        key: Option<String>,
        api_format: &str,
    ) -> Result<Self, LayaError> {
        let target = if api_format == "systemone_jev" {
            crate::services::formats::join_url(base_url, SYSTEMONE_PATH)
        } else {
            crate::services::formats::chat_url(base_url, api_format, model).ok_or_else(|| {
                LayaError::Unreachable(format!("{api_format} is not a decision format"))
            })?
        };
        let url = Url::parse(&target)
            .map_err(|_| LayaError::Unreachable("the Laya base URL is not a URL".into()))?;
        Ok(Self {
            http,
            url,
            model: model.to_owned(),
            key,
            api_format: api_format.to_string(),
            timeout: gate_budget(),
            effective_tenant: None,
            actor: None,
        })
    }

    /// Attach the router identity carried by an `inference_router` decision-model call.
    fn with_attribution(mut self, tenant: Option<Uuid>, actor: Option<Uuid>) -> Self {
        self.effective_tenant = tenant;
        self.actor = actor;
        self
    }

    /// The client for a resolved `gates` provider: the operator in-cluster client for the internal
    /// inference-router endpoint, else the tenant-service destination policy's pinned client.
    pub async fn for_resolved(
        r: &ResolvedLlm,
        policy: &Policy,
        tenant: Uuid,
    ) -> Result<Self, LayaError> {
        Self::for_resolved_with_timeout(r, policy, tenant, gate_budget()).await
    }

    /// [`for_resolved`] with an explicit per-call timeout.
    pub async fn for_resolved_with_timeout(
        r: &ResolvedLlm,
        _policy: &Policy,
        _tenant: Uuid,
        timeout: Duration,
    ) -> Result<Self, LayaError> {
        let http = r.client(timeout).await.map_err(|e| match e {
            crate::error::ApiError::Unavailable("unavailable", _, _) => {
                LayaError::Unreachable("unreachable".into())
            }
            other => LayaError::Unreachable(format!("destination_not_allowed: {}", other.code())),
        })?;
        let api_format = if r.api_format.is_empty() {
            "systemone_jev"
        } else {
            r.api_format.as_str()
        };
        Ok(Self::new_with_format(
            http,
            &r.base_url,
            &r.model,
            r.key.as_ref().map(|k| k.expose().to_owned()),
            api_format,
        )?
        .with_timeout(timeout)
        .with_attribution(r.effective_tenant, r.actor))
    }

    /// The per-call timeout (default [`gate_budget`]).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The timeout one call runs within.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// The request this client would send.
    pub fn request(&self, state: Value, questions: &[&EffGateQuestion]) -> LayaRequest {
        request(&self.model, state, questions)
    }

    /// Ask `questions` about `state` in one call.
    pub async fn ask(
        &self,
        state: Value,
        questions: &[&EffGateQuestion],
    ) -> Result<LayaReply, LayaError> {
        if self.api_format != "systemone_jev" {
            return self.ask_chat(state, questions).await;
        }
        let body = self.request(state, questions);
        let mut req = self
            .http
            .post(self.url.clone())
            .timeout(self.timeout)
            .json(&body);
        if let Some(k) = &self.key {
            req = req.bearer_auth(k);
        }
        let call = async {
            let resp = req.send().await.map_err(transport)?;
            let status = resp.status();
            if !status.is_success() {
                return Err(LayaError::Status(status.as_u16()));
            }
            resp.bytes().await.map_err(transport)
        };
        let bytes = tokio::time::timeout(self.timeout, call)
            .await
            .map_err(|_| LayaError::Timeout)??;
        decode(&bytes, questions)
    }

    /// The chat decision formats: render state + question + criteria to strict JSON and parse the
    /// verdict. An outage stays an outage (an `Err`), never a reject verdict.
    async fn ask_chat(
        &self,
        state: Value,
        questions: &[&EffGateQuestion],
    ) -> Result<LayaReply, LayaError> {
        let payload = decision_chat_body(&self.model, &state, questions);
        let encoded = crate::services::formats::encode_chat_body(&self.api_format, &payload);
        let mut req = self
            .http
            .post(self.url.clone())
            .timeout(self.timeout)
            .json(&encoded);
        req = crate::services::formats::apply_auth(req, &self.api_format, self.key.as_deref());
        if let Some(t) = self.effective_tenant {
            for (k, v) in crate::providers::llm::router_identity_headers(t, self.actor) {
                req = req.header(k, v);
            }
        }
        let call = async {
            let resp = req.send().await.map_err(transport)?;
            let status = resp.status();
            if !status.is_success() {
                return Err(LayaError::Status(status.as_u16()));
            }
            resp.bytes().await.map_err(transport)
        };
        let bytes = tokio::time::timeout(self.timeout, call)
            .await
            .map_err(|_| LayaError::Timeout)??;
        let raw: Value =
            serde_json::from_slice(&bytes).map_err(|_| LayaError::BadBody("not JSON".into()))?;
        let decoded = crate::services::formats::decode_chat_response(&self.api_format, raw);
        let content = decoded["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| LayaError::BadBody("no answer content".into()))?;
        let parsed: Value = serde_json::from_str(content.trim())
            .map_err(|_| LayaError::BadBody("answer is not JSON".into()))?;
        let mut answer_body = if parsed.get("answers").is_some_and(Value::is_object) {
            parsed
        } else {
            json!({"answers": parsed})
        };
        answer_body["usage"] = json!({
            "input_tokens": decoded["usage"]["prompt_tokens"].as_i64().unwrap_or(0),
            "output_tokens": decoded["usage"]["completion_tokens"].as_i64().unwrap_or(0),
        });
        let bytes = serde_json::to_vec(&answer_body)
            .map_err(|_| LayaError::BadBody("answer is not encodable".into()))?;
        decode(&bytes, questions)
    }
}

/// The strict-JSON decision prompt for the chat decision formats: state and every question's
/// criteria as one user message, an explicit answer contract, `response_format: json_object`.
fn decision_chat_body(model: &str, state: &Value, questions: &[&EffGateQuestion]) -> Value {
    let map: BTreeMap<String, Value> = questions
        .iter()
        .map(|q| {
            (
                q.key.clone(),
                serde_json::to_value(question(q)).unwrap_or(Value::Null),
            )
        })
        .collect();
    let system = "You are a strict classifier. Given a state and questions with their criteria, answer every \
question. Reply with JSON only, of the form {\"answers\": {\"<question key>\": <answer>}}, where <answer> is \
{\"noul\": <probability 0..1 or boolean>} for type noul, {\"choice\": \"<option key>\", \"probabilities\": \
{\"<option key>\": <probability>}, \"confidence\": <0..1>} for type choice, or {\"score\": <zero-based integer>, \
\"probabilities\": {\"<zero-based index>\": <probability>}, \"confidence\": <0..1>} for type score. Use only \
option keys given in the question criteria.";
    json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": json!({"state": state, "questions": map}).to_string()},
        ],
        "temperature": 0,
        "max_tokens": 1024,
        "response_format": {"type": "json_object"},
    })
}

fn prob(v: &Value) -> Option<f64> {
    v.as_f64()
        .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
}

fn probabilities(a: &Map<String, Value>, qid: &str) -> Result<BTreeMap<String, f64>, LayaError> {
    match a.get("probabilities") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, v)| {
                prob(v)
                    .map(|p| (k.clone(), p))
                    .ok_or_else(|| LayaError::BadBody(format!("{qid}: a probability is not 0..1")))
            })
            .collect(),
        Some(_) => Err(LayaError::BadBody(format!(
            "{qid}: probabilities is not an object"
        ))),
    }
}

fn confidence(a: &Map<String, Value>, qid: &str) -> Result<f64, LayaError> {
    a.get("confidence")
        .and_then(prob)
        .ok_or_else(|| LayaError::BadBody(format!("{qid}: confidence is missing or not 0..1")))
}

/// Decode a reply body for the asked `questions`: every asked question must be answered in its own type.
pub fn decode(body: &[u8], questions: &[&EffGateQuestion]) -> Result<LayaReply, LayaError> {
    let v: Value =
        serde_json::from_slice(body).map_err(|_| LayaError::BadBody("not JSON".into()))?;
    let answers = v
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| LayaError::BadBody("no answers object".into()))?;
    let mut out = BTreeMap::new();
    for q in questions {
        let qid = q.key.as_str();
        let a = answers
            .get(qid)
            .and_then(Value::as_object)
            .ok_or_else(|| LayaError::BadBody(format!("no answer for {qid}")))?;
        let answer = match q.kind {
            GateType::Noul => {
                let p_true = match a.get("noul") {
                    Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
                    Some(n) => prob(n),
                    None => None,
                }
                .ok_or_else(|| LayaError::BadBody(format!("{qid}: noul is not a bool or 0..1")))?;
                LayaAnswer::Noul { p_true }
            }
            GateType::Choice => {
                let choice = a
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|c| q.options.iter().any(|o| !o.hidden && o.key == *c))
                    .ok_or_else(|| {
                        LayaError::BadBody(format!("{qid}: choice is not an asked option"))
                    })?
                    .to_owned();
                LayaAnswer::Choice {
                    choice,
                    probabilities: probabilities(a, qid)?,
                    confidence: confidence(a, qid)?,
                }
            }
            GateType::Score => {
                let n = q.options.len() as f64;
                let score = a
                    .get("score")
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite() && *s >= 0.0 && *s <= (n - 1.0).max(0.0))
                    .ok_or_else(|| LayaError::BadBody(format!("{qid}: score is not a level")))?;
                let mut probs = BTreeMap::new();
                for (k, p) in probabilities(a, qid)? {
                    let i: usize = k.parse().map_err(|_| {
                        LayaError::BadBody(format!("{qid}: a score key is not a level"))
                    })?;
                    probs.insert((i + 1).to_string(), p);
                }
                LayaAnswer::Score {
                    level: score + 1.0,
                    probabilities: probs,
                    confidence: confidence(a, qid)?,
                }
            }
        };
        out.insert(q.key.clone(), answer);
    }
    let usage = v.get("usage");
    let tokens = |k: &str| {
        usage
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Ok(LayaReply {
        model: v.get("model").and_then(Value::as_str).map(str::to_owned),
        answers: out,
        input_tokens: tokens("input_tokens"),
        output_tokens: tokens("output_tokens"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_budget_env_parses_only_whole_seconds_in_range() {
        assert_eq!(parse_gate_budget_secs("6"), Some(6));
        assert_eq!(parse_gate_budget_secs(" 10 "), Some(10));
        assert_eq!(parse_gate_budget_secs("1"), Some(1));
        assert_eq!(parse_gate_budget_secs("0"), None);
        assert_eq!(parse_gate_budget_secs("11"), None);
        assert_eq!(parse_gate_budget_secs("2.5"), None);
        assert_eq!(parse_gate_budget_secs("six"), None);
        assert_eq!(parse_gate_budget_secs(""), None);
    }
}

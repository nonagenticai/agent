//! The two model-graded judge prompts (rubric and pairwise), adapted from conveyor's
//! `crates/actions/src/prompts/eval_judge_{rubric,pairwise}_v1.md` to the agent platform's subjects (a chat reply,
//! a gate verdict, a tool call sequence), plus their pinned hashes and message builders.
//!
//! Both judges ask for exactly one JSON object `{"score": <0..1>, "explanation": "<one or two sentences>"}` at
//! temperature 0 with a bounded token budget; [`super::grade::parse_verdict_text`] validates the reply and a
//! malformed or truncated reply is a grader failure, never a zero. The judge model must differ from the subject
//! model ([`super::grade::check_judge_not_subject`]).
//!
//! The prompt text is part of the instrument: [`rubric_prompt_sha256`] and [`pairwise_prompt_sha256`] are folded
//! into the instrument digest, so changing a prompt changes the digest and voids every sign-off taken at the old
//! one.
//!
//! Live judge execution ([`invoke`]) resolves the metric's `grader.judge_service` (`decision_model`, `gate_judge`
//! or `llm_small`) through the tenant's registered services, sends the chat completion (`temperature` 0, bounded
//! tokens, JSON mode, one corrective retry after a malformed reply) and validates the verdict with
//! [`super::grade::parse_verdict`]. A failed call or malformed verdict is [`JudgeError`] — the runner records a
//! `grader` attempt failure, never a zero.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::grade::{self, GradingError, JudgeVerdict};
use super::sha256_hex;
use crate::design::{DesignOf, JobRef};
use crate::providers::llm::{self, ResolvedLlm, Use};
use crate::state::AppState;
use crate::usage::LlmUsage;

/// The version tag of the rubric prompt.
pub const RUBRIC_PROMPT_VERSION: &str = "agent-eval-judge-rubric-v1";
/// The version tag of the pairwise prompt.
pub const PAIRWISE_PROMPT_VERSION: &str = "agent-eval-judge-pairwise-v1";
/// The judge's token budget: enough for a two-sentence verdict and a short reason.
pub const JUDGE_MAX_TOKENS: u32 = 1024;
/// The judge's sampling temperature: deterministic, sent on the wire as the integer `0` (the judge wire
/// contract asserts `temperature: 0`, not `0.0`).
pub const JUDGE_TEMPERATURE: u32 = 0;

/// The rubric judge's system prompt: score the candidate answer against the metric's rubric only.
pub const RUBRIC_PROMPT: &str = "You are grading one answer against a rubric. You are not the assistant that produced it, and you are not one of the people who wrote the rubric.

You will be given a case input (what the customer or the test asked), the rubric, and the candidate answer. Score the candidate against the rubric **only**. Do not reward length, confidence, formatting, or agreement with your own views; do not penalise an answer for being short when the rubric does not ask for more.

Return exactly one JSON object and nothing else:

    {\"score\": <number between 0 and 1>, \"explanation\": \"<one or two sentences>\"}

- `1.0` — every requirement in the rubric is met.
- `0.5` — the answer is directionally right and misses something the rubric names.
- `0.0` — the answer misses the rubric's central requirement, or is empty.

`explanation` names the specific rubric line that decided the score. An empty explanation is not a valid response. A missing or malformed object is worse than a low score: the runner cannot tell a wrong answer from a failed call, so it records the attempt as a grader failure rather than a zero.";

/// The pairwise judge's system prompt: compare candidate B with reference A on which answer the person would rather
/// receive.
pub const PAIRWISE_PROMPT: &str = "You are comparing two answers to the same question. You did not write either of them.

**A** is the reference answer (the expected behaviour recorded for this case). **B** is the candidate answer. Judge B against A on the rubric's question: which answer would the person asking the question rather receive?

The comparison is about the answer, not about style. A shorter B that is correct beats a longer A that hedges. A B that is merely a paraphrase of A is not better than A. If B is worse, say what it gets wrong; if B is better, say what it adds.

Return exactly one JSON object and nothing else:

    {\"score\": <number between 0 and 1>, \"explanation\": \"<one or two sentences>\"}

- `1.0` — B is at least as good as A.
- `0.5` — B is partly right: usable, but A is the better answer.
- `0.0` — B is wrong, empty, or answers a different question.

`explanation` names the difference that decided it. An empty explanation is not a valid response. A missing or malformed object is worse than a low score: the runner cannot tell a worse answer from a failed call, so it records the attempt as a grader failure rather than a zero.";

/// Lowercase hex SHA-256 of [`RUBRIC_PROMPT`] (folded into the instrument digest).
pub fn rubric_prompt_sha256() -> String {
    sha256_hex(RUBRIC_PROMPT.as_bytes())
}

/// Lowercase hex SHA-256 of [`PAIRWISE_PROMPT`] (folded into the instrument digest).
pub fn pairwise_prompt_sha256() -> String {
    sha256_hex(PAIRWISE_PROMPT.as_bytes())
}

/// The rubric judge's user message: the case input, the rubric and the candidate answer as one JSON document so
/// the judge sees where each field starts and ends.
pub fn rubric_user_message(input: &Value, rubric: &str, candidate: &str) -> String {
    json!({
        "input": input,
        "rubric": rubric,
        "candidate": candidate,
    })
    .to_string()
}

/// The pairwise judge's user message: the case input, the reference answer A and the candidate B.
pub fn pairwise_user_message(input: &Value, reference: &str, candidate: &str) -> String {
    json!({
        "input": input,
        "reference_a": reference,
        "candidate_b": candidate,
    })
    .to_string()
}

/// The pairwise judge's user message including the metric's rubric question (the prompt tells the judge to decide
/// on the rubric's question; the metric always carries one, see `check_metric`).
pub fn pairwise_user_message_with_rubric(
    input: &Value,
    rubric: &str,
    reference: &str,
    candidate: &str,
) -> String {
    json!({
        "input": input,
        "rubric": rubric,
        "reference_a": reference,
        "candidate_b": candidate,
    })
    .to_string()
}

// ── live judge calls ─────────────────────────────────────────────────────────────────────────────

/// One judge call's timeout (fits a run's inline budget; a timeout is a `grader` attempt failure).
pub const JUDGE_TIMEOUT: Duration = Duration::from_secs(25);
/// The `grader.judge_service` vocabulary.
pub const JUDGE_SERVICES: [&str; 3] = ["decision_model", "gate_judge", "llm_small"];
/// The single corrective turn sent after a malformed verdict (at most one retry per judge call).
pub const CORRECTIVE_MESSAGE: &str = "Your previous reply was not a valid verdict. Return exactly one JSON object and nothing else: {\"score\": <number between 0 and 1>, \"explanation\": \"<one or two sentences>\"}. The explanation must not be empty.";

/// One metric's judge call: what the judge reads and the model it must not be.
pub struct JudgeRequest<'a> {
    /// The metric key (for error messages).
    pub metric_key: &'a str,
    /// `rubric`, `pairwise` or `gate_judge`.
    pub grader_kind: &'a str,
    /// `eval_metric.grader`.
    pub grader: &'a Value,
    /// `eval_metric.rubric`.
    pub rubric: Option<&'a str>,
    /// The case input.
    pub input: &'a Value,
    /// The write-only answer key (the pairwise reference A).
    pub expected: Option<&'a Value>,
    /// The subject's output document.
    pub output: &'a Value,
    /// The instrument's subject model: the judge must differ from it.
    pub subject_model: &'a str,
}

/// A validated judge verdict and the call that produced it.
#[derive(Clone, Debug, PartialEq)]
pub struct JudgeOutcome {
    pub verdict: JudgeVerdict,
    /// The model the service served.
    pub model: String,
    /// The provider row id (or service key) the call is metered under.
    pub provider_id: String,
    /// `local_gpu` or `tenant_byo`.
    pub funding: &'static str,
    /// The call's usage (metered by the runner as `eval_judge`).
    pub usage: LlmUsage,
    /// See [`billed_elsewhere`].
    pub billed_elsewhere: bool,
}

/// Whether calls of this judge service are billed outside agent: license-authz bills `decision_model`, the router
/// bills `gate_judge`. Like the gate engine's own calls they get a ledger row and never an outbox row.
pub fn billed_elsewhere(service: &str) -> bool {
    matches!(service, "decision_model" | "gate_judge")
}

/// Why a judge metric produced no verdict: every variant is a `grader` attempt failure, never a zero.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum JudgeError {
    /// The metric's grader is misconfigured or the judge model is the subject model.
    #[error("{0}")]
    Config(#[from] GradingError),
    /// The named judge service is missing or unusable.
    #[error("the judge service is unavailable ({0})")]
    Unavailable(String),
    /// The call failed, timed out or returned a malformed verdict.
    #[error("{0}")]
    Call(String),
}

/// The service a judge metric names in `grader.judge_service`: `decision_model` for rubric/pairwise and
/// `gate_judge` for the gate_judge kind unless the metric says otherwise.
pub fn judge_service<'a>(grader: &'a Value, grader_kind: &str) -> Result<&'a str, GradingError> {
    match grader
        .get("judge_service")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        None | Some("") => Ok(if grader_kind == "gate_judge" {
            "gate_judge"
        } else {
            "decision_model"
        }),
        Some(service) if JUDGE_SERVICES.contains(&service) => Ok(service),
        Some(_) => Err(GradingError::Misconfigured {
            why: "grader.judge_service must be decision_model, gate_judge or llm_small",
        }),
    }
}

/// The system prompt and user message of one judge request.
fn judge_messages(req: &JudgeRequest<'_>) -> Result<(&'static str, String), GradingError> {
    let candidate = grade::as_text(req.output);
    match req.grader_kind {
        "pairwise" => {
            let reference =
                req.expected
                    .map(grade::as_text)
                    .ok_or_else(|| GradingError::MissingAnswerKey {
                        key: req.metric_key.to_owned(),
                    })?;
            let rubric = req.rubric.map(str::trim).unwrap_or("");
            let user = if rubric.is_empty() {
                pairwise_user_message(req.input, &reference, &candidate)
            } else {
                pairwise_user_message_with_rubric(req.input, rubric, &reference, &candidate)
            };
            Ok((PAIRWISE_PROMPT, user))
        }
        _ => {
            let rubric = req.rubric.map(str::trim).filter(|r| !r.is_empty()).ok_or(
                GradingError::Misconfigured {
                    why: "a rubric or gate_judge metric needs its rubric text",
                },
            )?;
            Ok((
                RUBRIC_PROMPT,
                rubric_user_message(req.input, rubric, &candidate),
            ))
        }
    }
}

/// The outermost JSON object of a judge reply, tolerating a ```json fence or surrounding text.
fn verdict_slice(content: &str) -> Option<&str> {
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
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end < start {
        return None;
    }
    s.get(start..=end)
}

/// Parse a chat judge's content as the strict `{score, explanation}` verdict (one object, no extra keys).
pub fn parse_verdict_content(content: &str) -> Result<JudgeVerdict, GradingError> {
    let slice = verdict_slice(content).ok_or(GradingError::MalformedVerdict {
        why: "the reply contains no JSON object",
    })?;
    grade::parse_verdict_text(slice)
}

/// Resolve the tenant service a judge metric names (`decision_model`, `gate_judge` or `llm_small`).
async fn resolve_judge(
    c: &mut PgConnection,
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    actor: Option<&str>,
    service: &str,
) -> Result<ResolvedLlm, JudgeError> {
    let of = DesignOf::Draft;
    let resolved = match service {
        "decision_model" => llm::resolve(&mut *c, st, tenant, job, Use::Gates, &of).await,
        "llm_small" => llm::resolve(&mut *c, st, tenant, job, Use::Qualify, &of).await,
        "gate_judge" => llm::resolve_service(&mut *c, st, tenant, "gate_judge").await,
        _ => {
            return Err(JudgeError::Config(GradingError::Misconfigured {
                why: "unknown judge_service",
            }));
        }
    };
    match resolved {
        Ok(Some(r)) => Ok(r.acting_for(actor)),
        Ok(None) => Err(JudgeError::Unavailable(format!(
            "no `{service}` service is registered"
        ))),
        Err(e) => Err(JudgeError::Unavailable(format!(
            "`{service}`: {}",
            e.code()
        ))),
    }
}

/// Call the judge a metric names and return its validated verdict. Never returns a zero for a failed call: every
/// failure is a [`JudgeError`] the runner records as a `grader` attempt error.
pub async fn invoke(
    c: &mut PgConnection,
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    actor: Option<&str>,
    req: &JudgeRequest<'_>,
) -> Result<JudgeOutcome, JudgeError> {
    let service = judge_service(req.grader, req.grader_kind)?;
    grade::check_judge_not_subject(grade::judge_model_of(req.grader), req.subject_model)?;
    let (system, user) = judge_messages(req)?;
    let resolved = resolve_judge(c, st, tenant, job, actor, service).await?;
    if !req.subject_model.trim().is_empty()
        && resolved
            .model
            .eq_ignore_ascii_case(req.subject_model.trim())
    {
        return Err(JudgeError::Config(GradingError::JudgeIsSubject {
            judge: resolved.model.clone(),
            subject: req.subject_model.to_owned(),
        }));
    }
    let api_format = if resolved.api_format.is_empty() {
        "openai_chat".to_owned()
    } else {
        resolved.api_format.clone()
    };
    let url = crate::services::formats::chat_url(&resolved.base_url, &api_format, &resolved.model)
        .ok_or(JudgeError::Config(GradingError::Misconfigured {
            why: "the judge service format has no chat completions path",
        }))?;
    let http = resolved
        .client(JUDGE_TIMEOUT)
        .await
        .map_err(|e| JudgeError::Unavailable(e.code().to_owned()))?;
    let token: Option<String> = resolved.key.as_ref().map(|k| k.expose().to_owned());
    let local_gpu = resolved.funding == "local_gpu";
    let provider_id = resolved
        .provider_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| resolved.service.clone());
    let mut messages: Vec<Value> = vec![
        json!({"role": "system", "content": system}),
        json!({"role": "user", "content": user}),
    ];
    let mut last_error = String::from("no verdict");
    for attempt in 0..2 {
        let started = std::time::Instant::now();
        let mut body = json!({
            "model": resolved.model.as_str(),
            "messages": messages,
            "temperature": JUDGE_TEMPERATURE,
            "response_format": {"type": "json_object"},
            "max_tokens": JUDGE_MAX_TOKENS,
        });
        if local_gpu {
            body["chat_template_kwargs"] = json!({"enable_thinking": false});
        }
        let encoded = crate::services::formats::encode_chat_body(&api_format, &body);
        let deadline = tokio::time::Instant::now() + JUDGE_TIMEOUT;
        let sent = tokio::time::timeout_at(
            deadline,
            llm::send_with_transient_retry(|| {
                let mut r = http.post(&url).json(&encoded);
                r = crate::services::formats::apply_auth(r, &api_format, token.as_deref());
                if let Some(t) = resolved.effective_tenant {
                    for (k, v) in llm::router_identity_headers(t, resolved.actor) {
                        r = r.header(k, v);
                    }
                }
                r.send()
            }),
        )
        .await;
        let resp = match sent {
            Err(_) => {
                return Err(JudgeError::Call("the judge call timed out".to_owned()));
            }
            Ok(Err(e)) if e.is_timeout() => {
                return Err(JudgeError::Call("the judge call timed out".to_owned()));
            }
            Ok(Err(_)) => {
                return Err(JudgeError::Call(
                    "the judge service is unreachable".to_owned(),
                ));
            }
            Ok(Ok(r)) => r,
        };
        if !resp.status().is_success() {
            return Err(JudgeError::Call(format!(
                "the judge service answered {}",
                resp.status().as_u16()
            )));
        }
        let raw: Value = resp
            .json()
            .await
            .map_err(|_| JudgeError::Call("the judge reply is not JSON".to_owned()))?;
        let ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let v = crate::services::formats::decode_chat_response(&api_format, raw);
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default();
        let served = v["model"]
            .as_str()
            .filter(|m| !m.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| resolved.model.clone());
        let usage = LlmUsage {
            provider_id: provider_id.clone(),
            model: served,
            funding: resolved.funding.to_owned(),
            tokens_in: i64::try_from(v["usage"]["prompt_tokens"].as_u64().unwrap_or(0))
                .unwrap_or(i64::MAX),
            tokens_out: i64::try_from(v["usage"]["completion_tokens"].as_u64().unwrap_or(0))
                .unwrap_or(i64::MAX),
            latency_ms: ms,
        };
        match parse_verdict_content(content) {
            Ok(verdict) => {
                return Ok(JudgeOutcome {
                    verdict,
                    model: usage.model.clone(),
                    provider_id,
                    funding: resolved.funding,
                    usage,
                    billed_elsewhere: billed_elsewhere(service),
                });
            }
            Err(e) => {
                last_error = e.to_string();
                if attempt == 0 {
                    messages.push(json!({"role": "assistant", "content": content}));
                    messages.push(json!({"role": "user", "content": CORRECTIVE_MESSAGE}));
                }
            }
        }
    }
    Err(JudgeError::Call(format!(
        "the judge's verdict is malformed: {last_error}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_hashes_are_stable_lowercase_hex_and_distinct() {
        let rubric = rubric_prompt_sha256();
        let pairwise = pairwise_prompt_sha256();
        assert_eq!(rubric.len(), 64);
        assert_eq!(pairwise.len(), 64);
        assert!(
            rubric
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "{rubric}"
        );
        assert_ne!(rubric, pairwise, "the two prompts hash differently");
        assert_eq!(rubric_prompt_sha256(), rubric, "deterministic");
        assert_eq!(pairwise_prompt_sha256(), pairwise, "deterministic");
    }

    #[test]
    fn prompts_ask_for_strict_json_and_a_nonempty_explanation() {
        for prompt in [RUBRIC_PROMPT, PAIRWISE_PROMPT] {
            assert!(prompt.contains("\"score\""), "{prompt}");
            assert!(prompt.contains("\"explanation\""), "{prompt}");
            assert!(prompt.contains("exactly one JSON object"), "{prompt}");
            assert!(prompt.contains("malformed"), "{prompt}");
        }
        let temperature = JUDGE_TEMPERATURE;
        let max_tokens = JUDGE_MAX_TOKENS;
        assert_eq!(temperature, 0);
        assert!((1..=4096).contains(&max_tokens));
    }

    #[test]
    fn user_messages_carry_input_rubric_and_candidate() {
        let input = json!({"message": "Where is my parcel?"});
        let msg = rubric_user_message(&input, "Names the order status", "It is on the way.");
        let parsed: Value = serde_json::from_str(&msg).expect("json");
        assert_eq!(parsed["input"], input);
        assert_eq!(parsed["rubric"], "Names the order status");
        assert_eq!(parsed["candidate"], "It is on the way.");

        let pair = pairwise_user_message(&input, "A reference", "B candidate");
        let parsed: Value = serde_json::from_str(&pair).expect("json");
        assert_eq!(parsed["reference_a"], "A reference");
        assert_eq!(parsed["candidate_b"], "B candidate");

        let with_rubric = pairwise_user_message_with_rubric(
            &input,
            "Which answer is more useful?",
            "A reference",
            "B candidate",
        );
        let parsed: Value = serde_json::from_str(&with_rubric).expect("json");
        assert_eq!(parsed["rubric"], "Which answer is more useful?");
        assert_eq!(parsed["reference_a"], "A reference");
    }

    #[test]
    fn judge_service_defaults_and_vocabulary() {
        assert_eq!(
            judge_service(&json!({}), "rubric").expect("default"),
            "decision_model"
        );
        assert_eq!(
            judge_service(&json!({}), "pairwise").expect("default"),
            "decision_model"
        );
        assert_eq!(
            judge_service(&json!({}), "gate_judge").expect("default"),
            "gate_judge"
        );
        assert_eq!(
            judge_service(&json!({"judge_service": "llm_small"}), "rubric").expect("named"),
            "llm_small"
        );
        assert!(judge_service(&json!({"judge_service": "elsewhere"}), "rubric").is_err());
    }

    #[test]
    fn verdict_content_is_strict_but_tolerates_a_fence() {
        let ok = parse_verdict_content(r#"{"score": 0.5, "explanation": "x"}"#).expect("verdict");
        assert_eq!(ok.score, 0.5);
        let fenced = parse_verdict_content("```json\n{\"score\": 1, \"explanation\": \"y\"}\n```")
            .expect("fenced");
        assert_eq!(fenced.score, 1.0);
        assert!(parse_verdict_content("no object here").is_err());
        assert!(parse_verdict_content(r#"{"score": 2, "explanation": "x"}"#).is_err());
        assert!(parse_verdict_content(r#"{"score": 0.5}"#).is_err());
    }
}

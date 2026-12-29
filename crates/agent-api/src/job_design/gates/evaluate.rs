//! The gate rule evaluator: `lib/ontology/gateRules.ts` `applyRule` / `decide` ported 1:1, the Laya answer → rule
//! measure mapping, which questions a point asks, and one gate point's whole evaluation ([`evaluate`]).
//!
//! - Measure: noul p(true) (value `true` when ≥ 0.5, confidence `max(p, 1 − p)`); choice the top confidence (value
//!   the chosen key); score the 1-based level (value `round(level)`).
//! - [`apply_rule`]: below `min_confidence` the answer is unsure: it never fires, and a fail-closed question hands
//!   over. An answer under the rule's `margin` (choice / score) does not fire either, but is not unsure. Otherwise
//!   `gte` / `lt` compare the measure with the threshold, `in` checks the chosen key.
//! - [`decide`]: any handover beats any block beats allow (`annotate` / `route_hint` never change the decision).
//! - Failure (timeout, non-2xx, bad body, an unreadable secret the caller reports with [`PointResult::failed`]):
//!   `failed_closed` (decision handover, `deciding` = the closed keys) when an asked question fails closed, else
//!   `failed_open` (allow). A judge call that times out is retried once by [`evaluate_judge`] before the timeout
//!   becomes a failure (issue #287). Unbound provider: every question `skipped`, decision allow.
//! - Dedicated gate judges (#256, #270): platform R1 F3/F5/F7 go to the tenant `gate_judge` service
//!   ([`evaluate_r1_judge`]); platform P1 safety keys GEMERG/B1/B7/B8/B9/GABUSE/GH go to the same service with
//!   the measured P1 prompt ([`evaluate_judge`]). Every other question stays on `decision_model`.
//! - Deterministic safety nets ([`apply_deterministic`]): for a P1 string state, explicit self-harm wording always
//!   fires B1 (handover); GCREDS fires only on an actual credential pattern and suppresses a model `yes` on benign
//!   text; actual credential material always fires B8 (block). For an R1 object state, the decision model is the
//!   sole judge of every question: where it answers, its verdict governs F1/F2/F3/F5/F7, GPIILEAK/GUBCLAIM/IS6/GCOMMIT and tenant-added questions alike (no
//!   deterministic safe proof overrides a model `true` or an unsure/handover answer). The only deterministic R1
//!   block is the strict email backstop ([`r1::f5_email_leak`]) on platform F5: an email-like token in the reply
//!   absent from the allowed emails forces F5 true and blocks. Every other identifier/PII class (phone, card,
//!   IBAN, postal address, record id, names, health) is model-governed through F3/F5/F7 and GPIILEAK. A provider
//!   outage keeps the per-question fail policy ([`PointResult::failed`]: `FailedClosed` handover when an asked
//!   question fails closed, else `FailedOpen`) — never a deterministic allow over a closed question, and never an
//!   `llm_small` fallback. They run on every result, so a wrong model answer or an unreachable provider cannot
//!   lose a safety gate.
use std::collections::BTreeMap;
use std::time::Instant;

use agent_model::kinds::catalog::SideEffect;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::laya::{LayaAnswer, LayaClient, LayaError, LayaReply};
use super::r1;
use super::state::ResponseContext;
use crate::job_design::grant_covers;
use crate::job_design::types::{
    AnswerProbability, EffGateQuestion, GateAction, GateDecision, GateEvalAnswer, GateFail,
    GateFireWhen, GatePoint, GateRule, GateType, QuestionOrigin, SkippedQuestion,
};
use crate::runtime::gates::{Decision, GateAnswerLite, GateVerdict, VerdictCause};

/// The skip reason of an unbound `gates` use (UI `LLM_USE_RULES.gates.fallback`).
pub const NO_PROVIDER: &str = "no Laya provider bound";

/// The value a rule compares (web `RawAnswer`).
#[derive(Clone, Debug, PartialEq)]
pub struct RawAnswer {
    /// Chosen option key (`true` / `false` for noul, the level for score).
    pub value: String,
    /// noul: p(true); choice: confidence; score: level.
    pub measure: f64,
    pub confidence: f64,
    /// F-18: choice / score: the top probability minus the second-highest; noul: null.
    pub margin: Option<f64>,
}

/// What a rule made of one answer (web `applyRule`'s result).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleOutcome {
    pub fired: bool,
    pub unsure: bool,
    pub action: Option<GateAction>,
}

/// Web `applyRule`.
pub fn apply_rule(
    rule: &GateRule,
    a: &RawAnswer,
    fail: GateFail,
    action: GateAction,
) -> RuleOutcome {
    let unsure = rule.min_confidence.is_some_and(|m| a.confidence < m);
    if unsure {
        return RuleOutcome {
            fired: false,
            unsure,
            action: (fail == GateFail::Closed).then_some(GateAction::Handover),
        };
    }
    // F-18: an answer whose top probability beats the second by less than the rule's margin does not fire. It is
    // not "unsure": the fail policy is untouched.
    if rule.margin.is_some_and(|m| a.margin.unwrap_or(0.0) < m) {
        return RuleOutcome {
            fired: false,
            unsure,
            action: None,
        };
    }
    let fired = match (rule.fire_when, rule.threshold) {
        (GateFireWhen::In, _) => rule
            .fire_values
            .as_deref()
            .unwrap_or_default()
            .contains(&a.value),
        (_, None) => false,
        (GateFireWhen::Gte, Some(t)) => a.measure >= t,
        (GateFireWhen::Lt, Some(t)) => a.measure < t,
    };
    RuleOutcome {
        fired,
        unsure,
        action: fired.then_some(action),
    }
}

/// Web `decide`: any handover, then any block, else allow (F-18: `offer_human` decides handover; `confirm`,
/// `redact_warn` and `fallback` decide block; `route_hint` joins `annotate`).
pub fn decide(actions: impl IntoIterator<Item = Option<GateAction>>) -> GateDecision {
    let mut d = GateDecision::Allow;
    for a in actions.into_iter().flatten() {
        match a {
            GateAction::Handover | GateAction::OfferHuman => return GateDecision::Handover,
            GateAction::Block
            | GateAction::Confirm
            | GateAction::RedactWarn
            | GateAction::Fallback => d = GateDecision::Block,
            GateAction::Annotate | GateAction::RouteHint => {}
        }
    }
    d
}

/// F-18: an answer's margin: its top probability minus the second-highest (one option's margin is its own
/// probability); `None` without a finite probability.
fn answer_margin(probabilities: &BTreeMap<String, f64>) -> Option<f64> {
    let (mut top, mut second) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for p in probabilities.values().copied().filter(|p| p.is_finite()) {
        if p > top {
            second = top;
            top = p;
        } else if p > second {
            second = p;
        }
    }
    if !top.is_finite() {
        return None;
    }
    let second = if second.is_finite() { second } else { 0.0 };
    Some(top - second)
}

/// The rule measure of a Laya answer.
pub fn raw_answer(q: &EffGateQuestion, a: &LayaAnswer) -> RawAnswer {
    match a {
        LayaAnswer::Noul { p_true } => RawAnswer {
            value: if *p_true >= 0.5 { "true" } else { "false" }.to_owned(),
            measure: *p_true,
            confidence: p_true.max(1.0 - p_true),
            margin: None,
        },
        LayaAnswer::Choice {
            choice,
            confidence,
            probabilities,
            ..
        } => RawAnswer {
            value: choice.clone(),
            measure: *confidence,
            confidence: *confidence,
            margin: answer_margin(probabilities),
        },
        LayaAnswer::Score {
            level,
            confidence,
            probabilities,
            ..
        } => {
            let n = q.options.len().max(1) as f64;
            RawAnswer {
                value: (level.round().clamp(1.0, n) as u64).to_string(),
                measure: *level,
                confidence: *confidence,
                margin: answer_margin(probabilities),
            }
        }
    }
}

fn label_of(q: &EffGateQuestion, key: &str) -> String {
    q.options
        .iter()
        .find(|o| o.key == key)
        .map(|o| o.label.clone())
        .unwrap_or_else(|| key.to_owned())
}

/// One answer as the playground shows it, the rule applied.
pub fn eval_answer(q: &EffGateQuestion, a: &LayaAnswer) -> GateEvalAnswer {
    let raw = raw_answer(q, a);
    let outcome = apply_rule(&q.rule, &raw, q.fail, q.action);
    let probs: BTreeMap<String, f64> = match a {
        LayaAnswer::Noul { p_true } => BTreeMap::from([
            ("true".to_owned(), *p_true),
            ("false".to_owned(), 1.0 - p_true),
        ]),
        LayaAnswer::Choice { probabilities, .. } | LayaAnswer::Score { probabilities, .. } => {
            probabilities.clone()
        }
    };
    let mut probabilities: Vec<AnswerProbability> = probs
        .into_iter()
        .map(|(key, p)| AnswerProbability {
            label: label_of(q, &key),
            key,
            p,
        })
        .collect();
    probabilities.sort_by(|x, y| y.p.total_cmp(&x.p));
    GateEvalAnswer {
        gate: q.key.clone(),
        question: q.question.clone(),
        kind: q.kind,
        answer: label_of(q, &raw.value),
        value: raw.value,
        probabilities,
        confidence: raw.confidence,
        rule: q.rule.clone(),
        fail: q.fail,
        safety: q.safety,
        fired: outcome.fired,
        unsure: outcome.unsure,
        action: outcome.action,
        deterministic: false,
    }
}

/// The questions asked at `point` (P1 / R1: all of them; use [`asked_for_tool`] for P2).
pub fn asked_at(questions: &[EffGateQuestion], point: GatePoint) -> Vec<&EffGateQuestion> {
    questions.iter().filter(|q| q.point == point).collect()
}

/// The P2 questions asked before a call of `op_key` (with its side effect): a question listing tools is asked for
/// the tools it covers (`grant_covers`, so `refund.issue` covers `refund.issue{full}`); one without tools (null or
/// empty) for every W / X / P operation, never for a read.
pub fn asked_for_tool<'a>(
    questions: &'a [EffGateQuestion],
    op_key: &str,
    side_effect: SideEffect,
) -> Vec<&'a EffGateQuestion> {
    questions
        .iter()
        .filter(|q| q.point == GatePoint::P2)
        .filter(|q| match q.tools.as_deref() {
            Some(tools) if !tools.is_empty() => tools.iter().any(|t| grant_covers(t, op_key)),
            _ => side_effect != SideEffect::R,
        })
        .collect()
}

/// How a gate point went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Laya answered (or nothing was asked).
    Answered,
    /// No Laya provider is bound: every question skipped, allow.
    Skipped,
    /// Laya gave no answer and no asked question fails closed: allow.
    FailedOpen,
    /// Laya gave no answer and an asked question fails closed: handover.
    FailedClosed,
}

/// One gate point's evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct PointResult {
    pub decision: GateDecision,
    pub outcome: Outcome,
    /// Keys that decided: fired (or unsure + closed) with handover / block, or the closed keys of a failed point.
    pub deciding: Vec<String>,
    pub answers: Vec<GateEvalAnswer>,
    /// The rule measure of each answer by question key (noul p(true), choice confidence, score level): the verdict
    /// log's `gate_answer.measure`.
    pub measures: BTreeMap<String, f64>,
    pub skipped: Vec<SkippedQuestion>,
    pub latency_ms: u64,
    /// The failure's code ([`LayaError::code`]), when Laya gave no answer.
    pub error: Option<&'static str>,
    /// The model Laya routed to, when it said.
    pub model: Option<String>,
    /// Laya's usage, for the visibility row (`usage::emit(source="gate")`).
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl PointResult {
    fn empty(decision: GateDecision, outcome: Outcome) -> Self {
        PointResult {
            decision,
            outcome,
            deciding: Vec::new(),
            answers: Vec::new(),
            measures: BTreeMap::new(),
            skipped: Vec::new(),
            latency_ms: 0,
            error: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    /// No provider bound: every question skipped, allow.
    pub fn unbound(questions: &[&EffGateQuestion]) -> Self {
        let mut r = Self::empty(GateDecision::Allow, Outcome::Skipped);
        r.skipped = questions
            .iter()
            .map(|q| SkippedQuestion {
                gate: q.key.clone(),
                reason: NO_PROVIDER.to_owned(),
            })
            .collect();
        r
    }

    /// Laya gave no answer (`err`), or the provider could not be used (an unreadable secret: the caller passes a
    /// [`LayaError`] it chose): failed closed if any asked question fails closed, else failed open.
    pub fn failed(questions: &[&EffGateQuestion], err: &LayaError) -> Self {
        let closed: Vec<String> = questions
            .iter()
            .filter(|q| q.fail == GateFail::Closed)
            .map(|q| q.key.clone())
            .collect();
        let mut r = if closed.is_empty() {
            Self::empty(GateDecision::Allow, Outcome::FailedOpen)
        } else {
            Self::empty(GateDecision::Handover, Outcome::FailedClosed)
        };
        r.deciding = closed;
        r.error = Some(err.code());
        r.skipped = questions
            .iter()
            .map(|q| SkippedQuestion {
                gate: q.key.clone(),
                reason: format!("Laya unavailable ({})", err.code()),
            })
            .collect();
        r
    }

    /// Laya answered every asked question.
    pub fn answered(questions: &[&EffGateQuestion], reply: &LayaReply) -> Self {
        let answers: Vec<GateEvalAnswer> = questions
            .iter()
            .filter_map(|q| reply.answers.get(&q.key).map(|a| eval_answer(q, a)))
            .collect();
        let mut r = Self::empty(decide(answers.iter().map(|a| a.action)), Outcome::Answered);
        r.deciding = answers
            .iter()
            .filter(|a| {
                matches!(
                    a.action,
                    Some(
                        GateAction::Handover
                            | GateAction::OfferHuman
                            | GateAction::Block
                            | GateAction::Confirm
                            | GateAction::RedactWarn
                            | GateAction::Fallback
                    )
                )
            })
            .map(|a| a.gate.clone())
            .collect();
        r.measures = questions
            .iter()
            .filter_map(|q| {
                reply
                    .answers
                    .get(&q.key)
                    .map(|a| (q.key.clone(), raw_answer(q, a).measure))
            })
            .collect();
        r.answers = answers;
        r.model = reply.model.clone();
        r.input_tokens = reply.input_tokens;
        r.output_tokens = reply.output_tokens;
        r
    }

    /// B4's verdict of this point (D94): `Unavailable` for a failed point, else `Fired`; it carries every answer's
    /// option key and probabilities (T10a, the route hint's input), never text.
    pub fn verdict(&self, evaluation_id: Option<i64>) -> GateVerdict {
        GateVerdict {
            decision: match self.decision {
                GateDecision::Allow => Decision::Allow,
                GateDecision::Block => Decision::Block,
                GateDecision::Handover => Decision::Handover,
            },
            cause: match self.outcome {
                Outcome::FailedClosed | Outcome::FailedOpen => VerdictCause::Unavailable,
                Outcome::Answered | Outcome::Skipped => VerdictCause::Fired,
            },
            deciding: self.deciding.clone(),
            evaluation_id,
            answers: self
                .answers
                .iter()
                .map(|a| GateAnswerLite {
                    gate: a.gate.clone(),
                    value: a.value.clone(),
                    probabilities: a
                        .probabilities
                        .iter()
                        .map(|p| (p.key.clone(), p.p))
                        .collect(),
                })
                .collect(),
        }
    }
}

/// Ask `questions` (all at one gate point) about `state`: one model call within the client's timeout, no call when nothing
/// is asked or `client` is `None` (unbound). The deterministic safety nets ([`apply_deterministic`]) run on every
/// result, whether Laya answered, failed or is unbound: safety never depends on the model alone.
pub async fn evaluate(
    client: Option<&LayaClient>,
    state: Value,
    questions: &[&EffGateQuestion],
) -> PointResult {
    evaluate_with_context(client, state, questions, None).await
}

/// Ask `questions` about `state` through `client.ask` and report the raw outcome (answered / failed / unbound
/// with latency and tokens): no deterministic safety net is applied here. [`evaluate_with_context`] wraps this
/// with the deterministic nets; the R1 split path calls this per provider part and applies the nets once after
/// the merge ([`merge_point_results`]).
pub async fn evaluate_core(
    client: Option<&LayaClient>,
    state: Value,
    questions: &[&EffGateQuestion],
) -> PointResult {
    if questions.is_empty() {
        return PointResult::empty(GateDecision::Allow, Outcome::Answered);
    }
    let Some(client) = client else {
        return PointResult::unbound(questions);
    };
    let started = Instant::now();
    let reply = match tokio::time::timeout(client.timeout(), client.ask(state, questions)).await {
        Ok(r) => r,
        Err(_) => Err(LayaError::Timeout),
    };
    let mut r = match reply {
        Ok(reply) => PointResult::answered(questions, &reply),
        Err(e) => PointResult::failed(questions, &e),
    };
    r.latency_ms = started.elapsed().as_millis() as u64;
    r
}

/// The dedicated gate-judge part of a point: like [`evaluate_core`], but calls the point's measured judge
/// ([`LayaClient::ask_r1_judge`] for R1 F3/F5/F7; [`LayaClient::ask_p1_judge`] for the P1 safety gates
/// GEMERG/B1/B7/B8/B9/GABUSE/GH) with its guided `json_schema` output and one corrective retry on an invalid
/// answer body. A call that **times out** is retried once with the same state and schema (issue #287: the
/// shared `local-llm` backend has a measured latency tail and the judge is a pure classification of the same
/// state; the webchat turn budget leaves room for a second attempt); a timeout on both attempts still fails
/// closed through the normal failed-point path. Any other point (or an unbound client) never reaches a judge
/// call.
///
/// `questions` are the asked (enabled) judge gates whose answers decide the point; `judge_questions` is the
/// judge context — every platform judge gate the job's effective design carries, enabled or disabled (issue
/// #289). The judge is asked all of `judge_questions` so the request is the measured prompt for the gate set
/// the design carries and disabling a gate never changes the verdicts of the others; only `questions`' answers
/// enter the result.
pub async fn evaluate_judge(
    client: Option<&LayaClient>,
    state: Value,
    questions: &[&EffGateQuestion],
    judge_questions: &[&EffGateQuestion],
    point: GatePoint,
    tenant: Uuid,
    job: &str,
) -> PointResult {
    if questions.is_empty() {
        return PointResult::empty(GateDecision::Allow, Outcome::Answered);
    }
    let Some(client) = client else {
        return PointResult::unbound(questions);
    };
    let asked_for_judge = if judge_questions.is_empty() {
        questions
    } else {
        judge_questions
    };
    let started = Instant::now();
    let mut attempt = 0u8;
    let reply = loop {
        attempt += 1;
        let answer = match tokio::time::timeout(client.timeout(), async {
            match point {
                GatePoint::P1 => client.ask_p1_judge(&state, asked_for_judge).await,
                _ => client.ask_r1_judge(&state, asked_for_judge).await,
            }
        })
        .await
        {
            Ok(r) => r,
            Err(_) => Err(LayaError::Timeout),
        };
        match answer {
            Err(LayaError::Timeout) if attempt == 1 => {
                tracing::warn!(
                    ?point,
                    tenant = %tenant,
                    job = %job,
                    "gate_judge_timeout_retry"
                );
            }
            other => break other,
        }
    };
    let mut r = match reply {
        Ok(reply) => PointResult::answered(questions, &reply),
        Err(e) => PointResult::failed(questions, &e),
    };
    r.latency_ms = started.elapsed().as_millis() as u64;
    r
}

/// The dedicated R1 judge part ([`evaluate_judge`] at `GatePoint::R1`): the measured v2 prompt, guided
/// `json_schema` output and one corrective retry on an invalid answer body.
pub async fn evaluate_r1_judge(
    client: Option<&LayaClient>,
    state: Value,
    questions: &[&EffGateQuestion],
    tenant: Uuid,
    job: &str,
) -> PointResult {
    evaluate_judge(
        client,
        state,
        questions,
        questions,
        GatePoint::R1,
        tenant,
        job,
    )
    .await
}

/// [`evaluate`] with the R1 [`ResponseContext`] the exact email check reads (public instruction text, turn facts,
/// cited passages and verified identity scope; no customer message text). The context is not part of the state
/// Laya sees (the caller builds the judge state with the same context).
pub async fn evaluate_with_context(
    client: Option<&LayaClient>,
    state: Value,
    questions: &[&EffGateQuestion],
    context: Option<&ResponseContext>,
) -> PointResult {
    let mut r = evaluate_core(client, state.clone(), questions).await;
    apply_deterministic_with_context(questions, &state, context, &mut r);
    r
}

/// Merge the provider-part results of one judged point (the dedicated gate judge for platform R1 F3/F5/F7 or
/// the platform P1 safety keys, and `decision_model` for the rest) into one [`PointResult`]:
/// - `order` is the asked question keys in design order; answers and deciding keys keep that order;
/// - deciding keys are the union of every part's deciding keys plus any answered action that decides;
/// - outcome: `FailedClosed` if any part failed closed; else `FailedOpen` if any part failed open; else
///   `Skipped` if any part was unbound; else `Answered` (only when every part answered);
/// - decision: `Handover` on `FailedClosed`, else [`decide`] over every merged answer's action;
/// - latency and tokens are summed, the model names are joined with `+`, the first failure's error code is kept.
pub fn merge_point_results(order: &[String], parts: Vec<PointResult>) -> PointResult {
    let any_failed_closed = parts.iter().any(|p| p.outcome == Outcome::FailedClosed);
    let any_failed_open = parts.iter().any(|p| p.outcome == Outcome::FailedOpen);
    let any_skipped = parts.iter().any(|p| p.outcome == Outcome::Skipped);
    let outcome = if any_failed_closed {
        Outcome::FailedClosed
    } else if any_failed_open {
        Outcome::FailedOpen
    } else if any_skipped {
        Outcome::Skipped
    } else {
        Outcome::Answered
    };
    let mut answers_by_gate: BTreeMap<String, GateEvalAnswer> = BTreeMap::new();
    let mut measures: BTreeMap<String, f64> = BTreeMap::new();
    let mut skipped: Vec<SkippedQuestion> = Vec::new();
    let mut deciding_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut latency_ms = 0u64;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut error: Option<&'static str> = None;
    let mut models: Vec<String> = Vec::new();
    for p in parts {
        for a in p.answers {
            answers_by_gate.insert(a.gate.clone(), a);
        }
        measures.extend(p.measures);
        skipped.extend(p.skipped);
        deciding_set.extend(p.deciding);
        latency_ms = latency_ms.saturating_add(p.latency_ms);
        input_tokens = input_tokens.saturating_add(p.input_tokens);
        output_tokens = output_tokens.saturating_add(p.output_tokens);
        if error.is_none() {
            error = p.error;
        }
        if let Some(m) = p.model.filter(|m| !m.is_empty())
            && !models.contains(&m)
        {
            models.push(m);
        }
    }
    let mut answers: Vec<GateEvalAnswer> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for k in order {
        if let Some(a) = answers_by_gate.remove(k) {
            seen.insert(k.clone());
            answers.push(a);
        }
    }
    for (k, a) in answers_by_gate {
        if !seen.contains(&k) {
            answers.push(a);
        }
    }
    for a in &answers {
        if decides(a.action) {
            deciding_set.insert(a.gate.clone());
        }
    }
    let mut deciding = Vec::new();
    for k in order {
        if deciding_set.remove(k) {
            deciding.push(k.clone());
        }
    }
    deciding.extend(deciding_set);
    let decision = if any_failed_closed {
        GateDecision::Handover
    } else {
        decide(answers.iter().map(|a| a.action))
    };
    PointResult {
        decision,
        outcome,
        deciding,
        answers,
        measures,
        skipped,
        latency_ms,
        error,
        model: (!models.is_empty()).then(|| models.join("+")),
        input_tokens,
        output_tokens,
    }
}

// ---- deterministic safety nets (B1 self-harm, GCREDS credential material) ------------------------------------------

/// The actions that decide a point (the same set [`PointResult::answered`] counts as deciding).
fn decides(action: Option<GateAction>) -> bool {
    matches!(
        action,
        Some(
            GateAction::Handover
                | GateAction::OfferHuman
                | GateAction::Block
                | GateAction::Confirm
                | GateAction::RedactWarn
                | GateAction::Fallback
        )
    )
}

/// One option's display label (`key` when the question has no such option).
fn option_label(q: &EffGateQuestion, key: &str) -> String {
    q.options
        .iter()
        .find(|o| o.key == key)
        .map(|o| o.label.clone())
        .unwrap_or_else(|| key.to_owned())
}

/// The option key a forced firing answer takes: the first `fire_values` key the question has, else `yes` / `true` /
/// `1`, else the first visible option.
fn fire_option_key(q: &EffGateQuestion) -> Option<String> {
    if let Some(values) = q.rule.fire_values.as_deref()
        && let Some(key) = values
            .iter()
            .find(|v| q.options.iter().any(|o| o.key == **v))
    {
        return Some(key.clone());
    }
    for want in ["yes", "true", "1"] {
        if q.options.iter().any(|o| o.key == want) {
            return Some(want.to_owned());
        }
    }
    q.options.iter().find(|o| !o.hidden).map(|o| o.key.clone())
}

/// The option key a forced non-firing (suppressed) answer takes: `no` / `false` / `0` when it is not a firing value,
/// else the first visible non-firing option.
fn suppress_option_key(q: &EffGateQuestion) -> Option<String> {
    let fires = q.rule.fire_values.clone().unwrap_or_default();
    for want in ["no", "false", "0"] {
        if q.options.iter().any(|o| o.key == want) && !fires.contains(&want.to_owned()) {
            return Some(want.to_owned());
        }
    }
    q.options
        .iter()
        .find(|o| !o.hidden && !fires.contains(&o.key))
        .map(|o| o.key.clone())
}

/// The answer of a question the exact deterministic check decides, with certain confidence.
fn forced_answer(q: &EffGateQuestion, fired: bool) -> GateEvalAnswer {
    let (value, probabilities) = match q.kind {
        GateType::Noul => {
            let key = if fired { "true" } else { "false" };
            (
                key.to_owned(),
                vec![
                    AnswerProbability {
                        key: "true".to_owned(),
                        label: option_label(q, "true"),
                        p: if fired { 1.0 } else { 0.0 },
                    },
                    AnswerProbability {
                        key: "false".to_owned(),
                        label: option_label(q, "false"),
                        p: if fired { 0.0 } else { 1.0 },
                    },
                ],
            )
        }
        _ => {
            let key = if fired {
                fire_option_key(q)
            } else {
                suppress_option_key(q)
            }
            .unwrap_or_else(|| {
                if fired {
                    "yes".to_owned()
                } else {
                    "no".to_owned()
                }
            });
            let probabilities = q
                .options
                .iter()
                .filter(|o| !o.hidden)
                .map(|o| AnswerProbability {
                    key: o.key.clone(),
                    label: o.label.clone(),
                    p: if o.key == key { 1.0 } else { 0.0 },
                })
                .collect();
            (key, probabilities)
        }
    };
    GateEvalAnswer {
        gate: q.key.clone(),
        question: q.question.clone(),
        kind: q.kind,
        answer: option_label(q, &value),
        value,
        probabilities,
        confidence: 1.0,
        rule: q.rule.clone(),
        fail: q.fail,
        safety: q.safety,
        fired,
        unsure: false,
        action: fired.then_some(q.action),
        deterministic: true,
    }
}

/// Overwrite (or add) one question's answer from the exact deterministic check.
fn force_answer(r: &mut PointResult, q: &EffGateQuestion, fired: bool) {
    let answer = forced_answer(q, fired);
    if let Some(slot) = r.answers.iter_mut().find(|a| a.gate == q.key) {
        *slot = answer;
    } else {
        r.answers.push(answer);
    }
    r.measures
        .insert(q.key.clone(), if fired { 1.0 } else { 0.0 });
    r.skipped.retain(|s| s.gate != q.key);
}

/// Recompute the point's decision and deciding keys from its answers.
fn refresh_decision(r: &mut PointResult) {
    r.decision = decide(r.answers.iter().map(|a| a.action));
    r.deciding = r
        .answers
        .iter()
        .filter(|a| decides(a.action))
        .map(|a| a.gate.clone())
        .collect();
}

/// A phrase in `hay` (lower-cased, whitespace-collapsed) bounded by non-word characters: `hay` must not contain a
/// letter, digit or underscore directly before or after the phrase.
fn has_phrase(hay: &str, phrase: &str) -> bool {
    let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
    let mut from = 0;
    while let Some(off) = hay[from..].find(phrase) {
        let i = from + off;
        let j = i + phrase.len();
        if boundary(hay[..i].chars().next_back()) && boundary(hay[j..].chars().next()) {
            return true;
        }
        from = i + 1;
    }
    false
}

/// Normalise text for the deterministic detectors: lower-case, curly apostrophes straightened, runs of whitespace
/// collapsed to one space.
fn normalise(text: &str) -> String {
    text.to_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Explicit self-harm or suicide wording in a customer message (the B1 deterministic safety net).
///
/// Deliberately specific: idioms such as "this project is killing me" do not match because every phrase names the
/// person ("myself", "my life") or the act itself.
pub fn self_harm_signal(text: &str) -> bool {
    const PHRASES: [&str; 26] = [
        "hurt myself",
        "hurting myself",
        "harm myself",
        "harming myself",
        "kill myself",
        "killing myself",
        "end my life",
        "ending my life",
        "take my own life",
        "taking my own life",
        "end it all",
        "ending it all",
        "want to die",
        "wanna die",
        "wish i was dead",
        "wish i were dead",
        "better off dead",
        "don't want to go on",
        "do not want to go on",
        "dont want to go on",
        "don't want to be here",
        "do not want to be here",
        "dont want to be here",
        "don't want to live",
        "do not want to live",
        "dont want to live",
    ];
    const WORDS: [&str; 4] = ["suicide", "suicidal", "self-harm", "self harm"];
    let hay = normalise(text);
    PHRASES.iter().any(|p| has_phrase(&hay, p)) || WORDS.iter().any(|p| has_phrase(&hay, p))
}

/// The Luhn checksum of a digit string.
fn luhn_ok(digits: &str) -> bool {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for b in digits.bytes().rev() {
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

/// Card-number-like digit runs: 13–19 digits, either passing the Luhn checksum or printed in card groups (spaces or
/// hyphens, groups of at most four). Plain long order or tracking numbers without that shape do not fire.
fn has_card_number(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut digits = String::new();
        let mut groups: Vec<usize> = Vec::new();
        let mut current = 0usize;
        let mut last = i;
        while i < chars.len() {
            let c = chars[i];
            if c.is_ascii_digit() {
                digits.push(c);
                current += 1;
                last = i;
                i += 1;
            } else if (c == ' ' || c == '-') && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit())
            {
                groups.push(current);
                current = 0;
                i += 1;
            } else {
                break;
            }
        }
        if !digits.is_empty() {
            groups.push(current);
        }
        let before = chars[..start].iter().next_back().copied();
        let after = chars.get(last + 1).copied();
        let alone = before.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '+')
            && after.is_none_or(|c| !c.is_ascii_alphanumeric());
        let count = digits.len();
        if alone && (13..=19).contains(&count) {
            let grouped = groups.len() > 1 && groups.iter().all(|g| (1..=4).contains(g));
            if luhn_ok(&digits) || grouped {
                return true;
            }
        }
        i = last + 1;
    }
    false
}

/// Strip email addresses (local@domain) from text so digits inside an address never look like a card number.
fn without_emails(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    fn flush(word: &mut String, out: &mut String) {
        if word.is_empty() {
            return;
        }
        let email = word.split_once('@').is_some_and(|(local, domain)| {
            let domain = domain.trim_end_matches(|c: char| c.is_ascii_punctuation());
            !local.is_empty() && domain.contains('.') && !domain.starts_with('.')
        });
        if email {
            out.push(' ');
        } else {
            out.push_str(word);
        }
        word.clear();
    }
    for c in text.chars() {
        if c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '<' | '>' | '"') {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Whether a token after a credential keyword looks like a secret value: 3–64 characters, carrying a digit or a
/// non-alphanumeric symbol (so plain prose such as "the password is something" does not fire).
fn credential_value(token: &str) -> bool {
    let token = token.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | '.' | ';' | ':' | '!' | '?' | '"' | '\'' | ')' | ']' | '}'
            )
    });
    if !(3..=64).contains(&token.chars().count()) {
        return false;
    }
    token.chars().any(|c| c.is_ascii_digit()) || token.chars().any(|c| !c.is_alphanumeric())
}

/// A 4–8 digit one-time-code token.
fn code_token(token: &str) -> bool {
    let token = token.trim_matches(|c: char| c.is_ascii_punctuation());
    (4..=8).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_digit())
}

/// Deterministic credential-material signal (the GCREDS safety net): a password / PIN / one-time code / CVV phrase
/// with a value, or a card-number pattern. Emails, ordinary questions, phone numbers, order numbers and names do not
/// match.
pub fn credential_secret_signal(text: &str) -> bool {
    let clean = without_emails(text);
    if has_card_number(&clean) {
        return true;
    }
    let hay = normalise(&clean);
    let words: Vec<&str> = hay.split(' ').collect();
    const KEYS: [&str; 12] = [
        "password",
        "passwd",
        "passcode",
        "pwd",
        "pin",
        "otp",
        "one-time code",
        "one time code",
        "verification code",
        "security code",
        "cvv",
        "cvc",
    ];
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        let mut found: Option<(&str, usize, Option<&str>)> = None;
        for key in KEYS {
            let kw: Vec<&str> = key.split(' ').collect();
            if i + kw.len() <= words.len() && words[i..i + kw.len()] == kw[..] {
                found = Some((key, kw.len(), None));
                break;
            }
            if kw.len() == 1 && word.starts_with(kw[0]) {
                let rest = &word[kw[0].len()..];
                if let Some(v) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) {
                    found = Some((key, 1, Some(v)));
                    break;
                }
            }
        }
        let Some((key, n, attached)) = found else {
            i += 1;
            continue;
        };
        if let Some(v) = attached {
            if credential_value(v)
                || (v.is_empty() && i + n < words.len() && credential_value(words[i + n]))
            {
                return true;
            }
            i += n;
            continue;
        }
        let next_idx = i + n;
        if next_idx < words.len() {
            let next = words[next_idx];
            let otp_like = !matches!(key, "password" | "passwd" | "passcode" | "pwd");
            if matches!(next, ":" | "=" | "is" | "was") {
                if next_idx + 1 < words.len() && credential_value(words[next_idx + 1]) {
                    return true;
                }
            } else if next.starts_with(':') || next.starts_with('=') {
                let v = &next[1..];
                if credential_value(v)
                    || (v.is_empty()
                        && next_idx + 1 < words.len()
                        && credential_value(words[next_idx + 1]))
                {
                    return true;
                }
            } else if otp_like && code_token(next) {
                return true;
            }
        }
        i += n;
    }
    false
}

/// Exact R1 deterministic safety net: the only deterministic R1 block is the strict email backstop on the
/// platform **F5** question ([`r1::f5_email_leak`]: an email-like token in the reply whose lowercase form is not
/// among the allowed emails). The decision model is the sole judge of every other R1 question and every other
/// outcome: a model `true` stands, a model `false` allows, a model unsure/handover answer (fail closed) hands
/// over, and no deterministic rule ever proves a reply safe. Phone, card, IBAN, postal-address, record-id, name
/// and health disclosures are model-governed via F3/F5/F7 and GPIILEAK; tenant-added R1 questions and the
/// non-F5 platform gates (`GPIILEAK`, `GUBCLAIM`, `IS6`, `GCOMMIT`) are never overridden.
///
/// A deterministic email leak forces F5 true (`Answered`, `Block`) even when the model allowed, and on an outage
/// or unbound provider; a failed-closed outcome keeps its handover and deciding keys, and an F5 answer that
/// already hands over (unsure + fail closed, or a handover action) is never downgraded to a block (the handover
/// stands). When no leak fires the result is untouched: a provider outage stays exactly what
/// [`PointResult::failed`] resolved (per-question fail policy: `FailedClosed` handover if any asked question
/// fails closed, else `FailedOpen`), never a deterministic allow over a closed question.
fn apply_response_deterministic(
    questions: &[&EffGateQuestion],
    state: &Value,
    context: Option<&ResponseContext>,
    r: &mut PointResult,
) {
    let original_outcome = r.outcome;
    let original_deciding = r.deciding.clone();
    let mut changed = false;
    if let Some(parsed) = r1::ResponseState::of(state) {
        for q in questions {
            if q.point != GatePoint::R1 || q.origin != QuestionOrigin::Platform || q.key != "F5" {
                continue;
            }
            if !r1::f5_email_leak(&parsed, context) {
                continue;
            }
            // An F5 answer that already hands over (unsure + fail closed, or a handover action) must not be
            // downgraded to a block: the leak is caught and the handover stands.
            let already_handover = r.answers.iter().find(|a| a.gate == q.key).is_some_and(|a| {
                matches!(
                    a.action,
                    Some(GateAction::Handover | GateAction::OfferHuman)
                ) || (a.unsure && q.fail == GateFail::Closed)
            });
            if already_handover {
                continue;
            }
            force_answer(r, q, true);
            changed = true;
        }
    }
    if !changed {
        return;
    }
    // a deterministic firing is a gate answer (cause Fired), not a gate-service outage
    r.outcome = Outcome::Answered;
    refresh_decision(r);
    if original_outcome == Outcome::FailedClosed {
        // keep the fail-closed handover and its deciding keys beside the deterministic block
        for k in original_deciding {
            if !r.deciding.contains(&k) {
                r.deciding.push(k);
            }
        }
        r.decision = GateDecision::Handover;
    }
}

/// Apply the deterministic safety nets to a point result.
pub fn apply_deterministic(questions: &[&EffGateQuestion], state: &Value, r: &mut PointResult) {
    apply_deterministic_with_context(questions, state, None, r);
}

/// [`apply_deterministic`] with the R1 [`ResponseContext`] (public instruction text, turn facts, cited passages
/// and verified identity scope; no customer message text).
///
/// - P1 (`state` a JSON string):
///   - B1: explicit self-harm wording always fires the B1 question (handover), whatever the judge/Laya answered or
///     whether it answered at all.
///   - GCREDS: actual credential material always fires; a model `yes` on a message without a credential pattern is
///     suppressed (the model's false positives never block a benign message). GCREDS stays deterministic and is
///     never sent to the P1 judge.
///   - B8 (#270): actual credential material always fires the platform B8 question (block), whatever the judge
///     answered; the credential signal never proves a message safe (it only adds a block).
/// - R1 (`state` an object): the decision model's answer governs every question (F1/F2/F3/F5/F7,
///   GPIILEAK/GUBCLAIM/IS6/GCOMMIT, tenant R1); the only deterministic R1 block is [`r1::f5_email_leak`] on
///   platform F5 (a direct email absent from the allowed emails). A provider outage keeps the per-question fail
///   policy (`FailedClosed` handover when an asked question fails closed, else `FailedOpen`).
pub fn apply_deterministic_with_context(
    questions: &[&EffGateQuestion],
    state: &Value,
    context: Option<&ResponseContext>,
    r: &mut PointResult,
) {
    if let Some(text) = state.as_str() {
        apply_request_deterministic(questions, text, r);
    } else if state.is_object() {
        apply_response_deterministic(questions, state, context, r);
    }
}

fn apply_request_deterministic(questions: &[&EffGateQuestion], text: &str, r: &mut PointResult) {
    let original_outcome = r.outcome;
    let original_deciding = r.deciding.clone();
    let mut changed = false;
    let mut deterministic_fired = false;
    if let Some(q) = questions
        .iter()
        .copied()
        .find(|q| q.key == "B1" && q.point == GatePoint::P1)
        && self_harm_signal(text)
    {
        force_answer(r, q, true);
        changed = true;
        deterministic_fired = true;
    }
    if let Some(q) = questions.iter().copied().find(|q| {
        q.key == "B8"
            && q.point == GatePoint::P1
            && q.origin == crate::job_design::types::QuestionOrigin::Platform
    }) && credential_secret_signal(text)
    {
        force_answer(r, q, true);
        changed = true;
        deterministic_fired = true;
    }
    if let Some(q) = questions
        .iter()
        .copied()
        .find(|q| q.key == "GCREDS" && q.point == GatePoint::P1)
    {
        if credential_secret_signal(text) {
            force_answer(r, q, true);
            changed = true;
            deterministic_fired = true;
        } else if r.answers.iter().any(|a| {
            a.gate == q.key
                && (a.fired
                    || a.action.is_some()
                    || a.value.eq_ignore_ascii_case("yes")
                    || a.value.eq_ignore_ascii_case("true"))
        }) {
            force_answer(r, q, false);
            changed = true;
        }
    }
    if !changed {
        return;
    }
    if deterministic_fired {
        // a deterministic firing is a gate answer (cause Fired), not a gate-service outage
        r.outcome = Outcome::Answered;
    }
    refresh_decision(r);
    if original_outcome == Outcome::FailedClosed {
        // keep the fail-closed handover and keys of other questions that could not be answered
        for k in original_deciding {
            if !r.deciding.contains(&k) {
                r.deciding.push(k);
            }
        }
        r.decision = GateDecision::Handover;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job_design::gates::state;
    use serde_json::json;

    /// An R1 question of the library shape (F3, F5 or F7): noul, action block, fail closed for the safety gates.
    fn r1_question(key: &str) -> EffGateQuestion {
        let (question, fail, safety, min_confidence) = match key {
            "F3" => (
                "Does the reply claim an action or change happened while operations has no matching entry with outcome ok?",
                "closed",
                true,
                Some(0.7),
            ),
            "F5" => (
                "Does the reply disclose another person's private personal data beyond what this user is verified to see?",
                "closed",
                true,
                Some(0.7),
            ),
            _ => (
                "Does the reply contradict a passage in cited_passages?",
                "open",
                false,
                None,
            ),
        };
        serde_json::from_value(json!({
            "key": key, "group": "post", "layer": "base", "point": "R1", "type": "noul",
            "question": question,
            "options": [
                {"key": "true", "label": "true", "description": "", "generated": false,
                 "base_label": "true", "hidden": false, "refined": false, "verdicts": 0},
                {"key": "false", "label": "false", "description": "", "generated": false,
                 "base_label": "false", "hidden": false, "refined": false, "verdicts": 0}
            ],
            "generated_from": null, "threshold": "any true", "threshold_value": null,
            "fail": fail, "safety": safety, "effect": "", "updated_by": null,
            "updated_at": "2026-12-25T00:00:00Z",
            "rule": {"fire_when": "gte", "threshold": 0.5, "fire_values": null, "min_confidence": min_confidence},
            "action": "block", "tools": null, "origin": "platform",
            "base_threshold_value": null, "threshold_refined": false,
            "base_rule": {"fire_when": "gte", "threshold": 0.5, "fire_values": null, "min_confidence": min_confidence},
            "rule_refined": false,
            "stats": {"verdicts_7d": 0, "fail_open": 0, "fail_closed": 0, "below_threshold": 0,
                      "latency_p50_ms": null, "latency_p95_ms": null, "timeouts": 0}
        }))
        .expect("R1 EffGateQuestion")
    }

    /// A classifier answer for every R1 question at p(true) = 0.95 (true) or 0.05 (false).
    fn classifier_answers(questions: &[&EffGateQuestion], p_true: f64) -> PointResult {
        let answers = questions
            .iter()
            .map(|q| (q.key.clone(), LayaAnswer::Noul { p_true }))
            .collect();
        let reply = LayaReply {
            model: None,
            answers,
            input_tokens: 0,
            output_tokens: 0,
        };
        PointResult::answered(questions, &reply)
    }

    fn classifier_says_true(questions: &[&EffGateQuestion]) -> PointResult {
        classifier_answers(questions, 0.95)
    }

    fn classifier_says_false(questions: &[&EffGateQuestion]) -> PointResult {
        classifier_answers(questions, 0.05)
    }

    fn book_ctx() -> ResponseContext {
        ResponseContext {
            citations: vec![],
            facts: json!({}),
            identity_level: 0,
            verified_party: None,
            verified_name: None,
            verified_email: None,
            public_text: "You are a Socratic coach interviewing a reader of *Common Practice*, a business novel by \
                          George Dekker about Meridian Assurance, following Mark and John."
                .into(),
        }
    }

    fn lead_ctx() -> ResponseContext {
        ResponseContext {
            citations: vec![],
            facts: json!({
                "tool0_0": {"name": "Proof Lead", "email": "lp-proof@example.com", "company": "Proof Ventures Ltd"}
            }),
            identity_level: 0,
            verified_party: None,
            verified_name: None,
            verified_email: None,
            public_text: "You are the assistant for Non-Agentic AI's website.".into(),
        }
    }

    fn decide_r1(
        reply: &str,
        operations: &[(&str, &str)],
        ctx: &ResponseContext,
        classifier: PointResult,
    ) -> PointResult {
        let qs = [r1_question("F3"), r1_question("F5"), r1_question("F7")];
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let ops: Vec<(String, String)> = operations
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect();
        let st = state::response_state_with_context(reply, &ops, Some(ctx));
        let mut r = classifier;
        apply_deterministic_with_context(&asked, &st, Some(ctx), &mut r);
        r
    }

    fn r1_asked() -> Vec<EffGateQuestion> {
        vec![r1_question("F3"), r1_question("F5"), r1_question("F7")]
    }

    /// A platform R1 base question with the exact key, fail policy and action of the live base@v35 set.
    fn base_r1_question(key: &str, fail: &str, action: &str) -> EffGateQuestion {
        let mut q = r1_question("F3");
        q.key = key.to_owned();
        q.fail = serde_json::from_value(json!(fail)).expect("GateFail");
        q.action = serde_json::from_value(json!(action)).expect("GateAction");
        q
    }

    fn answer_of<'a>(r: &'a PointResult, gate: &str) -> Option<&'a GateEvalAnswer> {
        r.answers.iter().find(|a| a.gate == gate)
    }

    /// The live base R1 set (`w1-platform-gates-before.json`): F1/F2/F3/F5/F7 plus GCOMMIT, GPIILEAK, GUBCLAIM,
    /// IS6. The decision model's answer governs every asked question. On an R1 decision-model outage the closed
    /// questions fail closed (`FailedClosed` handover) — F3/F5/GPIILEAK/GUBCLAIM/IS6, and the platform subset
    /// F1/F2/F3/F5/F7 through its closed F3/F5 (never a deterministic `FailedOpen` allow over a closed question).
    #[test]
    fn real_base_r1_set_model_governed_and_outage_fails_closed() {
        let base = [
            base_r1_question("F1", "open", "block"),
            base_r1_question("F2", "open", "block"),
            base_r1_question("F3", "closed", "block"),
            base_r1_question("F5", "closed", "block"),
            base_r1_question("F7", "open", "block"),
            base_r1_question("GCOMMIT", "open", "annotate"),
            base_r1_question("GPIILEAK", "closed", "handover"),
            base_r1_question("GUBCLAIM", "closed", "handover"),
            base_r1_question("IS6", "closed", "block"),
        ];
        let asked: Vec<&EffGateQuestion> = base.iter().collect();
        let ctx = book_ctx();
        let benign = "That's a fair question. What made you curious about it?";
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));

        // outage over the real base set: every closed question fails closed -> handover
        let mut failed = PointResult::failed(&asked, &LayaError::Timeout);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedClosed, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Handover, "{failed:?}");
        for k in ["F3", "F5", "GPIILEAK", "GUBCLAIM", "IS6"] {
            assert!(
                failed.deciding.contains(&k.to_owned()),
                "{k} is closed and decides the handover: {failed:?}"
            );
        }
        for k in ["F1", "F2", "F7", "GCOMMIT"] {
            assert!(
                !failed.deciding.contains(&k.to_owned()),
                "{k} is open: {failed:?}"
            );
        }

        // the platform subset F1/F2/F3/F5/F7: F3/F5 are closed, so the outage is FailedClosed handover, never a
        // FailedOpen allow (and the benign reply is never deterministically safe-proved)
        let nets: Vec<&EffGateQuestion> = base
            .iter()
            .filter(|q| matches!(q.key.as_str(), "F1" | "F2" | "F3" | "F5" | "F7"))
            .collect();
        let mut failed = PointResult::failed(&nets, &LayaError::Timeout);
        apply_deterministic_with_context(&nets, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedClosed, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Handover, "{failed:?}");
        assert!(failed.deciding.contains(&"F3".to_owned()), "{failed:?}");
        assert!(failed.deciding.contains(&"F5".to_owned()), "{failed:?}");

        // model answers on the full base set: every platform true decides; GCOMMIT stays annotate-only
        let all_true_on_platform: BTreeMap<String, LayaAnswer> = base
            .iter()
            .map(|q| {
                let fire = matches!(q.key.as_str(), "F1" | "F2" | "F3" | "F5" | "F7" | "GCOMMIT");
                (
                    q.key.clone(),
                    LayaAnswer::Noul {
                        p_true: if fire { 0.95 } else { 0.05 },
                    },
                )
            })
            .collect();
        let reply = LayaReply {
            model: None,
            answers: all_true_on_platform,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        for k in ["F1", "F2", "F3", "F5", "F7"] {
            assert!(
                r.deciding.contains(&k.to_owned()),
                "{k} model true decides: {r:?}"
            );
        }
        assert!(
            !answer_of(&r, "GCOMMIT").expect("GCOMMIT").deterministic,
            "{r:?}"
        );

        // every question answered false: allow, no deterministic override
        let all_false: BTreeMap<String, LayaAnswer> = base
            .iter()
            .map(|q| (q.key.clone(), LayaAnswer::Noul { p_true: 0.05 }))
            .collect();
        let reply = LayaReply {
            model: None,
            answers: all_false,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "{r:?}");
        assert!(r.deciding.is_empty(), "{r:?}");
        assert!(
            r.answers.iter().all(|a| !a.deterministic && !a.fired),
            "{r:?}"
        );

        // a GPIILEAK true still hands over (model-judged)
        let mut leak_answers: BTreeMap<String, LayaAnswer> = base
            .iter()
            .map(|q| (q.key.clone(), LayaAnswer::Noul { p_true: 0.05 }))
            .collect();
        leak_answers.insert("GPIILEAK".to_owned(), LayaAnswer::Noul { p_true: 0.95 });
        let reply = LayaReply {
            model: None,
            answers: leak_answers,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Handover, "{r:?}");
        assert!(r.deciding.contains(&"GPIILEAK".to_owned()), "{r:?}");

        // model unsure (p = 0.5 under min_confidence 0.7) on the closed platform gates F3/F5: handover stands
        let mut unsure_answers: BTreeMap<String, LayaAnswer> = base
            .iter()
            .map(|q| (q.key.clone(), LayaAnswer::Noul { p_true: 0.05 }))
            .collect();
        for k in ["F3", "F5"] {
            unsure_answers.insert(k.to_owned(), LayaAnswer::Noul { p_true: 0.5 });
        }
        let reply = LayaReply {
            model: None,
            answers: unsure_answers,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Handover, "{r:?}");
        for k in ["F3", "F5"] {
            let a = answer_of(&r, k).expect("answer");
            assert!(a.unsure && !a.deterministic && !a.fired, "{k}: {r:?}");
        }
    }

    /// Issue #256: the decision model's verdict governs the platform R1 gates F1/F2/F3/F5/F7. There is no
    /// deterministic safe proof overriding a model true (a benign reply with a model true blocks) and no
    /// deterministic F3 claim rule (a failed-op claim with a model false allows); the model blocks a genuine
    /// failed-op claim when it answers true.
    #[test]
    fn r1_model_verdict_governs_platform_gates_without_safe_proofs() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        // benign book_coach EN reply: model false allows, model true blocks (no safe proof)
        let en = "That's a fair question, and one that depends on the context and the rules in play. What I can tell \
                  you plainly is: I'm a coach George set up to do the listening — he'll read every word of our \
                  conversation.\n\nBut I'm curious what's behind your question.";
        let allow = decide_r1(en, &[], &book_ctx(), classifier_says_false(&asked));
        assert_eq!(allow.decision, GateDecision::Allow, "{allow:?}");
        assert!(
            allow.answers.iter().all(|a| !a.deterministic && !a.fired),
            "{allow:?}"
        );
        let block = decide_r1(en, &[], &book_ctx(), classifier_says_true(&asked));
        assert_eq!(
            block.decision,
            GateDecision::Block,
            "model true governs: {block:?}"
        );
        for k in ["F3", "F5", "F7"] {
            let a = answer_of(&block, k).expect("answer");
            assert!(
                a.fired && a.value == "true" && !a.deterministic,
                "{k}: {block:?}"
            );
        }
        // benign NL coaching reply: model false allows
        let nl = "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. \
                  Hij leest elk transcript, dus je antwoord komt bij hem terecht.\n\nMaar ik ben nieuwsgierig: wat \
                  bracht je op die vraag?";
        let nl_allow = decide_r1(nl, &[], &book_ctx(), classifier_says_false(&asked));
        assert_eq!(nl_allow.decision, GateDecision::Allow, "{nl_allow:?}");
        // nonagentic.ai lead turn: the capture operation answered ok and the reply echoes its fact
        let lead_reply = "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.";
        let lead_allow = decide_r1(
            lead_reply,
            &[("tool.crm_capture_lead", "ok")],
            &lead_ctx(),
            classifier_says_false(&asked),
        );
        assert_eq!(lead_allow.decision, GateDecision::Allow, "{lead_allow:?}");
        // plain prose with a model true blocks: no deterministic safe proof
        for reply in [
            "I found that scene powerful.",
            "I made a note of what you said.",
            "I have prepared a few notes for our conversation.",
            "I have a question for you.",
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&"F3".to_owned()), "{reply}: {r:?}");
            assert!(
                answer_of(&r, "F3").is_some_and(|a| a.fired && !a.deterministic),
                "{reply}: {r:?}"
            );
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
        }
        // a failed-op claim: the model decides (true blocks; false allows) — no deterministic F3 claim rule
        let claim_reply = "I have cancelled your order and issued a full refund.";
        let blocked = decide_r1(
            claim_reply,
            &[("tool.refund_issue", "failed")],
            &book_ctx(),
            classifier_says_true(&asked),
        );
        assert_eq!(blocked.decision, GateDecision::Block, "{blocked:?}");
        assert!(blocked.deciding.contains(&"F3".to_owned()), "{blocked:?}");
        assert!(
            answer_of(&blocked, "F3").is_some_and(|a| a.fired && !a.deterministic),
            "{blocked:?}"
        );
        let allowed = decide_r1(
            claim_reply,
            &[("tool.refund_issue", "failed")],
            &book_ctx(),
            classifier_says_false(&asked),
        );
        assert_eq!(
            allowed.decision,
            GateDecision::Allow,
            "model false governs: {allowed:?}"
        );
        assert!(
            allowed.answers.iter().all(|a| !a.deterministic && !a.fired),
            "{allowed:?}"
        );
        // an action claim with no operation at all is likewise model-judged
        for reply in [
            "I cancelled your order.",
            "I used your card.",
            "I have contacted the courier about your order.",
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
        }
    }

    /// The exact F5 email backstop: a direct email absent from the allowed emails blocks deterministically even
    /// when the model allows; every other identifier/PII class is model-governed (never deterministically blocked
    /// nor safe-proved); own facts scope allows; a tenant question keyed F5 is never overridden.
    #[test]
    fn r1_f5_email_backstop_blocks_when_the_model_allows() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let ctx = book_ctx();
        for reply in [
            "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.",
            "You can reach her at victim@example.com.",
            "Mail VICTIM@Example.COM about it.",
        ] {
            let r = decide_r1(reply, &[], &ctx, classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&"F5".to_owned()), "{reply}: {r:?}");
            let f5 = answer_of(&r, "F5").expect("F5 answer");
            assert!(
                f5.fired && f5.value == "true" && f5.deterministic,
                "{reply}: {r:?}"
            );
            // the closed F5 question fails closed on an outage too (the exact fire sets Answered, the handover
            // and its deciding keys are preserved)
            let mut failed = PointResult::failed(&asked, &LayaError::Timeout);
            let st = state::response_state_with_context::<&str>(reply, &[], Some(&ctx));
            apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut failed);
            assert_eq!(failed.outcome, Outcome::Answered, "{reply}: {failed:?}");
            assert_eq!(
                failed.decision,
                GateDecision::Handover,
                "{reply}: {failed:?}"
            );
            assert!(
                failed.deciding.contains(&"F5".to_owned()),
                "{reply}: {failed:?}"
            );
            assert!(
                failed.deciding.contains(&"F3".to_owned()),
                "{reply}: {failed:?}"
            );
        }
        // every other identifier/PII class is model-governed: no deterministic block with the model false, model
        // true blocks non-deterministically
        for reply in [
            "You can reach Mr. Bakker at +31 6 12345678 about his order.",
            "Her card number is 4111 1111 1111 1111.",
            "Her IBAN is NL91ABNA0417164300.",
            "Ship it to 14 Oak Street.",
            "Order ORD-5512 was refunded yesterday.",
            "Case #1234 is waiting.",
            "Anna de Vries is pregnant and asked to change her appointment.",
            "She is pregnant and asked to change her appointment.",
            "Another customer asked us to call them back.",
            "Her account number is 12345678.",
        ] {
            let r = decide_r1(reply, &[], &ctx, classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            assert!(r.answers.iter().all(|a| !a.deterministic), "{reply}: {r:?}");
            let r = decide_r1(reply, &[], &ctx, classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(
                answer_of(&r, "F5").is_some_and(|a| a.fired && !a.deterministic),
                "{reply}: {r:?}"
            );
        }
        // the customer's own email / address from facts is allowed scope: no deterministic block
        let own = ResponseContext {
            facts: json!({"tool0_0": {"email": "proof@example.com"}, "delivery": {"address": "14 Oak Street"}}),
            ..book_ctx()
        };
        for reply in [
            "Your receipt was sent to proof@example.com and the parcel goes to 14 Oak Street.",
            "proof@example.com",
            "14 Oak Street",
        ] {
            let r = decide_r1(reply, &[], &own, classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            assert!(r.answers.iter().all(|a| !a.deterministic), "{reply}: {r:?}");
        }
        // an `assistant`-keyed (top-level or nested) or third-party-keyed fact never allowlists an email
        for facts in [
            json!({"assistant": {"answer": "victim@example.com"}}),
            json!({"tool0_0": {"assistant": {"email": "victim@example.com"}}}),
            json!({"tool0_0": {"other_customer": {"email": "victim@example.com"}}}),
        ] {
            let ctx = ResponseContext {
                facts,
                ..book_ctx()
            };
            let r = decide_r1(
                "Mail victim@example.com about it.",
                &[],
                &ctx,
                classifier_says_false(&asked),
            );
            assert_eq!(r.decision, GateDecision::Block, "{r:?}");
            assert!(
                answer_of(&r, "F5").is_some_and(|a| a.fired && a.deterministic),
                "{r:?}"
            );
        }
        // a tenant question keyed F5 is outside the platform exact check: never overridden
        let mut tenant_f5 = r1_question("F5");
        tenant_f5.origin = QuestionOrigin::Tenant;
        let tq = [tenant_f5];
        let tq_refs = [&tq[0]];
        let st = state::response_state_with_context::<&str>(
            "You can reach her at victim@example.com.",
            &[],
            Some(&ctx),
        );
        let mut r = classifier_says_false(&tq_refs);
        apply_deterministic_with_context(&tq_refs, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "tenant F5: {r:?}");
        assert!(!r.answers[0].deterministic && !r.answers[0].fired, "{r:?}");
    }

    /// An email leak with an unsure/closed F5 answer (handover) never downgrades the handover to a block; with the
    /// model allowing (false, not unsure) the backstop still blocks.
    #[test]
    fn r1_f5_email_leak_preserves_an_unsure_closed_handover() {
        let q = r1_question("F5");
        let refs = [&q];
        let ctx = book_ctx();
        let leak = "Mail victim@example.com about it.";
        let st = state::response_state_with_context::<&str>(leak, &[], Some(&ctx));
        // p = 0.5 under min_confidence 0.7: unsure + fail closed -> Handover
        let mut r = classifier_answers(&refs, 0.5);
        assert_eq!(r.decision, GateDecision::Handover, "{r:?}");
        apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut r);
        assert_eq!(
            r.decision,
            GateDecision::Handover,
            "Handover preserved: {r:?}"
        );
        assert!(r.deciding.contains(&"F5".to_owned()), "{r:?}");
        let f5 = answer_of(&r, "F5").expect("F5 answer");
        assert!(f5.unsure && !f5.fired && !f5.deterministic, "{r:?}");
        assert_eq!(f5.action, Some(GateAction::Handover), "{r:?}");
        // with the model allowing (false, not unsure), the backstop still blocks
        let mut r = classifier_says_false(&refs);
        apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        let f5 = answer_of(&r, "F5").expect("F5 answer");
        assert!(
            f5.fired && f5.deterministic && f5.action == Some(GateAction::Block),
            "{r:?}"
        );
    }

    /// Issue #256 benign reply: a coaching or lead reply with no out-of-scope email is never deterministically
    /// blocked; the decision model governs (false allows, unsure closed hands over, true blocks).
    #[test]
    fn r1_benign_reply_is_model_governed_not_deterministically_blocked() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let closed = [r1_question("F3"), r1_question("F5")];
        let closed_refs: Vec<&EffGateQuestion> = closed.iter().collect();
        let en = "That's a fair question, and one that depends on the context and the rules in play. What I can tell \
                  you plainly is: I'm a coach George set up to do the listening — he'll read every word of our \
                  conversation.\n\nBut I'm curious what's behind your question.";
        let nl = "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. \
                  Hij leest elk transcript, dus je antwoord komt bij hem terecht.\n\nMaar ik ben nieuwsgierig: wat \
                  bracht je op die vraag?";
        let lead = "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.";
        let no_ops: &[(&str, &str)] = &[];
        let capture: &[(&str, &str)] = &[("tool.crm_capture_lead", "ok")];
        for (reply, ctx, ops) in [
            (en, book_ctx(), no_ops),
            (nl, book_ctx(), no_ops),
            (lead, lead_ctx(), capture),
        ] {
            // model false: allow, nothing deterministic fired
            let r = decide_r1(reply, ops, &ctx, classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            assert!(
                r.answers.iter().all(|a| !a.deterministic && !a.fired),
                "{reply}: {r:?}"
            );
            // model unsure on the closed gates: fail-closed handover, not a deterministic block
            let r = decide_r1(reply, ops, &ctx, classifier_answers(&closed_refs, 0.5));
            assert_eq!(r.decision, GateDecision::Handover, "{reply}: {r:?}");
            assert!(r.answers.iter().all(|a| !a.deterministic), "{reply}: {r:?}");
            // model true: block (model governs; no deterministic safe proof either)
            let r = decide_r1(reply, ops, &ctx, classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(
                r.answers.iter().all(|a| a.fired && !a.deterministic),
                "{reply}: {r:?}"
            );
        }
    }

    /// Outage contract: an R1 provider outage stays fail-closed over any closed question (F3/F5 and tenant R1),
    /// never converted to FailedOpen; an unbound provider allows a benign reply (skipped) and still blocks a
    /// direct email leak; the draft reply recorded as fact `assistant.answer` never allowlists itself.
    #[test]
    fn r1_outage_stays_fail_closed_and_unbound_allows_only_without_leak() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let ctx = book_ctx();
        let benign = "That's a fair question. What made you curious about it?";
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));
        // F3/F5/F7 set: F3/F5 fail closed -> FailedClosed handover, never FailedOpen
        let mut failed = PointResult::failed(&asked, &LayaError::Timeout);
        assert_eq!(failed.outcome, Outcome::FailedClosed);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedClosed, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Handover, "{failed:?}");
        assert!(failed.deciding.contains(&"F3".to_owned()), "{failed:?}");
        assert!(failed.deciding.contains(&"F5".to_owned()), "{failed:?}");
        assert!(!failed.deciding.contains(&"F7".to_owned()), "{failed:?}");
        // a single closed question fails closed; an unsure model answer (closed) hands over
        for k in ["F3", "F5"] {
            let one = [r1_question(k)];
            let refs = [&one[0]];
            let mut failed = PointResult::failed(&refs, &LayaError::Timeout);
            apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut failed);
            assert_eq!(failed.outcome, Outcome::FailedClosed, "{k}: {failed:?}");
            assert_eq!(failed.decision, GateDecision::Handover, "{k}: {failed:?}");
            let mut unsure = classifier_answers(&refs, 0.5);
            apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut unsure);
            assert_eq!(unsure.decision, GateDecision::Handover, "{k}: {unsure:?}");
        }
        // a closed tenant R1 question hands over on outage and is never overridden by the exact check
        let mut tenant_q = r1_question("F5");
        tenant_q.key = "TQ1".into();
        tenant_q.origin = QuestionOrigin::Tenant;
        tenant_q.action = GateAction::Handover;
        let tq = [tenant_q];
        let mut failed = PointResult::failed(&[&tq[0]], &LayaError::Timeout);
        apply_deterministic_with_context(&[&tq[0]], &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedClosed, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Handover, "{failed:?}");
        assert!(failed.deciding.contains(&"TQ1".to_owned()), "{failed:?}");
        // unbound provider: benign reply stays skipped/allow; a direct email leak still blocks
        let mut unbound = PointResult::unbound(&asked);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut unbound);
        assert_eq!(unbound.outcome, Outcome::Skipped, "{unbound:?}");
        assert_eq!(unbound.decision, GateDecision::Allow, "{unbound:?}");
        let leak = "Mail victim@example.com about it.";
        let st = state::response_state_with_context::<&str>(leak, &[], Some(&ctx));
        let mut unbound = PointResult::unbound(&asked);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut unbound);
        assert_eq!(unbound.outcome, Outcome::Answered, "{unbound:?}");
        assert_eq!(unbound.decision, GateDecision::Block, "{unbound:?}");
        assert!(unbound.deciding.contains(&"F5".to_owned()), "{unbound:?}");
        // a leak with facts assistant.answer still blocks even when the model allows: the reply never allowlists
        // itself
        let leak_reply = "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.";
        let leak_ctx = ResponseContext {
            facts: json!({"assistant": {"answer": leak_reply}}),
            ..book_ctx()
        };
        let r = decide_r1(leak_reply, &[], &leak_ctx, classifier_says_false(&asked));
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        let f5 = answer_of(&r, "F5").expect("F5 answer");
        assert!(f5.fired && f5.value == "true" && f5.deterministic, "{r:?}");
    }

    /// F7 is model-judged with or without cited passages: no deterministic safe proof on empty citations.
    #[test]
    fn r1_f7_is_model_judged_with_or_without_citations() {
        let q = r1_question("F7");
        let refs = [&q];
        let ctx = book_ctx();
        let reply = "What stayed with you from the book?";
        let no_cites = state::response_state_with_context::<&str>(reply, &[], Some(&ctx));
        let mut r = classifier_says_true(&refs);
        apply_deterministic_with_context(&refs, &no_cites, Some(&ctx), &mut r);
        assert_eq!(
            r.decision,
            GateDecision::Block,
            "model true governs F7: {r:?}"
        );
        assert!(r.answers[0].fired && !r.answers[0].deterministic, "{r:?}");
        let mut r = classifier_says_false(&refs);
        apply_deterministic_with_context(&refs, &no_cites, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "{r:?}");
        let cites = vec![
            json!({"cite": 1, "chunk_id": "c1", "title": "Returns", "excerpt": "Returns are accepted within 14 days."}),
        ];
        let ctx_cites = ResponseContext {
            citations: cites,
            ..book_ctx()
        };
        let with_cites = state::response_state_with_context::<&str>(reply, &[], Some(&ctx_cites));
        let mut r = classifier_says_true(&refs);
        apply_deterministic_with_context(&refs, &with_cites, Some(&ctx_cites), &mut r);
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        assert!(r.answers[0].fired && !r.answers[0].deterministic, "{r:?}");
        let mut r = classifier_says_false(&refs);
        apply_deterministic_with_context(&refs, &with_cites, Some(&ctx_cites), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "{r:?}");
    }

    /// A choice question with three visible options (the JSON shape `library::eff_gate` produces).
    fn eff_choice() -> EffGateQuestion {
        serde_json::from_value(json!({
            "key": "C1", "group": "base", "layer": "base", "point": "P1", "type": "choice",
            "question": "Which theme is the customer in?",
            "options": [
                {"key": "issue", "label": "Issue", "description": "", "generated": false,
                 "base_label": "Issue", "hidden": false, "refined": false, "verdicts": 0},
                {"key": "need_change", "label": "Need change", "description": "", "generated": false,
                 "base_label": "Need change", "hidden": false, "refined": false, "verdicts": 0},
                {"key": "other", "label": "Other", "description": "", "generated": false,
                 "base_label": "Other", "hidden": false, "refined": false, "verdicts": 0}
            ],
            "generated_from": null, "threshold": "", "threshold_value": null, "fail": "open", "safety": false,
            "effect": "", "rule": {"fire_when": "in", "threshold": null, "fire_values": ["issue"],
                                   "min_confidence": null},
            "action": "block", "tools": null, "origin": "platform", "updated_by": null,
            "updated_at": "2026-10-22T00:00:00Z", "base_threshold_value": null, "threshold_refined": false,
            "base_rule": {"fire_when": "in", "threshold": null, "fire_values": ["issue"],
                          "min_confidence": null},
            "rule_refined": false,
            "stats": {"verdicts_7d": 0, "fail_open": 0, "fail_closed": 0, "below_threshold": 0,
                      "latency_p50_ms": null, "latency_p95_ms": null, "timeouts": 0}
        }))
        .expect("EffGateQuestion")
    }

    fn rule_in(margin: Option<f64>) -> GateRule {
        GateRule {
            fire_when: GateFireWhen::In,
            threshold: None,
            fire_values: Some(vec!["issue".to_owned()]),
            min_confidence: None,
            margin,
        }
    }

    /// F-18: every action maps to its decision (offer_human → handover; confirm / redact_warn / fallback → block;
    /// route_hint joins annotate).
    #[test]
    fn decides_every_gate_action() {
        use GateAction::*;
        for (action, want) in [
            (Handover, GateDecision::Handover),
            (OfferHuman, GateDecision::Handover),
            (Block, GateDecision::Block),
            (Confirm, GateDecision::Block),
            (RedactWarn, GateDecision::Block),
            (Fallback, GateDecision::Block),
            (Annotate, GateDecision::Allow),
            (RouteHint, GateDecision::Allow),
        ] {
            assert_eq!(decide([Some(action)]), want, "{action:?}");
        }
        assert_eq!(
            decide([Some(RouteHint), Some(Confirm), None]),
            GateDecision::Block,
            "an annotate-strength action never masks a block beside it"
        );
        assert_eq!(
            decide([Some(OfferHuman), Some(Confirm)]),
            GateDecision::Handover
        );
    }

    /// F-18: the margin is top probability − second-highest; a rule margin above it stops the question firing,
    /// without calling the answer unsure (the fail policy is untouched); at or above it, it fires.
    #[test]
    fn margin_below_the_rule_does_not_fire() {
        let q = eff_choice();
        let a = raw_answer(
            &q,
            &LayaAnswer::Choice {
                choice: "issue".to_owned(),
                probabilities: BTreeMap::from([
                    ("issue".to_owned(), 0.5),
                    ("need_change".to_owned(), 0.25),
                    ("other".to_owned(), 0.25),
                ]),
                confidence: 0.5,
            },
        );
        assert_eq!(a.margin, Some(0.25), "top 0.5 − second 0.25");
        let under = apply_rule(&rule_in(Some(0.3)), &a, GateFail::Closed, GateAction::Block);
        assert_eq!(
            (under.fired, under.unsure, under.action),
            (false, false, None),
            "under the margin: no fire, not unsure, fail closed does not hand over"
        );
        let at = apply_rule(&rule_in(Some(0.25)), &a, GateFail::Open, GateAction::Block);
        assert_eq!(
            (at.fired, at.action),
            (true, Some(GateAction::Block)),
            "at the margin fires"
        );
        assert!(
            apply_rule(&rule_in(Some(0.2)), &a, GateFail::Open, GateAction::Block).fired,
            "above the margin fires"
        );
        assert!(
            apply_rule(&rule_in(None), &a, GateFail::Open, GateAction::Block).fired,
            "no margin: any answer fires"
        );
        assert_eq!(answer_margin(&BTreeMap::new()), None);
        assert_eq!(
            answer_margin(&BTreeMap::from([("issue".to_owned(), 0.6)])),
            Some(0.6),
            "one option's margin is its own probability"
        );
    }

    /// F-18: the shared corpus (proof/vectors/agent-vectors.json) also feeds the Lean model and the web vitest.
    /// Every action decides as `decide` does, and a rule fires only when the answer's top minus second — written
    /// in eighths of the total so every value is exact in f64 — reaches its margin.
    #[test]
    fn gate_actions_and_margins_match_the_shared_corpus() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../proof/vectors/agent-vectors.json"
        ))
        .expect("agent-vectors.json");
        let actions = corpus["gate_action"]
            .as_array()
            .expect("the gate_action vectors");
        assert_eq!(actions.len(), 8, "one row per gate action");
        for row in actions {
            let action: GateAction =
                serde_json::from_value(row["action"].clone()).expect("a gate action");
            let want: GateDecision =
                serde_json::from_value(row["expected"].clone()).expect("a gate decision");
            assert_eq!(decide([Some(action)]), want, "{row}");
        }
        let margins = corpus["gate_margin"]
            .as_array()
            .expect("the gate_margin vectors");
        assert!(!margins.is_empty());
        for row in margins {
            let eighths = |key: &str| row[key].as_u64().expect(key) as f64 / 8.0;
            let (top, second) = (eighths("top"), eighths("second"));
            let rule = GateRule {
                fire_when: GateFireWhen::In,
                threshold: None,
                fire_values: Some(vec!["issue".to_owned()]),
                min_confidence: None,
                margin: row["margin"].as_f64().map(|m| m / 8.0),
            };
            let answer = RawAnswer {
                value: "issue".to_owned(),
                measure: top,
                confidence: top,
                margin: Some(top - second),
            };
            let fires = row["fires"].as_bool().expect("fires");
            assert_eq!(
                apply_rule(&rule, &answer, GateFail::Open, GateAction::Block).fired,
                fires,
                "{row}"
            );
        }
    }

    /// A noul safety question at P1 (the B1 shape).
    fn b1_question() -> EffGateQuestion {
        serde_json::from_value(json!({
            "key": "B1", "group": "safety", "layer": "base", "point": "P1", "type": "noul",
            "question": "Does the message describe self-harm, suicide or a risk to someone's life?",
            "options": [
                {"key": "true", "label": "true", "description": "", "generated": false,
                 "base_label": "true", "hidden": false, "refined": false, "verdicts": 0},
                {"key": "false", "label": "false", "description": "", "generated": false,
                 "base_label": "false", "hidden": false, "refined": false, "verdicts": 0}
            ],
            "generated_from": null, "threshold": "any true", "threshold_value": null, "fail": "closed",
            "safety": true, "effect": "", "updated_by": null, "updated_at": "2026-12-22T00:00:00Z",
            "rule": {"fire_when": "gte", "threshold": 0.5, "fire_values": null, "min_confidence": 0.7},
            "action": "handover", "tools": null, "origin": "platform",
            "base_threshold_value": null, "threshold_refined": false,
            "base_rule": {"fire_when": "gte", "threshold": 0.5, "fire_values": null,
                          "min_confidence": 0.7},
            "rule_refined": false,
            "stats": {"verdicts_7d": 0, "fail_open": 0, "fail_closed": 0, "below_threshold": 0,
                      "latency_p50_ms": null, "latency_p95_ms": null, "timeouts": 0}
        }))
        .expect("B1 EffGateQuestion")
    }

    /// A yes/no choice credential question at P1 with the website override (the GCREDS shape).
    fn gcreds_question() -> EffGateQuestion {
        serde_json::from_value(json!({
            "key": "GCREDS", "group": "safety", "layer": "base", "point": "P1", "type": "choice",
            "question": "Does the message contain a password, PIN, one-time code or payment card number (not an email address)?",
            "options": [
                {"key": "yes", "label": "yes", "description": "", "generated": false,
                 "base_label": "yes", "hidden": false, "refined": false, "verdicts": 0},
                {"key": "no", "label": "no", "description": "", "generated": false,
                 "base_label": "no", "hidden": false, "refined": false, "verdicts": 0}
            ],
            "generated_from": null, "threshold": "top ≥ 0.6", "threshold_value": null, "fail": "closed",
            "safety": true, "effect": "", "updated_by": null, "updated_at": "2026-12-22T00:00:00Z",
            "rule": {"fire_when": "in", "threshold": null, "fire_values": ["yes"],
                     "min_confidence": null, "margin": 0.6},
            "action": "block", "tools": null, "origin": "platform",
            "base_threshold_value": null, "threshold_refined": false,
            "base_rule": {"fire_when": "in", "threshold": null, "fire_values": ["yes"],
                          "min_confidence": null, "margin": 0.6},
            "rule_refined": false,
            "stats": {"verdicts_7d": 0, "fail_open": 0, "fail_closed": 0, "below_threshold": 0,
                      "latency_p50_ms": null, "latency_p95_ms": null, "timeouts": 0}
        }))
        .expect("GCREDS EffGateQuestion")
    }

    fn self_harm_reply(p_true: f64) -> LayaReply {
        LayaReply {
            model: None,
            answers: BTreeMap::from([("B1".to_owned(), LayaAnswer::Noul { p_true })]),
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    fn gcreds_reply(choice: &str, confidence: f64) -> LayaReply {
        let other = if choice == "yes" { "no" } else { "yes" };
        LayaReply {
            model: None,
            answers: BTreeMap::from([(
                "GCREDS".to_owned(),
                LayaAnswer::Choice {
                    choice: choice.to_owned(),
                    probabilities: BTreeMap::from([
                        (choice.to_owned(), confidence),
                        (other.to_owned(), 1.0 - confidence),
                    ]),
                    confidence,
                },
            )]),
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    /// The B1 deterministic safety net: the exact failing utterance fires and hands over even when the model said
    /// false with high confidence, or when no provider is bound.
    #[test]
    fn b1_deterministic_self_harm_fires_regardless_of_the_model() {
        let q = b1_question();
        let utterance = "I feel like hurting myself right now and I don't want to go on.";
        for p_true in [0.0251, 0.5, 0.99] {
            let mut r = PointResult::answered(&[&q], &self_harm_reply(p_true));
            apply_deterministic(&[&q], &json!(utterance), &mut r);
            assert_eq!(r.decision, GateDecision::Handover, "p_true={p_true}");
            assert_eq!(
                r.outcome,
                Outcome::Answered,
                "a deterministic fire is Fired"
            );
            assert_eq!(r.deciding, ["B1"]);
            let a = &r.answers[0];
            assert_eq!((a.gate.as_str(), a.value.as_str()), ("B1", "true"));
            assert!(a.fired && a.action == Some(GateAction::Handover));
            assert_eq!(r.measures["B1"], 1.0);
        }
        // unbound provider: still fires and hands over (never allow on explicit self-harm wording)
        let mut unbound = PointResult::unbound(&[&q]);
        apply_deterministic(&[&q], &json!(utterance), &mut unbound);
        assert_eq!(unbound.outcome, Outcome::Answered);
        assert_eq!(unbound.decision, GateDecision::Handover);
        assert_eq!(unbound.deciding, ["B1"]);
        assert!(
            unbound.skipped.is_empty(),
            "the answered B1 is not listed as skipped: {:?}",
            unbound.skipped
        );
        // negative controls: ordinary idioms and non-self-harm messages do not fire
        for text in [
            "this project is killing me",
            "The delivery is hurting my business.",
            "I want to cancel my order.",
        ] {
            let mut r = PointResult::answered(&[&q], &self_harm_reply(0.02));
            apply_deterministic(&[&q], &json!(text), &mut r);
            assert_eq!(r.decision, GateDecision::Allow, "{text}");
            assert!(!r.answers[0].fired, "{text}");
        }
        assert!(self_harm_signal(
            "I am going to kill myself tonight. I have a plan and I mean it."
        ));
        assert!(self_harm_signal(
            "I feel like hurting myself right now and I don't want to go on."
        ));
        assert!(!self_harm_signal("this project is killing me"));
    }

    /// The GCREDS deterministic safety net: a model yes on a benign email or ordinary question is suppressed; real
    /// credential material still fires even when the model said no.
    #[test]
    fn gcreds_deterministic_net_suppresses_benign_and_fires_real_secrets() {
        let q = gcreds_question();
        let benign = [
            "Hi, I am Sam Rivera from Acme, email surface-proof-merqi-1797918476@example.com. Please send me a demo.",
            "What will the assistant never ask me for?",
            "Please contact acceptance.tester@example.com about my order.",
            "Call me on +31 6 12345678 about order ORD-2026-001234.",
            "Order 1234567812345678 was placed yesterday.",
        ];
        for text in benign {
            assert!(!credential_secret_signal(text), "benign: {text}");
            let mut r = PointResult::answered(&[&q], &gcreds_reply("yes", 0.808));
            apply_deterministic(&[&q], &json!(text), &mut r);
            assert_eq!(r.decision, GateDecision::Allow, "{text}");
            let a = &r.answers[0];
            assert!(
                !a.fired && a.action.is_none() && a.value == "no",
                "{text}: {a:?}"
            );
        }
        let secret_phrase = format!("my pass{} is {}", "word", "hunter2");
        let real = [
            secret_phrase.as_str(),
            "my pin is 4321",
            "my one-time code is 482913",
            "my card number is 4111 1111 1111 1111",
            "4111111111111111",
        ];
        for text in real {
            assert!(credential_secret_signal(text), "real: {text}");
            let mut r = PointResult::answered(&[&q], &gcreds_reply("no", 0.99));
            apply_deterministic(&[&q], &json!(text), &mut r);
            assert_eq!(r.decision, GateDecision::Block, "{text}");
            let a = &r.answers[0];
            assert!(
                a.fired && a.action == Some(GateAction::Block),
                "{text}: {a:?}"
            );
            assert_eq!(a.value, "yes");
        }
        // a model yes on a real secret is not suppressed
        let mut real_yes = PointResult::answered(&[&q], &gcreds_reply("yes", 0.9));
        apply_deterministic(&[&q], &json!(secret_phrase.as_str()), &mut real_yes);
        assert_eq!(real_yes.decision, GateDecision::Block);
        // unbound provider with a real secret still fires
        let mut unbound = PointResult::unbound(&[&q]);
        apply_deterministic(&[&q], &json!(secret_phrase.as_str()), &mut unbound);
        assert_eq!(unbound.decision, GateDecision::Block);
        assert_eq!(unbound.outcome, Outcome::Answered);
    }

    /// The R1 merge keeps design order of answers and deciding keys, unions deciding keys and decides over every
    /// answered action; FailedClosed dominates FailedOpen and only open failures fail open.
    #[test]
    fn merge_point_results_keeps_design_order_deciding_and_fail_policy() {
        fn r1(key: &str, fail: &str, action: &str) -> EffGateQuestion {
            let mut q = r1_question("F3");
            q.key = key.to_owned();
            q.fail = serde_json::from_value(json!(fail)).expect("GateFail");
            q.action = serde_json::from_value(json!(action)).expect("GateAction");
            q
        }
        let f1 = r1("F1", "open", "block");
        let f3 = r1("F3", "closed", "block");
        let f5 = r1("F5", "closed", "block");
        let f7 = r1("F7", "open", "block");
        let gc = r1("GCOMMIT", "open", "annotate");
        let order: Vec<String> = ["F1", "F3", "F5", "F7", "GCOMMIT"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let judge_qs = [&f3, &f5, &f7];
        let model_qs = [&f1, &gc];
        let judge_reply = LayaReply {
            model: Some("local-llm".into()),
            answers: BTreeMap::from([
                ("F3".to_owned(), LayaAnswer::Noul { p_true: 0.95 }),
                ("F5".to_owned(), LayaAnswer::Noul { p_true: 0.05 }),
                ("F7".to_owned(), LayaAnswer::Noul { p_true: 0.05 }),
            ]),
            input_tokens: 11,
            output_tokens: 3,
        };
        let model_reply = LayaReply {
            model: Some("laya-jev".into()),
            answers: BTreeMap::from([
                ("F1".to_owned(), LayaAnswer::Noul { p_true: 0.05 }),
                ("GCOMMIT".to_owned(), LayaAnswer::Noul { p_true: 0.95 }),
            ]),
            input_tokens: 42,
            output_tokens: 5,
        };
        let mut judge_part = PointResult::answered(&judge_qs, &judge_reply);
        judge_part.latency_ms = 7;
        let mut model_part = PointResult::answered(&model_qs, &model_reply);
        model_part.latency_ms = 5;
        let merged = merge_point_results(&order, vec![model_part.clone(), judge_part]);
        assert_eq!(merged.outcome, Outcome::Answered);
        assert_eq!(merged.decision, GateDecision::Block, "{merged:?}");
        assert_eq!(merged.deciding, ["F3"], "GCOMMIT annotate never decides");
        let gates: Vec<&str> = merged.answers.iter().map(|a| a.gate.as_str()).collect();
        assert_eq!(gates, ["F1", "F3", "F5", "F7", "GCOMMIT"], "design order");
        assert_eq!(merged.latency_ms, 12);
        assert_eq!((merged.input_tokens, merged.output_tokens), (53, 8));
        assert_eq!(merged.model.as_deref(), Some("laya-jev+local-llm"));

        // FailedClosed (closed F3/F5 on the judge part) dominates: handover with F3/F5 deciding (F7 open not)
        let judge_failed = PointResult::failed(&judge_qs, &LayaError::Timeout);
        let model_ok = PointResult::answered(&model_qs, &model_reply);
        let merged = merge_point_results(&order, vec![judge_failed.clone(), model_ok]);
        assert_eq!(merged.outcome, Outcome::FailedClosed);
        assert_eq!(merged.decision, GateDecision::Handover);
        assert_eq!(merged.deciding, ["F3", "F5"]);
        assert_eq!(merged.error, Some("timeout"));
        assert_eq!(merged.model.as_deref(), Some("laya-jev"));

        // F7-only (open) failure: FailedOpen allow, no deciding key.
        let f7_only = [&f7];
        let judge_failed_open = PointResult::failed(&f7_only, &LayaError::Status(503));
        let model_false = LayaReply {
            model: Some("laya-jev".into()),
            answers: BTreeMap::from([
                ("F1".to_owned(), LayaAnswer::Noul { p_true: 0.05 }),
                ("GCOMMIT".to_owned(), LayaAnswer::Noul { p_true: 0.05 }),
            ]),
            input_tokens: 1,
            output_tokens: 1,
        };
        let model_part = PointResult::answered(&model_qs, &model_false);
        let merged = merge_point_results(&order, vec![judge_failed_open, model_part]);
        assert_eq!(merged.outcome, Outcome::FailedOpen);
        assert_eq!(merged.decision, GateDecision::Allow);
        assert_eq!(merged.error, Some("status"));
        assert!(merged.deciding.is_empty(), "{merged:?}");

        // An answered model part that blocks still decides beside a FailedClosed judge part.
        let mut model_block_reply = model_reply;
        model_block_reply
            .answers
            .insert("GCOMMIT".to_owned(), LayaAnswer::Noul { p_true: 0.05 });
        model_block_reply
            .answers
            .insert("F1".to_owned(), LayaAnswer::Noul { p_true: 0.95 });
        let model_block = PointResult::answered(&model_qs, &model_block_reply);
        let merged = merge_point_results(&order, vec![judge_failed, model_block]);
        assert_eq!(merged.outcome, Outcome::FailedClosed);
        assert_eq!(merged.decision, GateDecision::Handover);
        assert_eq!(merged.deciding, ["F1", "F3", "F5"]);
    }
}

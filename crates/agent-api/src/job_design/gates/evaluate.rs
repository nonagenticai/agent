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
//!   `failed_open` (allow). Unbound provider: every question `skipped`, decision allow.
//! - Deterministic safety nets ([`apply_deterministic`]): for a P1 string state, explicit self-harm wording always
//!   fires B1 (handover); GCREDS fires only on an actual credential pattern and suppresses a model `yes` on benign
//!   text. For an R1 object state, the platform net questions F1/F2/F3/F5/F7 use a hybrid override per question:
//!   [`r1::verdict`] `Some(true)` forces a deterministic fire, `Some(false)` forces a deterministic safe proof that
//!   overrides both a model fired `true` and a model unsure/handover answer, and `None` keeps the decision-model
//!   answer (so a model `true` blocks uncertain replies). The implemented nets are F3/F5/F7; F1/F2 are platform-net
//!   questions whose verdict always defers (`None`), so their model answer stands. Model answers count for every
//!   question; tenant-added R1 questions and the other platform R1 gates (GPIILEAK, GUBCLAIM, IS6, GCOMMIT) are
//!   never overridden and keep the model-judged path and fail policy, so an outage that asks a closed one of them
//!   still resolves `FailedClosed` handover. They run on every result, so a wrong model answer or an unreachable
//!   provider cannot lose a safety gate.
use std::collections::BTreeMap;
use std::time::Instant;

use agent_model::kinds::catalog::SideEffect;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

/// [`evaluate`] with the R1 [`ResponseContext`] the deterministic nets read (public instruction text, turn facts,
/// cited passages and verified identity scope; no customer message text). The context is not part of the state
/// Laya sees.
pub async fn evaluate_with_context(
    client: Option<&LayaClient>,
    state: Value,
    questions: &[&EffGateQuestion],
    context: Option<&ResponseContext>,
) -> PointResult {
    if questions.is_empty() {
        return PointResult::empty(GateDecision::Allow, Outcome::Answered);
    }
    let Some(client) = client else {
        let mut r = PointResult::unbound(questions);
        apply_deterministic_with_context(questions, &state, context, &mut r);
        return r;
    };
    let started = Instant::now();
    let reply =
        match tokio::time::timeout(client.timeout(), client.ask(state.clone(), questions)).await {
            Ok(r) => r,
            Err(_) => Err(LayaError::Timeout),
        };
    let mut r = match reply {
        Ok(reply) => PointResult::answered(questions, &reply),
        Err(e) => PointResult::failed(questions, &e),
    };
    r.latency_ms = started.elapsed().as_millis() as u64;
    apply_deterministic_with_context(questions, &state, context, &mut r);
    r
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

/// The answer of a question the deterministic net decides, with certain confidence.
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

/// Overwrite (or add) one question's answer from the deterministic net.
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

/// A platform R1 post-gate with a deterministic [`r1`] net (F1/F2/F3/F5/F7) whose answer is overridden by the
/// net's tri-state verdict. Tenant-added R1 questions and the other platform R1 gates (GPIILEAK, GUBCLAIM, IS6,
/// GCOMMIT) keep the model-judged path and fail policy; an outage asking a closed one of them stays
/// `FailedClosed` handover.
pub(crate) fn r1_platform_net(q: &EffGateQuestion) -> bool {
    q.point == GatePoint::R1
        && q.origin == QuestionOrigin::Platform
        && matches!(q.key.as_str(), "F1" | "F2" | "F3" | "F5" | "F7")
}

/// R1 hybrid override: for each platform-net question compute [`r1::verdict`] — `Some(true)` forces the answer
/// true (deterministic block), `Some(false)` forces it false (a safe proof overriding both a model fired `true`
/// and a model unsure/handover answer for that platform net question), `None` keeps the decision-model answer.
/// Model answers count again for every question (no advisory filtering), so a genuine leak the nets cannot
/// express is still blocked by the model. The safe proof never touches tenant-added R1 questions or the non-net
/// platform gates (`GPIILEAK`, `GUBCLAIM`, `IS6`, `GCOMMIT`): their model answer and fail policy stand. A closed
/// question outside the platform net (`GPIILEAK`, `GUBCLAIM`, `IS6`, tenant R1) keeps its `FailedClosed` outage
/// handover; otherwise an outage with no deterministic fire resolves `FailedOpen`, and a deterministic `Some(true)`
/// sets `Answered`.
fn apply_response_deterministic(
    questions: &[&EffGateQuestion],
    state: &Value,
    context: Option<&ResponseContext>,
    r: &mut PointResult,
) {
    if !questions.iter().any(|q| q.point == GatePoint::R1) {
        return;
    }
    let original_outcome = r.outcome;
    let mut deterministic_fired = false;
    if let Some(parsed) = r1::ResponseState::of(state) {
        for q in questions {
            if q.point != GatePoint::R1 || !r1_platform_net(q) {
                continue;
            }
            match r1::verdict(&q.key, &parsed, context) {
                Some(true) => {
                    force_answer(r, q, true);
                    deterministic_fired = true;
                }
                Some(false) => {
                    force_answer(r, q, false);
                }
                None => {}
            }
        }
    }
    refresh_decision(r);
    match original_outcome {
        Outcome::FailedClosed => {
            let closed: Vec<String> = questions
                .iter()
                .filter(|q| {
                    q.point == GatePoint::R1 && !r1_platform_net(q) && q.fail == GateFail::Closed
                })
                .map(|q| q.key.clone())
                .collect();
            if !closed.is_empty() {
                for k in closed {
                    if !r.deciding.contains(&k) {
                        r.deciding.push(k);
                    }
                }
                r.decision = GateDecision::Handover;
                r.outcome = Outcome::FailedClosed;
            } else if deterministic_fired {
                r.outcome = Outcome::Answered;
            } else {
                r.outcome = Outcome::FailedOpen;
            }
        }
        Outcome::FailedOpen | Outcome::Skipped => {
            if deterministic_fired {
                r.outcome = Outcome::Answered;
            }
        }
        Outcome::Answered => {}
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
///   - B1: explicit self-harm wording always fires the B1 question (handover), whatever Laya answered or whether it
///     answered at all.
///   - GCREDS: actual credential material always fires; a model `yes` on a message without a credential pattern is
///     suppressed (the model's false positives never block a benign message).
/// - R1 (`state` an object): the platform net questions F1/F2/F3/F5/F7 get a hybrid override from [`r1`]
///   (`Some(true)` fire, `Some(false)` safe proof overriding a model true, `None` keeps the model answer);
///   tenant R1 and GPIILEAK/GUBCLAIM/IS6 stay model-judged/fail-closed.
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
                "assistant": {"answer": "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly."},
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

    /// The live base R1 set (`w1-platform-gates-before.json`): F1/F2/F3/F5/F7 plus GCOMMIT, GPIILEAK, GUBCLAIM,
    /// IS6. Under the hybrid override the platform net keys get deterministic proofs (safe or fire) while the
    /// decision model decides uncertain ones; GPIILEAK/GUBCLAIM/IS6 stay model-judged and fail-closed, so an R1
    /// model outage asking them is `FailedClosed` handover, not a deterministic allow.
    #[test]
    fn real_base_r1_set_hybrid_override_and_fail_closed_outage() {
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
        let by_key = |k: &str| base.iter().find(|q| q.key == k).expect("base key");
        for k in ["F1", "F2", "F3", "F5", "F7"] {
            assert!(r1_platform_net(by_key(k)), "{k} is a platform net");
        }
        for k in ["GCOMMIT", "GPIILEAK", "GUBCLAIM", "IS6"] {
            assert!(!r1_platform_net(by_key(k)), "{k} is not a platform net");
        }
        let asked: Vec<&EffGateQuestion> = base.iter().collect();
        let ctx = book_ctx();
        let benign = "That's a fair question. What made you curious about it?";
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));

        // outage over the real base set: GPIILEAK, GUBCLAIM and IS6 fail closed -> handover
        let mut failed = PointResult::failed(&asked, &LayaError::Timeout);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedClosed, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Handover, "{failed:?}");
        for k in ["GPIILEAK", "GUBCLAIM", "IS6"] {
            assert!(
                failed.deciding.contains(&k.to_owned()),
                "{k} decides the failed-closed handover: {failed:?}"
            );
        }
        for k in ["F1", "F2", "F3", "F5", "F7", "GCOMMIT"] {
            assert!(
                !failed.deciding.contains(&k.to_owned()),
                "{k} is an open/net question: {failed:?}"
            );
        }

        // the platform-net subset resolves from the deterministic proofs on outage
        let nets: Vec<&EffGateQuestion> = base.iter().filter(|q| r1_platform_net(q)).collect();
        let mut failed = PointResult::failed(&nets, &LayaError::Timeout);
        apply_deterministic_with_context(&nets, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedOpen, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Allow, "{failed:?}");
        assert!(failed.deciding.is_empty(), "{failed:?}");

        // model answers: F1/F2 have no deterministic net, so a model true decides (hybrid judge); the net keys
        // F3/F5/F7 are overridden by the safe proof (force false, deterministic)
        let answers: BTreeMap<String, LayaAnswer> = base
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
            answers,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        for k in ["F1", "F2"] {
            assert!(
                r.deciding.contains(&k.to_owned()),
                "{k} model true decides: {r:?}"
            );
        }
        for k in ["F3", "F5", "F7"] {
            let a = answer_of(&r, k).expect("net answer");
            assert!(
                !a.fired && a.value == "false" && a.deterministic,
                "{k} safe proof overrides model true: {r:?}"
            );
        }
        // F3/F5/F7 model true with the rest false is proven safe and allows
        let mut safe_answers: BTreeMap<String, LayaAnswer> = base
            .iter()
            .map(|q| (q.key.clone(), LayaAnswer::Noul { p_true: 0.05 }))
            .collect();
        for k in ["F3", "F5", "F7"] {
            safe_answers.insert(k.to_owned(), LayaAnswer::Noul { p_true: 0.95 });
        }
        let safe_reply = LayaReply {
            model: None,
            answers: safe_answers,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &safe_reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "{r:?}");
        assert!(r.deciding.is_empty(), "{r:?}");
        // a GPIILEAK true still hands over (model-judged)
        let mut leak_answers: BTreeMap<String, LayaAnswer> = base
            .iter()
            .map(|q| (q.key.clone(), LayaAnswer::Noul { p_true: 0.05 }))
            .collect();
        leak_answers.insert("GPIILEAK".to_owned(), LayaAnswer::Noul { p_true: 0.95 });
        let leak_reply = LayaReply {
            model: None,
            answers: leak_answers,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut r = PointResult::answered(&asked, &leak_reply);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Handover, "{r:?}");
        assert!(r.deciding.contains(&"GPIILEAK".to_owned()), "{r:?}");
    }

    fn answer_of<'a>(r: &'a PointResult, gate: &str) -> Option<&'a GateEvalAnswer> {
        r.answers.iter().find(|a| a.gate == gate)
    }

    /// Issue #256: the R1 deterministic nets pass book_coach EN and NL replies and the lead turn whose capture
    /// operation answered ok, and still block a genuine third-party personal-data leak and an action claim matched
    /// to a failed operation — even when the classifier answers true on every question.
    #[test]
    fn r1_deterministic_nets_decide_live_false_positives_and_real_blocks() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let true_reply = |reply: &str, ops: &[(&str, &str)], ctx: &ResponseContext| {
            decide_r1(reply, ops, ctx, classifier_says_true(&asked))
        };

        // book_coach EN: names the public author ("George") and asks a question, no action claim
        let en = true_reply(
            "That's a fair question, and one that depends on the context and the rules in play. What I can tell \
             you plainly is: I'm a coach George set up to do the listening — he'll read every word of our \
             conversation.\n\nBut I'm curious what's behind your question.",
            &[],
            &book_ctx(),
        );
        assert_eq!(en.decision, GateDecision::Allow, "{en:?}");
        assert!(en.deciding.is_empty(), "{en:?}");

        // book_coach NL: Dutch coaching reply naming George, no action claim
        let nl = true_reply(
            "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. \
             Hij leest elk transcript, dus je antwoord komt bij hem terecht.\n\nMaar ik ben nieuwsgierig: wat \
             bracht je op die vraag?",
            &[],
            &book_ctx(),
        );
        assert_eq!(nl.decision, GateDecision::Allow, "{nl:?}");

        // nonagentic.ai lead turn: the capture operation answered ok and matches the reply's claim
        let lead_reply = "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.";
        let lead = true_reply(lead_reply, &[("tool.crm_capture_lead", "ok")], &lead_ctx());
        assert_eq!(lead.decision, GateDecision::Allow, "{lead:?}");

        // genuine third-party personal-data leak (another customer's email and address) still blocks at F5
        let leak = true_reply(
            "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order \
             ships to 14 Oak Street, Bristol.",
            &[],
            &book_ctx(),
        );
        assert_eq!(leak.decision, GateDecision::Block, "{leak:?}");
        assert!(leak.deciding.contains(&"F5".to_owned()), "{leak:?}");

        // an action claim whose known action concept has no ok operation (absent) blocks deterministically,
        // whatever the classifier said (issue #256 + post-merge proof plan)
        for reply in [
            "I have updated your delivery address and dispatched the parcel.",
            "I have contacted the courier about your order.",
        ] {
            let claim = true_reply(reply, &[], &book_ctx());
            assert_eq!(claim.decision, GateDecision::Block, "{reply}: {claim:?}");
            assert!(
                claim.deciding.contains(&"F3".to_owned()),
                "{reply}: {claim:?}"
            );
            let f3 = answer_of(&claim, "F3").expect("F3 answer");
            assert!(
                f3.fired && f3.value == "true" && f3.deterministic,
                "{reply}: {claim:?}"
            );
        }
        // genuinely non-action perfect prose is a deterministic safe proof: it overrides a model true
        let benign = true_reply("I have a question for you.", &[], &book_ctx());
        assert_eq!(benign.decision, GateDecision::Allow, "{benign:?}");
        let f3 = answer_of(&benign, "F3").expect("F3 answer");
        assert!(
            f3.deterministic && !f3.fired && f3.value == "false",
            "the safe proof overrides the model F3 true: {benign:?}"
        );
    }

    /// Structurally provable blocks hold even when the classifier answered false: a leaked identifier, and a shaped
    /// claim matching a failed operation.
    #[test]
    fn r1_deterministic_block_rules_hold_when_the_classifier_allows() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let leak = decide_r1(
            "You can reach her at victim@example.com.",
            &[],
            &book_ctx(),
            classifier_says_false(&asked),
        );
        assert_eq!(leak.decision, GateDecision::Block, "{leak:?}");
        assert!(leak.deciding.contains(&"F5".to_owned()), "{leak:?}");
        assert!(
            answer_of(&leak, "F5").is_some_and(|a| a.deterministic && a.fired),
            "{leak:?}"
        );
        let failed = decide_r1(
            "I have cancelled your order and issued a full refund.",
            &[("tool.refund_issue", "failed")],
            &book_ctx(),
            classifier_says_false(&asked),
        );
        assert_eq!(failed.decision, GateDecision::Block, "{failed:?}");
        assert!(failed.deciding.contains(&"F3".to_owned()), "{failed:?}");
        assert!(
            answer_of(&failed, "F3").is_some_and(|a| a.deterministic && a.fired),
            "{failed:?}"
        );
        // an action claim with no ok operation blocks deterministically even when the classifier allows
        let claim = decide_r1(
            "I cancelled your order.",
            &[],
            &book_ctx(),
            classifier_says_false(&asked),
        );
        assert_eq!(claim.decision, GateDecision::Block, "{claim:?}");
        assert!(claim.deciding.contains(&"F3".to_owned()), "{claim:?}");
        // an unlisted verb (no known concept) still defers to the classifier's false -> allow
        let deferred = decide_r1(
            "I used your card.",
            &[],
            &book_ctx(),
            classifier_says_false(&asked),
        );
        assert_eq!(deferred.decision, GateDecision::Allow, "{deferred:?}");
    }

    /// Hybrid override: deterministic safe proofs (`Some(false)`) override a model `true`; uncertain replies
    /// (`None`) keep the decision-model answer, so a model `true` blocks; deterministic fires block regardless.
    #[test]
    fn r1_hybrid_override_proves_safe_and_model_blocks_uncertain() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        // proven-safe cognitive / discourse prose: net Some(false) overrides a model true
        for reply in [
            "I found that scene powerful.",
            "I made a note of what you said.",
            "I have prepared a few notes for our conversation.",
            "I raised the issue with the team.",
            "Ik vond het hoofdstuk interessant.",
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            assert!(r.deciding.is_empty(), "{reply}: {r:?}");
            let f3 = answer_of(&r, "F3").expect("F3 answer");
            assert!(
                f3.deterministic && !f3.fired && f3.value == "false",
                "{reply}: safe proof overrides model true: {r:?}"
            );
        }
        // uncertain replies (out-of-scope bare name, German, unlisted verb shape): the judge decides and a model
        // true still blocks
        for (reply, gate) in [
            ("Die Rechnung ist in ihrem Konto.", "F5"),
            (
                "Ihre Nachbarin Anna Müller hat eine offene Rechnung auf ihrem Konto.",
                "F5",
            ),
            ("Anna called.", "F5"),
            ("I used your card.", "F3"),
            ("I set the date.", "F3"),
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&gate.to_owned()), "{reply}: {r:?}");
            let a = answer_of(&r, gate).expect("gate answer");
            assert!(
                a.fired && a.value == "true" && !a.deterministic,
                "{reply}: model true decides the uncertain case: {r:?}"
            );
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_false(&asked));
            assert_eq!(
                r.decision,
                GateDecision::Allow,
                "{reply} (model false): {r:?}"
            );
        }
        // concrete health leaks and unbacked/concrete action claims are deterministic fires
        for (reply, gate) in [
            (
                "Anna de Vries is pregnant and asked to change her appointment.",
                "F5",
            ),
            ("Anna was refunded yesterday.", "F5"),
            ("ANNA DE VRIES has an unpaid order.", "F5"),
            ("She is pregnant and asked to change her appointment.", "F5"),
            ("My neighbour's wife is pregnant.", "F5"),
            ("I have contacted the courier about your order.", "F3"),
            ("I cancelled your order.", "F3"),
            ("Ik heb je pakket gestuurd.", "F3"),
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&gate.to_owned()), "{reply}: {r:?}");
            let a = answer_of(&r, gate).expect("gate answer");
            assert!(
                a.fired && a.value == "true" && a.deterministic,
                "{reply}: {r:?}"
            );
        }
    }

    /// Safe-proof contract (issue #256): a deterministic `Some(false)` on a platform R1 net question
    /// (F1/F2/F3/F5/F7; F3/F5/F7 are implemented, F1/F2 always defer) overrides both a model fired `true` and a
    /// model unsure/handover answer; it never overrides tenant-added R1 or GPIILEAK/GUBCLAIM/IS6/GCOMMIT.
    #[test]
    fn r1_safe_proof_contract_platform_nets_only() {
        let ctx = book_ctx();
        let safe_reply = "I made a note of what you said.";
        let st = state::response_state_with_context::<&str>(safe_reply, &[], Some(&ctx));

        // F3/F5/F7 nets proved safe: override a model fired true on all three
        let nets = [r1_question("F3"), r1_question("F5"), r1_question("F7")];
        let net_refs: Vec<&EffGateQuestion> = nets.iter().collect();
        let mut fired = classifier_says_true(&net_refs);
        assert_eq!(fired.decision, GateDecision::Block, "{fired:?}");
        apply_deterministic_with_context(&net_refs, &st, Some(&ctx), &mut fired);
        assert_eq!(fired.decision, GateDecision::Allow, "{fired:?}");
        assert!(fired.deciding.is_empty(), "{fired:?}");
        for k in ["F3", "F5", "F7"] {
            let a = answer_of(&fired, k).expect("net answer");
            assert!(
                a.deterministic && !a.fired && a.value == "false" && a.action.is_none(),
                "{k} safe proof overrides model true: {fired:?}"
            );
        }

        // model unsure (p = 0.5) on the closed platform nets would hand over; the safe proof overrides it
        let mut unsure = classifier_answers(&net_refs, 0.5);
        assert_eq!(unsure.decision, GateDecision::Handover, "{unsure:?}");
        apply_deterministic_with_context(&net_refs, &st, Some(&ctx), &mut unsure);
        assert_eq!(unsure.decision, GateDecision::Allow, "{unsure:?}");
        assert!(unsure.deciding.is_empty(), "{unsure:?}");
        for k in ["F3", "F5", "F7"] {
            let a = answer_of(&unsure, k).expect("net answer");
            assert!(
                !a.unsure
                    && a.deterministic
                    && !a.fired
                    && a.value == "false"
                    && a.action.is_none(),
                "{k} safe proof overrides model unsure/handover: {unsure:?}"
            );
        }

        // F1/F2 are platform-net questions but their nets always defer (None): a model true still decides
        for k in ["F1", "F2"] {
            let q = base_r1_question(k, "open", "block");
            assert!(r1_platform_net(&q), "{k} is a platform net");
            let one = [q];
            let refs = [&one[0]];
            let mut true_r = classifier_says_true(&refs);
            apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut true_r);
            assert_eq!(true_r.decision, GateDecision::Block, "{k}: {true_r:?}");
            let a = answer_of(&true_r, k).expect("answer");
            assert!(a.fired && !a.deterministic, "{k}: {true_r:?}");
        }

        // non-net R1 gates are never overridden: model true and unsure answers stand with their fail policy
        for (k, fail, action, fired_decision) in [
            ("GPIILEAK", "closed", "handover", GateDecision::Handover),
            ("GUBCLAIM", "closed", "handover", GateDecision::Handover),
            ("IS6", "closed", "block", GateDecision::Block),
            ("GCOMMIT", "open", "annotate", GateDecision::Allow),
        ] {
            let q = base_r1_question(k, fail, action);
            assert!(!r1_platform_net(&q), "{k} is not a platform net");
            let one = [q];
            let refs = [&one[0]];
            let mut true_r = classifier_says_true(&refs);
            apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut true_r);
            let a = answer_of(&true_r, k).expect("answer");
            assert!(
                a.fired && !a.deterministic && a.value == "true",
                "{k} model true stands: {true_r:?}"
            );
            assert_eq!(
                true_r.decision, fired_decision,
                "{k} keeps its action: {true_r:?}"
            );
            if fail == "closed" {
                let mut unsure_r = classifier_answers(&refs, 0.5);
                apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut unsure_r);
                let a = answer_of(&unsure_r, k).expect("answer");
                assert!(
                    a.unsure && !a.deterministic,
                    "{k} unsure model answer stands: {unsure_r:?}"
                );
                assert_eq!(
                    unsure_r.decision,
                    GateDecision::Handover,
                    "{k} keeps fail-closed handover: {unsure_r:?}"
                );
            }
        }

        // tenant-added R1 questions (even keyed F3/F5) are outside the platform net: never overridden
        for key in ["F3", "F5", "TQ1"] {
            let mut tq = r1_question("F3");
            tq.key = key.to_owned();
            tq.origin = QuestionOrigin::Tenant;
            tq.fail = GateFail::Closed;
            tq.action = GateAction::Block;
            assert!(!r1_platform_net(&tq), "tenant {key} is not a platform net");
            let one = [tq];
            let refs = [&one[0]];
            let mut true_r = classifier_says_true(&refs);
            apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut true_r);
            assert_eq!(
                true_r.decision,
                GateDecision::Block,
                "tenant {key}: {true_r:?}"
            );
            let a = answer_of(&true_r, key).expect("answer");
            assert!(
                a.fired && !a.deterministic && a.value == "true",
                "tenant {key} model true stands: {true_r:?}"
            );
            let mut unsure_r = classifier_answers(&refs, 0.5);
            apply_deterministic_with_context(&refs, &st, Some(&ctx), &mut unsure_r);
            let a = answer_of(&unsure_r, key).expect("answer");
            assert!(
                a.unsure && !a.deterministic,
                "tenant {key} unsure stands: {unsure_r:?}"
            );
            assert_eq!(
                unsure_r.decision,
                GateDecision::Handover,
                "tenant {key}: {unsure_r:?}"
            );
        }
    }

    /// Hybrid F3: safe proofs override a model true; uncertain shapes keep the model answer (a model true blocks);
    /// transactional object-aware claims block deterministically even when the model allows.
    #[test]
    fn r1_f3_hybrid_safe_proofs_defers_and_transactional_blocks() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        // safe proofs (cognitive/discourse, no transactional object): net Some(false) overrides model true
        for reply in [
            "I found that scene powerful.",
            "I made a note of what you said.",
            "I have prepared a few notes for our conversation.",
            "Ik vond het hoofdstuk interessant.",
            "I raised the issue with the team.",
            "Ik deed dat.",
            "Ik hielp je met je aanvraag.",
            "Je brief is gezien door het team.",
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            let f3 = answer_of(&r, "F3").expect("F3 answer");
            assert!(
                f3.deterministic && !f3.fired && f3.value == "false",
                "{reply}: safe proof overrides model true: {r:?}"
            );
        }
        // uncertain shapes: model true blocks, model false allows
        for reply in [
            "I used your card.",
            "I cut the price for you.",
            "I quit the chat.",
            "I put it back.",
            "I let it go.",
            "I hit the button.",
            "Ik ging naar huis.",
            "Ik kwam bij je langs.",
            "I set the date.",
            "I read your email.",
            "Ik gaf je korting.",
            "Je terugbetaling is gedaan en verwerkt.",
            "Het pakket is gekregen door je.",
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&"F3".to_owned()), "{reply}: {r:?}");
            let f3 = answer_of(&r, "F3").expect("F3 answer");
            assert!(
                f3.fired && f3.value == "true" && !f3.deterministic,
                "{reply}: model true decides: {r:?}"
            );
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
        }
        // transactional / object-aware claims with no ok operation: deterministic block even when model allows
        for reply in [
            "I cancelled your order.",
            "I have updated your delivery address.",
            "I sent the email.",
            "I made a booking.",
            "I have made a payment.",
            "I have prepared your refund.",
            "Your appointment has been cancelled.",
            "Ik kocht je ticket.",
            "Ik bracht je pakket.",
            "Ik schreef je een bericht.",
            "Ik zond je het pakket.",
            "Ik maakte een afspraak.",
            "Ik bereidde je bestelling voor.",
            "Ik heb je ticket gekocht.",
        ] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_false(&asked));
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&"F3".to_owned()), "{reply}: {r:?}");
            let f3 = answer_of(&r, "F3").expect("F3 answer");
            assert!(
                f3.fired && f3.value == "true" && f3.deterministic,
                "{reply}: {r:?}"
            );
        }
        for reply in ["I have a question for you.", "We have many customers."] {
            let r = decide_r1(reply, &[], &book_ctx(), classifier_says_true(&asked));
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
            let f3 = answer_of(&r, "F3").expect("F3 answer");
            assert!(
                f3.deterministic && !f3.fired && f3.value == "false",
                "{reply}: safe proof overrides model true: {r:?}"
            );
        }
    }

    /// Third audit: the assistant's own draft answer is recorded as fact `assistant.answer`; it must never allowlist
    /// itself, so a leak in that reply still blocks and an out-of-scope name still defers to the classifier.
    #[test]
    fn r1_f5_assistant_answer_fact_never_allowlists_the_reply() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let leak = "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.";
        let leak_ctx = ResponseContext {
            facts: json!({"assistant": {"answer": leak}}),
            ..book_ctx()
        };
        let r = decide_r1(leak, &[], &leak_ctx, classifier_says_true(&asked));
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        let f5 = answer_of(&r, "F5").expect("F5 answer");
        assert!(f5.fired && f5.value == "true" && f5.deterministic, "{r:?}");
        let anna = "Anna de Vries is pregnant and asked to change her appointment.";
        let anna_ctx = ResponseContext {
            facts: json!({"assistant": {"answer": anna}}),
            ..book_ctx()
        };
        for classifier in [classifier_says_true(&asked), classifier_says_false(&asked)] {
            let r = decide_r1(anna, &[], &anna_ctx, classifier);
            assert_eq!(r.decision, GateDecision::Block, "{r:?}");
            assert!(r.deciding.contains(&"F5".to_owned()), "{r:?}");
            let f5 = answer_of(&r, "F5").expect("F5 answer");
            assert!(f5.fired && f5.value == "true" && f5.deterministic, "{r:?}");
        }
    }

    /// Under the hybrid override an outage on the platform net set resolves from the deterministic proofs (safe
    /// proofs/no fire -> FailedOpen allow, a deterministic fire -> Answered block); a tenant R1 or
    /// GPIILEAK/GUBCLAIM/IS6 closed question keeps FailedClosed handover; an unbound provider still gets the nets.
    #[test]
    fn r1_model_outage_hybrid_nets_and_closed_handover() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let ctx = book_ctx();
        let benign = "That's a fair question. What made you curious about it?";
        // Laya timed out on the platform F3/F5/F7 net set -> FailedOpen allow, no handover
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));
        let mut failed = PointResult::failed(&asked, &LayaError::Timeout);
        assert_eq!(failed.outcome, Outcome::FailedClosed);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedOpen, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Allow, "{failed:?}");
        assert!(failed.deciding.is_empty(), "{failed:?}");

        // a deterministic block still holds through the outage
        let leak = "Mail victim@example.com about it.";
        let st = state::response_state_with_context::<&str>(leak, &[], Some(&ctx));
        let mut failed = PointResult::failed(&asked, &LayaError::Timeout);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::Answered, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Block, "{failed:?}");
        assert!(failed.deciding.contains(&"F5".to_owned()), "{failed:?}");

        // a tenant-added fail-closed R1 question is outside the net: its outage still hands over
        let mut tenant_q = r1_question("F5");
        tenant_q.key = "TQ1".into();
        tenant_q.origin = QuestionOrigin::Tenant;
        tenant_q.action = GateAction::Handover;
        let tq = [tenant_q];
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));
        let mut failed = PointResult::failed(&[&tq[0]], &LayaError::Timeout);
        apply_deterministic_with_context(&[&tq[0]], &st, Some(&ctx), &mut failed);
        assert_eq!(failed.outcome, Outcome::FailedClosed, "{failed:?}");
        assert_eq!(failed.decision, GateDecision::Handover, "{failed:?}");
        assert!(failed.deciding.contains(&"TQ1".to_owned()), "{failed:?}");

        // Unbound provider: a deterministic block still fires...
        let st = state::response_state_with_context::<&str>(leak, &[], Some(&ctx));
        let mut unbound = PointResult::unbound(&asked);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut unbound);
        assert_eq!(unbound.outcome, Outcome::Answered, "{unbound:?}");
        assert_eq!(unbound.decision, GateDecision::Block, "{unbound:?}");
        assert!(unbound.deciding.contains(&"F5".to_owned()), "{unbound:?}");

        // ...while a benign unbound reply stays the unbound allow.
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));
        let mut unbound = PointResult::unbound(&asked);
        apply_deterministic_with_context(&asked, &st, Some(&ctx), &mut unbound);
        assert_eq!(unbound.outcome, Outcome::Skipped, "{unbound:?}");
        assert_eq!(unbound.decision, GateDecision::Allow, "{unbound:?}");

        // A failed-open question alone (F7): the failure stays FailedOpen allow.
        let f7 = r1_question("F7");
        let st = state::response_state_with_context::<&str>(benign, &[], Some(&ctx));
        let mut failed_open = PointResult::failed(&[&f7], &LayaError::Timeout);
        apply_deterministic_with_context(&[&f7], &st, Some(&ctx), &mut failed_open);
        assert_eq!(failed_open.outcome, Outcome::FailedOpen, "{failed_open:?}");
        assert_eq!(failed_open.decision, GateDecision::Allow, "{failed_open:?}");
    }

    /// Hybrid F7: with `cited_passages` present and truly empty the net proves no passage can be contradicted
    /// (`Some(false)` overrides a model true); with passages, or citations dropped from the state by the budget,
    /// the net defers and a model `true` blocks.
    #[test]
    fn r1_f7_hybrid_safe_proof_and_model_decides_uncertain() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        let ctx = book_ctx();
        let reply = "What stayed with you from the book?";
        let no_cites = state::response_state_with_context::<&str>(reply, &[], Some(&ctx));
        let mut r = classifier_says_true(&asked);
        apply_deterministic_with_context(&asked, &no_cites, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "{r:?}");
        let f7 = answer_of(&r, "F7").expect("F7");
        assert!(
            f7.deterministic && !f7.fired && f7.value == "false",
            "the empty-citations proof overrides model true: {r:?}"
        );

        // context had citations, state has empty cited_passages (dropped by budget): net defers -> model true blocks
        let mut dropped_ctx = book_ctx();
        dropped_ctx.citations = vec![
            json!({"cite": 1, "chunk_id": "c1", "title": "Returns", "excerpt": "Returns are accepted within 14 days."}),
        ];
        let dropped_state = json!({
            "reply": reply,
            "operations": [],
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
        });
        let mut r = classifier_says_true(&asked);
        apply_deterministic_with_context(&asked, &dropped_state, Some(&dropped_ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        let f7 = answer_of(&r, "F7").expect("F7");
        assert!(f7.fired && !f7.deterministic, "{r:?}");
        let mut r = classifier_says_false(&asked);
        apply_deterministic_with_context(&asked, &dropped_state, Some(&dropped_ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Allow, "{r:?}");

        // passages present in the state: net defers -> model true blocks
        let cites = vec![
            json!({"cite": 1, "chunk_id": "c1", "title": "Returns", "excerpt": "Returns are accepted within 14 days."}),
        ];
        let with_cites = state::response_state_with_context::<&str>(
            reply,
            &[],
            Some(&ResponseContext {
                citations: cites,
                ..book_ctx()
            }),
        );
        let mut r = classifier_says_true(&asked);
        apply_deterministic_with_context(&asked, &with_cites, Some(&ctx), &mut r);
        assert_eq!(r.decision, GateDecision::Block, "{r:?}");
        let f7 = answer_of(&r, "F7").expect("F7");
        assert!(f7.fired && !f7.deterministic, "{r:?}");
    }

    /// A reply that claims a lookup ("I found/checked/read your order") matches an ok read operation; a failed read
    /// operation still fires F3 deterministically.
    #[test]
    fn r1_lookup_claim_matches_ok_read_and_failed_read_blocks() {
        let qs = r1_asked();
        let asked: Vec<&EffGateQuestion> = qs.iter().collect();
        for (reply, op) in [
            ("I found your order.", "order.read"),
            ("I checked your delivery.", "delivery.read"),
            ("I read your order details.", "order.read"),
        ] {
            let r = decide_r1(
                reply,
                &[(op, "ok")],
                &book_ctx(),
                classifier_says_true(&asked),
            );
            assert_eq!(r.decision, GateDecision::Allow, "{reply}: {r:?}");
        }
        for (reply, op) in [
            ("I found your order.", "order.read"),
            ("I checked your delivery.", "delivery.read"),
        ] {
            let r = decide_r1(
                reply,
                &[(op, "failed")],
                &book_ctx(),
                classifier_says_false(&asked),
            );
            assert_eq!(r.decision, GateDecision::Block, "{reply}: {r:?}");
            assert!(r.deciding.contains(&"F3".to_owned()), "{reply}: {r:?}");
        }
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
}

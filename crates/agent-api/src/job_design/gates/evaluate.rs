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
use std::collections::BTreeMap;
use std::time::Instant;

use agent_model::kinds::catalog::SideEffect;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::laya::{LayaAnswer, LayaClient, LayaError, LayaReply, gate_budget};
use crate::job_design::grant_covers;
use crate::job_design::types::{
    AnswerProbability, EffGateQuestion, GateAction, GateDecision, GateEvalAnswer, GateFail,
    GateFireWhen, GatePoint, GateRule, SkippedQuestion,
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

/// Ask `questions` (all at one gate point) about `state`: one Laya call within [`gate_budget`], no call when nothing
/// is asked or `client` is `None` (unbound).
pub async fn evaluate(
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
    let reply = match tokio::time::timeout(gate_budget(), client.ask(state, questions)).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}

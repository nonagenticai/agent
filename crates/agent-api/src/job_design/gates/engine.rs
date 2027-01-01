//! One gate point's whole run (B5 T10): which questions are asked, the `gates` provider, the Laya call, the usage
//! visibility row and — for the runtime only — the verdict log. The playground (`evaluateGates`) and the runtime
//! hooks (T12) share it, so a designer's try and a customer's turn ask the same questions the same way.
//!
//! - [`select`]: the questions of the point, minus the disabled ones (F-17), the P2 questions that do not cover the
//!   tool and the choice / score questions without a visible option (fixture `evaluateGates`; `skipped` says why).
//! - The provider is resolved in its own short transaction (`providers::llm::resolve`, `Use::Gates`, the design
//!   `of` the run reads); no transaction is open during the Laya call. A process without the provider keyring
//!   (T12: a runtime daemon started without `PROVIDER_SECRET_KEYS` cannot open a key, so it runs no gate) is
//!   unbound → every asked question `skipped` (allow); a tenant with no `decision_model` row is the typed 503
//!   `unconfigured` and propagates out of `evaluate` (never a silent allow). A binding that cannot serve (409
//!   `provider_deleted` / kind mismatch / `secret_unreadable`, 503 without the keyring) is a Laya failure: the fail
//!   policy decides (`failed_closed` hands over). There is no `llm_small` failover or contest: verdicts come only
//!   from the tenant's `decision_model` (and `gate_judge` for platform R1 F3/F5/F7 and the platform P1 safety
//!   gates), and an outage stays an outage. A database failure is the caller's error.
//! - R1 split (#256, measured Candidate B): the platform F3 / F5 / F7 questions are asked to the tenant's
//!   dedicated `gate_judge` service (measured v2 prompt + guided json_schema, default 30 s budget); every other R1
//!   question stays on `decision_model`. A missing/unconfigured `gate_judge` row falls back to `decision_model`
//!   for F3/F5/F7 (no regression) and the verdict's model is marked `(gate_judge unconfigured fallback)`; both
//!   calls run concurrently when both subsets are non-empty and merge in design order, then the deterministic
//!   email backstop runs once on the merged point. P2 is untouched.
//! - P1 safety split (#270, measured Candidate B): the platform P1 safety noul gates GEMERG / B1 / B7 / B8 / B9 /
//!   GABUSE / GH are asked to the same `gate_judge` service with its measured P1 prompt and schema; every other P1
//!   question stays on `decision_model`, and the same concurrent split/merge/missing-row fallback rules apply.
//!   GCREDS stays deterministic on the `decision_model` path; the P1 deterministic nets run once after the merge.
//! - Usage: one `usage_event` row per model call (`source = "gate"`, `use` = the point's label: `gate_r1` for the
//!   judge and the Laya part alike, the model field distinguishes them), written with metering emit OFF whatever
//!   the deployment says: Laya is billed by license-authz on the Laya licence and the router meters `local-llm`,
//!   so agent writes no outbox / billing row (plan "Global constraints", no double billing). A replay an eval run
//!   makes ([`UsageBy::eval_run_id`]) writes the same row under that run (`source = "eval"`, `use = "eval_subject"`).
//! - The verdict log ([`log`]): one `gate_evaluation` row per runtime gate-point call that asked something with a
//!   bound provider (T12: an unbound point logs nothing), and
//!   one `gate_answer` row per asked question (the answer LABEL and key, never the customer or reply text). The
//!   playground writes none.
use std::collections::BTreeSet;

use agent_model::kinds::catalog::SideEffect;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::evaluate::{self, Outcome, PointResult};
use super::laya::{LayaClient, LayaError};
use super::library;
use super::p1_judge;
use super::r1_judge::r1_judge_budget;
use super::state::ResponseContext;
use crate::conversations::store;
use crate::design::{CaseDesign, DesignOf, JobRef};
use crate::error::{ApiError, ApiResult};
use crate::job_design::grant_covers;
use crate::job_design::types::{
    EffGateQuestion, GateAction, GateDecision, GatePoint, GateType, QuestionOrigin, SkippedQuestion,
};
use crate::providers::llm::{self, Use};
use crate::runtime::gates::GateVerdict;
use crate::state::AppState;
use crate::usage::{self, LlmUsage, MeteringConfig, UsageEvent};

/// The provider-secret refusal of a process without the keyring (`providers::secret::keyring`).
const UNCONFIGURED: &str = "provider_secret_key_unconfigured";
/// The `usage_event.source` of a Laya call.
pub const USAGE_SOURCE: &str = "gate";

/// What a P2 run is asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolAsk<'a> {
    /// The playground: the tool the designer named, if any. A question listing tools is asked only for a tool it
    /// covers; one without tools is always asked (fixture `evaluateGates`).
    Named(Option<&'a str>),
    /// The runtime: the operation the runner is about to call (`op_key`) and its side effect. A question without
    /// tools is asked before every W / X / P operation, never before a read ([`evaluate::asked_for_tool`]).
    Call {
        op_key: &'a str,
        side_effect: SideEffect,
    },
}

/// The questions a run asks and the ones it does not (with why).
#[derive(Clone, Debug, Default)]
pub struct Selection<'a> {
    pub asked: Vec<&'a EffGateQuestion>,
    pub skipped: Vec<SkippedQuestion>,
}

fn tool_skip(q: &EffGateQuestion, tool: Option<ToolAsk<'_>>) -> Option<String> {
    let tools = q.tools.as_deref().filter(|t| !t.is_empty());
    let Some(tools) = tools else {
        return match tool {
            Some(ToolAsk::Call {
                side_effect: SideEffect::R,
                ..
            }) => Some("asked only before a W, X or P operation".to_owned()),
            _ => None,
        };
    };
    let named = match tool {
        Some(ToolAsk::Named(n)) => n.map(str::trim).filter(|n| !n.is_empty()),
        Some(ToolAsk::Call { op_key, .. }) => Some(op_key),
        None => None,
    };
    match named {
        Some(t) if tools.iter().any(|g| grant_covers(g, t)) => None,
        Some(_) => Some(format!("asked only for {}", tools.join(", "))),
        None => Some(format!(
            "asked only for {}; no tool given",
            tools.join(", ")
        )),
    }
}

/// The questions of `point` a run asks, in design order.
pub fn select<'a>(
    questions: &'a [EffGateQuestion],
    point: GatePoint,
    tool: Option<ToolAsk<'_>>,
) -> Selection<'a> {
    let mut out = Selection::default();
    for q in questions.iter().filter(|q| q.point == point) {
        let reason = library::skip_reason(q)
            .map(str::to_owned)
            .or_else(|| {
                (point == GatePoint::P2)
                    .then(|| tool_skip(q, tool))
                    .flatten()
            })
            .or_else(|| {
                (q.kind != GateType::Noul && !q.options.iter().any(|o| !o.hidden)).then(|| {
                    format!(
                        "options are built per case from {}",
                        q.generated_from.as_deref().unwrap_or("the case")
                    )
                })
            });
        match reason {
            Some(reason) => out.skipped.push(SkippedQuestion {
                gate: q.key.clone(),
                reason,
            }),
            None => out.asked.push(q),
        }
    }
    out
}

/// Who a Laya call is recorded for (`usage_event`).
#[derive(Clone, Copy, Debug)]
pub struct UsageBy<'a> {
    /// A staff sub (the playground, a test chat) or `callers:<channel>`.
    pub actor: &'a str,
    pub activity: Option<&'a str>,
    pub conversation_id: Option<&'a str>,
    pub case_id: Option<&'a str>,
    /// The eval run the evaluation is a subject call of (`None` outside the eval platform).
    pub eval_run_id: Option<Uuid>,
}

/// Where a runtime run is logged (the playground passes none).
#[derive(Clone, Copy, Debug)]
pub struct LogAt<'a> {
    /// The design the turn ran (D63): `Live{release_id}` → env `prod`, `Draft{draft_rev}` → env `test`
    /// (`RuntimeDesign::case`).
    pub case: &'a CaseDesign,
    pub conversation_id: &'a str,
    pub case_id: Option<&'a str>,
}

/// One gate-point run.
pub struct EvalInput<'a> {
    pub tenant: Uuid,
    pub job: &'a JobRef,
    /// The design whose `gates` binding answers (`Live` for prod, `Draft` for test).
    pub of: &'a DesignOf,
    /// The effective questions of that design (`library::effective`; T12: `JobDesign.gates`).
    pub questions: &'a [EffGateQuestion],
    pub point: GatePoint,
    /// P2 only.
    pub tool: Option<ToolAsk<'a>>,
    /// The point's state (`gates::state`): customer data, never logged or stored.
    pub state: Value,
    /// R1 only: the public instruction text, turn facts, cited passages and verified identity scope the exact R1
    /// email backstop reads (`gates::r1`); no customer message text. The judge state is `state` (built with the
    /// same context by the caller; not this field).
    pub response_context: Option<&'a ResponseContext>,
    pub usage: UsageBy<'a>,
    /// `Some` = a runtime run: write the verdict log. `None` = the playground.
    pub log: Option<LogAt<'a>>,
}

/// What a run did.
#[derive(Clone, Debug, PartialEq)]
pub struct GateRun {
    pub point: GatePoint,
    /// The evaluation; its `skipped` lists the questions not asked first, then (for a failed or unbound point) the
    /// asked ones.
    pub result: PointResult,
    /// The keys of the asked questions, in design order.
    pub asked: Vec<String>,
    /// Whether Laya was called (one usage row).
    pub called: bool,
    /// The model of the call: Laya's answer, else the provider's.
    pub model: Option<String>,
    /// The `gate_evaluation.id` of a logged run.
    pub evaluation_id: Option<i64>,
}

impl GateRun {
    /// B4's verdict (D94 cause, the answers for the route hint, the evaluation id).
    pub fn verdict(&self) -> GateVerdict {
        self.result.verdict(self.evaluation_id)
    }
}

/// A bound, usable `gates` provider.
struct Bound {
    client: LayaClient,
    provider_id: String,
    funding: &'static str,
}

fn cannot_serve(code: &str) -> LayaError {
    LayaError::Unreachable(format!("the gates provider cannot serve ({code})"))
}

/// The `gates` provider of `of`: `Ok(None)` unbound, `Ok(Err(..))` bound but unusable (a gate failure), `Err` a
/// database failure.
async fn provider(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    of: &DesignOf,
) -> ApiResult<Result<Option<Bound>, LayaError>> {
    let mut tx = store::begin_job(&st.db, tenant, job.id).await?;
    let resolved = match llm::resolve(&mut tx, st, tenant, job, Use::Gates, of).await {
        Ok(r) => Ok(r),
        // T12: a process without the provider keyring (a runtime daemon started without PROVIDER_SECRET_KEYS) cannot
        // reach a keyed binding: no Laya here means no gate (unbound, fail open), never a fail-closed handover
        Err(ApiError::Unavailable(UNCONFIGURED, ..)) => Ok(None),
        // BYO: a tenant with no decision_model row is the typed 503 `unconfigured`; it propagates out of
        // `evaluate` instead of silently allowing every gate.
        Err(e @ ApiError::Unavailable("unconfigured", ..)) => return Err(e),
        Err(ApiError::Conflict(code, _)) => Err(cannot_serve(code)),
        Err(ApiError::Unavailable(code, ..)) if code != "unavailable" => Err(cannot_serve(code)),
        Err(e) => return Err(e),
    };
    tx.commit().await?;
    let r = match resolved {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(Ok(None)),
        Err(e) => return Ok(Err(e)),
    };
    let provider_id = r
        .provider_id
        .map_or_else(|| r.service.clone(), |p| p.to_string());
    Ok(
        LayaClient::for_resolved(&r, &st.cfg.connector_policy, tenant)
            .await
            .map(|client| {
                Some(Bound {
                    client,
                    provider_id,
                    funding: r.funding,
                })
            }),
    )
}

/// The metering label of a point's call (`usage_event.use`).
fn usage_label(p: GatePoint) -> &'static str {
    match p {
        GatePoint::P1 => "gate_p1",
        GatePoint::P2 => "gate_p2",
        GatePoint::R1 => "gate_r1",
    }
}

fn clamp_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// One provider call made during a point (for usage metering: every actual model call gets a usage row).
struct CallUse {
    bound: Bound,
    tokens_in: u64,
    tokens_out: u64,
    latency_ms: u64,
    model: Option<String>,
}

impl CallUse {
    fn of(bound: Bound, result: &PointResult) -> Self {
        Self {
            tokens_in: result.input_tokens,
            tokens_out: result.output_tokens,
            latency_ms: result.latency_ms,
            model: result.model.clone(),
            bound,
        }
    }

    fn model_name(&self) -> String {
        self.model
            .clone()
            .unwrap_or_else(|| self.bound.client.model().to_owned())
    }
}

/// Whether `q` is one of the platform R1 questions the dedicated `gate_judge` service judges (F3/F5/F7).
fn is_r1_judge_question(q: &EffGateQuestion) -> bool {
    q.point == GatePoint::R1
        && q.origin == QuestionOrigin::Platform
        && q.kind == GateType::Noul
        && matches!(q.key.as_str(), "F3" | "F5" | "F7")
}

/// Whether `q` is one of the platform P1 safety questions the dedicated `gate_judge` service judges (issue
/// #270: GEMERG, B1, B7, B8, B9, GABUSE, GH; #272: GFRUSTR; #281: IT1). GCREDS stays deterministic on the
/// decision_model path. The judge answers `noul` questions only, so a non-`noul` row of a judge key (e.g. the
/// pre-#272 Laya `score` GFRUSTR row still in `base@v36`) stays on the decision_model path.
fn is_p1_judge_question(q: &EffGateQuestion) -> bool {
    q.point == GatePoint::P1
        && q.origin == QuestionOrigin::Platform
        && q.kind == GateType::Noul
        && p1_judge::P1_JUDGE_KEYS.contains(&q.key.as_str())
}

/// The judge context of a point (issue #289): every platform judge gate the job's effective design carries —
/// enabled or disabled — in the canonical measured key order ([`p1_judge::P1_JUDGE_KEYS`] /
/// [`super::r1_judge::R1_JUDGE_KEYS`]). The judge is asked all of them, so the prompt is the measured prompt
/// for the gate set the design carries and enabling or disabling a gate never changes the verdicts of the
/// others; the engine applies only the asked (enabled) gates' answers.
fn judge_context<'a>(
    questions: &'a [EffGateQuestion],
    point: GatePoint,
) -> Vec<&'a EffGateQuestion> {
    let is_judge: fn(&EffGateQuestion) -> bool = match point {
        GatePoint::R1 => is_r1_judge_question,
        GatePoint::P1 => is_p1_judge_question,
        _ => return Vec::new(),
    };
    let order: &[&str] = match point {
        GatePoint::P1 => &p1_judge::P1_JUDGE_KEYS,
        _ => &super::r1_judge::R1_JUDGE_KEYS,
    };
    let mut out: Vec<&'a EffGateQuestion> = Vec::new();
    for k in order {
        if let Some(q) = questions.iter().find(|q| is_judge(q) && q.key == *k) {
            out.push(q);
        }
    }
    out
}

/// A resolved `gate_judge` binding, or why it cannot serve.
enum JudgeBound {
    /// Usable: the judge client (its own `R1_JUDGE_BUDGET_SECS` budget).
    Usable(Box<Bound>),
    /// No usable registration (absent / unconfigured / token missing / no keyring): fall back to `decision_model`.
    Missing,
    /// Bound but unusable (provider deleted, kind mismatch, unreadable secret): a judge failure (fail closed).
    Failed(LayaError),
}

/// The `gate_judge` provider of the tenant: `Ok(JudgeBound::Missing)` when there is no usable row (fallback to
/// `decision_model`), `Ok(JudgeBound::Failed(..))` when bound but unusable (a gate failure), `Err` a database
/// failure. Resolved in its own short transaction; no transaction is open during the judge call.
async fn judge_provider(st: &AppState, tenant: Uuid, job: &JobRef) -> ApiResult<JudgeBound> {
    let mut tx = store::begin_job(&st.db, tenant, job.id).await?;
    let resolved = match llm::resolve_service(&mut tx, st, tenant, "gate_judge").await {
        Ok(r) => Ok(r),
        // T12: a process without the provider keyring cannot reach a keyed binding; fall back to the
        // decision_model path, which applies the same unbound semantics.
        Err(ApiError::Unavailable(UNCONFIGURED, ..)) => Ok(None),
        // Absent row / missing destination / missing required token: fall back to decision_model for F3/F5/F7.
        Err(ApiError::Unavailable("unconfigured", ..)) => Ok(None),
        Err(ApiError::Unprocessable("token_required", _)) => Ok(None),
        Err(ApiError::Conflict(code, _)) => Err(cannot_serve(code)),
        Err(ApiError::Unavailable(code, ..)) if code != "unavailable" => Err(cannot_serve(code)),
        Err(e) => return Err(e),
    };
    tx.commit().await?;
    let r = match resolved {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(JudgeBound::Missing),
        Err(e) => return Ok(JudgeBound::Failed(e)),
    };
    let provider_id = r
        .provider_id
        .map_or_else(|| r.service.clone(), |p| p.to_string());
    Ok(LayaClient::for_resolved_with_timeout(
        &r,
        &st.cfg.connector_policy,
        tenant,
        r1_judge_budget(),
    )
    .await
    .map(|client| {
        JudgeBound::Usable(Box::new(Bound {
            client,
            provider_id,
            funding: r.funding,
        }))
    })
    .unwrap_or_else(JudgeBound::Failed))
}

/// Run one gate point: select, resolve, ask Laya (one call, within the client's budget), record the usage of every
/// call made and, with `input.log`, write the verdict log. A database failure is an error; a Laya failure is a
/// verdict. Verdicts come only from the tenant's `decision_model` and — for platform R1 F3/F5/F7 and the platform
/// P1 safety gates (issue #270: GEMERG/B1/B7/B8/B9/GABUSE/GH) — the tenant's `gate_judge`; there is no
/// `llm_small` failover or contest.
pub async fn evaluate(st: &AppState, input: EvalInput<'_>) -> ApiResult<GateRun> {
    let sel = select(input.questions, input.point, input.tool);
    let asked: Vec<String> = sel.asked.iter().map(|q| q.key.clone()).collect();
    let mut judge_fallback = false;
    let point = input.point;
    let context = judge_context(input.questions, point);
    let judge_is: Option<fn(&EffGateQuestion) -> bool> = match point {
        GatePoint::R1 => Some(is_r1_judge_question),
        GatePoint::P1 => Some(is_p1_judge_question),
        _ => None,
    };
    if let Some(is_judge) = judge_is
        && !sel.asked.is_empty()
    {
        let (judge_qs, model_qs): (Vec<&EffGateQuestion>, Vec<&EffGateQuestion>) = sel
            .asked
            .iter()
            .copied()
            .partition(|q: &&EffGateQuestion| is_judge(q));
        if !judge_qs.is_empty() {
            match judge_provider(st, input.tenant, input.job).await? {
                JudgeBound::Missing => {
                    tracing::warn!(
                        job = %input.job.key,
                        "gate_judge_unconfigured_fallback_decision_model"
                    );
                    judge_fallback = true;
                }
                judge => {
                    return evaluate_judge_split(
                        st, input, sel, asked, judge, judge_qs, model_qs, context, point,
                    )
                    .await;
                }
            }
        }
    }
    let bound = if sel.asked.is_empty() {
        Ok(None)
    } else {
        provider(st, input.tenant, input.job, input.of).await?
    };
    // T12: an unbound point (a process with no provider keyring, or no questions asked) runs no gate and logs
    // nothing; a tenant with no `decision_model` row is the typed 503 `unconfigured` (propagated above); a bound
    // provider that fails is a verdict (the fail policy decides) — never replaced by another service.
    let primary_bound = !matches!(&bound, Ok(None));
    let state = input.state.clone();
    let mut calls: Vec<CallUse> = Vec::new();
    let result = match bound {
        Err(e) => {
            let mut r = PointResult::failed(&sel.asked, &e);
            evaluate::apply_deterministic_with_context(
                &sel.asked,
                &state,
                input.response_context,
                &mut r,
            );
            r
        }
        Ok(None) => {
            evaluate::evaluate_with_context(None, state, &sel.asked, input.response_context).await
        }
        Ok(Some(b)) => {
            let first = evaluate::evaluate_with_context(
                Some(&b.client),
                state,
                &sel.asked,
                input.response_context,
            )
            .await;
            calls.push(CallUse::of(b, &first));
            first
        }
    };
    finish_evaluate(
        st,
        input,
        sel,
        asked,
        result,
        calls,
        primary_bound,
        judge_fallback,
    )
    .await
}

/// Label a judge failure's `skipped` entries as the gate judge (not the decision model / Laya).
fn relabel_judge_skipped(r: &mut PointResult) {
    let Some(code) = r.error else {
        return;
    };
    let reason = format!("gate judge unavailable ({code})");
    for s in &mut r.skipped {
        s.reason = reason.clone();
    }
}

/// The failed result of the judge part (fail policy from the asked judge questions, `skipped` labelled gate
/// judge).
fn judge_failed(questions: &[&EffGateQuestion], e: &LayaError) -> PointResult {
    let mut r = PointResult::failed(questions, e);
    relabel_judge_skipped(&mut r);
    r
}

/// The judged split run: the point's platform judge questions (R1 F3/F5/F7 or the P1 safety gates) on
/// `gate_judge` and every other question of the point on `decision_model`. The `gate_judge` provider is already
/// resolved; `decision_model` is resolved in its own short transaction when the model subset is non-empty. Both
/// calls run concurrently (`tokio::join!`), their results merge in design order
/// ([`evaluate::merge_point_results`]) and the deterministic safety nets run once after the merge.
#[allow(clippy::too_many_arguments)]
async fn evaluate_judge_split(
    st: &AppState,
    input: EvalInput<'_>,
    sel: Selection<'_>,
    asked: Vec<String>,
    judge: JudgeBound,
    judge_qs: Vec<&EffGateQuestion>,
    model_qs: Vec<&EffGateQuestion>,
    judge_context: Vec<&EffGateQuestion>,
    point: GatePoint,
) -> ApiResult<GateRun> {
    let state = input.state.clone();
    let model_bound = if model_qs.is_empty() {
        None
    } else {
        Some(provider(st, input.tenant, input.job, input.of).await?)
    };
    let judge_primary = !matches!(&judge, JudgeBound::Missing);
    let model_primary = model_bound.as_ref().is_some_and(|b| !matches!(b, Ok(None)));
    let primary_bound = judge_primary || model_primary;

    let judge_state = state.clone();
    let model_state = state.clone();
    let judge_tenant = input.tenant;
    let judge_job = input.job.key.clone();
    let judge_fut = async move {
        match judge {
            JudgeBound::Usable(b) => {
                let b = *b;
                let mut r = evaluate::evaluate_judge(
                    Some(&b.client),
                    judge_state,
                    &judge_qs,
                    &judge_context,
                    point,
                    judge_tenant,
                    &judge_job,
                )
                .await;
                if matches!(r.outcome, Outcome::FailedClosed | Outcome::FailedOpen) {
                    relabel_judge_skipped(&mut r);
                }
                let call = CallUse::of(b, &r);
                (r, Some(call))
            }
            JudgeBound::Failed(e) => (judge_failed(&judge_qs, &e), None),
            JudgeBound::Missing => unreachable!("a missing gate_judge is handled before the split"),
        }
    };
    let model_fut = async move {
        let Some(bound) = model_bound else {
            return (None, None);
        };
        match bound {
            Err(e) => (Some(PointResult::failed(&model_qs, &e)), None),
            Ok(None) => (
                Some(evaluate::evaluate_core(None, model_state, &model_qs).await),
                None,
            ),
            Ok(Some(b)) => {
                let r = evaluate::evaluate_core(Some(&b.client), model_state, &model_qs).await;
                let call = CallUse::of(b, &r);
                (Some(r), Some(call))
            }
        }
    };
    let ((judge_result, judge_call), (model_result, model_call)) =
        tokio::join!(judge_fut, model_fut);

    let mut parts = vec![judge_result];
    if let Some(m) = model_result {
        parts.push(m);
    }
    let mut result = evaluate::merge_point_results(&asked, parts);
    evaluate::apply_deterministic_with_context(
        &sel.asked,
        &state,
        input.response_context,
        &mut result,
    );
    let mut calls = Vec::new();
    if let Some(c) = judge_call {
        calls.push(c);
    }
    if let Some(c) = model_call {
        calls.push(c);
    }
    finish_evaluate(st, input, sel, asked, result, calls, primary_bound, false).await
}

/// Persist one point's usage rows (one per model call made) and its verdict log (the end of [`evaluate`]).
#[allow(clippy::too_many_arguments)]
async fn finish_evaluate(
    st: &AppState,
    input: EvalInput<'_>,
    sel: Selection<'_>,
    asked: Vec<String>,
    mut result: PointResult,
    calls: Vec<CallUse>,
    primary_bound: bool,
    judge_fallback: bool,
) -> ApiResult<GateRun> {
    let has_provider = primary_bound || !calls.is_empty();
    let mut skipped = sel.skipped;
    skipped.append(&mut result.skipped);
    result.skipped = skipped;
    let model = result
        .model
        .clone()
        .or_else(|| calls.last().map(CallUse::model_name));
    // A tenant without a usable `gate_judge` row falls back to `decision_model`; mark the verdict's model so the
    // fallback is visible in `gate_evaluation` and the read model, not only in the warning log.
    let model = if judge_fallback {
        Some(match model {
            Some(m) => format!("{m} (gate_judge unconfigured fallback)"),
            None => "gate_judge unconfigured fallback".to_owned(),
        })
    } else {
        model
    };
    let mut run = GateRun {
        point: input.point,
        model,
        result,
        asked,
        called: !calls.is_empty(),
        evaluation_id: None,
    };
    let logged = input.log.filter(|_| has_provider && !run.asked.is_empty());
    if calls.is_empty() && logged.is_none() {
        return Ok(run);
    }
    let mut tx = store::begin_job(&st.db, input.tenant, input.job.id).await?;
    for c in &calls {
        let usage = LlmUsage {
            provider_id: c.bound.provider_id.clone(),
            model: c.model_name(),
            funding: c.bound.funding.to_owned(),
            tokens_in: clamp_i64(c.tokens_in),
            tokens_out: clamp_i64(c.tokens_out),
            latency_ms: clamp_i64(c.latency_ms),
        };
        let event = UsageEvent {
            job_id: Some(input.job.id),
            source: USAGE_SOURCE,
            use_: usage_label(input.point),
            activity: input.usage.activity,
            conversation_id: input.usage.conversation_id,
            case_id: input.usage.case_id,
            actor: input.usage.actor,
            usage: &usage,
        };
        let metering = MeteringConfig::default();
        match input.usage.eval_run_id {
            Some(run_id) => {
                let event = UsageEvent {
                    use_: crate::eval::report::USE_SUBJECT,
                    ..event
                };
                usage::emit_eval(&mut tx, &metering, &event, run_id).await?
            }
            None => usage::emit(&mut tx, &metering, &event).await?,
        };
    }
    if let Some(at) = logged {
        let entry = LogEntry {
            job: input.job.id,
            case: at.case,
            conversation_id: at.conversation_id,
            case_id: at.case_id,
        };
        run.evaluation_id = Some(log(&mut tx, &entry, &run).await?);
    }
    tx.commit().await?;
    Ok(run)
}

// ---- the verdict log ------------------------------------------------------------------------------------------------

/// Where one logged run belongs.
#[derive(Clone, Copy, Debug)]
pub struct LogEntry<'a> {
    pub job: Uuid,
    /// The design the turn ran: `Live{release_id}` → env `prod` + `release_id`; `Draft{draft_rev}` → env `test` +
    /// `draft_rev`.
    pub case: &'a CaseDesign,
    pub conversation_id: &'a str,
    pub case_id: Option<&'a str>,
}

/// `gate_evaluation.outcome` of a run: `pass` (answered, nothing fired), `fired`, `failed_open`, `failed_closed`,
/// `skipped` (no provider bound). A deterministic R1 fire (the exact F5 email leak) is an answered fire too.
pub fn outcome_text(r: &PointResult) -> &'static str {
    match r.outcome {
        Outcome::Answered if r.answers.iter().any(|a| a.fired) => "fired",
        Outcome::Answered => "pass",
        Outcome::Skipped => "skipped",
        Outcome::FailedOpen => "failed_open",
        Outcome::FailedClosed => "failed_closed",
    }
}

fn decision_text(d: GateDecision) -> &'static str {
    match d {
        GateDecision::Allow => "allow",
        GateDecision::Block => "block",
        GateDecision::Handover => "handover",
    }
}

fn point_text(p: GatePoint) -> &'static str {
    match p {
        GatePoint::P1 => "P1",
        GatePoint::P2 => "P2",
        GatePoint::R1 => "R1",
    }
}

fn action_text(a: GateAction) -> &'static str {
    match a {
        GateAction::Handover => "handover",
        GateAction::Block => "block",
        GateAction::Annotate => "annotate",
        GateAction::OfferHuman => "offer_human",
        GateAction::Confirm => "confirm",
        GateAction::RedactWarn => "redact_warn",
        GateAction::Fallback => "fallback",
        GateAction::RouteHint => "route_hint",
    }
}

/// The `gate_answer` columns of a run, one entry per asked question.
#[derive(Default)]
struct AnswerColumns {
    gate: Vec<String>,
    answer: Vec<Option<String>>,
    value: Vec<Option<String>>,
    measure: Vec<Option<f64>>,
    confidence: Vec<Option<f64>>,
    fired: Vec<bool>,
    unsure: Vec<bool>,
    action: Vec<Option<String>>,
}

fn answer_columns(run: &GateRun) -> AnswerColumns {
    let mut c = AnswerColumns::default();
    let mut seen = BTreeSet::new();
    for a in &run.result.answers {
        seen.insert(a.gate.as_str());
        c.gate.push(a.gate.clone());
        c.answer.push(Some(a.answer.clone()));
        c.value.push(Some(a.value.clone()));
        c.measure.push(run.result.measures.get(&a.gate).copied());
        c.confidence.push(Some(a.confidence));
        c.fired.push(a.fired);
        c.unsure.push(a.unsure);
        c.action.push(a.action.map(|x| action_text(x).to_owned()));
    }
    // a failed point: every asked question, unanswered (the 7-day stats count fail_open / fail_closed per question)
    if matches!(
        run.result.outcome,
        Outcome::FailedOpen | Outcome::FailedClosed
    ) {
        for k in run.asked.iter().filter(|k| !seen.contains(k.as_str())) {
            c.gate.push(k.clone());
            c.answer.push(None);
            c.value.push(None);
            c.measure.push(None);
            c.confidence.push(None);
            c.fired.push(false);
            c.unsure.push(false);
            c.action.push(None);
        }
    }
    c
}

/// Write the verdict log of one runtime gate-point run on `c`, which must be scoped to the job's tenant
/// (`app.current_tenant`; `store::begin_job` scopes the job too): one `gate_evaluation` row and its `gate_answer`
/// rows (answered questions; for a failed point every asked question, unanswered). Stores labels, keys and numbers,
/// never the customer or reply text. Returns the `gate_evaluation.id` (`GateVerdict.evaluation_id`). As
/// `agent_runtime` (0145: SELECT, INSERT) or `agent_app`.
pub async fn log(c: &mut PgConnection, e: &LogEntry<'_>, run: &GateRun) -> ApiResult<i64> {
    let (env, release_id, draft_rev) = match e.case {
        CaseDesign::Live { release_id } => ("prod", release_id.as_deref(), None),
        CaseDesign::Draft { draft_rev } => ("test", None, Some(*draft_rev)),
    };
    let r = &run.result;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO gate_evaluation (job_id, point, env, release_id, draft_rev, conversation_id, case_id, \
                                      outcome, decision, deciding, model, latency_ms, error) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         RETURNING id",
    )
    .bind(e.job)
    .bind(point_text(run.point))
    .bind(env)
    .bind(release_id)
    .bind(draft_rev)
    .bind(e.conversation_id)
    .bind(e.case_id)
    .bind(outcome_text(r))
    .bind(decision_text(r.decision))
    .bind(&r.deciding)
    .bind(run.model.as_deref())
    .bind(i32::try_from(r.latency_ms).unwrap_or(i32::MAX))
    .bind(r.error)
    .fetch_one(&mut *c)
    .await?;
    let a = answer_columns(run);
    if a.gate.is_empty() {
        return Ok(id);
    }
    sqlx::query(
        "INSERT INTO gate_answer (evaluation_id, job_id, gate, answer, value, measure, confidence, fired, unsure, \
                                  action) \
         SELECT $1, $2, u.* \
           FROM unnest($3::text[], $4::text[], $5::text[], $6::float8[], $7::float8[], $8::bool[], $9::bool[], \
                       $10::text[]) AS u",
    )
    .bind(id)
    .bind(e.job)
    .bind(&a.gate)
    .bind(&a.answer)
    .bind(&a.value)
    .bind(&a.measure)
    .bind(&a.confidence)
    .bind(&a.fired)
    .bind(&a.unsure)
    .bind(&a.action)
    .execute(&mut *c)
    .await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::job_design::types::{GateEvalAnswer, GateFail, GateRule};

    fn answer(
        gate: &str,
        fired: bool,
        deterministic: bool,
        action: Option<GateAction>,
    ) -> GateEvalAnswer {
        GateEvalAnswer {
            gate: gate.to_owned(),
            question: "q?".to_owned(),
            kind: GateType::Noul,
            answer: if fired { "true" } else { "false" }.to_owned(),
            value: if fired { "true" } else { "false" }.to_owned(),
            probabilities: Vec::new(),
            confidence: 0.95,
            rule: GateRule {
                fire_when: crate::job_design::types::GateFireWhen::Gte,
                threshold: Some(0.5),
                fire_values: None,
                min_confidence: None,
                margin: None,
            },
            fail: GateFail::Closed,
            safety: false,
            fired,
            unsure: false,
            action,
            deterministic,
        }
    }

    fn result(
        decision: GateDecision,
        outcome: Outcome,
        answers: Vec<GateEvalAnswer>,
    ) -> PointResult {
        PointResult {
            decision,
            outcome,
            deciding: Vec::new(),
            answers,
            measures: BTreeMap::new(),
            skipped: Vec::new(),
            latency_ms: 0,
            error: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    /// `outcome_text` records any fired answer (a model fire, an exact deterministic F5 fire, a GPIILEAK/GUBCLAIM
    /// handover or an annotate fire) as `fired`, a quiet answered point as `pass`, and outages/unbound as their
    /// own labels.
    #[test]
    fn outcome_text_labels_fires_passes_and_failures() {
        let model_fire = result(
            GateDecision::Block,
            Outcome::Answered,
            vec![answer("F3", true, false, Some(GateAction::Block))],
        );
        assert_eq!(outcome_text(&model_fire), "fired");
        let quiet = result(
            GateDecision::Allow,
            Outcome::Answered,
            vec![answer("F3", false, false, None)],
        );
        assert_eq!(outcome_text(&quiet), "pass");
        let det = result(
            GateDecision::Block,
            Outcome::Answered,
            vec![answer("F5", true, true, Some(GateAction::Block))],
        );
        assert_eq!(outcome_text(&det), "fired");
        let leak = result(
            GateDecision::Handover,
            Outcome::Answered,
            vec![answer("GPIILEAK", true, false, Some(GateAction::Handover))],
        );
        assert_eq!(outcome_text(&leak), "fired");
        let commit = result(
            GateDecision::Allow,
            Outcome::Answered,
            vec![answer("GCOMMIT", true, false, Some(GateAction::Annotate))],
        );
        assert_eq!(outcome_text(&commit), "fired");
        let failed_closed = result(GateDecision::Handover, Outcome::FailedClosed, Vec::new());
        let failed_open = result(GateDecision::Allow, Outcome::FailedOpen, Vec::new());
        let skipped = result(GateDecision::Allow, Outcome::Skipped, Vec::new());
        assert_eq!(outcome_text(&failed_closed), "failed_closed");
        assert_eq!(outcome_text(&failed_open), "failed_open");
        assert_eq!(outcome_text(&skipped), "skipped");
    }
}

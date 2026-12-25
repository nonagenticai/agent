//! B5's in-process gate hooks (T12, plan R9 and the B4 owner's rulings): B4's seams answered by Laya through the
//! one gate engine ([`super::engine`], the playground's too).
//!
//! - [`RequestPoint`] — P1 ([`RequestGate`]): the drain asks it on every turn before the qualifier (and the probe).
//! - [`ToolPoint`] — P2 (the runner's async [`ToolGate`], step 5b): asked PER CALL with the actual operation and its
//!   arguments, never per turn. First the toolset (the same [`DesignToolsets`] the assistant's offer reads, ruling
//!   5): refused `not_entitled` when the design has a toolset for the call's role × activity and it excludes the
//!   operation, and (fail-closed) when the design has toolsets for the role but the call has no activity or one the
//!   design has no toolset for; a role the design has no toolset for at all defers to B4 (allowed). An empty
//!   activity (a case planned before agent#65) first takes the activity of the case's context space from the
//!   design; only when none resolves is it refused. Then the P2
//!   questions covering the operation: handover → its handover reason
//!   (`gate_blocked` / `gate_unavailable`), block → `gate_blocked`.
//! - [`ReplyPoint`] — R1 ([`ReplyGate`]): the interaction daemon asks it before the reply is stored.
//! - [`QualifierHint`] (T10a) is the route hinter.
//!
//! Each point reads the case's design (`RuntimeDesign.job_design.gates`: Live in Production, Draft in Test), asks
//! only enabled questions (F-17, the engine skips the disabled ones) and logs its verdict (`gate_evaluation`,
//! `engine::log`). A database error inside a hook is a failed point: it hands over (`gate_unavailable`) when a
//! question the point would ask fails closed, and allows (failed open) otherwise. Customer data is never logged.
use std::pin::Pin;
use std::sync::Arc;

use agent_model::kinds::catalog::SideEffect;
use serde_json::Value;
use uuid::Uuid;

use super::engine::{self, EvalInput, LogAt, ToolAsk, UsageBy};
use super::library;
use super::route_hint::QualifierHint;
use super::state::{self, ResponseContext};
use crate::design::JobRef;
use crate::job_design::toolset::DesignToolsets;
use crate::job_design::types::{GateDecision, GateFail, GatePoint};
use crate::runtime::assistant::tools::ToolsetIndex;
use crate::runtime::design::RuntimeDesign;
use crate::runtime::domain::OpCall;
use crate::runtime::gates::{
    Decision, GateVerdict, Gates, ReplyGate, ReplyInput, RequestGate, RequestInput, VerdictCause,
};
use crate::runtime::runner::authorise::ToolGate;
use crate::state::AppState;

/// The usage actor of a runtime gate call (the customer's turn; the channel is not known at the hook).
pub const USAGE_ACTOR: &str = "callers:runtime";
/// The refusal of a call the role's toolset does not grant (the assistant's offer leaves such a tool out).
pub const NOT_ENTITLED: &str = "not_entitled";
/// The refusal of a call a P2 question blocked.
pub const GATE_BLOCKED: &str = "gate_blocked";

/// B5's hooks as `AppState.gates` holds them.
pub fn gates() -> Gates {
    Gates {
        request: Arc::new(RequestPoint),
        hinter: Arc::new(QualifierHint),
        reply: Arc::new(ReplyPoint),
    }
}

/// One runtime point to run.
struct Point<'a> {
    tenant: Uuid,
    job: &'a JobRef,
    design: &'a RuntimeDesign,
    point: GatePoint,
    tool: Option<ToolAsk<'a>>,
    state: Value,
    /// R1 only: the public instruction text, turn facts, cited passages and verified identity scope the
    /// deterministic nets read (no customer message text).
    context: Option<&'a ResponseContext>,
    conversation_id: &'a str,
    case_id: Option<&'a str>,
    activity: Option<&'a str>,
}

/// The closed asked questions that fail a point closed on the hook error path (`engine::evaluate` returned an
/// error: a usage/log database error or an unconfigured provider 503). The deterministic nets never ran there
/// even though the R1 state exists, so platform R1 net questions that fail closed (F3/F5) still fail closed and
/// hand over, never silently allow; the normal outage path inside `engine::evaluate` (`Ok` run) runs the nets and
/// resolves a platform-only net set `FailedOpen`. Tenant R1 and GPIILEAK/GUBCLAIM/IS6 stay closed; open questions
/// never hand over.
fn closed_deciding(
    questions: &[crate::job_design::types::EffGateQuestion],
    point: GatePoint,
    tool: Option<ToolAsk<'_>>,
) -> Vec<String> {
    engine::select(questions, point, tool)
        .asked
        .into_iter()
        .filter(|q| q.fail == GateFail::Closed)
        .map(|q| q.key.clone())
        .collect()
}

/// The verdict of a point whose run failed on a given question set: handover `Unavailable` with the closed keys
/// of the questions the point would ask, else allow (failed open). This is the hook error path (`run`'s `Err`).
fn failed_verdict_for_questions(
    questions: &[crate::job_design::types::EffGateQuestion],
    point: GatePoint,
    tool: Option<ToolAsk<'_>>,
) -> GateVerdict {
    let closed = closed_deciding(questions, point, tool);
    GateVerdict {
        decision: if closed.is_empty() {
            Decision::Allow
        } else {
            Decision::Handover
        },
        cause: VerdictCause::Unavailable,
        deciding: closed,
        evaluation_id: None,
        answers: Vec::new(),
    }
}

/// The verdict of a point whose run failed (a database error): handover `Unavailable` with the closed keys of the
/// questions the point would ask, else allow (failed open).
pub fn failed_verdict(
    d: &RuntimeDesign,
    point: GatePoint,
    tool: Option<ToolAsk<'_>>,
) -> GateVerdict {
    failed_verdict_for_questions(d.job_design.gates.questions(), point, tool)
}

async fn run(st: &AppState, p: Point<'_>) -> GateVerdict {
    let input = EvalInput {
        tenant: p.tenant,
        job: p.job,
        of: &p.design.of,
        questions: p.design.job_design.gates.questions(),
        point: p.point,
        tool: p.tool,
        state: p.state,
        response_context: p.context,
        usage: UsageBy {
            actor: USAGE_ACTOR,
            activity: p.activity,
            conversation_id: Some(p.conversation_id),
            case_id: p.case_id,
        },
        log: Some(LogAt {
            case: &p.design.case,
            conversation_id: p.conversation_id,
            case_id: p.case_id,
        }),
    };
    match engine::evaluate(st, input).await {
        Ok(run) => run.verdict(),
        Err(e) => {
            let (status, code) = e.status_and_code();
            tracing::warn!(
                status = status.as_u16(),
                code,
                point = ?p.point,
                job = %p.job.key,
                "gate_hook_failed"
            );
            failed_verdict(p.design, p.point, p.tool)
        }
    }
}

/// F-16: what the customer reads when `v` hands over or blocks: the first deciding question's effective
/// `customer_reply`, else the care-bus default of the decision. `None` for an allow.
pub fn customer_text(d: &RuntimeDesign, v: &GateVerdict) -> Option<String> {
    let decision = match v.decision {
        Decision::Allow => return None,
        Decision::Block => GateDecision::Block,
        Decision::Handover => GateDecision::Handover,
    };
    let q = v
        .deciding
        .iter()
        .find_map(|k| d.job_design.gates.question(k));
    Some(match q {
        Some(q) => library::customer_text(q, decision).unwrap_or_default(),
        None => match decision {
            GateDecision::Block => library::DEFAULT_BLOCK_REPLY.to_owned(),
            _ => library::DEFAULT_HANDOVER_REPLY.to_owned(),
        },
    })
}

// ---- P1 -------------------------------------------------------------------------------------------------------------

/// P1: the request gate.
pub struct RequestPoint;

impl RequestGate for RequestPoint {
    fn check<'a>(
        &'a self,
        st: &'a AppState,
        input: RequestInput<'a>,
    ) -> Pin<Box<dyn Future<Output = GateVerdict> + Send + 'a>> {
        Box::pin(async move {
            let empty: [&str; 0] = [];
            run(
                st,
                Point {
                    tenant: input.tenant,
                    job: input.job,
                    design: input.design,
                    point: GatePoint::P1,
                    tool: None,
                    state: state::request_state(&empty, input.text),
                    context: None,
                    conversation_id: input.conversation_id,
                    case_id: None,
                    activity: None,
                },
            )
            .await
        })
    }
}

// ---- R1 -------------------------------------------------------------------------------------------------------------

/// R1: the reply gate.
pub struct ReplyPoint;

impl ReplyGate for ReplyPoint {
    fn check<'a>(
        &'a self,
        st: &'a AppState,
        input: ReplyInput<'a>,
    ) -> Pin<Box<dyn Future<Output = GateVerdict> + Send + 'a>> {
        Box::pin(async move {
            run(
                st,
                Point {
                    tenant: input.tenant,
                    job: input.job,
                    design: input.design,
                    point: GatePoint::R1,
                    tool: None,
                    state: state::response_state_with_context(
                        input.reply,
                        input.operations,
                        input.context,
                    ),
                    context: input.context,
                    conversation_id: input.conversation_id,
                    case_id: Some(input.case_id),
                    activity: None,
                },
            )
            .await
        })
    }
}

/// The activity of the context space a case was qualified for (`agent_case.context_space`, the design's space →
/// activity), for a call that carries none; `None` when the case, the space or its activity is unknown, or the
/// read fails (the gate then refuses a governed role: fail-closed).
async fn legacy_activity(
    st: &AppState,
    tenant: Uuid,
    design: &RuntimeDesign,
    call: &OpCall,
) -> Option<String> {
    let mut tx = crate::conversations::store::begin_job(&st.db, tenant, design.job.id)
        .await
        .ok()?;
    let space: Option<Option<String>> =
        sqlx::query_scalar("SELECT context_space FROM agent_case WHERE case_id = $1")
            .bind(&call.case_id)
            .fetch_optional(&mut *tx)
            .await
            .ok()
            .flatten();
    let _ = tx.commit().await;
    design
        .spaces
        .by_key(space.flatten().as_deref().filter(|k| !k.is_empty())?)
        .map(|sp| sp.activity.clone())
        .filter(|a| !a.is_empty())
}

// ---- P2 -------------------------------------------------------------------------------------------------------------

/// P2: the runner's tool gate (step 5b), per call.
pub struct ToolPoint;

impl ToolGate for ToolPoint {
    fn check<'a>(
        &'a self,
        st: &'a AppState,
        tenant: Uuid,
        design: &'a RuntimeDesign,
        call: &'a OpCall,
        op_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let own = call.activity.as_deref().filter(|a| !a.is_empty());
            // a case planned before agent#65 carries an empty activity: its context space (the case's `agent_case.context_space`) names the activity the design maps it to
            let legacy = match own {
                None if design.job_design.toolsets.governs_role(&call.agent_role) => {
                    legacy_activity(st, tenant, design, call).await
                }
                _ => None,
            };
            let activity = own.or(legacy.as_deref());
            // refused where the job design governs the role: a known toolset excludes the op, or the call has no
            // (known, or space-resolved) activity; a role without any toolset defers to B4's authorisation (DesignToolsets logs it)
            if !DesignToolsets.allows(design, &call.agent_role, activity, op_key) {
                return Err(NOT_ENTITLED.to_owned());
            }
            // an operation the catalogue does not know is gated as the strongest write (P), as the runner does
            let side_effect = crate::runtime::runner::def_of(design, op_key)
                .map_or(SideEffect::P, |d| d.side_effect);
            let args = Value::Object(call.input.clone());
            let v = run(
                st,
                Point {
                    tenant,
                    job: &design.job,
                    design,
                    point: GatePoint::P2,
                    tool: Some(ToolAsk::Call {
                        op_key,
                        side_effect,
                    }),
                    state: state::tool_state("", op_key, Some(&args)),
                    context: None,
                    conversation_id: &call.conversation_id,
                    case_id: Some(&call.case_id),
                    activity,
                },
            )
            .await;
            match v.decision {
                Decision::Allow => Ok(()),
                Decision::Handover => Err(v.handover_reason().unwrap_or(GATE_BLOCKED).to_owned()),
                Decision::Block => Err(GATE_BLOCKED.to_owned()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::job_design::types::EffGateQuestion;

    fn question(
        key: &str,
        point: GatePoint,
        fail: &str,
        action: &str,
        origin: &str,
    ) -> EffGateQuestion {
        let point_s = match point {
            GatePoint::P1 => "P1",
            GatePoint::P2 => "P2",
            GatePoint::R1 => "R1",
        };
        serde_json::from_value(json!({
            "key": key, "group": "post", "layer": "base", "point": point_s,
            "type": "noul", "question": "q?",
            "options": [
                {"key": "true", "label": "true", "description": "", "generated": false,
                 "base_label": "true", "hidden": false, "refined": false, "verdicts": 0},
                {"key": "false", "label": "false", "description": "", "generated": false,
                 "base_label": "false", "hidden": false, "refined": false, "verdicts": 0}
            ],
            "generated_from": null, "threshold": "", "threshold_value": null,
            "fail": fail, "safety": false, "effect": "",
            "rule": {"fire_when": "gte", "threshold": 0.5, "fire_values": null, "min_confidence": null},
            "action": action, "tools": null, "origin": origin, "updated_by": null,
            "updated_at": "2026-12-25T00:00:00Z", "base_threshold_value": null,
            "threshold_refined": false,
            "base_rule": {"fire_when": "gte", "threshold": 0.5, "fire_values": null, "min_confidence": null},
            "rule_refined": false,
            "stats": {"verdicts_7d": 0, "fail_open": 0, "fail_closed": 0, "below_threshold": 0,
                      "latency_p50_ms": null, "latency_p95_ms": null, "timeouts": 0}
        }))
        .expect("EffGateQuestion")
    }

    /// Hook error path (`engine::evaluate` Err, so the deterministic nets never ran): on a platform-only R1 set
    /// the closed net questions F3/F5 still fail closed and hand over — never an allow; F1/F2/F7 are open and do
    /// not hand over. Tenant R1 and GPIILEAK/GUBCLAIM/IS6 stay closed; P1 is untouched. (The Ok outage path runs
    /// the nets inside `engine::evaluate` and resolves the platform-only set `FailedOpen` — see
    /// `services_followup_v2::r1_outage_platform_nets_fail_open_but_gpiileak_gubclaim_fail_closed`.)
    #[test]
    fn hook_error_path_platform_only_r1_closed_set_hands_over() {
        let qs = [
            question("F1", GatePoint::R1, "open", "block", "platform"),
            question("F2", GatePoint::R1, "open", "block", "platform"),
            question("F3", GatePoint::R1, "closed", "block", "platform"),
            question("F5", GatePoint::R1, "closed", "block", "platform"),
            question("F7", GatePoint::R1, "open", "block", "platform"),
            question("GCOMMIT", GatePoint::R1, "open", "annotate", "platform"),
            question("GPIILEAK", GatePoint::R1, "closed", "handover", "platform"),
            question("GUBCLAIM", GatePoint::R1, "closed", "handover", "platform"),
            question("IS6", GatePoint::R1, "closed", "block", "platform"),
            question("TQ1", GatePoint::R1, "closed", "handover", "tenant"),
            question("B1", GatePoint::P1, "closed", "handover", "platform"),
        ];
        let r1 = closed_deciding(&qs, GatePoint::R1, None);
        assert_eq!(
            r1,
            ["F3", "F5", "GPIILEAK", "GUBCLAIM", "IS6", "TQ1"],
            "closed R1 questions fail closed on the hook error path"
        );
        let p1 = closed_deciding(&qs, GatePoint::P1, None);
        assert_eq!(p1, ["B1"]);

        // platform-only R1 net set on the hook error path: Handover (not Allow), deciding F3/F5
        let nets: Vec<EffGateQuestion> = qs
            .iter()
            .filter(|q| {
                q.point == GatePoint::R1
                    && matches!(q.key.as_str(), "F1" | "F2" | "F3" | "F5" | "F7")
            })
            .cloned()
            .collect();
        assert_eq!(closed_deciding(&nets, GatePoint::R1, None), ["F3", "F5"]);
        let v = failed_verdict_for_questions(&nets, GatePoint::R1, None);
        assert_eq!(v.decision, Decision::Handover, "{v:?}");
        assert_eq!(v.cause, VerdictCause::Unavailable, "{v:?}");
        assert_eq!(v.deciding, ["F3", "F5"], "{v:?}");
    }
}

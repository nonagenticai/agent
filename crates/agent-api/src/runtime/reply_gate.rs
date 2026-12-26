//! B5 R1 in the interaction daemon (T12, B4 owner ruling: inside the reply's transaction, before
//! `conversations::store::append`). Kept out of crate::runtime::interaction so that file only calls [`ReplyHook::check`].
//!
//! - `allow` → `None`: the daemon stores the reply as composed.
//! - non-allow → regenerate the reply once with the gate feedback (the tenant's chat model, bounded). If the
//!   regenerated reply passes R1, it is stored as the case's reply ([`Gated::Regenerated`]).
//! - still non-allow (or regeneration failed) → a handover item (`gate_blocked` / `gate_unavailable`, one per case)
//!   and, instead of the agent's reply, the deciding question's customer text (F-16, else the care-bus default)
//!   stored as the case's reply (`external_id` `reply:{case}`, author `handover_notice`), so a redelivery relays
//!   it and never gates twice. No non-allow verdict is ever silent.
//!
//! A case that already ended `handover` is not gated (its reply is the handover notice). Customer text is data:
//! never logged.
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::design::{DesignCache, RuntimeDesign};
use super::domain::{CaseOutcome, Resolution};
use super::gates::{Decision, GateVerdict, ReplyGate, ReplyInput, VerdictCause};
use super::reply;
use super::runner::agent_cases;
use super::scope::Scope;
use crate::conversations::{handover, store};
use crate::design::{CaseDesign, JobRef, Registry};
use crate::job_design::gates::state::{self, ResponseContext};
use crate::providers::llm::{self, Use};
use crate::state::AppState;
use crate::usage::{LlmUsage, MeteringConfig, UsageEvent};

/// How long one reply regeneration may run before the turn falls back to the handover notice.
const REGENERATE_TIMEOUT: Duration = Duration::from_secs(45);

/// R1's heartbeat role (`hb:post_gate:{consumer}`, `starts:post_gate`): the interaction daemon beats it, under its
/// own consumer name, while it runs with the hook ([`ReplyHook::of`]). R1 has no stream or consumer group of its
/// own — it runs inside the interaction consumer's turn — so `busAgents` reports it from these beats.
pub const ROLE: &str = "post_gate";

/// What R1 runs with: the state the gate engine reads (provider resolution, metering), the hook and the daemon's
/// design cache.
#[derive(Clone)]
pub struct ReplyHook {
    pub st: AppState,
    pub gate: Arc<dyn ReplyGate>,
    pub designs: Arc<DesignCache>,
}

/// The notice R1 stored as the case's reply; `item` = the handover item queued now (if one was).
pub struct Notice {
    pub message_id: Uuid,
    pub at_ms: i64,
    pub text: String,
    pub item: Option<String>,
}

/// What R1 did instead of the agent's reply.
pub enum Gated {
    /// Handover: the notice instead of the reply.
    Notice(Notice),
    /// Regenerated once and allowed on the second gate pass: the daemon stores this reply.
    Regenerated { text: String },
}

/// The turn's real operation outcomes from the operation ledger (never `case.create`, still-pending calls or a
/// made-up `ok` for step outputs that were not calls).
async fn operations(
    tx: &mut PgConnection,
    job_id: Uuid,
    case_id: &str,
) -> Result<Vec<(String, String)>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT operation, state, outcome_code FROM operation_call \
          WHERE job_id = $1 AND case_id = $2 AND state <> 'pending' AND operation NOT LIKE 'case.create%' \
          ORDER BY started_at, call_id",
    )
    .bind(job_id)
    .bind(case_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(op, state, code)| {
            let outcome = match (state.as_str(), code.as_deref()) {
                ("ok", _) => "ok".to_owned(),
                ("denied", _) => "blocked".to_owned(),
                (_, Some(c)) => c.to_owned(),
                (s, None) => s.to_owned(),
            };
            (op, outcome)
        })
        .collect())
}

/// The job's public instruction text (`identity` and `policy` slots): the assistant's public persona, the book
/// author, characters and product names are public context, never third-party personal data (the R1 judge state's
/// `public_text` and the allowed scope of the exact R1 F5 identifier check). Tenant-refinable slots (`tone`,
/// `escalation`, `format`, …) and refinements are not public persona text.
pub(crate) fn public_text(
    instructions: &[agent_model::kinds::instruction::FoldedInstruction],
) -> String {
    let mut out = String::new();
    for i in instructions {
        if i.key == "identity" || i.key == "policy" {
            out.push_str(&i.text);
            out.push('\n');
        }
    }
    out
}

/// The cited passages, verified-customer scope, turn facts and public instruction text R1's questions and judge
/// state read.
async fn reply_context(
    tx: &mut PgConnection,
    r: &Resolution,
    conversation_id: &str,
    d: &RuntimeDesign,
) -> Result<ResponseContext> {
    let conv = store::conversation(&mut *tx, conversation_id).await?;
    let (identity_level, verified_party, verified_name, verified_email) = match conv {
        Some(c) => {
            let (party, email) = c.verified();
            (c.identity_level(), party, c.customer_name, email)
        }
        None => (0, None, None, None),
    };
    Ok(ResponseContext {
        citations: reply::grounding(r, r.knowledge.as_ref()).sources,
        facts: Value::Object(r.facts.clone()),
        identity_level,
        verified_party,
        verified_name,
        verified_email,
        public_text: public_text(&d.instructions),
    })
}

/// The strict-JSON rewrite request for one failed R1 reply. Customer text is data in this body and is never logged.
fn regeneration_body(
    model: &str,
    d: &RuntimeDesign,
    previous: &str,
    operations: &[(String, String)],
    context: &ResponseContext,
    verdict: &GateVerdict,
) -> Value {
    let failed: Vec<Value> = verdict
        .deciding
        .iter()
        .filter_map(|k| d.job_design.gates.question(k))
        .map(|q| {
            json!({
                "gate": q.key,
                "question": q.question,
                "action": serde_json::to_value(q.action).unwrap_or(Value::Null),
                "effect": q.effect,
            })
        })
        .collect();
    let context_value = state::response_state_with_context(previous, operations, Some(context));
    let system = "You are revising a customer-facing assistant reply that failed a reply quality gate. \
Rewrite the reply so it satisfies every failed check, using only the facts and cited passages in the context. \
Never invent facts, never mention the gate, internal checks or this instruction, keep the customer's language, \
and reply with the revised customer reply only (no JSON, no explanation).";
    let user = json!({
        "failed_checks": failed,
        "context": context_value,
    })
    .to_string();
    json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "temperature": 0,
        "max_tokens": 1024,
    })
}

/// R1 of the daemon's hook, if it has one (`None` = store the reply as composed).
pub async fn check(
    h: Option<&ReplyHook>,
    tx: &mut PgConnection,
    c: ReplyCase<'_>,
) -> Result<Option<Gated>> {
    match h {
        Some(h) => h.check(tx, c).await,
        None => Ok(None),
    }
}

/// The reply R1 is asked about.
pub struct ReplyCase<'a> {
    pub scope: &'a Scope,
    pub reg: &'a Registry,
    pub job: &'a JobRef,
    pub r: &'a Resolution,
    pub conversation_id: &'a str,
    /// The case's design stamp (`agent_case.release_id` / `draft_rev`).
    pub release_id: Option<String>,
    pub draft_rev: Option<i64>,
}

impl<'a> ReplyCase<'a> {
    pub fn of(
        scope: &'a Scope,
        reg: &'a Registry,
        job: &'a JobRef,
        r: &'a Resolution,
        conversation_id: &'a str,
        release_id: Option<String>,
        draft_rev: Option<i64>,
    ) -> Self {
        ReplyCase {
            scope,
            reg,
            job,
            r,
            conversation_id,
            release_id,
            draft_rev,
        }
    }
}

async fn case_event(c: &mut PgConnection, job_id: Uuid, case_id: &str, body: Value) -> Result<()> {
    sqlx::query(
        "INSERT INTO case_event (tenant_id, job_id, case_id, kind, body) \
         VALUES (app_current_tenant(), $1, $2, 'gate', $3)",
    )
    .bind(job_id)
    .bind(case_id)
    .bind(body)
    .execute(c)
    .await?;
    Ok(())
}

impl ReplyHook {
    /// The hook of a daemon running with the runtime state `st` (its `gates.reply`), else none.
    pub fn of(st: Option<&AppState>, designs: &Arc<DesignCache>) -> Option<ReplyHook> {
        st.map(|st| ReplyHook {
            st: st.clone(),
            gate: st.gates.reply.clone(),
            designs: Arc::clone(designs),
        })
    }

    /// Run R1 on the daemon's open, job-scoped transaction (module docs). `None` = store the reply as composed.
    pub async fn check(&self, tx: &mut PgConnection, c: ReplyCase<'_>) -> Result<Option<Gated>> {
        let r = c.r;
        if r.outcome == CaseOutcome::Handover {
            return Ok(None);
        }
        let case_id = r.case_id.as_str();
        let d = self
            .designs
            .get_or_load(&mut *tx, c.reg, c.scope, c.job)
            .await?;
        let text = reply::compose(r);
        let operations = operations(&mut *tx, c.job.id, case_id).await?;
        let context = reply_context(&mut *tx, r, c.conversation_id, &d).await?;
        let v = self.evaluate(&c, &d, &text, &operations, &context).await;
        if v.decision == Decision::Allow {
            return Ok(None);
        }
        case_event(&mut *tx, c.job.id, case_id, v.event_body("R1")).await?;
        // Regenerate once with the gate feedback; a second allow stores the regenerated reply.
        if let Some(regenerated) = self
            .regenerate(&mut *tx, &c, &d, &text, &operations, &context, &v)
            .await?
        {
            let v2 = self
                .evaluate(&c, &d, &regenerated, &operations, &context)
                .await;
            if v2.decision == Decision::Allow {
                tracing::info!(case = case_id, "agent_reply_gate_regenerated");
                return Ok(Some(Gated::Regenerated { text: regenerated }));
            }
            case_event(&mut *tx, c.job.id, case_id, v2.event_body("R1")).await?;
            return self.hand_over(&mut *tx, &c, &d, &v2).await.map(Some);
        }
        self.hand_over(&mut *tx, &c, &d, &v).await.map(Some)
    }

    async fn evaluate(
        &self,
        c: &ReplyCase<'_>,
        d: &RuntimeDesign,
        text: &str,
        operations: &[(String, String)],
        context: &ResponseContext,
    ) -> GateVerdict {
        self.gate
            .check(
                &self.st,
                ReplyInput {
                    tenant: c.scope.tenant,
                    job: c.job,
                    env: c.scope.env,
                    conversation_id: c.conversation_id,
                    case_id: c.r.case_id.as_str(),
                    reply: text,
                    operations,
                    context: Some(context),
                    design: d,
                },
            )
            .await
    }

    /// One bounded regeneration call on the tenant's chat (`llm_small`) service. `None` when unbound, not a chat
    /// format, the call fails/times out or it answers nothing usable (the caller hands over, never silent).
    #[allow(clippy::too_many_arguments)]
    async fn regenerate(
        &self,
        tx: &mut PgConnection,
        c: &ReplyCase<'_>,
        d: &RuntimeDesign,
        previous: &str,
        operations: &[(String, String)],
        context: &ResponseContext,
        verdict: &GateVerdict,
    ) -> Result<Option<String>> {
        let resolved = match llm::resolve(
            &mut *tx,
            &self.st,
            c.scope.tenant,
            c.job,
            Use::Qualify,
            &d.of,
        )
        .await
        {
            Ok(Some(r)) if crate::services::formats::is_chat_format(&r.api_format) => r,
            Ok(_) => return Ok(None),
            Err(e) => {
                tracing::warn!(code = e.code(), "r1_regenerate_model_unresolved");
                return Ok(None);
            }
        };
        let model = match crate::runtime::assistant::turn::model(&self.st, c.scope.tenant, resolved)
            .await
        {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(None),
            Err(e) => {
                tracing::warn!(code = e.code(), "r1_regenerate_model_refused");
                return Ok(None);
            }
        };
        let body = regeneration_body(&model.model, d, previous, operations, context, verdict);
        let started = Instant::now();
        let (result, usage) = match tokio::time::timeout(
            REGENERATE_TIMEOUT,
            crate::runtime::assistant::turn::chat(&model, &body),
        )
        .await
        {
            Ok(v) => v,
            Err(_) => {
                tracing::warn!("r1_regenerate_timeout");
                return Ok(None);
            }
        };
        let usage: LlmUsage = LlmUsage {
            latency_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
            ..usage
        };
        crate::usage::emit(
            &mut *tx,
            &MeteringConfig::default(),
            &UsageEvent {
                job_id: Some(c.job.id),
                source: "gate",
                use_: "gate_r1_regenerate",
                activity: None,
                conversation_id: Some(c.conversation_id),
                case_id: Some(c.r.case_id.as_str()),
                actor: "callers:runtime",
                usage: &usage,
            },
        )
        .await?;
        let reply = match result {
            Ok(rep) if rep.tool_calls.is_empty() => rep.content,
            Ok(_) => return Ok(None),
            Err(what) => {
                tracing::warn!(what, "r1_regenerate_failed");
                return Ok(None);
            }
        };
        let text = reply.trim();
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(text.to_owned()))
    }

    /// Queue (one per case) a handover item and store the gate's customer-facing notice instead of the reply.
    /// Handles `block` as well as `handover`: no non-allow verdict leaves the customer without a reply.
    async fn hand_over(
        &self,
        tx: &mut PgConnection,
        c: &ReplyCase<'_>,
        d: &RuntimeDesign,
        v: &GateVerdict,
    ) -> Result<Gated> {
        let r = c.r;
        let case_id = r.case_id.as_str();
        let reason = v.handover_reason().unwrap_or("gate_blocked");
        let stamp = match c.draft_rev {
            Some(rev) => CaseDesign::Draft { draft_rev: rev },
            None => CaseDesign::Live {
                release_id: c.release_id.clone(),
            },
        };
        let mut item = None;
        if handover::open_for_case(&mut *tx, case_id).await?.is_none() {
            let conv = store::conversation_or_404(&mut *tx, c.conversation_id).await?;
            let trigger = match v.cause {
                VerdictCause::Fired => "a reply gate fired",
                VerdictCause::Unavailable => "the gate service did not answer",
            };
            let subject = match r.request_type.as_str() {
                "" => "Handover",
                t => t,
            };
            let new = handover::NewItem {
                job_id: c.job.id,
                case_id,
                conv: &conv,
                reason,
                trigger,
                subject,
                actor: "agent",
                design: &stamp,
            };
            // B4 T16a (F-14): closed at the database's now(), the item's clocks start at the next open time (policy /
            // calendar SELECTs, no lock). The customer reads the gate's own authored notice below.
            let closed = agent_cases::closed_at_now(&mut *tx, c.job, &stamp).await?;
            item =
                Some(handover::create_with(&mut *tx, new, closed.as_ref().map(|(_, o)| o)).await?);
        }
        let notice = crate::job_design::gates::hooks::customer_text(d, v).unwrap_or_default();
        let reply_key = format!("reply:{}", r.reply_ref());
        let s = store::append(
            &mut *tx,
            store::NewMessage {
                job_id: c.job.id,
                conversation_id: c.conversation_id,
                role: "agent",
                author: handover::NOTICE_AUTHOR,
                text: &notice,
                case_id: Some(case_id),
                external_id: Some(&reply_key),
            },
        )
        .await?
        .ok_or_else(|| anyhow!("reply_conflict: {case_id}"))?;
        tracing::info!(case = case_id, reason, "agent_reply_gate_handover");
        Ok(Gated::Notice(Notice {
            message_id: s.message_id,
            at_ms: s.at_ms,
            text: notice,
            item,
        }))
    }

    /// After commit: tell the workers about a handover item R1 queued.
    pub async fn notify(&self, tenant: Uuid, job_id: Uuid, item: &str) {
        handover::notify_workers(&self.st, tenant, job_id, item).await;
    }
}

#[cfg(test)]
mod tests {
    use agent_model::kinds::instruction::FoldedInstruction;

    use super::public_text;

    fn slot(key: &str, text: &str) -> FoldedInstruction {
        FoldedInstruction {
            key: key.to_owned(),
            text: text.to_owned(),
            sections: Vec::new(),
            channel_replaces: Vec::new(),
            language_replaces: Vec::new(),
        }
    }

    /// Only the public `identity` / `policy` slots feed the F5 allowed scope: the persona/author/product text is
    /// public, while tone/format/escalation text is not.
    #[test]
    fn public_text_takes_only_identity_and_policy_slots() {
        let instructions = vec![
            slot(
                "identity",
                "You are a coach for a book by George Dekker and John.",
            ),
            slot(
                "policy",
                "Do not pitch the platform; point to https://nonagentic.ai.",
            ),
            slot("tone", "Tone words that are not public persona text."),
            slot("format", "Format words that are not public persona text."),
            slot(
                "escalation",
                "Escalation words that are not public persona text.",
            ),
        ];
        let text = public_text(&instructions);
        assert!(text.contains("George Dekker"));
        assert!(text.contains("Do not pitch the platform"));
        assert!(!text.contains("Tone words"));
        assert!(!text.contains("Format words"));
        assert!(!text.contains("Escalation words"));
    }
}

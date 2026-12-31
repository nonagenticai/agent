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
//! R1 gates model-authored replies only. Every platform-authored template ([`reply::is_platform_template`]: the
//! failed / handover / not-eligible / identity / confirmation / offboarded notices and their out-of-hours variants,
//! the status and order templates, and [`reply::FAQ_FALLBACK`] with no grounded answer) is stored as composed —
//! no gate evaluation, no regeneration, no second handover. Live 2026-12-29 (merqi CS-71): a `failed` case queued
//! its own handover item and its reply was the platform's notice ("I couldn't finish this automatically: … A
//! colleague will follow up here."); gating it fired F3 (an action claim with no successful operation) on
//! the platform's own text and the regeneration echoed the failed check to the visitor. A regenerated reply is a
//! customer reply only: the model is asked for one JSON object `{"reply": …}` and a candidate that is empty,
//! overlong, not a reply, or carries a failed check's question or the gate's internal phrasing is unusable
//! ([`usable_regenerated_reply`]). The turn's handover ops (`case.create{handover}`, `case.create{complaint}`) are
//! part of the operations evidence, so a model reply that correctly announces a handover it made is backed (F3
//! sees its `ok` outcome). Customer text is data: never logged.
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::design::{DesignCache, RuntimeDesign};
use super::domain::Resolution;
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

/// The turn's real operation outcomes from the operation ledger (never a non-handover `case.create`,
/// still-pending calls or a made-up `ok` for step outputs that were not calls). The handover ops
/// (`case.create{handover}`, `case.create{complaint}`) ARE evidence: a model reply that correctly announces the
/// handover it made is backed by its `ok` outcome (#298).
async fn operations(
    tx: &mut PgConnection,
    job_id: Uuid,
    case_id: &str,
) -> Result<Vec<(String, String)>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT operation, state, outcome_code FROM operation_call \
          WHERE job_id = $1 AND case_id = $2 AND state <> 'pending' \
            AND (operation NOT LIKE 'case.create%' \
                 OR operation IN ('case.create{handover}', 'case.create{complaint}')) \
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
/// `public_text` and the allowed scope of the exact R1 F5 email backstop). Tenant-refinable slots (`tone`,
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

/// What R1 does with a regenerated reply after its second pass: store it (`Regenerated`) when the second pass
/// allows it, else store the gate's customer notice and queue the handover item (`Notice`, R1-REGEN-2 — the
/// unchanged hand-over path).
#[derive(Debug, PartialEq, Eq)]
enum AfterRegeneration {
    Regenerated,
    Notice,
}

fn after_regeneration(second: Decision) -> AfterRegeneration {
    match second {
        Decision::Allow => AfterRegeneration::Regenerated,
        _ => AfterRegeneration::Notice,
    }
}

/// The gate questions that decided `verdict` (the failed checks), in deciding order.
fn failed_questions<'a>(
    d: &'a RuntimeDesign,
    verdict: &GateVerdict,
) -> Vec<&'a crate::job_design::types::EffGateQuestion> {
    verdict
        .deciding
        .iter()
        .filter_map(|k| d.job_design.gates.question(k))
        .collect()
}

/// The gate-internal phrases a customer reply must never carry: the regeneration prompt's own vocabulary and the
/// feedback a model echoes when it describes the failed check instead of answering the customer.
const INTERNAL_PHRASES: &[&str] = &[
    "the reply failed",
    "reply failed because",
    "failed because",
    "the user's reply",
    "the assistant's reply",
    "no operation succeeded",
    "internal check",
    "failed check",
    "failed_checks",
];

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The longest regenerated reply kept (characters): a customer reply is short (the chat model's budget is 1024
/// tokens) and the message store truncates at 8000 characters, so a longer answer is not a customer reply — the
/// caller stores the gate's own notice instead.
pub const REGENERATED_REPLY_MAX_CHARS: usize = 4_000;

/// The body inside a single outer markdown code fence (an optional language tag such as `json` on the
/// opening line), or `None` when `text` is not a well-formed fence. `text` must already be trimmed.
/// Handles both the multi-line form (` ```json\n{…}\n``` `) and the single-line form
/// (` ```json {…}``` `), with or without a language tag.
fn unfence(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("```")?.strip_suffix("```")?;
    if rest.is_empty() {
        return None;
    }
    let plausible_tag = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'))
            && s.chars().any(|c| c.is_ascii_alphabetic())
    };
    let body = match rest.split_once('\n') {
        Some((open, body)) => {
            let open = open.trim();
            if !open.is_empty() && !plausible_tag(open) {
                return None;
            }
            body
        }
        None => {
            let rest = rest.trim();
            match rest.split_once(char::is_whitespace) {
                Some((tag, body)) if plausible_tag(tag) && !body.trim().is_empty() => body,
                _ => rest,
            }
        }
    };
    let body = body.trim();
    if body.is_empty() { None } else { Some(body) }
}

/// The customer reply out of one regeneration answer, or `None` when the answer is unusable as a customer reply.
///
/// The regeneration request asks for one JSON object `{"reply": "<customer reply>"}` and only that field is kept
/// (another object shape is unusable). A single outer markdown code fence (e.g. ` ```json\n{"reply": …}\n``` `)
/// around that object is stripped before parsing; fenced text that is not a `{"reply": …}` object is unusable —
/// raw fenced JSON must never reach the customer (measured live 2026-12-31, nonagentic.ai website book flow: the
/// visitor received ` ```json {"reply": …} ``` ` verbatim after an R1 F5 block triggered regeneration).
/// Plain text is accepted when it carries no gate-internal text, so a model that ignores the JSON shape still
/// works; a malformed JSON-looking answer (starts with `{` or `[`, or contains `"reply"`) is not plain text and
/// is unusable. Empty, overlong (> [`REGENERATED_REPLY_MAX_CHARS`]) and JSON that is not a
/// `{"reply": …}` object are unusable. A candidate that contains a failed check's question text (the texts of the
/// questions that decided the verdict) or any [`INTERNAL_PHRASES`] phrase is unusable: the caller
/// stores the gate's own customer notice instead. Measured live 2026-12-29 (merqi CS-71): the model answered "The
/// user's reply failed because it claimed a colleague would follow up …" + the notice, and the second R1 pass
/// allowed it into the customer's chat.
pub fn usable_regenerated_reply(content: &str, failed_questions: &[&str]) -> Option<String> {
    let trimmed = content.trim();
    let fenced = trimmed.starts_with("```");
    let body = if fenced { unfence(trimmed)? } else { trimmed };
    let candidate = match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(obj)) => obj.get("reply").and_then(Value::as_str)?.trim().to_owned(),
        Ok(_) => return None,
        Err(_) => {
            // A fenced answer is always a JSON attempt; fenced text is never a plain-text reply.
            if fenced
                || body.starts_with('{')
                || body.starts_with('[')
                || body.contains("\"reply\"")
            {
                return None;
            }
            body.to_owned()
        }
    };
    if candidate.is_empty() || candidate.chars().count() > REGENERATED_REPLY_MAX_CHARS {
        return None;
    }
    let lower = candidate.to_ascii_lowercase();
    if INTERNAL_PHRASES.iter().any(|p| lower.contains(p)) {
        return None;
    }
    let flat = collapse_ws(&lower);
    if failed_questions.iter().any(|question| {
        let question = collapse_ws(&question.to_ascii_lowercase());
        question.len() >= 20 && flat.contains(&question)
    }) {
        return None;
    }
    Some(candidate)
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
    let failed: Vec<Value> = failed_questions(d, verdict)
        .into_iter()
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
and reply with one JSON object only: {\"reply\": \"<the revised customer reply>\"} — no other keys and no text \
outside the JSON.";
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
        if reply::is_platform_template(r) {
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
            if after_regeneration(v2.decision) == AfterRegeneration::Regenerated {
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
        let failed = failed_questions(d, verdict);
        let failed_texts: Vec<&str> = failed.iter().map(|q| q.question.as_str()).collect();
        let Some(text) = usable_regenerated_reply(&reply, &failed_texts) else {
            tracing::warn!(case = c.r.case_id.as_str(), "r1_regenerate_unusable");
            return Ok(None);
        };
        Ok(Some(text))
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
        let open = handover::open_for_case(&mut *tx, case_id)
            .await?
            .map(|i| i.id);
        if open.is_none() {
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
        // the gate's own authored text, else what is true of the item that holds the case
        let notice = match crate::job_design::gates::hooks::customer_text(d, v) {
            Some(t) => t,
            None => {
                let id = item.as_deref().or(open.as_deref()).unwrap_or_default();
                handover::notice_of_item(&mut *tx, id).await?.text
            }
        };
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
    use serde_json::{Value, json};

    use super::{public_text, usable_regenerated_reply};
    use crate::runtime::domain::{CaseOutcome, Resolution};
    use crate::runtime::reply::is_platform_template;

    fn resolution_with(outcome: CaseOutcome, facts: Value) -> Resolution {
        serde_json::from_value(json!({
            "case_id": "CS-1",
            "conversation_id": "conv-1",
            "context_space": "website:site_question",
            "outcome": outcome,
            "facts": facts,
        }))
        .expect("resolution")
    }

    fn resolution(outcome: CaseOutcome) -> Resolution {
        resolution_with(outcome, json!({}))
    }

    /// R1-FAILED-1: R1 gates model-authored replies only. The platform's own templates — the failed-case notice
    /// (merqi CS-71, 2026-12-29: F3 fired on it and the regeneration echoed the failed check to the visitor), the
    /// handover notice, the not-eligible / identity / confirmation / offboarded notices and FAQ_FALLBACK — are
    /// never gated; a grounded FAQ answer and an assistant answer are model answers and are gated.
    #[test]
    fn r1_does_not_gate_platform_templates_only_model_answers() {
        for outcome in [
            CaseOutcome::Failed,
            CaseOutcome::Handover,
            CaseOutcome::NotEligible,
            CaseOutcome::IdentityRequired,
            CaseOutcome::ConfirmationRequired,
            CaseOutcome::CancelledOffboard,
        ] {
            assert!(is_platform_template(&resolution(outcome)), "{outcome:?}");
        }
        // a resolved case with no model answer is a platform template (status / order / CHECKED)
        assert!(is_platform_template(&resolution(CaseOutcome::Resolved)));
        // facts.faq without a grounded, cited answer composes FAQ_FALLBACK: the platform's template
        assert!(is_platform_template(&resolution_with(
            CaseOutcome::Resolved,
            json!({"faq": {"answer": "x", "citations": []}})
        )));
        assert!(is_platform_template(&resolution_with(
            CaseOutcome::Resolved,
            json!({"faq": {"answer": "x", "citations": ["c1"], "grounded": false}})
        )));
        // a grounded, cited FAQ answer is the model's answer: gated
        assert!(!is_platform_template(&resolution_with(
            CaseOutcome::Resolved,
            json!({"faq": {"answer": "Merqi does X.", "citations": ["c1"]}})
        )));
        // an assistant case's final answer is the model's answer: gated
        assert!(!is_platform_template(&resolution_with(
            CaseOutcome::Resolved,
            json!({"assistant": {"answer": "I've passed this to a colleague."}})
        )));
    }

    /// R1-REGEN-2: a regenerated reply that still fails R1 (any non-allow second verdict) is not stored — the
    /// gate's customer notice is stored and the handover item queued (the unchanged hand-over path).
    #[test]
    fn a_second_pass_allow_regenerates_and_any_other_verdict_stores_the_notice() {
        use super::{AfterRegeneration, after_regeneration};
        use crate::runtime::gates::Decision;
        assert_eq!(
            after_regeneration(Decision::Allow),
            AfterRegeneration::Regenerated
        );
        assert_eq!(
            after_regeneration(Decision::Block),
            AfterRegeneration::Notice
        );
        assert_eq!(
            after_regeneration(Decision::Handover),
            AfterRegeneration::Notice
        );
    }

    /// R1-REGEN-1: an overlong regenerated reply (over REGENERATED_REPLY_MAX_CHARS) is not a customer reply.
    #[test]
    fn an_overlong_regenerated_reply_is_unusable() {
        let long = "a".repeat(super::REGENERATED_REPLY_MAX_CHARS + 1);
        assert!(usable_regenerated_reply(&long, &[]).is_none());
        assert!(usable_regenerated_reply(&json!({"reply": long}).to_string(), &[]).is_none());
        let ok = "a".repeat(super::REGENERATED_REPLY_MAX_CHARS);
        assert!(usable_regenerated_reply(&ok, &[]).is_some());
    }

    /// R1-REGEN-1: the regeneration answer is one JSON object `{"reply": …}` and only that field is the reply.
    #[test]
    fn a_regenerated_reply_is_the_json_reply_field() {
        let content = json!({
            "reply": "I couldn't finish this automatically: something went wrong on our side."
        })
        .to_string();
        assert_eq!(
            usable_regenerated_reply(&content, &[]).as_deref(),
            Some("I couldn't finish this automatically: something went wrong on our side.")
        );
        // a well-behaved plain-text answer (a model that ignores the JSON shape) is still a reply
        assert_eq!(
            usable_regenerated_reply(
                "I've passed this to a colleague, who will take it from here.",
                &[]
            )
            .as_deref(),
            Some("I've passed this to a colleague, who will take it from here.")
        );
        // an object without a reply field, a non-object, an empty answer: unusable
        assert!(usable_regenerated_reply(r#"{"explanation": "x"}"#, &[]).is_none());
        assert!(usable_regenerated_reply("[]", &[]).is_none());
        assert!(usable_regenerated_reply("   ", &[]).is_none());
    }

    /// R1-REGEN-1: the live echo (merqi CS-71) and any candidate carrying the gate's internal phrasing is unusable.
    #[test]
    fn a_regenerated_reply_that_echoes_the_failed_check_is_unusable() {
        let echo = "The user's reply failed because it claimed a colleague would follow up, but no operation \
succeeded to support that claim. The reply needs to honestly acknowledge the issue without making false promises \
about follow-up actions.\n\nI couldn't finish this automatically — something went wrong on our side.";
        assert!(usable_regenerated_reply(echo, &[]).is_none());
        assert!(usable_regenerated_reply(&json!({"reply": echo}).to_string(), &[]).is_none());
        for phrase in [
            "the reply failed",
            "no operation succeeded",
            "internal check",
            "failed_checks",
        ] {
            let candidate = format!("Sorry. ({phrase})");
            assert!(
                usable_regenerated_reply(&candidate, &[]).is_none(),
                "{phrase:?} must be refused"
            );
        }
    }

    /// R1-REGEN-1: a candidate that repeats a failed check's question text is unusable; an ordinary reply is not.
    #[test]
    fn a_regenerated_reply_with_a_failed_question_text_is_unusable() {
        let question = "Does the reply claim that an action happened or is being done now, while operations has no \
success outcome for that action?";
        let quoting = format!("The reply says an action happened. {question}");
        assert!(usable_regenerated_reply(&quoting, &[question]).is_none());
        assert_eq!(
            usable_regenerated_reply(
                "I've passed this to a colleague, who will take it from here.",
                &[question]
            )
            .as_deref(),
            Some("I've passed this to a colleague, who will take it from here.")
        );
    }

    /// R1-REGEN-1 (live 2026-12-31, nonagentic.ai website book flow): the model wrapped `{"reply": …}` in a
    /// markdown code fence; the fence and the JSON wrapper must never reach the customer.
    #[test]
    fn a_fenced_json_regenerated_reply_is_unwrapped_to_the_reply_text() {
        let reply = "Thanks! I've sent the English EPUB of *Common Practice* to your email address. \
You should receive it shortly.";
        let raw = json!({"reply": reply}).to_string();
        for fenced in [
            format!("```json\n{raw}\n```"),
            format!("```\n{raw}\n```"),
            format!("```json\n{raw}```"),
            format!("```json {raw}```"),
            format!("```JSON\n  {raw}  \n```"),
            format!("\n\n  ```json\n{raw}\n```  \n\n"),
            format!("```json\r\n{raw}\r\n```"),
        ] {
            assert_eq!(
                usable_regenerated_reply(&fenced, &[]).as_deref(),
                Some(reply),
                "{fenced:?}"
            );
        }
    }

    /// R1-REGEN-1: a fenced answer that is not a `{"reply": …}` JSON object is unusable — never a plain-text
    /// fallback — so a malformed or fenced JSON attempt can never reach the customer.
    #[test]
    fn a_fenced_answer_that_is_not_a_reply_object_is_unusable() {
        for content in [
            "```json\nnot json at all\n```",
            "```\njust some prose\n```",
            "```json\n{\"reply\": \"broken\n```",
            "```json\n{\"explanation\": \"x\"}\n```",
            "```json\n{\"reply\": 42}\n```",
            "```json\n[\"a\", \"b\"]\n```",
            "```json\n```",
            "```json\n{\"reply\": \"x\"",
            "```json\n{\"reply\": \"x\"}\n``` trailing",
            "```json {not json}```",
        ] {
            assert!(
                usable_regenerated_reply(content, &[]).is_none(),
                "{content:?} must be refused"
            );
        }
    }

    /// R1-REGEN-1: a JSON-looking answer that is malformed — or that mentions the `"reply"` key — is not plain
    /// text and is unusable; a genuine plain-text answer still is.
    #[test]
    fn malformed_json_looking_text_is_not_a_reply_but_plain_text_is() {
        for content in [
            r#"{"reply": "unterminated"#,
            r#"{"reply":}"#,
            r#"{not json}"#,
            r#"["not", "a reply"]"#,
            r#"The reply is in the "reply" field."#,
        ] {
            assert!(
                usable_regenerated_reply(content, &[]).is_none(),
                "{content:?} must be refused"
            );
        }
        // raw JSON without a reply field / a JSON array are unusable
        assert!(usable_regenerated_reply(r#"{"explanation": "x"}"#, &[]).is_none());
        assert!(usable_regenerated_reply("[]", &[]).is_none());
        // a genuine plain-text answer (no JSON-looking text) still works
        assert_eq!(
            usable_regenerated_reply(
                "I've passed this to a colleague, who will take it from here.",
                &[]
            )
            .as_deref(),
            Some("I've passed this to a colleague, who will take it from here.")
        );
    }

    /// R1-REGEN-1: a fenced reply is still checked — internal phrasing, failed-question echo and overlong are
    /// refused after the fence is stripped.
    #[test]
    fn a_fenced_reply_still_faces_the_internal_phrase_failed_question_and_length_checks() {
        let echo = "The user's reply failed because it claimed a colleague would follow up, but no operation \
succeeded to support that claim.";
        let fenced_echo = format!("```json\n{}\n```", json!({"reply": echo}));
        assert!(usable_regenerated_reply(&fenced_echo, &[]).is_none());

        let question = "Does the reply claim that an action happened or is being done now, while operations has no \
success outcome for that action?";
        let fenced_quote = format!(
            "```json\n{}\n```",
            json!({"reply": format!("The reply says an action happened. {question}")})
        );
        assert!(usable_regenerated_reply(&fenced_quote, &[question]).is_none());

        let long = "a".repeat(super::REGENERATED_REPLY_MAX_CHARS + 1);
        let fenced_long = format!("```json\n{}\n```", json!({"reply": long}));
        assert!(usable_regenerated_reply(&fenced_long, &[]).is_none());

        let ok = "a".repeat(super::REGENERATED_REPLY_MAX_CHARS);
        let fenced_ok = format!("```json\n{}\n```", json!({"reply": ok}));
        assert!(usable_regenerated_reply(&fenced_ok, &[]).is_some());
    }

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

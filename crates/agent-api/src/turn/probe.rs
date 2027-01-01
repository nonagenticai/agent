//! `probe_turn` (B4 T9a): one test-env answer to one message, with no side effects, for B8's draft validation
//! (`runDraftValidation`, the validation cuts).
//!
//! The probe runs what a staff test-chat turn runs, in this process: the licence gate, the `RequestGate` hook,
//! qualify (the job's `qualify` binding, one model call, no draft carried between turns), the plan
//! ([`DesignProcedures`] over the design read), then each phase's steps — a read (`R`) through the same executors the
//! runner uses (its registrations, B7's [`ConnectorExecutor`] for instance targets, B4's built-ins) — and finally the
//! reply template ([`compose`]).
//!
//! - **Writes.** By default ([`ProbeOpts::allow_writes`] false) a `W`/`X`/`P` operation is never sent: it is reported
//!   in [`Probe::would_call`] and the plan goes on without its output. With `allow_writes` true the probe uses the
//!   bounded validated-write mode: `surface.show` is dry-run validated against the design's templates and returned as
//!   its normal output with nothing stored or published; a write routed to a **stub** instance in the test env (its
//!   executor replays fixtures and never touches the network or production) runs through the normal executor; any
//!   other write target (a non-stub instance, `agent_cases`, an unknown operation) is never sent and is reported as
//!   `write_probe_unsupported` ([`Probe::write_unsupported`], with an error result for the step and the probe stops
//!   failed there) rather than silently skipped.
//! - **Design.** The caller names it: `CaseDesign::Live{release_id}` reads the job's live design, which must be that
//!   release (a job never released: `release_id: None`), `CaseDesign::Draft{draft_rev}` the working rows, which must
//!   be at that revision. A design that is not (or no longer) the one named answers 409 `design_changed`. The env is
//!   always `test`: the demo stub serves, a prod-only route does not.
//! - **No writes by default.** No `agent_case`, `case_event`, `conversation*`, `operation_call*` or handover row, no
//!   audit row and no Redis key. The only write is one `usage_event` (`source = "validation"`, D56) per model call,
//!   in its own transaction after the probe finished. A probe an eval run makes ([`ProbeOpts::for_eval_run`]) writes
//!   the same one row per call under that run instead (`source = "eval"`, `use = "eval_subject"`).
//! - **Budget.** [`BUDGET`] (20 s, B8-5) for the whole probe; over it → 503 `unavailable` and nothing is stored (the
//!   usage of a probe that ran out of time is not emitted: no answer came of it).
//!
//! The identity level is the staff test chat's ([`KNOWN_CUSTOMER_IDENTITY`]): a validation stands in for a customer the
//! staff member picked. Message text is data: it is never logged.
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use agent_model::kinds::catalog::SideEffect;
use serde_json::{Map, Value, json};

use super::drain::{KNOWN_CUSTOMER_IDENTITY, LicenceGate, gate_block_text, gate_handover_notice};
use super::qualify::{self, Draft, LlmUsage, Outcome};
use super::{REFUSAL_TEXT, TURN_FAILED};
use crate::connectors::routes_store;
use crate::conversations::store;
use crate::design::{CaseDesign, DesignOf, JobRef};
use crate::error::{ApiError, ApiResult};
use crate::job_design::toolset::ROLE_ASSISTANT;
use crate::licensing::gate::VerdictGate;
use crate::providers::llm::{self, Use};
use crate::runtime::Env;
use crate::runtime::assistant;
use crate::runtime::catalog::{OpDef, OperationCatalog};
use crate::runtime::design::RuntimeDesign;
use crate::runtime::domain::{
    CaseOutcome, Plan, QualifiedRequest, Resolution, answered_false, resolve_args,
};
use crate::runtime::gates::{Decision, Gates, RequestInput};
use crate::runtime::orchestrator::{
    DesignProcedures, ProcedureSource, STEP_UP_REQUIRED, case_facts, failure_reason, knowledge_use,
};
use crate::runtime::reply::compose;
use crate::runtime::routes::{DefaultRoutes, ResolvedTarget, RouteQuery};
use crate::runtime::runner::ops::{
    self, ConnectorExecutor, Executors, OpExecutor, OpOutcome, OpRequest, OpState, failed, outcome,
};
use crate::runtime::runner::{
    LIVE_TIMEOUT, STUB_TIMEOUT, authorise, builtin, served_refusal, serves_case_create,
};
use crate::state::AppState;
use crate::tenancy::TenantCtx;

/// The whole probe's budget (B8-5).
pub const BUDGET: Duration = Duration::from_secs(20);

/// The id the probe's request carries where a turn carries its case and conversation (nothing is stored under it).
pub const PROBE_ID: &str = "probe";

/// The usage source of every probe model call (0064 `usage_event_source_check`, D56).
pub const SOURCE: &str = "validation";

/// The outcome code / error of a write the validated-write mode cannot safely execute in a probe.
pub const WRITE_PROBE_UNSUPPORTED: &str = "write_probe_unsupported";

/// The usage of a probe's model calls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub calls: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub latency_ms: i64,
}

impl UsageTotals {
    fn of(calls: &[LlmUsage]) -> UsageTotals {
        UsageTotals {
            calls: u32::try_from(calls.len()).unwrap_or(u32::MAX),
            tokens_in: calls.iter().map(|u| u.tokens_in.max(0)).sum(),
            tokens_out: calls.iter().map(|u| u.tokens_out.max(0)).sum(),
            latency_ms: calls.iter().map(|u| u.latency_ms.max(0)).sum(),
        }
    }
}

/// What the agent would have answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Probe {
    /// The reply the customer would read.
    pub reply: String,
    /// The chunk ids the reply cites (a knowledge step's citations).
    pub cited: Vec<String>,
    /// The W/X/P operations the plan reached but the probe did not send, in plan order (all of them by default; with
    /// [`ProbeOpts::allow_writes`] true, only those it could not run safely).
    pub would_call: Vec<String>,
    /// The W/X/P operations executed in the bounded validated-write mode (`allow_writes` only), in plan order.
    pub writes: Vec<String>,
    /// The W/X/P operations `allow_writes` could not safely execute (`write_probe_unsupported`), in plan order.
    pub write_unsupported: Vec<String>,
    /// The R operations that ran (answered or failed), in plan order.
    pub ran: Vec<String>,
    /// The turn would have been handed over (a gate, no procedure, a required operation not offered, unmet success
    /// criteria).
    pub handover: bool,
    pub usage: UsageTotals,
}

/// How a probe runs: the gate hooks, the executors and the budget ([`ProbeOpts::new`]: what the runtime runs with).
#[derive(Clone)]
pub struct ProbeOpts {
    pub gates: Gates,
    pub executors: Executors,
    pub budget: Duration,
    /// Opt in to the bounded validated-write mode (default false: read-only, every write in `would_call`). Only
    /// dry-run `surface.show` and stub-instance writes run; any other write is `write_probe_unsupported`.
    pub allow_writes: bool,
    /// The eval run the probe is a subject call of: its model calls are metered under that run.
    pub eval_run_id: Option<uuid::Uuid>,
}

impl ProbeOpts {
    /// The gate hooks on `st` (`AppState.gates`), B7's connector executor for instance targets, [`BUDGET`]; writes
    /// stay disabled until [`ProbeOpts::with_writes`] opts in.
    pub fn new(st: &AppState) -> ProbeOpts {
        let instance: Arc<dyn OpExecutor> = Arc::new(ConnectorExecutor::new(st.clone()));
        ProbeOpts {
            gates: st.gates.clone(),
            executors: Executors::default().with_instance(instance),
            budget: BUDGET,
            allow_writes: false,
            eval_run_id: None,
        }
    }

    /// Enable or disable the bounded validated-write mode.
    pub fn with_writes(mut self, allow: bool) -> Self {
        self.allow_writes = allow;
        self
    }

    /// A different per-probe budget (validation runs many probes at once and needs headroom over the runtime's
    /// 20 s default; bounded by the caller's own scenario budget).
    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    /// Meter the probe's model calls under the eval run `run_id` instead of as `validation`.
    pub fn for_eval_run(mut self, run_id: uuid::Uuid) -> Self {
        self.eval_run_id = Some(run_id);
        self
    }
}

/// How a probe handles one non-read (`W`/`X`/`P` or unknown) step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteStep {
    /// Read-only mode or not a write: report the operation in [`Probe::would_call`] and never send it.
    WouldCall,
    /// `surface.show` on the built-in surface target: validate the template and params and return the normal
    /// output without storing or publishing anything.
    SurfaceDryRun,
    /// A write routed to a stub instance in the test env: its executor replays fixtures, never the network or prod.
    StubSandbox,
    /// Nothing safe to execute: report [`WRITE_PROBE_UNSUPPORTED`] instead of silently skipping.
    Unsupported,
}

/// Decide how a probe treats a non-read step: default read-only (`WouldCall`); with `allow_writes` only the
/// dry-run `surface.show` and a stub instance are safe, everything else is `Unsupported`.
pub fn write_step(
    allow_writes: bool,
    known_side_effect: Option<SideEffect>,
    target: &ResolvedTarget,
    stub: bool,
) -> WriteStep {
    if known_side_effect == Some(SideEffect::R) || !allow_writes {
        return WriteStep::WouldCall;
    }
    match (known_side_effect, target) {
        (None, _) => WriteStep::Unsupported,
        (Some(_), ResolvedTarget::Builtin { detail }) if detail.as_deref() == Some("surface") => {
            WriteStep::SurfaceDryRun
        }
        (Some(_), ResolvedTarget::Instance { .. }) if stub => WriteStep::StubSandbox,
        _ => WriteStep::Unsupported,
    }
}

/// Dry-run `surface.show` for the probe: the same template lookup and params validation as the runner's built-in,
/// answering the same `{surface_id, status}` output, but never storing or publishing a surface or frame.
pub fn dry_surface_show(design: &RuntimeDesign, input: &Map<String, Value>) -> OpOutcome {
    let Some(key) = input
        .get("template")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
    else {
        return failed("invalid_input", "surface.show needs a template key.");
    };
    let Some(template) = crate::interaction::SurfaceTemplate::find(&design.surfaces, key) else {
        return failed(
            "unknown_template",
            format!("{key} is not a surface template of this job."),
        );
    };
    let params = match input.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return failed(
                "invalid_input",
                "params is an object of the template's slots.",
            );
        }
    };
    let data = match crate::interaction::surface_template::data_model(template, &params) {
        Ok(d) => d,
        Err(
            crate::interaction::surface_template::Refusal::Template(m)
            | crate::interaction::surface_template::Refusal::Params(m),
        ) => return failed("invalid_input", m),
    };
    let _payload = template.payload(data);
    let mut out = Map::new();
    out.insert("surface_id".into(), json!(template.key));
    out.insert("status".into(), json!("shown"));
    outcome(OpState::Ok, None, None, out)
}

/// One message's test-env answer on `design`, with no side effects (see the module doc).
pub async fn probe_turn(
    st: &AppState,
    acting: &TenantCtx,
    job: &JobRef,
    design: CaseDesign,
    text: &str,
) -> ApiResult<Probe> {
    probe_turn_with(st, acting, job, design, text, &ProbeOpts::new(st)).await
}

/// [`probe_turn`] with `opts` (B5's gate hooks, a test's executors or budget).
pub async fn probe_turn_with(
    st: &AppState,
    acting: &TenantCtx,
    job: &JobRef,
    design: CaseDesign,
    text: &str,
    opts: &ProbeOpts,
) -> ApiResult<Probe> {
    let ran = tokio::time::timeout(opts.budget, run(st, acting, job, &design, text, opts)).await;
    let Ok((answer, calls)) = ran else {
        tracing::warn!(job = %job.key, code = "probe_over_budget", "probe_turn");
        return Err(ApiError::Unavailable(
            "unavailable",
            "The validation turn did not finish in time; try again shortly.".into(),
            Some(5),
        ));
    };
    if !calls.is_empty() {
        let mut tx = store::begin_job(&st.db, acting.tenant, job.id).await?;
        for (label, usage) in &calls {
            let event = crate::usage::UsageEvent {
                job_id: Some(job.id),
                source: SOURCE,
                use_: label,
                activity: None,
                conversation_id: None,
                case_id: None,
                actor: &acting.caller.sub,
                usage,
            };
            match opts.eval_run_id {
                Some(run_id) => {
                    let event = crate::usage::UsageEvent {
                        use_: crate::eval::report::USE_SUBJECT,
                        ..event
                    };
                    crate::usage::emit_eval(&mut tx, &st.cfg.metering, &event, run_id).await?
                }
                None => crate::usage::emit(&mut tx, &st.cfg.metering, &event).await?,
            };
        }
        tx.commit().await?;
    }
    let mut probe = answer?;
    let usages: Vec<LlmUsage> = calls.into_iter().map(|(_, u)| u).collect();
    probe.usage = UsageTotals::of(&usages);
    Ok(probe)
}

/// The assistant probe's prompt: a probe has no web chat session and no recorded conversation locale, so it never
/// selects a language variant or appends a reply-language directive. The job's format/assistant instructions mirror
/// the language the visitor writes in, exactly as a no-locale staff/API turn does.
fn assistant_probe_prompt(design: &RuntimeDesign) -> crate::runtime::prompt::SystemMessage {
    crate::runtime::prompt::assemble(&design.into(), None, None)
}

/// A probe that answers `reply` and ran nothing.
fn answered(reply: impl Into<String>, handover: bool) -> Probe {
    Probe {
        reply: reply.into(),
        handover,
        ..Probe::default()
    }
}

/// The routes a probe of `design` reads: the release snapshot for a Live design, else the working rows.
fn routes_of(design: &CaseDesign) -> routes_store::DesignOf {
    match design {
        CaseDesign::Live { .. } => routes_store::DesignOf::Live,
        CaseDesign::Draft { .. } => routes_store::DesignOf::Draft,
    }
}

/// One metered model call of a probe: its `usage_event.use` label and its usage.
type Metered = (&'static str, LlmUsage);

/// The probe until the reply, plus the usage of every model call it made (emitted by the caller, within budget).
async fn run(
    st: &AppState,
    acting: &TenantCtx,
    job: &JobRef,
    want: &CaseDesign,
    text: &str,
    opts: &ProbeOpts,
) -> (ApiResult<Probe>, Vec<Metered>) {
    let mut calls = Vec::new();
    let out = turn(st, acting, job, want, text, opts, &mut calls).await;
    (out, calls)
}

#[allow(clippy::too_many_arguments)]
async fn turn(
    st: &AppState,
    acting: &TenantCtx,
    job: &JobRef,
    want: &CaseDesign,
    text: &str,
    opts: &ProbeOpts,
    calls: &mut Vec<Metered>,
) -> ApiResult<Probe> {
    let tenant = acting.tenant;
    // gate 2, as a turn: a tenant that is not active gets the neutral text and no model call
    if !VerdictGate.admits(st, tenant).await? {
        return Ok(answered(REFUSAL_TEXT, false));
    }
    let of = match want {
        CaseDesign::Live { .. } => DesignOf::Live,
        CaseDesign::Draft { .. } => DesignOf::Draft,
    };
    let (design, resolved) = {
        let mut tx = store::begin_job(&st.db, tenant, job.id).await?;
        let d = RuntimeDesign::load(&mut tx, &st.design, job, &of).await?;
        let r = llm::resolve(&mut tx, st, tenant, job, Use::Qualify, &of).await?;
        tx.commit().await?;
        (d, r)
    };
    if design.case != *want {
        return Err(ApiError::Conflict(
            "design_changed",
            "The job's design is no longer the one named; read it again and retry.".into(),
        ));
    }
    let verdict = opts
        .gates
        .request
        .check(
            st,
            RequestInput {
                tenant,
                job,
                env: Env::Test,
                conversation_id: PROBE_ID,
                text,
                design: &design,
            },
        )
        .await;
    if verdict.handover_reason().is_some() {
        let eta_minutes = async {
            let mut tx = store::begin_job(&st.db, tenant, job.id).await.ok()?;
            let eta = crate::conversations::handover::eta_minutes_for(&mut tx, job, &of, "normal")
                .await
                .ok()
                .flatten();
            let _ = tx.commit().await;
            eta
        }
        .await;
        let lang = crate::conversations::visitor_text::Lang::of(
            crate::knowledge::kinds::message_language(text, &design.languages, None).as_deref(),
        );
        let notice = gate_handover_notice(&design, &verdict).unwrap_or_else(|| {
            use crate::conversations::visitor_text::{handed_over, handed_over_within};
            match eta_minutes {
                Some(m) => handed_over_within(lang, m),
                None => handed_over(lang).to_owned(),
            }
        });
        return Ok(answered(notice, true));
    }
    if verdict.decision == Decision::Block {
        let locale = crate::knowledge::kinds::message_language(text, &design.languages, None);
        return Ok(answered(
            gate_block_text(&design, &verdict, locale.as_deref()),
            false,
        ));
    }
    let hint = opts.gates.hinter.hint(&verdict, &design);
    let assistant_resolved = resolved.clone();
    let model = match resolved {
        // a person runs the probe: the router attributes the call to them, not to agent's service account
        Some(r) => {
            qualify::model(st, tenant, r.acting_for(Some(acting.caller.sub.as_str()))).await?
        }
        None => None,
    };
    let Some(model) = model else {
        tracing::warn!(code = "qualify_unbound", job = %job.key, "probe_turn");
        return Ok(answered(TURN_FAILED, false));
    };
    let prompt = crate::runtime::prompt::assemble(&(&design).into(), None, None);
    let (extracted, usage) = qualify::extract(
        &model,
        text,
        None,
        &design.spaces,
        &design.settings,
        &prompt,
        None,
    )
    .await;
    calls.push(("qualify", usage));
    let extracted = extracted?;
    // `qualify::step` strips system slots (retail ones, every registered record kind's key and any other lookup key; a live case fills them from the customer context). The probe is a staff
    // dry-run with no customer records to resolve them from, so it keeps the ids the staff message typed and plans the
    // whole procedure; a customer's typed id never reaches a live plan.
    let typed: Vec<(String, String)> = extracted
        .slots
        .iter()
        .filter(|(k, v)| qualify::never_asked(k) && !v.trim().is_empty())
        .map(|(k, v)| (k.clone(), v.trim().to_owned()))
        .collect();
    let named_space = extracted.context_space.clone().unwrap_or_default();
    // the sole-space fallback keeps what the extraction found, even though the classifier named no space
    let slots = extracted.slots.clone();
    let (qualified, _) = qualify::step(None, extracted, &design.spaces, PROBE_ID);
    let d = match qualified {
        Outcome::Unclear => {
            // A one-space job has no menu to offer (the drain's fallback, #135): the message belongs to its only
            // space, deterministically, and the staff dry run keeps the ids the tester typed.
            let Some(space) = qualify::sole_space(&design.spaces) else {
                return Ok(answered(qualify::unclear(&design.spaces), false));
            };
            let mut d = Draft {
                context_space: space.key.clone(),
                slots: Default::default(),
                awaiting: None,
                message_id: Some(PROBE_ID.to_owned()),
            };
            qualify::fold(space, &mut d, slots);
            d.slots.extend(typed);
            d
        }
        Outcome::Ask(slot) => return Ok(answered(qualify::question(&slot, &named_space), false)),
        Outcome::Ready(mut d) => {
            d.slots.extend(typed);
            d
        }
    };
    let Some(space) = design
        .spaces
        .by_key(&d.context_space)
        .filter(|s| !s.area.is_empty())
    else {
        return Ok(answered(qualify::unclear(&design.spaces), false));
    };
    let (release_id, draft_rev) = store::stamp(&design.case);
    let req = QualifiedRequest {
        case_id: PROBE_ID.to_owned(),
        conversation_id: PROBE_ID.to_owned(),
        area: space.area.clone(),
        context_space: space.key.clone(),
        request_type: space.space().to_owned(),
        activity: Some(space.activity.clone()).filter(|a| !a.is_empty()),
        object: None,
        modality: None,
        slots: d.slots,
        customer_id: None,
        identity_level: KNOWN_CUSTOMER_IDENTITY,
        message_id: None,
        initiator_sub: Some(acting.caller.sub.clone()),
        qualified_release_id: release_id,
        qualified_draft_rev: draft_rev,
        route_hint: hint,
        layers: prompt.layers(),
        prompt_warning: prompt.warning.clone(),
        knowledge_first: false,
    };
    let (procedure, phases) = match DesignProcedures.plan(&design, &req) {
        Some(planned) => planned,
        // an activity served by the assistant with no procedure: answer through the assistant model, as the turn does
        None if design.job_design.roles.enabled(ROLE_ASSISTANT) => {
            let Some(r) = assistant_resolved else {
                return Ok(answered(TURN_FAILED, false));
            };
            let Some(am) =
                assistant::turn::model(st, tenant, r.acting_for(Some(acting.caller.sub.as_str())))
                    .await?
            else {
                return Ok(answered(TURN_FAILED, false));
            };
            let activity = Some(space.activity.as_str()).filter(|a| !a.is_empty());
            let tools = assistant::tools::offered(
                &design.catalog,
                &design,
                &crate::job_design::toolset::DesignToolsets,
                ROLE_ASSISTANT,
                activity,
            );
            let audience: String = {
                let mut tx = store::begin_job(&st.db, tenant, job.id).await?;
                sqlx::query_scalar("SELECT audience FROM jobs WHERE id = $1")
                    .bind(job.id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .unwrap_or_default()
            };
            let task = design.job_design.roles.system_prompt(&audience);
            let prompt = assistant_probe_prompt(&design);
            let user = assistant::turn::user_message(&req, Some(text), None);
            let body = assistant::turn::body_with_settings(
                &am.model,
                &prompt,
                task.as_ref(),
                &design.settings,
                &user,
                &[],
                &assistant::tools::specs(&tools),
            );
            let (reply, usage) = assistant::turn::chat(&am, &body).await;
            calls.push((assistant::USAGE_LABEL, usage));
            let Ok(reply) = reply else {
                return Ok(answered(TURN_FAILED, false));
            };
            let mut probe = Probe {
                ran: vec!["assistant".into()],
                ..Probe::default()
            };
            let mut tool_calls: Vec<(String, Map<String, Value>)> = reply
                .tool_calls
                .iter()
                .map(|tc| (tc.name.clone(), tc.arguments.clone()))
                .collect();
            if tool_calls.is_empty()
                && let Some((name, args)) = raw_tool_call(&reply.content)
            {
                tool_calls.push((name, args));
            }
            let content = reply.content.trim();
            if !content.is_empty() && !is_tool_call_json(content) {
                probe.reply = content.to_owned();
            }
            if !tool_calls.is_empty() {
                let exec = Exec {
                    st,
                    opts,
                    tenant,
                    job,
                    design: &design,
                    routes: routes_of(want),
                    question: text,
                    answers: Mutex::new(Vec::new()),
                };
                let level = req.identity_level;
                for (name, args) in &tool_calls {
                    let offered = assistant::tools::by_name(&tools, name);
                    let op_key: Option<String> = match offered {
                        Some(t) => Some(t.op_key.clone()),
                        None if design.catalog.get(name).is_some() => Some(name.clone()),
                        None => design
                            .catalog
                            .keys()
                            .into_iter()
                            .find(|k| assistant::tools::tool_name(k) == name.as_str())
                            .map(str::to_owned),
                    };
                    let Some(op_key) = op_key else {
                        // a tool the design does not offer is refused without a call, as in the runtime loop
                        continue;
                    };
                    let input = match offered {
                        Some(t) => assistant::tools::input_of(t, args),
                        None => args.clone(),
                    };
                    let def = def_of(&design, &op_key);
                    let known_side_effect = def.as_ref().map(|d| d.side_effect);
                    if known_side_effect == Some(SideEffect::R) {
                        if let Ok(_out) = exec.call(&op_key, def.as_ref(), input, level).await? {
                            probe.ran.push(op_key);
                        }
                        continue;
                    }
                    // a write (W/X/P, or an operation the catalogue does not know): never sent in read-only mode
                    if !opts.allow_writes {
                        probe.would_call.push(op_key);
                        continue;
                    }
                    let (target, stub) = exec.target(&op_key).await?;
                    match write_step(true, known_side_effect, &target, stub) {
                        WriteStep::WouldCall => probe.would_call.push(op_key),
                        WriteStep::Unsupported => {
                            probe.would_call.push(op_key.clone());
                            probe.write_unsupported.push(op_key);
                        }
                        WriteStep::SurfaceDryRun => {
                            let _ = dry_surface_show(&design, &input);
                            probe.writes.push(op_key);
                        }
                        WriteStep::StubSandbox => {
                            match exec.call(&op_key, def.as_ref(), input, level).await? {
                                Ok(_) => probe.writes.push(op_key),
                                Err(_) => probe.would_call.push(op_key),
                            }
                        }
                    }
                }
                calls.extend(
                    std::mem::take(
                        &mut *exec.answers.lock().unwrap_or_else(PoisonError::into_inner),
                    )
                    .into_iter()
                    .map(|u| (builtin::USAGE_LABEL, u)),
                );
                if probe.reply.is_empty() && !probe.would_call.is_empty() {
                    probe.reply =
                        format!("The assistant would call: {}.", probe.would_call.join(", "));
                }
            }
            return Ok(probe);
        }
        None => {
            // no procedure serves the request: the turn would be handed over (`out_of_scope`)
            return Ok(answered(
                resolution_reply(&req, None, CaseOutcome::Handover),
                true,
            ));
        }
    };
    let checks = DesignProcedures.checks(&design, &req);
    let plan = Plan {
        procedure,
        design: design.case.clone(),
        phases,
        success_criteria: checks.success_criteria,
        tool_requirements: checks.tool_requirements,
        assistant: None,
    };
    let exec = Exec {
        st,
        opts,
        tenant,
        job,
        design: &design,
        routes: routes_of(want),
        question: text,
        answers: Mutex::new(Vec::new()),
    };
    for op in &plan.tool_requirements {
        if exec.target(op).await?.0 == ResolvedTarget::NotOffered {
            return Ok(answered(
                resolution_reply(&req, Some(&plan), CaseOutcome::Handover),
                true,
            ));
        }
    }
    let mut probe = Probe::default();
    let mut results = Map::new();
    let level = req.identity_level;
    let mut end: Option<(CaseOutcome, Option<String>, Option<String>)> = None;
    'phases: for phase in &plan.phases {
        let mut ctx = results.clone();
        ctx.insert("request".into(), request_ctx(&req));
        let mut stop: Option<(CaseOutcome, Option<String>, Option<String>)> = None;
        for step in &phase.steps {
            let op_key = step.op_key();
            // an operation the catalogue does not know is a write (P), never a read (the runner's rule): only a KNOWN
            // read (or a validated write) reaches the level check below
            let def = def_of(&design, &op_key);
            let known_side_effect = def.as_ref().map(|d| d.side_effect);
            let read = known_side_effect == Some(SideEffect::R);
            let mode = if read {
                WriteStep::WouldCall
            } else if opts.allow_writes {
                let (target, stub) = exec.target(&op_key).await?;
                write_step(true, known_side_effect, &target, stub)
            } else {
                WriteStep::WouldCall
            };
            if !read {
                match mode {
                    WriteStep::WouldCall => {
                        probe.would_call.push(op_key);
                        continue;
                    }
                    WriteStep::Unsupported => {
                        probe.would_call.push(op_key.clone());
                        probe.write_unsupported.push(op_key.clone());
                        results
                            .insert(step.name.clone(), json!({"error": WRITE_PROBE_UNSUPPORTED}));
                        if stop.is_none() {
                            stop = Some((
                                CaseOutcome::Failed,
                                Some(WRITE_PROBE_UNSUPPORTED.to_owned()),
                                Some(format!(
                                    "{op_key}: validated write probe is not supported on this target"
                                )),
                            ));
                        }
                        continue;
                    }
                    WriteStep::SurfaceDryRun | WriteStep::StubSandbox => {}
                }
            }
            let Some(def) = def else {
                // unreachable for a read (def_of returned Some) and for a validated write (write_step refuses an
                // unknown operation); keep the default read-only behaviour as a safe fallback
                probe.would_call.push(op_key);
                continue;
            };
            let need = def.identity_level;
            if authorise::identity(level, need).is_err() {
                // a known customer is never asked for a factor: a step above their level goes to a colleague
                if stop.is_none() {
                    stop = Some((
                        CaseOutcome::Handover,
                        Some(STEP_UP_REQUIRED.to_owned()),
                        None,
                    ));
                }
                continue;
            }
            if !step.preconditions.is_empty() {
                let mut facts = case_facts(&req, &plan, &results, &Default::default());
                facts.identity_level = level;
                let unmet = crate::runtime::conditions::failed(&step.preconditions, &facts);
                if !unmet.is_empty() {
                    let outcome = if step.gate {
                        CaseOutcome::NotEligible
                    } else {
                        CaseOutcome::Handover
                    };
                    if stop.is_none() {
                        stop = Some((outcome, Some("precondition_unmet".into()), None));
                    }
                    continue;
                }
            }
            let input = resolve_args(&step.args, &ctx);
            let out = if mode == WriteStep::SurfaceDryRun {
                dry_surface_show(&design, &input)
            } else {
                match exec.call(&op_key, Some(&def), input, level).await? {
                    Ok(o) => o,
                    // runner step 6b: refused before the call, as the live case is (it hands over)
                    Err(code) => {
                        if stop.is_none() {
                            let code = if code == "identity_required" {
                                STEP_UP_REQUIRED
                            } else {
                                code
                            };
                            stop = Some((CaseOutcome::Handover, Some(code.to_owned()), None));
                        }
                        continue;
                    }
                }
            };
            if read {
                probe.ran.push(op_key.clone());
            } else {
                probe.writes.push(op_key.clone());
            }
            if out.state == OpState::Ok {
                results.insert(step.name.clone(), Value::Object(out.output));
            } else {
                let code = out.outcome_code.clone();
                let reason = failure_reason(&step.operation, code.as_deref());
                if stop.is_none() {
                    stop = Some((CaseOutcome::Failed, code, Some(reason)));
                }
            }
        }
        if stop.is_some() {
            end = stop;
            break 'phases;
        }
        for step in phase.steps.iter().filter(|s| s.gate) {
            let out = results.get(&step.name);
            if answered_false(out) {
                let text = |k: &str| {
                    out.and_then(|o| o.get(k))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                // as the runtime: a rule that cannot decide hands over, its reason stays internal
                if let Some(undecided) =
                    text("outcome").filter(|o| matches!(o.as_str(), "placeholder" | "escalate"))
                {
                    let code = text("code").filter(|c| !c.is_empty()).unwrap_or(undecided);
                    end = Some((CaseOutcome::Handover, Some(code), None));
                    break 'phases;
                }
                let code = text("code").unwrap_or_else(|| "not_eligible".into());
                // as the runtime: only the platform's rule's reason reaches the customer
                let reason = text("reason").filter(|_| step.operation == "rule.evaluate");
                end = Some((CaseOutcome::NotEligible, Some(code), reason));
                break 'phases;
            }
        }
    }
    // KH T7: the knowledge step's synthesis calls are metered with the probe's
    calls.extend(
        std::mem::take(&mut *exec.answers.lock().unwrap_or_else(PoisonError::into_inner))
            .into_iter()
            .map(|u| (builtin::USAGE_LABEL, u)),
    );
    let (outcome, code, reason) = match end {
        Some(e) => e,
        None => {
            let unmet = crate::runtime::conditions::failed(
                &plan.success_criteria,
                &case_facts(&req, &plan, &results, &Default::default()),
            );
            if unmet.is_empty() {
                (CaseOutcome::Resolved, None, None)
            } else {
                (CaseOutcome::Handover, None, None)
            }
        }
    };
    let mut ctx = results.clone();
    ctx.insert("request".into(), request_ctx(&req));
    probe.cited = knowledge_use(&plan, &results, &ctx)
        .map(|k| k.citations)
        .unwrap_or_default();
    probe.handover = outcome == CaseOutcome::Handover;
    let res = Resolution {
        case_id: PROBE_ID.to_owned(),
        conversation_id: PROBE_ID.to_owned(),
        context_space: req.context_space.clone(),
        request_type: req.request_type.clone(),
        outcome,
        code,
        retry_after_s: None,
        reason,
        facts: results,
        procedure: plan.procedure_label(),
        design: Some(plan.design.clone()),
        knowledge: None,
        trace: None,
        out_of_hours: None,
        // the live case would have run every write the plan reached (skipped or validated in the sandbox)
        wrote: !probe.would_call.is_empty() || !probe.writes.is_empty(),
        round: 0,
    };
    probe.reply = compose(&res);
    Ok(probe)
}

/// The reply of a request that ends `outcome` before any step ran.
fn resolution_reply(req: &QualifiedRequest, plan: Option<&Plan>, outcome: CaseOutcome) -> String {
    compose(&Resolution {
        case_id: PROBE_ID.to_owned(),
        conversation_id: PROBE_ID.to_owned(),
        context_space: req.context_space.clone(),
        request_type: req.request_type.clone(),
        outcome,
        code: None,
        retry_after_s: None,
        reason: None,
        facts: Map::new(),
        procedure: plan.and_then(Plan::procedure_label),
        design: plan.map(|p| p.design.clone()),
        knowledge: None,
        trace: None,
        out_of_hours: None,
        wrote: false,
        round: 0,
    })
}

/// The JSON object in a model's content (a fenced block is fine), when it is a raw tool-call payload such as
/// `{"tool": "tool_crm_capture_lead", "input": {...}}` or `{"name": "...", "arguments": {...}}`: never a
/// customer-facing reply. Returns the tool name and its parsed arguments.
pub fn raw_tool_call(text: &str) -> Option<(String, Map<String, Value>)> {
    let mut s = text.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest)
            .trim_start();
        s = rest.strip_suffix("```").map(str::trim_end).unwrap_or(rest);
    }
    if !s.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(s).ok()?;
    let obj = v.as_object()?;
    let args_of = |key: &str| -> Map<String, Value> {
        match obj.get(key) {
            Some(Value::Object(m)) => m.clone(),
            Some(Value::String(s)) => {
                serde_json::from_str::<Map<String, Value>>(s).unwrap_or_default()
            }
            _ => Map::new(),
        }
    };
    if let Some(name) = obj
        .get("tool")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
    {
        let args = ["input", "arguments", "args"]
            .iter()
            .find(|k| obj.contains_key(**k))
            .map(|k| args_of(k))
            .unwrap_or_default();
        return Some((name.to_owned(), args));
    }
    if let Some(f) = obj.get("function").and_then(Value::as_object)
        && let Some(name) = f
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
    {
        let args = match f.get("arguments") {
            Some(Value::Object(m)) => m.clone(),
            Some(Value::String(s)) => {
                serde_json::from_str::<Map<String, Value>>(s).unwrap_or_default()
            }
            _ => Map::new(),
        };
        return Some((name.to_owned(), args));
    }
    if let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        && (obj.contains_key("arguments") || obj.contains_key("input"))
    {
        let args = ["input", "arguments", "args"]
            .iter()
            .find(|k| obj.contains_key(**k))
            .map(|k| args_of(k))
            .unwrap_or_default();
        return Some((name.to_owned(), args));
    }
    None
}

/// Whether `text` is a raw tool-call JSON payload (rejected as a customer reply).
pub fn is_tool_call_json(text: &str) -> bool {
    raw_tool_call(text).is_some()
}

/// The request's slots (and customer) as a step's `$request.*` context (crate::runtime::case::CaseStore::context).
fn request_ctx(req: &QualifiedRequest) -> Value {
    let mut request: Map<String, Value> = req
        .slots
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    if let Some(c) = &req.customer_id {
        request.insert("customer_id".into(), Value::String(c.clone()));
    }
    Value::Object(request)
}

/// The catalogue entry of `op_key`: the exact key, else its base operation (a rule id is a variant the catalogue
/// does not list).
fn def_of(design: &RuntimeDesign, op_key: &str) -> Option<OpDef> {
    design
        .catalog
        .get(op_key)
        .or_else(|| {
            op_key
                .split_once('{')
                .and_then(|(base, _)| design.catalog.get(base))
        })
        .cloned()
}

/// The variant of an operation key (`rule.evaluate{RET-01}` → `RET-01`; none → `""`).
fn variant_of(op_key: &str) -> &str {
    op_key
        .split_once('{')
        .and_then(|(_, v)| v.strip_suffix('}'))
        .unwrap_or("")
}

/// The R10 defaults (read from the embedded connector seed once).
static DEFAULTS: LazyLock<DefaultRoutes> = LazyLock::new(DefaultRoutes::new);

/// One probe's read path: the routes of its design in env `test`, then the runner's executors.
struct Exec<'a> {
    st: &'a AppState,
    opts: &'a ProbeOpts,
    tenant: uuid::Uuid,
    job: &'a JobRef,
    design: &'a RuntimeDesign,
    routes: routes_store::DesignOf,
    /// The probe's message: the question a knowledge step answers (KH T7).
    question: &'a str,
    /// The usage of every knowledge synthesis call (metered with the probe's, KH T7).
    answers: Mutex<Vec<LlmUsage>>,
}

impl Exec<'_> {
    /// The target of `op` (B7's routes of the design, then the defaults) and whether it is a stub instance, in a
    /// short read-only transaction.
    async fn target(&self, op: &str) -> ApiResult<(ResolvedTarget, bool)> {
        let mut tx = store::begin_job(&self.st.db, self.tenant, self.job.id).await?;
        let routes = routes_store::effective(
            &mut tx,
            &self.st.design,
            self.job.id,
            Env::Test.as_str(),
            self.routes,
        )
        .await?;
        let target = match ops::route_for(&routes, op) {
            Some(r) => ops::target_of(&r.target, op),
            None => {
                let q = RouteQuery {
                    tenant: self.tenant,
                    job_id: self.job.id,
                    job_key: self.job.key.clone(),
                    env: Env::Test,
                    op: op.to_owned(),
                };
                DEFAULTS.default_target(&q)
            }
        };
        let stub = match &target {
            ResolvedTarget::Instance { instance_id } => ops::is_stub(&mut tx, instance_id).await?,
            _ => false,
        };
        tx.commit().await?;
        Ok((target, stub))
    }

    /// One read with the runner's step 9 timeout (stub 3 s, else 300 s); `Err(code)` = refused before the call by the
    /// runner's step 6b ([`served_refusal`]: the operation that serves a variant needs inputs or a level the call
    /// lacks), so no executor runs.
    async fn call(
        &self,
        op_key: &str,
        def: Option<&OpDef>,
        inputs: Map<String, Value>,
        level: u8,
    ) -> ApiResult<Result<OpOutcome, &'static str>> {
        let (target, stub) = self.target(op_key).await?;
        // as the runner (F4): a connector case.create never sends a customer_email the call names; a probe has no
        // case party, so the template's service user answers
        let mut req = OpRequest {
            tenant_id: self.tenant,
            job_id: self.job.id,
            operation: op_key.to_owned(),
            env: Env::Test.into(),
            inputs,
            outputs: self
                .design
                .catalog
                .outputs(def.map_or(op_key, |d| d.key.as_str())),
            idempotency_key: String::new(),
            actor: None,
            case_id: None,
        };
        // also when the operation that SERVES the call is a case.create (audit of agent#92)
        if matches!(target, ResolvedTarget::Instance { .. })
            && serves_case_create(&self.opts.executors, &req, &target).await
        {
            req.inputs = ops::with_customer_email(std::mem::take(&mut req.inputs), None);
        }
        // the probe's identified customer holds the channel identity keys in state; an anonymous probe holds none
        let state_keys: std::collections::BTreeSet<String> = if level >= 1 {
            [
                crate::conversations::state::SUBJECT,
                crate::conversations::state::EMAIL,
            ]
            .map(str::to_owned)
            .into()
        } else {
            std::collections::BTreeSet::new()
        };
        if let Some((code, _)) = served_refusal(
            &self.opts.executors,
            &req,
            &target,
            self.design,
            &state_keys,
        )
        .await
        {
            return Ok(Err(code));
        }
        let limit = if stub { STUB_TIMEOUT } else { LIVE_TIMEOUT };
        Ok(Ok(tokio::time::timeout(
            limit,
            self.dispatch(&req, &target),
        )
        .await
        .unwrap_or_else(|_| {
            failed("timeout", format!("{op_key} did not answer in time."))
        })))
    }

    /// A registered executor, else the instance executor (`not_handled` from it is an error: the target was an
    /// instance); `None` for a target no executor runs.
    async fn run_executor(&self, req: &OpRequest, target: &ResolvedTarget) -> Option<OpOutcome> {
        if let Some(x) = self.opts.executors.registered(&req.operation) {
            return Some(x.execute(req, target).await);
        }
        let ResolvedTarget::Instance { instance_id } = target else {
            return None;
        };
        let Some(x) = self.opts.executors.instance() else {
            return Some(failed(
                "connector_misconfigured",
                "No connector executor is registered.",
            ));
        };
        let _permit = ops::instance_permit(req.tenant_id, instance_id).await;
        let o = x.execute(req, target).await;
        Some(if o.state == OpState::NotHandled {
            failed(
                "connector_misconfigured",
                "The routed system did not run the call.",
            )
        } else {
            o
        })
    }

    /// The runner's step 9 for a read: the executor of the target, else B4's built-ins.
    async fn dispatch(&self, req: &OpRequest, target: &ResolvedTarget) -> OpOutcome {
        if let Some(o) = self.run_executor(req, target).await {
            return o;
        }
        match target {
            ResolvedTarget::Builtin { detail } => match detail.as_deref() {
                Some("knowledge") => {
                    let asked = builtin::Asked {
                        operation: &req.operation,
                        channel: None,
                        question: Some(self.question),
                    };
                    // #176: a probe searches the job's primary served language (deterministic hits in a multilingual
                    // store), but the reply is never forced into that language: the visitor's own message decides it.
                    let search_locale = self.design.languages.first().map(String::as_str);
                    let run = builtin::knowledge_with_locales(
                        self.st,
                        self.tenant,
                        self.job,
                        self.design,
                        &asked,
                        &req.inputs,
                        search_locale,
                        None,
                    )
                    .await;
                    self.answers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend(run.usage);
                    run.outcome
                }
                Some("rule") => builtin::rule(self.design, variant_of(&req.operation), &req.inputs),
                _ => failed(
                    "not_offered",
                    format!("{} is not a built-in operation.", req.operation),
                ),
            },
            ResolvedTarget::DeepLink { url } => {
                let mut out = Map::new();
                out.insert("deep_link".into(), Value::String(url.clone()));
                outcome(OpState::Ok, None, None, out)
            }
            // agent_cases only runs writes (`case.create{…}`), which a probe never sends
            ResolvedTarget::Instance { .. }
            | ResolvedTarget::AgentCases
            | ResolvedTarget::NotOffered => failed(
                "not_offered",
                format!("{} is not offered on this job.", req.operation),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::catalog::{OpDef, OperationCatalog};
    use agent_model::kinds::instruction::{FoldedInstruction, InstructionSection};

    /// The assistant probe prompt carries no forced locale: with the job serving `nl` first and language-variant
    /// instructions, the prompt keeps the neutral/English/Dutch text and never narrows to the first language only
    /// (the visitor's own message decides the reply language).
    #[test]
    fn assistant_probe_prompt_does_not_force_the_first_served_language() {
        let mut d = RuntimeDesign::blank(
            JobRef {
                id: uuid::Uuid::nil(),
                key: "coach".into(),
            },
            DesignOf::Draft,
        );
        d.languages = vec!["nl".into(), "en".into()];
        let sec = |layer: &str, text: &str, language: Option<&str>| InstructionSection {
            layer: layer.into(),
            tag: Some("job/coach@v1".into()),
            text: text.into(),
            language: language.map(str::to_owned),
            channel: None,
        };
        d.instructions = vec![FoldedInstruction {
            key: "identity".into(),
            text: "You are a coach.".into(),
            sections: vec![
                sec("job/coach", "You are a coach.", None),
                sec("job/coach/language=en", "You are a coach (EN).", Some("en")),
                sec(
                    "job/coach/language=nl",
                    "Je bent een coach (NL).",
                    Some("nl"),
                ),
            ],
            channel_replaces: Vec::new(),
            language_replaces: vec!["en".into(), "nl".into()],
        }];
        let content = assistant_probe_prompt(&d).content();
        assert!(
            content.contains("You are a coach.") && content.contains("(EN)"),
            "no locale keeps the neutral and English instructions: {content}"
        );
        assert!(
            content.contains("Je bent een coach (NL)."),
            "no locale keeps the Dutch instruction too: {content}"
        );
        assert!(!content.contains("[locale]"), "{content}");
    }

    /// A fake catalogue holding one operation definition.
    struct One(OpDef);

    impl OperationCatalog for One {
        fn get(&self, key: &str) -> Option<&OpDef> {
            (key == self.0.key).then_some(&self.0)
        }
        fn keys(&self) -> Vec<&str> {
            vec![self.0.key.as_str()]
        }
    }

    #[test]
    fn write_step_is_read_only_by_default_and_bounded_when_opted_in() {
        let catalog = One(crate::runtime::catalog::builtin_defs()
            .into_iter()
            .find(|d| d.key == "surface.show")
            .expect("surface.show built-in"));
        let surface = catalog.get("surface.show").expect("the fake catalogue");
        assert_eq!(surface.side_effect, SideEffect::W);
        let surface_target = ResolvedTarget::Builtin {
            detail: Some("surface".into()),
        };
        assert_eq!(
            write_step(false, Some(surface.side_effect), &surface_target, false),
            WriteStep::WouldCall,
            "default probe never writes"
        );
        assert_eq!(
            write_step(true, Some(surface.side_effect), &surface_target, false),
            WriteStep::SurfaceDryRun
        );
        let instance = ResolvedTarget::Instance {
            instance_id: "demo-retail-stub".into(),
        };
        assert_eq!(
            write_step(true, Some(surface.side_effect), &instance, true),
            WriteStep::StubSandbox
        );
        assert_eq!(
            write_step(true, Some(surface.side_effect), &instance, false),
            WriteStep::Unsupported,
            "a live/non-stub instance is never written in a probe"
        );
        assert_eq!(
            write_step(
                true,
                Some(surface.side_effect),
                &ResolvedTarget::AgentCases,
                false
            ),
            WriteStep::Unsupported
        );
        assert_eq!(
            write_step(true, None, &instance, true),
            WriteStep::Unsupported,
            "an unknown operation is a write and never runs"
        );
        let read = crate::runtime::catalog::builtin_defs()
            .into_iter()
            .find(|d| d.key == "knowledge.search")
            .expect("knowledge.search built-in");
        assert_eq!(
            write_step(true, Some(read.side_effect), &surface_target, false),
            WriteStep::WouldCall
        );
    }

    #[test]
    fn surface_dry_run_validates_like_the_runner_without_storing() {
        let template: crate::interaction::SurfaceTemplate = serde_json::from_value(json!({
            "key": "licence_estimate",
            "description": "An estimated licence price",
            "slots": {"seats": {"type": "integer", "required": true, "min": 1.0, "max": 2000.0}},
            "components": [
                {"id": "root", "component": "Card", "child": "col"},
                {"id": "col", "component": "Column", "children": ["title", "seats"]},
                {"id": "title", "component": "Text", "text": "Estimate"},
                {"id": "seats", "component": "Text", "text": {"@path": "/seats"}}
            ]
        }))
        .expect("a valid surface template");
        let mut d = RuntimeDesign::blank(
            JobRef {
                id: uuid::Uuid::nil(),
                key: "web".into(),
            },
            DesignOf::Draft,
        );
        d.surfaces.push(template);
        let mut input = Map::new();
        input.insert("template".into(), json!("licence_estimate"));
        input.insert("params".into(), json!({"seats": 5}));
        let out = dry_surface_show(&d, &input);
        assert_eq!(out.state, OpState::Ok);
        assert_eq!(out.output["surface_id"], "licence_estimate");
        assert_eq!(out.output["status"], "shown");
        let mut unknown = Map::new();
        unknown.insert("template".into(), json!("missing"));
        assert_eq!(
            dry_surface_show(&d, &unknown).outcome_code.as_deref(),
            Some("unknown_template")
        );
        let mut bad = Map::new();
        bad.insert("template".into(), json!("licence_estimate"));
        bad.insert("params".into(), json!({"seats": 0}));
        assert_eq!(
            dry_surface_show(&d, &bad).outcome_code.as_deref(),
            Some("invalid_input")
        );
        assert_eq!(
            dry_surface_show(&d, &Map::new()).outcome_code.as_deref(),
            Some("invalid_input")
        );
    }

    #[test]
    fn usage_totals_sum_every_call() {
        let u = |i, o, ms| LlmUsage {
            tokens_in: i,
            tokens_out: o,
            latency_ms: ms,
            ..LlmUsage::default()
        };
        assert_eq!(UsageTotals::of(&[]), UsageTotals::default());
        assert_eq!(
            UsageTotals::of(&[u(9, 5, 100), u(3, -1, 20)]),
            UsageTotals {
                calls: 2,
                tokens_in: 12,
                tokens_out: 5,
                latency_ms: 120
            }
        );
    }

    #[test]
    fn variant_is_the_braced_part() {
        assert_eq!(variant_of("rule.evaluate{RET-01}"), "RET-01");
        assert_eq!(variant_of("order.read"), "");
    }

    #[test]
    fn raw_tool_call_json_is_recognised_and_parsed() {
        let (name, args) = raw_tool_call(
            r#"{"tool": "tool_crm_capture_lead", "input": {"email": "ada@example.com"}}"#,
        )
        .expect("the evidence raw tool payload");
        assert_eq!(name, "tool_crm_capture_lead");
        assert_eq!(args["email"], "ada@example.com");
        let (name, args) = raw_tool_call(r#"{"name": "capture", "arguments": "{\"a\": 1}"}"#)
            .expect("the name/arguments shape");
        assert_eq!(name, "capture");
        assert_eq!(args["a"], 1);
        assert!(is_tool_call_json(
            "```json\n{\"function\": {\"name\": \"x\", \"arguments\": {}}}\n```"
        ));
        assert!(!is_tool_call_json("Your details are saved."));
        assert!(!is_tool_call_json(
            r#"{"context_space": "retail:order-support:returns", "slots": {}}"#
        ));
    }
}

//! The `tests` area of the J3 board and the `dor_tests` definition-of-ready line (B2 §2.6 "tests: B7 (contract
//! tests), blocks apply: no"; fixture `readinessOf` `dor_tests` / `buildBoard` area `tests` and its go-live gap).
//!
//! It READS the B7 contract results (`connector_contract_result`, one latest row per instance × op, through
//! crate::connectors::routes_store) and never runs a test. Its subjects are the bundle's required Production routes
//! (`requires.routes`) that land on a connector instance in the design checked; built-in, `agent_cases`, deep-link
//! and unrouted operations have nothing to contract-test (the routes area owns unrouted ones). Each subject's
//! B7 cell (crate::connectors::readiness::cell_of) gives its latest result:
//!
//! - `ready` (green, or a platform-tested instance) → proven;
//! - `red`, or an instance that fails every call / no longer exists (`failing`) → failing → `blocked`;
//! - `needs_ok` (a prod W write not yet allowed) → attention → `current` (fixture "1 write unverified
//!   (payment.create) — needs an explicit OK for prod writes");
//! - `unverified` (a prod X/P confirm-back write: the contract test makes no prod call by design; the runtime
//!   confirms each call with the customer and checks it by a read-back) → accepted, never a gap;
//! - `untested` (never run) or a stub ("stubs never count as tested") → pending → `todo`.
//!
//! The line is the worst of them: failing, else attention, else pending, else confirm-back, else `done` "All green".
//! A job with required
//! routes but none on an instance is `todo` "No contract tests — nothing connected" when one is unrouted, else
//! `not_applicable` "Nothing required — no required operation needs a contract test". A job that requires no route
//! (and has no external-system procedure step) reports the area and both the `tests` step and `dor_tests` as
//! `not_applicable`. The `tests` step and `dor_tests` always carry the same status and detail. Any line other than
//! `done` / `not_applicable` is a go-live gap (warning `contract_tests_pending`), never a blocking item.
use std::sync::Arc;

use futures_util::future::BoxFuture;
use sqlx::PgConnection;

use super::board::{NOT_CHECKED, area_shell, job_path, split_route, step};
use super::{
    AreaKey, AreaStatus, Assessment, Blocks, Enforced, Fixer, Readiness, ReadinessContributor,
    ReadinessCx, ReadinessGap, ReadinessStatus,
};
use crate::connectors::opkey::parse_op_key;
use crate::connectors::places;
use crate::connectors::readiness::{RouteCell, cell_of, procedure_ops, runtime_target};
use crate::connectors::resolve::RouteData;
use crate::connectors::routes_store::{self, ExpectedCatalogue};
use crate::error::ApiResult;
use crate::job_design::runtime as job_runtime;
use crate::runtime::routes::ResolvedTarget;
use crate::runtime::scope::Env;

/// The summary / step detail when no required operation needs a contract test.
pub const NOTHING_REQUIRED: &str = "Nothing required — no required operation needs a contract test";

/// Register the contract-tests contributor (one line in crate::readiness::registry).
pub fn register(r: &mut Readiness) {
    r.register(Arc::new(ContractTestsReadiness));
}

/// The `tests` area of the J3 board and the `dor_tests` line.
pub struct ContractTestsReadiness;

impl ReadinessContributor for ContractTestsReadiness {
    fn area(&self) -> AreaKey {
        AreaKey::Tests
    }

    fn assess<'a>(
        &'a self,
        c: &'a mut PgConnection,
        cx: &'a ReadinessCx<'a>,
    ) -> BoxFuture<'a, ApiResult<Assessment>> {
        Box::pin(assess(c, cx))
    }
}

/// What the latest contract result of one subject says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    Green,
    /// A prod X/P write confirmed with the customer and checked by a read-back (by design not prod-written).
    ConfirmBack,
    Pending,
    Attention,
    Failing,
}

/// The outcome of a required Production route's cell; `None` = no instance behind it (nothing to contract-test).
pub fn outcome_of(cell: &RouteCell) -> Option<Outcome> {
    cell.instance.as_ref().map(|_| match cell.state.as_str() {
        "ready" => Outcome::Green,
        "red" | "failing" => Outcome::Failing,
        "needs_ok" => Outcome::Attention,
        "unverified" => Outcome::ConfirmBack,
        _ => Outcome::Pending,
    })
}

/// One subject: `op@env`, its instance and outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub route: String,
    pub instance: String,
    pub outcome: Outcome,
}

/// The `dor_tests` status and detail over `subjects`; `unrouted` = some required route has no target at all.
pub fn line(subjects: &[Subject], unrouted: bool) -> (ReadinessStatus, String) {
    let named = |v: Outcome| {
        subjects
            .iter()
            .filter(|s| s.outcome == v)
            .map(|s| format!("{} on {}", split_route(&s.route).0, s.instance))
            .collect::<Vec<_>>()
    };
    let Some(worst) = subjects.iter().map(|s| s.outcome).max() else {
        return if unrouted {
            (
                ReadinessStatus::Todo,
                "No contract tests \u{2014} nothing connected".to_owned(),
            )
        } else {
            (ReadinessStatus::NotApplicable, NOTHING_REQUIRED.to_owned())
        };
    };
    match worst {
        Outcome::Failing => {
            let xs = named(Outcome::Failing);
            (
                ReadinessStatus::Blocked,
                format!("{} failing: {}", xs.len(), xs.join(", ")),
            )
        }
        Outcome::Attention => {
            let xs = named(Outcome::Attention);
            (
                ReadinessStatus::Current,
                format!(
                    "{} write unverified ({}) \u{2014} needs an explicit OK for prod writes",
                    xs.len(),
                    xs.join(", ")
                ),
            )
        }
        Outcome::Pending => {
            let xs = named(Outcome::Pending);
            (
                ReadinessStatus::Todo,
                format!("{} not run yet: {}", xs.len(), xs.join(", ")),
            )
        }
        Outcome::ConfirmBack => {
            let xs = named(Outcome::ConfirmBack);
            (
                ReadinessStatus::Done,
                format!(
                    "{} confirm-back write{}: each call is confirmed by the customer and checked by a read-back",
                    xs.len(),
                    if xs.len() == 1 { "" } else { "s" }
                ),
            )
        }
        Outcome::Green => (ReadinessStatus::Done, "All green".to_owned()),
    }
}

fn area_status(s: ReadinessStatus) -> AreaStatus {
    match s {
        ReadinessStatus::Done => AreaStatus::Ok,
        ReadinessStatus::Current | ReadinessStatus::Placeholder => AreaStatus::Warn,
        ReadinessStatus::Todo => AreaStatus::Todo,
        ReadinessStatus::Missing | ReadinessStatus::Blocked => AreaStatus::Gap,
        ReadinessStatus::NotApplicable => AreaStatus::NotApplicable,
    }
}

/// Whether a procedure of the design checked has a step (or tool requirement) that needs an external system: its
/// runtime target is an instance or a route it still lacks, never a built-in or the agent's own case store.
async fn has_external_steps(c: &mut PgConnection, cx: &ReadinessCx<'_>) -> ApiResult<bool> {
    let procs = job_runtime::read(&mut *c, cx.reg, cx.compiler, cx.job, &cx.design)
        .await?
        .procedures;
    let ops = procedure_ops(&procs);
    if ops.is_empty() {
        return Ok(false);
    }
    let routes = places::design_routes(&mut *c, cx.reg, cx.job, &cx.design).await?;
    Ok(ops.keys().any(|op| {
        matches!(
            runtime_target(&routes, Env::Prod, op),
            ResolvedTarget::Instance { .. } | ResolvedTarget::NotOffered
        )
    }))
}

async fn assess(c: &mut PgConnection, cx: &ReadinessCx<'_>) -> ApiResult<Assessment> {
    let key = cx.job.key.as_str();
    let mut area = area_shell(AreaKey::Tests, key);
    if cx.requires.routes.is_empty() {
        if !has_external_steps(&mut *c, cx).await? {
            area.status = AreaStatus::NotApplicable;
            area.template_part = "No required operations in Production".to_owned();
            area.summary = NOTHING_REQUIRED.to_owned();
            return Ok(Assessment {
                area,
                blocking: Vec::new(),
                testing: Vec::new(),
                go_live: Vec::new(),
                steps: vec![
                    step(
                        key,
                        "tests",
                        ReadinessStatus::NotApplicable,
                        NOTHING_REQUIRED,
                    ),
                    step(
                        key,
                        "dor_tests",
                        ReadinessStatus::NotApplicable,
                        NOTHING_REQUIRED,
                    ),
                ],
            });
        }
        // External-system procedure steps exist: do not read as "nothing required"; keep the old unchecked state.
        return Ok(Assessment {
            area,
            blocking: Vec::new(),
            testing: Vec::new(),
            go_live: Vec::new(),
            steps: vec![
                step(key, "tests", ReadinessStatus::Todo, NOT_CHECKED),
                step(key, "dor_tests", ReadinessStatus::Todo, NOT_CHECKED),
            ],
        });
    }
    // the routes of the design checked, over the tenant's instances and their latest contract results (live, D69)
    let routes = places::design_routes(&mut *c, cx.reg, cx.job, &cx.design).await?;
    let row = routes_store::job_row(&mut *c, cx.job.id).await?;
    let base = routes_store::view_of(&mut *c, row, ExpectedCatalogue::default(), routes)
        .await?
        .data;
    let (subjects, unrouted) = subjects_of(&base, &cx.requires.routes);
    let (mut status, mut detail) = line(&subjects, unrouted);
    if status == ReadinessStatus::NotApplicable && has_external_steps(&mut *c, cx).await? {
        status = ReadinessStatus::Done;
        detail = "No required operation reaches a connected system: nothing to test".to_owned();
    }
    let green = subjects
        .iter()
        .filter(|s| s.outcome == Outcome::Green)
        .count();
    area.ready = u32::try_from(green).unwrap_or(u32::MAX);
    area.total = u32::try_from(subjects.len()).unwrap_or(u32::MAX);
    area.status = area_status(status);
    if status == ReadinessStatus::NotApplicable {
        area.template_part = "No required operation reaches an external system".to_owned();
    }
    area.summary = detail.clone();
    let href = job_path(key, "/operations");
    let go_live = if matches!(
        status,
        ReadinessStatus::Done | ReadinessStatus::NotApplicable
    ) {
        Vec::new()
    } else {
        vec![ReadinessGap {
            key: "tests".to_owned(),
            area: AreaKey::Tests,
            subject: "contract tests".to_owned(),
            title: "Not every operation is proven against its system".to_owned(),
            why: format!("{detail}. Stubs and unverified writes never count as tested."),
            cause: None,
            blocks: Blocks::GoLive,
            fixer: Fixer::TenantAdmin,
            fix_label: "Review contract tests".to_owned(),
            href,
            enforced_from: Enforced::M4,
        }]
    };
    let steps = vec![
        step(key, "tests", status, detail.clone()),
        step(key, "dor_tests", status, detail),
    ];
    Ok(Assessment {
        area,
        blocking: Vec::new(),
        testing: Vec::new(),
        go_live,
        steps,
    })
}

/// The subjects of `required` (`op@env` keys) over `d`, and whether any required route has no target.
pub fn subjects_of(d: &RouteData, required: &[String]) -> (Vec<Subject>, bool) {
    let mut out = Vec::new();
    let mut unrouted = false;
    for r in required {
        let (op, env) = split_route(r);
        let op = parse_op_key(op);
        if env.is_empty() || op.object.is_empty() {
            continue;
        }
        let cell = cell_of(d, &op, env);
        if cell.state == "unrouted" {
            unrouted = true;
        }
        if let (Some(v), Some(instance)) = (outcome_of(&cell), cell.instance.clone()) {
            out.push(Subject {
                route: r.clone(),
                instance,
                outcome: v,
            });
        }
    }
    (out, unrouted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(route: &str, v: Outcome) -> Subject {
        Subject {
            route: route.to_owned(),
            instance: "shop-prod".to_owned(),
            outcome: v,
        }
    }

    #[test]
    fn the_worst_subject_decides() {
        assert_eq!(line(&[], true).0, ReadinessStatus::Todo);
        assert_eq!(
            line(&[], false),
            (ReadinessStatus::NotApplicable, NOTHING_REQUIRED.to_owned())
        );
        assert_eq!(
            area_status(ReadinessStatus::NotApplicable),
            AreaStatus::NotApplicable
        );
        let green = s("case.read@prod", Outcome::Green);
        assert_eq!(
            line(std::slice::from_ref(&green), false),
            (ReadinessStatus::Done, "All green".to_owned())
        );
        let pending = s("order.read@prod", Outcome::Pending);
        assert_eq!(
            line(&[green.clone(), pending.clone()], false),
            (
                ReadinessStatus::Todo,
                "1 not run yet: order.read on shop-prod".to_owned()
            )
        );
        let attention = s("payment.create@prod", Outcome::Attention);
        assert_eq!(
            line(&[pending.clone(), attention.clone()], false).0,
            ReadinessStatus::Current
        );
        let confirm = s("credential.reset@prod", Outcome::ConfirmBack);
        assert_eq!(
            line(&[green.clone(), confirm.clone()], false),
            (
                ReadinessStatus::Done,
                "1 confirm-back write: each call is confirmed by the customer and checked by a read-back"
                    .to_owned()
            ),
            "a prod X/P confirm-back write is accepted, not a gap"
        );
        assert_eq!(
            line(&[confirm.clone(), pending.clone()], false).0,
            ReadinessStatus::Todo,
            "a pending subject still dominates a confirm-back one"
        );
        let failing = s("case.create{return}@prod", Outcome::Failing);
        assert_eq!(
            line(&[green, pending, attention, confirm, failing], false),
            (
                ReadinessStatus::Blocked,
                "1 failing: case.create{return} on shop-prod".to_owned()
            )
        );
    }
}

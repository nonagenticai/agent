//! B8 T7 + T7a: the job's journey refinements (J4/J5) — the ledger kind `activity` and its writes.
//!
//! **One store (Q-R3 (a)).** A tenant's refinement of a journey activity is a row of B2's `job_overlay_row`, object
//! `activity`, key = the activity key (`<stage>:<name>`); there is no table of B8's own. This module is its ONLY
//! writer (through [`crate::release::overlay::write_activity_row`], which wraps B2's `write_overlay`, so the hashes
//! and conflict decisions are J13's); J13's `refine` / `resolveConflict` answer 409 `edit_on_journey_page` for the
//! object. B2's `base_removed` conflict on an activity is F-43's "activity retired".
//!
//! | refinement | row | item |
//! |---|---|---|
//! | hide | `tombstone` over the base | none |
//! | relabel / card (F-44) of a template activity | `override` over the base (`base_hash`) | sparse `{key, label?, card?}` |
//! | extension | `extension` (no base) | the whole activity (`JourneyActivity`) + `card?` |
//!
//! `card` holds only the fields the tenant changed (`summary`, `examples`, `metric`, `sample_dialogue`) and its own
//! scenario additions (`add_scenarios`, F-55); `scenarios` are the platform's (422 `scenarios_not_refinable`). A hide
//! replaces a relabel / card on the same activity (one row has one kind); relabelling or editing the card of a hidden
//! activity is 409 `hidden`.
//!
//! **The target.** [`ActivityTarget`] is a thin view of that row for the ledger: key `journey:<key>`, `get` / `set` /
//! `proj` are B2's [`Overlay`] at `{object: "activity", key}` (so a discard, rollback or follow-live restores the
//! row exactly, hashes included), `text` is the fixture's (`as the template has it` / `your activity “…”` /
//! `hidden · “…”`) plus `card refined`.
//!
//! **The writes** are the 7 job-scoped routes of `routes/journey.rs` and B4's `draftHandoverProposal`
//! ([`draft_from_handover`]). Each runs in the caller's job-scoped transaction, validates against the job's DRAFT
//! bases (`job_design::base::at`, the bundle's `objects.activity` with the seed's operations) and the tenant's rows,
//! then writes one tracked row (D54: never live on save). They return the job's `draft_rev`.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use agent_model::kinds::journey::{CardScenario, ScenarioStyle};
use agent_model::kinds::{Kind, validate_fields};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::model::{
    ActivityObject, Actor, JourneyActivity, ObjectRole, OperationExpectation, Slug, is_slug,
};
use crate::design::{DesignOf, DesignTarget, DraftRef, JobRef, Place, Registry, Scope, Snap};
use crate::error::{ApiError, ApiResult};
use crate::job_design::base::{self, BaseActivity, Bases};
use crate::release::compile::TemplateCompiler;
use crate::release::overlay::{ACTIVITY, ActivityWrite, base_hash, write_activity_row};
use crate::release::targets::Overlay;
use crate::tenancy::JobCtx;

const TOMBSTONE: &str = "tombstone";
const OVERRIDE: &str = "override";
const EXTENSION: &str = "extension";

/// The fields of a use case card a tenant may refine (F-44); `scenarios` are the platform's.
pub const CARD_FIELDS: [&str; 4] = ["summary", "examples", "metric", "sample_dialogue"];

/// The job-layer card field that ADDS scenarios (F-55): not a field of the `use_case_card` kind (which holds the whole
/// `scenarios` list, never replaced by a tenant), stored beside the refined text fields and appended by the fold.
pub const ADD_SCENARIOS: &str = "add_scenarios";

/// Register the `activity` target (one line in `design::registry()`).
pub fn register(r: &mut Registry) {
    r.register(Arc::new(ActivityTarget));
}

// ---- the ledger target ----------------------------------------------------------------------------------------------

fn key_of(r: &DraftRef) -> &str {
    r.get("key").and_then(Value::as_str).unwrap_or("")
}

/// The overlay place of an `activity` place.
fn overlay_ref(r: &DraftRef) -> DraftRef {
    let mut m = DraftRef::new();
    m.insert("object".to_owned(), Value::String(ACTIVITY.to_owned()));
    m.insert("key".to_owned(), Value::String(key_of(r).to_owned()));
    m
}

/// The tenant's refinement of one journey activity (`job_overlay_row` object `activity`); the value is B2's overlay
/// row `{key, kind, item, base_hash, content_hash, updated_by, updated_at}`.
pub struct ActivityTarget;

impl DesignTarget for ActivityTarget {
    fn kind(&self) -> &'static str {
        "activity"
    }
    fn scope(&self) -> Scope {
        Scope::Job
    }
    fn key(&self, r: &DraftRef) -> String {
        format!("journey:{}", key_of(r))
    }
    fn get<'a>(
        &'a self,
        c: &'a mut PgConnection,
        at: Place<'a>,
        r: &'a DraftRef,
    ) -> BoxFuture<'a, ApiResult<Snap>> {
        Box::pin(async move { Overlay.get(&mut *c, at, &overlay_ref(r)).await })
    }
    fn set<'a>(
        &'a self,
        c: &'a mut PgConnection,
        at: Place<'a>,
        r: &'a DraftRef,
        v: &'a Snap,
    ) -> BoxFuture<'a, ApiResult<()>> {
        Box::pin(async move { Overlay.set(&mut *c, at, &overlay_ref(r), v).await })
    }
    fn places<'a>(
        &'a self,
        c: &'a mut PgConnection,
        at: Place<'a>,
    ) -> BoxFuture<'a, ApiResult<Option<Vec<DraftRef>>>> {
        Box::pin(async move {
            let job = at.job.ok_or_else(|| {
                ApiError::Internal(anyhow::anyhow!(
                    "the activity target is read and written at a job place"
                ))
            })?;
            let keys: Vec<String> = sqlx::query_scalar(
                "SELECT key FROM job_overlay_row WHERE job_id = $1 AND object = $2 ORDER BY key",
            )
            .bind(job.id)
            .bind(ACTIVITY)
            .fetch_all(&mut *c)
            .await?;
            Ok(Some(
                keys.into_iter()
                    .map(|k| {
                        let mut m = DraftRef::new();
                        m.insert("key".to_owned(), Value::String(k));
                        m
                    })
                    .collect(),
            ))
        })
    }
    fn proj(&self, v: &Snap) -> Value {
        Overlay.proj(v)
    }
    fn text(&self, v: &Snap, _r: &DraftRef) -> Option<String> {
        let Some(row) = v.as_ref().filter(|x| !x.is_null()) else {
            return Some("as the template has it".to_owned());
        };
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
        let item = row.get("item");
        let label = item
            .and_then(|i| i.get("label"))
            .and_then(Value::as_str)
            .filter(|l| !l.is_empty());
        let card = item.is_some_and(|i| i.get("card").is_some_and(|c| !c.is_null()));
        if kind == TOMBSTONE {
            return Some("hidden".to_owned());
        }
        let mut parts: Vec<String> = Vec::new();
        if kind == EXTENSION {
            parts.push(match label {
                Some(l) => format!("your activity “{l}”"),
                None => "your activity".to_owned(),
            });
        } else if let Some(l) = label {
            parts.push(format!("“{l}”"));
        }
        if card {
            parts.push("card refined".to_owned());
        }
        Some(parts.join(" · "))
    }
}

// ---- reading the job's activities -----------------------------------------------------------------------------------

/// A tenant's `activity` row, as the writes read it.
struct Row {
    kind: String,
    item: Map<String, Value>,
    base_hash: Option<String>,
}

/// The job's DRAFT bases and the tenant's activity rows, read under the job lock.
struct State {
    bases: Arc<Bases>,
    rows: BTreeMap<String, Row>,
}

async fn load(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
) -> ApiResult<State> {
    sqlx::query("SELECT 1 FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(j.job_id)
        .execute(&mut *c)
        .await?;
    let jr = JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    };
    let bases = base::at(&mut *c, reg, compiler, &jr, &DesignOf::Draft).await?;
    let stored: Vec<(String, String, Option<Value>, Option<String>)> = sqlx::query_as(
        "SELECT key, kind, item, base_hash FROM job_overlay_row WHERE job_id = $1 AND object = $2 ORDER BY key",
    )
    .bind(j.job_id)
    .bind(ACTIVITY)
    .fetch_all(&mut *c)
    .await?;
    let rows = stored
        .into_iter()
        .map(|(key, kind, item, base_hash)| {
            let item = match item {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            (
                key,
                Row {
                    kind,
                    item,
                    base_hash,
                },
            )
        })
        .collect();
    Ok(State { bases, rows })
}

fn activity_not_found(key: &str) -> ApiError {
    ApiError::Missing("activity_not_found", format!("No template activity {key}."))
}

fn hidden(key: &str) -> ApiError {
    ApiError::Conflict("hidden", format!("{key} is hidden; restore it first."))
}

fn not_refined(what: String) -> ApiError {
    ApiError::Conflict("not_refined", what)
}

fn base_label(a: &BaseActivity) -> Option<&str> {
    a.item.get("label").and_then(Value::as_str)
}

/// `object.verb{variant}` (fixture `opLabel`).
fn op_label(op: &str, variant: Option<&str>) -> String {
    match variant {
        Some(v) => format!("{op}{{{v}}}"),
        None => op.to_owned(),
    }
}

fn required_ops_of_base(a: &BaseActivity) -> Vec<String> {
    a.ops
        .iter()
        .filter(|o| o.required)
        .map(|o| op_label(&o.op, o.variant.as_deref()))
        .collect()
}

/// The required operations an extension item declares (`operations: [{op, variant, required}]`).
fn required_ops_of_item(item: &Map<String, Value>) -> Vec<String> {
    item.get("operations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|o| o.get("required") == Some(&Value::Bool(true)))
        .filter_map(|o| {
            let op = o.get("op")?.as_str()?;
            Some(op_label(op, o.get("variant").and_then(Value::as_str)))
        })
        .collect()
}

/// A sparse override that has nothing left but its key is no refinement: the row goes.
fn sparse(item: Map<String, Value>, base_hash: String) -> ActivityWrite {
    if item.keys().all(|k| k == "key") {
        ActivityWrite::Remove
    } else {
        ActivityWrite::Override {
            item: Value::Object(item),
            base_hash,
        }
    }
}

fn only_key(key: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("key".to_owned(), Value::String(key.to_owned()));
    m
}

/// SEAM (T5): is `stage` out of scope for this job — the effective `stage_scope` rows of its pinned department
/// layers (D107)? The job journey's fold answers it; until that lands no stage is out of scope, so
/// `stage_out_of_scope` cannot fire yet.
async fn stage_out_of_scope(
    _c: &mut PgConnection,
    _bases: &Bases,
    _stage: &str,
) -> ApiResult<bool> {
    Ok(false)
}

// ---- hide / restore -------------------------------------------------------------------------------------------------

/// `hideJobActivity`: tombstone a template activity. Refusals: 404 `activity_not_found`; 422 `is_extension` (your
/// own activity: remove it), `required_activity` (the template marks it required), `required_operation` (K48: a
/// required operation of it would be covered by no other enabled activity or extension); 409 `already_hidden`.
pub async fn hide(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    key: &str,
) -> ApiResult<i64> {
    let s = load(c, reg, compiler, j).await?;
    let current = s.rows.get(key);
    let Some(target) = s.bases.activity(key) else {
        if current.is_some_and(|r| r.kind == EXTENSION) {
            return Err(ApiError::Unprocessable(
                "is_extension",
                "This is your own extension: remove it instead of hiding it.".into(),
            ));
        }
        return Err(activity_not_found(key));
    };
    if current.is_some_and(|r| r.kind == TOMBSTONE) {
        return Err(ApiError::Conflict(
            "already_hidden",
            format!("{key} is already hidden."),
        ));
    }
    if target.item.get("required") == Some(&Value::Bool(true)) {
        return Err(ApiError::Unprocessable(
            "required_activity",
            format!("“{key}” is required by the job template and cannot be hidden."),
        ));
    }
    // K48: every required operation of the activity stays covered by another enabled activity or an extension
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for a in s.bases.activities.iter().filter(|a| a.key != key) {
        if s.rows.get(&a.key).is_some_and(|r| r.kind == TOMBSTONE) {
            continue;
        }
        covered.extend(required_ops_of_base(a));
    }
    for r in s.rows.values().filter(|r| r.kind == EXTENSION) {
        covered.extend(required_ops_of_item(&r.item));
    }
    let lost: Vec<String> = required_ops_of_base(target)
        .into_iter()
        .filter(|o| !covered.contains(o))
        .collect();
    if !lost.is_empty() {
        return Err(ApiError::Unprocessable(
            "required_operation",
            format!(
                "Hiding {key} would drop required operation {} (K48).",
                lost.join(", ")
            ),
        ));
    }
    let hash = base_hash(ACTIVITY, &target.item)?;
    write_activity_row(
        c,
        reg,
        j,
        key,
        format!("hid {key}"),
        ActivityWrite::Tombstone { base_hash: hash },
        None,
    )
    .await
}

/// `restoreJobActivity`: undo the hide first, else reset the relabel. 409 `not_refined` when there is neither.
pub async fn restore(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    key: &str,
) -> ApiResult<i64> {
    let s = load(c, reg, compiler, j).await?;
    match s.rows.get(key) {
        Some(r) if r.kind == TOMBSTONE => {
            write_activity_row(
                c,
                reg,
                j,
                key,
                format!("restored {key}"),
                ActivityWrite::Remove,
                Some("reverted"),
            )
            .await
        }
        Some(r) if r.kind == OVERRIDE && r.item.contains_key("label") => {
            let mut item = r.item.clone();
            item.remove("label");
            let w = sparse(item, r.base_hash.clone().unwrap_or_default());
            let choice = matches!(w, ActivityWrite::Remove).then_some("reverted");
            write_activity_row(c, reg, j, key, format!("reset label of {key}"), w, choice).await
        }
        _ => Err(not_refined(format!(
            "{key} has no hide or relabel to undo."
        ))),
    }
}

// ---- extensions -----------------------------------------------------------------------------------------------------

/// `addJobExtensionActivity` body (fixture `addJobExtensionActivity` input).
#[derive(Debug, serde::Deserialize)]
pub struct NewExtension {
    pub stage: String,
    pub slug: String,
    pub label: String,
    pub actor: Actor,
    #[serde(default)]
    pub trigger: String,
}

/// The extension every new tenant activity starts as: it reads the knowledge base (fixture): the `knowledge`
/// object (`article`, `passages`, `citation`) and the required operation `knowledge.search`.
fn extension_item(
    key: &str,
    stage: Slug,
    actor: Actor,
    label: &str,
    trigger: &str,
    objects: Vec<ActivityObject>,
    operations: Vec<OperationExpectation>,
) -> ApiResult<Value> {
    let a = JourneyActivity {
        key: key.to_owned(),
        stage,
        actor,
        label: label.to_owned(),
        trigger: trigger.to_owned(),
        also_in_stages: Vec::new(),
        objects,
        operations,
        summary: None,
        description: None,
        area: None,
        layer: None,
        required: false,
    };
    serde_json::to_value(&a).map_err(|e| {
        ApiError::Internal(anyhow::anyhow!(
            "an extension activity does not serialise: {e}"
        ))
    })
}

fn knowledge_defaults() -> (Vec<ActivityObject>, Vec<OperationExpectation>) {
    (
        vec![ActivityObject {
            object: "knowledge".to_owned(),
            role: ObjectRole::Subject,
            fields: vec![
                "article".to_owned(),
                "passages".to_owned(),
                "citation".to_owned(),
            ],
            required_inputs: Vec::new(),
        }],
        vec![OperationExpectation {
            op: "knowledge.search".to_owned(),
            variant: None,
            required: true,
        }],
    )
}

/// `addJobExtensionActivity`: the tenant's own activity `<stage>:<slug>`. Refusals: 422 `invalid_key` (stage or
/// slug is not `^[a-z][a-z0-9_]{1,40}$`), `label_required`, `stage_out_of_scope`; 409 `activity_exists`.
pub async fn add_extension(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    b: NewExtension,
) -> ApiResult<i64> {
    let slug = b.slug.trim();
    let stage = b.stage.trim();
    if !is_slug(slug) {
        return Err(ApiError::Unprocessable(
            "invalid_key",
            "Use lower_snake_case for the activity key (e.g. assembly_help).".into(),
        ));
    }
    let Some(stage_key) = Slug::new(stage) else {
        return Err(ApiError::Unprocessable(
            "invalid_key",
            format!("“{stage}” is not a stage key."),
        ));
    };
    let label = b.label.trim();
    if label.is_empty() {
        return Err(ApiError::Unprocessable(
            "label_required",
            "Give the activity a label.".into(),
        ));
    }
    let s = load(c, reg, compiler, j).await?;
    if stage_out_of_scope(c, &s.bases, stage).await? {
        return Err(ApiError::Unprocessable(
            "stage_out_of_scope",
            format!("{stage} is out of scope for this job."),
        ));
    }
    let key = format!("{stage}:{slug}");
    if s.bases.activity(&key).is_some() || s.rows.contains_key(&key) {
        return Err(ApiError::Conflict(
            "activity_exists",
            format!("{key} already exists."),
        ));
    }
    let (objects, operations) = knowledge_defaults();
    let item = extension_item(
        &key,
        stage_key,
        b.actor,
        label,
        b.trigger.trim(),
        objects,
        operations,
    )?;
    write_activity_row(
        c,
        reg,
        j,
        &key,
        format!("added extension {key}"),
        ActivityWrite::Extension { item },
        None,
    )
    .await
}

/// `removeJobExtensionActivity`: drop the tenant's own activity. 404 `extension_not_found`.
pub async fn remove_extension(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    key: &str,
) -> ApiResult<i64> {
    let s = load(c, reg, compiler, j).await?;
    if !s.rows.get(key).is_some_and(|r| r.kind == EXTENSION) {
        return Err(ApiError::Missing(
            "extension_not_found",
            format!("{key} is not a tenant extension."),
        ));
    }
    write_activity_row(
        c,
        reg,
        j,
        key,
        format!("removed extension {key}"),
        ActivityWrite::Remove,
        None,
    )
    .await
}

// ---- relabel --------------------------------------------------------------------------------------------------------

/// `relabelJobActivity`: a template activity gets a tenant label (an override); an extension's own label changes.
/// A label equal to the template's drops the relabel. Refusals: 422 `label_required`; 404 `activity_not_found`;
/// 409 `hidden`.
pub async fn relabel(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    key: &str,
    label: &str,
) -> ApiResult<i64> {
    let text = label.trim();
    if text.is_empty() {
        return Err(ApiError::Unprocessable(
            "label_required",
            "A label cannot be empty.".into(),
        ));
    }
    let s = load(c, reg, compiler, j).await?;
    let what = format!("relabelled {key} → “{text}”");
    match s.rows.get(key) {
        Some(r) if r.kind == EXTENSION => {
            let mut item = r.item.clone();
            item.insert("label".to_owned(), Value::String(text.to_owned()));
            write_activity_row(
                c,
                reg,
                j,
                key,
                what,
                ActivityWrite::Extension {
                    item: Value::Object(item),
                },
                None,
            )
            .await
        }
        row => {
            let Some(target) = s.bases.activity(key) else {
                return Err(ApiError::Missing(
                    "activity_not_found",
                    format!("No activity {key}."),
                ));
            };
            if row.is_some_and(|r| r.kind == TOMBSTONE) {
                return Err(hidden(key));
            }
            let mut item = row.map_or_else(|| only_key(key), |r| r.item.clone());
            if base_label(target) == Some(text) {
                item.remove("label");
            } else {
                item.insert("label".to_owned(), Value::String(text.to_owned()));
            }
            let hash = base_hash(ACTIVITY, &target.item)?;
            let w = sparse(item, hash);
            let choice = matches!(w, ActivityWrite::Remove).then_some("reverted");
            write_activity_row(c, reg, j, key, what, w, choice).await
        }
    }
}

// ---- the use case card (T7a, F-44) -----------------------------------------------------------------------------------

/// The first refusal of a kind check, as the message tail (`field: message`).
fn first_error(errors: &[agent_model::kinds::FieldError]) -> String {
    errors
        .first()
        .map(|e| match &e.field {
            Some(f) => format!("{f}: {}", e.message),
            None => e.message.clone(),
        })
        .unwrap_or_default()
}

/// The `add_scenarios` shape is the `use_case_card` kind's `scenarios` (ids, phrasing and expected non-empty, unique
/// ids, no unknown field); 422 `invalid_card` with the kind's first refusal.
fn check_additions(xs: &[Value]) -> ApiResult<()> {
    if let Err(errors) = validate_fields(Kind::UseCaseCard, &json!({"scenarios": xs})) {
        return Err(ApiError::Unprocessable(
            "invalid_card",
            format!("A scenario is not valid: {}", first_error(&errors)),
        ));
    }
    Ok(())
}

/// Validate a card refinement body: 422 `scenarios_not_refinable` for `scenarios` (the platform's, never replaced),
/// 422 `invalid_card` for another field than [`CARD_FIELDS`] or [`ADD_SCENARIOS`], an empty body, or a value the
/// `use_case_card` kind refuses (the additions are checked as that kind's `scenarios`). A `null` field drops that
/// field of the tenant's card. Returns the non-null fields and the nulls (fields to drop).
fn card_patch(body: &Map<String, Value>) -> ApiResult<(Map<String, Value>, Vec<String>)> {
    if body.contains_key("scenarios") {
        return Err(ApiError::Unprocessable(
            "scenarios_not_refinable",
            "Scenarios belong to the platform's use case card; a job adds its own with add_scenarios, never replaces them."
                .into(),
        ));
    }
    if let Some(f) = body
        .keys()
        .find(|k| !CARD_FIELDS.contains(&k.as_str()) && k.as_str() != ADD_SCENARIOS)
    {
        return Err(ApiError::Unprocessable(
            "invalid_card",
            format!(
                "A card has {} or {ADD_SCENARIOS} (not “{f}”).",
                CARD_FIELDS.join(", ")
            ),
        ));
    }
    if body.is_empty() {
        return Err(ApiError::Unprocessable(
            "invalid_card",
            "Nothing to change.".into(),
        ));
    }
    if let Some(v) = body.get(ADD_SCENARIOS).filter(|v| !v.is_null()) {
        let xs = v.as_array().ok_or_else(|| {
            ApiError::Unprocessable(
                "invalid_card",
                "add_scenarios must be an array of scenarios.".into(),
            )
        })?;
        check_additions(xs)?;
    }
    let mut set = Map::new();
    let mut unset = Vec::new();
    for (k, v) in body {
        if v.is_null() {
            unset.push(k.clone());
        } else {
            set.insert(k.clone(), v.clone());
        }
    }
    // the kind's check without the job-only additions field
    let mut kind_fields = set.clone();
    kind_fields.remove(ADD_SCENARIOS);
    if let Err(errors) = validate_fields(Kind::UseCaseCard, &Value::Object(kind_fields)) {
        return Err(ApiError::Unprocessable(
            "invalid_card",
            format!("The card is not valid: {}", first_error(&errors)),
        ));
    }
    Ok((set, unset))
}

/// `item.card` after `set` / `unset` are applied to it (an empty card is no card).
fn apply_card(item: &mut Map<String, Value>, set: Map<String, Value>, unset: &[String]) {
    let mut card: Map<String, Value> = item
        .get("card")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for k in unset {
        card.remove(k);
    }
    card.extend(set);
    if card.is_empty() {
        item.remove("card");
    } else {
        item.insert("card".to_owned(), Value::Object(card));
    }
}

/// `refineJobUseCaseCard`: the tenant's changes to one activity's card, a draft (D54). `add_scenarios` (F-55) adds the
/// job's own test scenarios; `scenarios` is never a refinement. Refusals: 422 `scenarios_not_refinable`,
/// `invalid_card`; 404 `activity_not_found`; 409 `hidden`.
pub async fn refine_card(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    key: &str,
    body: &Map<String, Value>,
) -> ApiResult<i64> {
    let (set, unset) = card_patch(body)?;
    let s = load(c, reg, compiler, j).await?;
    let what = format!("refined the use case card of {key}");
    match s.rows.get(key) {
        Some(r) if r.kind == TOMBSTONE => Err(hidden(key)),
        Some(r) if r.kind == EXTENSION => {
            let mut item = r.item.clone();
            apply_card(&mut item, set, &unset);
            write_activity_row(
                c,
                reg,
                j,
                key,
                what,
                ActivityWrite::Extension {
                    item: Value::Object(item),
                },
                None,
            )
            .await
        }
        row => {
            let Some(target) = s.bases.activity(key) else {
                return Err(activity_not_found(key));
            };
            let mut item = row.map_or_else(|| only_key(key), |r| r.item.clone());
            apply_card(&mut item, set, &unset);
            let hash = base_hash(ACTIVITY, &target.item)?;
            let w = sparse(item, hash);
            let choice = matches!(w, ActivityWrite::Remove).then_some("reverted");
            write_activity_row(c, reg, j, key, what, w, choice).await
        }
    }
}

/// `resetJobUseCaseCard`: back to the template's card. 409 `not_refined` when the tenant has no card for it.
pub async fn reset_card(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    key: &str,
) -> ApiResult<i64> {
    let s = load(c, reg, compiler, j).await?;
    let what = format!("reset the use case card of {key}");
    match s.rows.get(key) {
        Some(r) if r.kind != TOMBSTONE && r.item.contains_key("card") => {
            let mut item = r.item.clone();
            item.remove("card");
            if r.kind == EXTENSION {
                write_activity_row(
                    c,
                    reg,
                    j,
                    key,
                    what,
                    ActivityWrite::Extension {
                        item: Value::Object(item),
                    },
                    None,
                )
                .await
            } else {
                let w = sparse(item, r.base_hash.clone().unwrap_or_default());
                let choice = matches!(w, ActivityWrite::Remove).then_some("reverted");
                write_activity_row(c, reg, j, key, what, w, choice).await
            }
        }
        _ => Err(not_refined(format!("{key} has no refined card to reset."))),
    }
}

// ---- F-55: a scenario saved from the test chat ------------------------------------------------------------------------

/// The body of `POST /api/jobs/{job}/validation/scenarios` (F-55): one test-chat exchange saved as a scenario.
#[derive(Debug, serde::Deserialize)]
pub struct ChatScenario {
    pub activity: String,
    /// What the customer typed.
    pub phrasing: String,
    /// What the agent replied / what a correct reply does.
    pub expected: String,
    /// `plain` (default) | `indirect` | `nl`.
    #[serde(default)]
    pub style: Option<String>,
}

/// The job's stored additions of one activity's card (`card.add_scenarios`).
fn additions_of(item: Option<&Map<String, Value>>) -> Vec<CardScenario> {
    item.and_then(|i| i.get("card"))
        .and_then(|card| card.get(ADD_SCENARIOS))
        .and_then(Value::as_array)
        .map(|xs| {
            xs.iter()
                .filter_map(|x| serde_json::from_value(x.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The next `chat-<n>` no card of the activity uses (the job's additions and the platform's scenarios).
fn next_chat_id(additions: &[CardScenario], platform: &[CardScenario]) -> String {
    let taken = |id: &str| additions.iter().chain(platform).any(|s| s.id == id);
    let mut n = additions.len() + 1;
    loop {
        let id = format!("chat-{n}");
        if !taken(&id) {
            return id;
        }
        n += 1;
    }
}

fn invalid_scenario(message: impl Into<String>) -> ApiError {
    ApiError::Unprocessable("invalid_scenario", message.into())
}

/// `POST /api/jobs/{job}/validation/scenarios` (F-55): append one test-chat exchange to the job's draft card of
/// `activity` (`item.card.add_scenarios`), a tracked draft write (D54; never live on save). Refusals: 404
/// `activity_not_found`; 409 `activity_hidden`; 422 `invalid_scenario` (empty phrasing/expected, an unknown style, a
/// value the `use_case_card` kind refuses). Returns the scenario's card id (`chat-<n>`) and how many the job has added
/// to the activity.
pub async fn add_scenario(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    b: ChatScenario,
) -> ApiResult<(String, usize)> {
    let key = b.activity.trim();
    let phrasing = b.phrasing.trim();
    let expected = b.expected.trim();
    if phrasing.is_empty() || expected.is_empty() {
        return Err(invalid_scenario(
            "A scenario needs the customer's message and what a correct reply does.",
        ));
    }
    let style = match b.style.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("plain") => ScenarioStyle::Plain,
        Some("indirect") => ScenarioStyle::Indirect,
        Some("nl") => ScenarioStyle::Nl,
        Some(other) => {
            return Err(invalid_scenario(format!(
                "A style is plain, indirect or nl (not “{other}”)."
            )));
        }
    };
    let s = load(c, reg, compiler, j).await?;
    let row = s.rows.get(key);
    let extension = row.is_some_and(|r| r.kind == EXTENSION);
    let target = s.bases.activity(key);
    if !extension {
        if target.is_none() {
            return Err(activity_not_found(key));
        }
        if row.is_some_and(|r| r.kind == TOMBSTONE) {
            return Err(ApiError::Conflict(
                "activity_hidden",
                format!("{key} is hidden; restore it first."),
            ));
        }
    }
    let mut additions = additions_of(row.map(|r| &r.item));
    let platform = super::deps::pinned_card(c, &s.bases.pins, &s.bases.selection, key)
        .await?
        .and_then(|card| card.scenarios)
        .unwrap_or_default();
    let id = next_chat_id(&additions, &platform);
    additions.push(CardScenario {
        id: id.clone(),
        style,
        phrasing: phrasing.to_owned(),
        expected: expected.to_owned(),
        place: None,
        cites: Vec::new(),
    });
    let value = serde_json::to_value(&additions).map_err(|e| {
        ApiError::Internal(anyhow::anyhow!("a card's scenarios do not serialise: {e}"))
    })?;
    if let Err(errors) = validate_fields(Kind::UseCaseCard, &json!({"scenarios": value.clone()})) {
        return Err(invalid_scenario(format!(
            "The scenario is not valid: {}",
            first_error(&errors)
        )));
    }
    let count = additions.len();
    let what = format!("saved scenario {id} on {key}");
    let mut set = Map::new();
    set.insert(ADD_SCENARIOS.to_owned(), value);
    match (extension, target) {
        (true, _) => {
            let mut item = row.map_or_else(Map::new, |r| r.item.clone());
            apply_card(&mut item, set, &[]);
            write_activity_row(
                c,
                reg,
                j,
                key,
                what,
                ActivityWrite::Extension {
                    item: Value::Object(item),
                },
                None,
            )
            .await?;
        }
        (false, Some(target)) => {
            let mut item = row.map_or_else(|| only_key(key), |r| r.item.clone());
            apply_card(&mut item, set, &[]);
            let hash = base_hash(ACTIVITY, &target.item)?;
            let w = sparse(item, hash);
            let choice = matches!(w, ActivityWrite::Remove).then_some("reverted");
            write_activity_row(c, reg, j, key, what, w, choice).await?;
        }
        // checked above; a base that vanished under the lock is not an activity either
        (false, None) => return Err(activity_not_found(key)),
    }
    Ok((id, count))
}

// ---- F-55: editing and removing a scenario saved from the test chat ------------------------------------------------

/// The body of `PATCH /api/jobs/{job}/validation/scenarios/{activity}/{id}` (F-55): edit one scenario the job
/// added to the activity's draft card. An absent field keeps its value; at least one must be given.
#[derive(Debug, Default, serde::Deserialize)]
pub struct ScenarioPatch {
    pub phrasing: Option<String>,
    pub expected: Option<String>,
    pub style: Option<String>,
}

/// The tenant's card row a scenario write lands on, plus its base (template activities) or extension state.
struct CardTarget<'a> {
    key: &'a str,
    row: Option<&'a Row>,
    extension: bool,
    target: Option<&'a BaseActivity>,
}

fn scenario_not_found(activity: &str, id: &str) -> ApiError {
    ApiError::Missing(
        "scenario_not_found",
        format!("No scenario {id} added to {activity}."),
    )
}

/// Remove the job's own scenario `id` from `additions`; false when none has that id (platform scenarios are never
/// stored in `add_scenarios`, so a platform id is simply not found).
fn without_scenario(additions: &mut Vec<CardScenario>, id: &str) -> bool {
    let before = additions.len();
    additions.retain(|s| s.id != id);
    additions.len() != before
}

fn parse_style(raw: Option<&str>) -> ApiResult<ScenarioStyle> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("plain") => Ok(ScenarioStyle::Plain),
        Some("indirect") => Ok(ScenarioStyle::Indirect),
        Some("nl") => Ok(ScenarioStyle::Nl),
        Some(other) => Err(invalid_scenario(format!(
            "A style is plain, indirect or nl (not “{other}”)."
        ))),
    }
}

/// Write the job's `add_scenarios` list back onto the activity's draft card (a tracked draft write, D54). An empty
/// list drops the field (and the card when nothing else is left), so the activity reverts cleanly to the template's
/// card. The whole list is validated as the `use_case_card` kind's `scenarios`.
async fn write_additions(
    c: &mut PgConnection,
    reg: &Registry,
    j: &JobCtx,
    t: CardTarget<'_>,
    additions: &[CardScenario],
    what: String,
) -> ApiResult<()> {
    let mut set = Map::new();
    let mut unset: Vec<String> = Vec::new();
    if additions.is_empty() {
        unset.push(ADD_SCENARIOS.to_owned());
    } else {
        let value = serde_json::to_value(additions).map_err(|e| {
            ApiError::Internal(anyhow::anyhow!("a card's scenarios do not serialise: {e}"))
        })?;
        if let Err(errors) =
            validate_fields(Kind::UseCaseCard, &json!({"scenarios": value.clone()}))
        {
            return Err(invalid_scenario(format!(
                "The scenario is not valid: {}",
                first_error(&errors)
            )));
        }
        set.insert(ADD_SCENARIOS.to_owned(), value);
    }
    match (t.extension, t.target) {
        (true, _) => {
            let mut item = t.row.map_or_else(Map::new, |r| r.item.clone());
            apply_card(&mut item, set, &unset);
            write_activity_row(
                c,
                reg,
                j,
                t.key,
                what,
                ActivityWrite::Extension {
                    item: Value::Object(item),
                },
                None,
            )
            .await?;
        }
        (false, Some(target)) => {
            let mut item = t.row.map_or_else(|| only_key(t.key), |r| r.item.clone());
            apply_card(&mut item, set, &unset);
            let hash = base_hash(ACTIVITY, &target.item)?;
            let w = sparse(item, hash);
            let choice = matches!(w, ActivityWrite::Remove).then_some("reverted");
            write_activity_row(c, reg, j, t.key, what, w, choice).await?;
        }
        (false, None) => return Err(activity_not_found(t.key)),
    }
    Ok(())
}

/// `DELETE /api/jobs/{job}/validation/scenarios/{activity}/{id}` (F-55): remove one scenario the job added to the
/// activity's draft card (`card.add_scenarios`). Platform scenarios are never in `add_scenarios`, so a platform id
/// is 404 `scenario_not_found`. Refusals: 404 `activity_not_found` / `scenario_not_found`. Returns how many
/// scenarios the job still adds to the activity.
pub async fn remove_scenario(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    activity: &str,
    id: &str,
) -> ApiResult<usize> {
    let key = activity.trim();
    let id = id.trim();
    let st = load(c, reg, compiler, j).await?;
    let row = st.rows.get(key);
    let extension = row.is_some_and(|r| r.kind == EXTENSION);
    let target = st.bases.activity(key);
    if !extension {
        if target.is_none() {
            return Err(activity_not_found(key));
        }
        if row.is_some_and(|r| r.kind == TOMBSTONE) {
            return Err(scenario_not_found(key, id));
        }
    }
    let mut additions = additions_of(row.map(|r| &r.item));
    if !without_scenario(&mut additions, id) {
        return Err(scenario_not_found(key, id));
    }
    let count = additions.len();
    let what = format!("deleted scenario {id} on {key}");
    write_additions(
        c,
        reg,
        j,
        CardTarget {
            key,
            row,
            extension,
            target,
        },
        &additions,
        what,
    )
    .await?;
    Ok(count)
}

/// `PATCH /api/jobs/{job}/validation/scenarios/{activity}/{id}` (F-55): update one scenario the job added to the
/// activity's draft card (`card.add_scenarios`). Returns `(count, changed fields)`. Refusals: 404
/// `activity_not_found` / `scenario_not_found`; 422 `invalid_scenario` (nothing to change, empty text, unknown
/// style, or a value the `use_case_card` kind refuses).
pub async fn update_scenario(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    activity: &str,
    id: &str,
    patch: ScenarioPatch,
) -> ApiResult<(usize, Vec<&'static str>)> {
    let key = activity.trim();
    let id = id.trim();
    let st = load(c, reg, compiler, j).await?;
    let row = st.rows.get(key);
    let extension = row.is_some_and(|r| r.kind == EXTENSION);
    let target = st.bases.activity(key);
    if !extension {
        if target.is_none() {
            return Err(activity_not_found(key));
        }
        if row.is_some_and(|r| r.kind == TOMBSTONE) {
            return Err(scenario_not_found(key, id));
        }
    }
    let mut additions = additions_of(row.map(|r| &r.item));
    let Some(idx) = additions.iter().position(|x| x.id == id) else {
        return Err(scenario_not_found(key, id));
    };
    let mut changed: Vec<&'static str> = Vec::new();
    if let Some(p) = patch.phrasing {
        let p = p.trim();
        if p.is_empty() {
            return Err(invalid_scenario(
                "A scenario needs the customer's message and what a correct reply does.",
            ));
        }
        additions[idx].phrasing = p.to_owned();
        changed.push("phrasing");
    }
    if let Some(e) = patch.expected {
        let e = e.trim();
        if e.is_empty() {
            return Err(invalid_scenario(
                "A scenario needs the customer's message and what a correct reply does.",
            ));
        }
        additions[idx].expected = e.to_owned();
        changed.push("expected");
    }
    if let Some(style) = patch.style {
        additions[idx].style = parse_style(Some(style.as_str()))?;
        changed.push("style");
    }
    if changed.is_empty() {
        return Err(invalid_scenario(
            "Nothing to change: give phrasing, expected or style.",
        ));
    }
    let count = additions.len();
    let what = format!("updated scenario {id} on {key}");
    write_additions(
        c,
        reg,
        j,
        CardTarget {
            key,
            row,
            extension,
            target,
        },
        &additions,
        what,
    )
    .await?;
    Ok((count, changed))
}

// ---- B4's draftHandoverProposal (D64) -----------------------------------------------------------------------------------

fn proposal_text<'p>(proposal: &'p Value, field: &str) -> Option<&'p str> {
    proposal
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Save a handover item's proposal (`enable_activity` / `tenant_extension`) to the draft as the J4 write it stands
/// for. `proposal` is the item's feedback proposal `{kind, activity, stage?, label?, objects?, operations?}`; the
/// caller has checked that its kind is draftable and that it names an activity. Refusals: 409 `already_enabled` (the
/// activity is not hidden), `already_extended` (the key is a template activity or already the tenant's).
pub async fn draft_from_handover(
    c: &mut PgConnection,
    reg: &Registry,
    compiler: &dyn TemplateCompiler,
    j: &JobCtx,
    proposal: &Value,
    subject: &str,
    item_id: &str,
) -> ApiResult<i64> {
    let text = |f: &str| proposal_text(proposal, f);
    let key = text("activity").unwrap_or_default().to_owned();
    let s = load(c, reg, compiler, j).await?;
    if text("kind") == Some("enable_activity") {
        if !s.rows.get(&key).is_some_and(|r| r.kind == TOMBSTONE) {
            return Err(ApiError::Conflict(
                "already_enabled",
                format!("{key} is already enabled."),
            ));
        }
        return write_activity_row(
            c,
            reg,
            j,
            &key,
            format!("enabled {key} (handover {item_id})"),
            ActivityWrite::Remove,
            Some("reverted"),
        )
        .await;
    }
    if s.bases.activity(&key).is_some() || s.rows.contains_key(&key) {
        return Err(ApiError::Conflict(
            "already_extended",
            format!("{key} is already one of your activities."),
        ));
    }
    let stage = text("stage")
        .and_then(Slug::new)
        .or_else(|| Slug::new("support"))
        .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("“support” is not a stage key")))?;
    let list = |f: &str| proposal.get(f).cloned().unwrap_or_else(|| json!([]));
    let objects: Vec<ActivityObject> = serde_json::from_value(list("objects")).unwrap_or_default();
    let operations: Vec<OperationExpectation> =
        serde_json::from_value(list("operations")).unwrap_or_default();
    let label = text("label").unwrap_or(&key).to_owned();
    let item = extension_item(
        &key,
        stage,
        Actor::Customer,
        &label,
        &format!("handover {item_id}: {subject}"),
        objects,
        operations,
    )?;
    write_activity_row(
        c,
        reg,
        j,
        &key,
        format!("added extension {key} (handover {item_id})"),
        ActivityWrite::Extension { item },
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(kind: &str, item: Value) -> Snap {
        Some(json!({"key": "support:a", "kind": kind, "item": item}))
    }

    fn r() -> DraftRef {
        overlay_ref(&{
            let mut m = DraftRef::new();
            m.insert("key".into(), json!("support:a"));
            m
        })
    }

    #[test]
    fn key_and_text_follow_the_fixture() {
        let t = ActivityTarget;
        let mut m = DraftRef::new();
        m.insert("key".into(), json!("support:a"));
        assert_eq!(t.key(&m), "journey:support:a");
        assert_eq!(r()["object"], json!("activity"));
        assert_eq!(t.text(&None, &m).as_deref(), Some("as the template has it"));
        assert_eq!(
            t.text(&snap(TOMBSTONE, Value::Null), &m).as_deref(),
            Some("hidden")
        );
        assert_eq!(
            t.text(
                &snap(OVERRIDE, json!({"key": "support:a", "label": "Mine"})),
                &m
            )
            .as_deref(),
            Some("“Mine”")
        );
        assert_eq!(
            t.text(
                &snap(
                    OVERRIDE,
                    json!({"key": "support:a", "card": {"summary": "s"}})
                ),
                &m
            )
            .as_deref(),
            Some("card refined")
        );
        assert_eq!(
            t.text(
                &snap(
                    EXTENSION,
                    json!({"key": "support:a", "label": "Gifts", "card": {"summary": "s"}})
                ),
                &m
            )
            .as_deref(),
            Some("your activity “Gifts” · card refined")
        );
    }

    #[test]
    fn card_patch_rules() {
        let body = |v: Value| v.as_object().cloned().unwrap();
        let err = |v: Value| match card_patch(&body(v)).unwrap_err() {
            ApiError::Unprocessable(code, _) => code,
            other => panic!("{other:?}"),
        };
        assert_eq!(err(json!({"scenarios": []})), "scenarios_not_refinable");
        assert_eq!(err(json!({"label": "x"})), "invalid_card");
        assert_eq!(err(json!({})), "invalid_card");
        assert_eq!(err(json!({"metric": "90%"})), "invalid_card");
        // a scenario addition is the use_case_card kind's scenario: phrasing and expected cannot be empty
        assert_eq!(
            err(json!({"add_scenarios": [
                {"id": "chat-1", "style": "plain", "phrasing": " ", "expected": "e", "cites": []}
            ]})),
            "invalid_card"
        );
        assert_eq!(
            err(
                json!({"add_scenarios": [{"id": "chat-1", "style": "loud", "phrasing": "p", "expected": "e"}]})
            ),
            "invalid_card"
        );
        let (set, unset) = card_patch(&body(json!({"summary": "s", "examples": null}))).unwrap();
        assert_eq!(set["summary"], json!("s"));
        assert_eq!(unset, ["examples"]);
        // add_scenarios is accepted beside the text fields and stored as given
        let (set, _) = card_patch(&body(json!({"add_scenarios": [
            {"id": "chat-1", "style": "indirect", "phrasing": "where is my parcel", "expected": "gives the status"}
        ]})))
        .unwrap();
        assert_eq!(set["add_scenarios"][0]["id"], json!("chat-1"));
        assert_eq!(set["add_scenarios"][0]["style"], json!("indirect"));
    }

    #[test]
    fn the_next_chat_id_avoids_the_jobs_additions_and_the_platforms_scenarios() {
        let sc = |id: &str| CardScenario {
            id: id.to_owned(),
            style: ScenarioStyle::Plain,
            phrasing: "p".into(),
            expected: "e".into(),
            place: None,
            cites: Vec::new(),
        };
        assert_eq!(next_chat_id(&[], &[]), "chat-1");
        assert_eq!(next_chat_id(&[sc("chat-1")], &[]), "chat-2");
        assert_eq!(
            next_chat_id(&[sc("chat-1"), sc("chat-2")], &[sc("chat-3")]),
            "chat-4"
        );
    }

    #[test]
    fn removing_an_addition_drops_only_that_id_and_frees_its_slot() {
        let sc = |id: &str| CardScenario {
            id: id.to_owned(),
            style: ScenarioStyle::Plain,
            phrasing: "p".into(),
            expected: "e".into(),
            place: None,
            cites: Vec::new(),
        };
        let mut xs = vec![sc("chat-1"), sc("chat-2")];
        assert!(!without_scenario(&mut xs, "chat-9"));
        assert!(!without_scenario(&mut xs, "s1"));
        assert_eq!(xs.len(), 2);
        assert!(without_scenario(&mut xs, "chat-2"));
        assert_eq!(
            xs.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["chat-1"]
        );
        // after the last addition is removed the next saved scenario may reuse the freed id
        assert_eq!(next_chat_id(&xs, &[]), "chat-2");
        assert!(without_scenario(&mut xs, "chat-1"));
        assert!(xs.is_empty());
        assert!(!without_scenario(&mut xs, "chat-1"));
    }

    #[test]
    fn apply_card_merges_and_drops() {
        let mut item = only_key("support:a");
        apply_card(
            &mut item,
            body_of(json!({"summary": "s", "examples": ["e"]})),
            &[],
        );
        apply_card(
            &mut item,
            body_of(json!({"summary": "t"})),
            &["examples".into()],
        );
        assert_eq!(item["card"], json!({"summary": "t"}));
        apply_card(&mut item, Map::new(), &["summary".into()]);
        assert!(!item.contains_key("card"));
        assert!(matches!(sparse(item, "h".into()), ActivityWrite::Remove));
    }

    fn body_of(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }
}

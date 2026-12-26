//! Write-time validation of a `procedure` row's `success_criteria` (issue #251 Part B; owner decisions 2026-12-25).
//!
//! The rule (Decision 1A): for a runnable effective procedure — its `steps` decode to `ProcedureStep` bodies, the
//! runtime's `base_steps` definition — every `success_criteria` entry must be a `conditions::valid_id` naming one of
//! the effective step names and be unique; `[]` (and an absent field) is valid, "no designed final check". Prose or
//! unknown names are refused. Legacy non-runnable rows (a bare step count, or prose steps) are grandfathered.
//!
//! A partial `patch` merges over the inherited effective row, so raw request fields are never enough: **every**
//! write (`add`, `patch` — including label-only patches — and `tombstone`) is validated against the effective
//! folded procedure, never skipped. For each write this module folds the written layer with the compiler's own
//! [`agent_model::compile::fold_overlay_item`] (there: `fold_order` + `apply_overlay`) for **every selection that
//! can fold the written layer** (Decision 3):
//!
//! - every tenant job's stored `job_target.selection` (the `SECURITY DEFINER` read `agent_job_selections_all()`,
//!   migration 0305; paired with the job layer key from the job's pins), falling back to the job layer's
//!   `template_selection` (Decision 2);
//! - every job head layer's `template_selection` and every `industry_dept` layer's `template_selection`;
//! - every department's own default selection (`industry = <i>`, `departments = [industry_dept/<i>/<d>]`), so an
//!   orphan department layer or a `base_dept/<a>` archetype still folds for its department;
//! - for a region sub-layer, only candidates whose stored selection already names that region (D111: a region
//!   sub-layer folds only for selections naming its region); a region sub-layer no stored selection names is
//!   refused `validation_selection_underivable`.
//!
//! Multi-department selections fold their departments in declared order, channel layers fold only when the
//! selection's `dimensions.channel` names the layer's value, and `language=<tag>` job layers fold for every
//! selection — all as [`agent_model::compile::fold_order`] defines them. A stored selection that does not
//! deserialize as a selection is skipped per candidate (it can never compile to a runtime effective procedure,
//! and must not poison unrelated procedure writes). Fail closed (Decision 5): a layer no derived selection folds
//! is 422 `validation_selection_underivable`; unreadable fold inputs (profile/axis-rule definition rows, an
//! unresolved target fold) are 422 `validation_incomplete`; database read errors propagate as before.
//! Exception: a `base_dept/<a>` archetype layer no department extends (and no selection names) is validated
//! stand-alone against its own row sequence (criteria + runnable -> non-runnable, authored-route add/patch/
//! tombstone semantics), so an archetype can be authored before any department extends it — but only when no
//! other `base`, profile, `industry` or same-department `base_dept` region-sub-layer row defines the same key;
//! such a row fails closed `validation_selection_underivable` (no fold context is guessed).
//!
//! Runnable -> non-runnable transition: the effective folded procedure **before** the write (`head.rows` as-is: the
//! written layer's previous current row) is compared with the procedure **after** it (the prospective row in
//! place). A write that converts a runnable effective procedure (`base_steps` non-empty before) into a non-runnable
//! one (`base_steps` empty after) is refused 422 `invalid_row` with `errors[].field = "steps"`: a partial patch over
//! a legacy bare-count lower layer silently drops the layer's typed steps and would otherwise be grandfathered as a
//! legacy non-runnable row. The full fields (including the typed `steps` array) must be sent instead. This is
//! refused **by design**: a non-tombstone write can never intentionally turn a runnable procedure non-runnable;
//! removing a procedure is what a tombstone is for.
//!
//! Tombstones are validated too: a tombstone that removes the effective procedure (the after fold has no fields —
//! nothing left of the key) is accepted, and one that leaves the effective procedure runnable (a higher layer
//! supplies it) is validated on its criteria like any other fold. A higher layer's override `patch` re-creates the
//! entry from its own partial fields after a lower-layer tombstone (`apply_overlay`: a patch with no entry below it
//! at `rev > 1` acts as the add), leaving a non-runnable stub — or, at `rev == 1`, a `patch_missing` fold error.
//! Both are refused (`invalid_row` field `steps` / `validation_incomplete`), never silently written.
use std::collections::BTreeSet;

use agent_model::compile::{self, CompileInput, Selection};
use agent_model::kinds::{FieldError, Kind, Op};
use serde_json::{Map, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use super::layers::{self, Layer};
use super::unprocessable;
use crate::error::{ApiError, ApiResult};
use crate::platform::routes::compile::job_of_pins;
use crate::platform::templates;

/// The problems of a procedure's effective `success_criteria` against its effective steps: none when the procedure
/// does not decode to `ProcedureStep` bodies (`runtime::spaces::base_steps` — legacy non-runnable rows are
/// grandfathered), when the list is absent or empty (`[]` = "no designed final check"), or when every entry is a
/// unique `conditions::valid_id` naming one of the effective step names. Prose entries, unknown step names, invalid
/// ids, duplicates and non-strings are reported, in entry order.
pub(crate) fn criteria_problems(key: &str, fields: &serde_json::Map<String, Value>) -> Vec<String> {
    let steps = crate::runtime::spaces::base_steps(key, fields);
    if steps.is_empty() {
        return Vec::new();
    }
    let Some(value) = fields.get("success_criteria") else {
        return Vec::new();
    };
    let Some(entries) = value.as_array() else {
        return vec![format!(
            "success_criteria must be an array of step names, got {value}"
        )];
    };
    let names: BTreeSet<&str> = steps.iter().map(|s| s.name.as_str()).collect();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut problems = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let Some(name) = entry.as_str() else {
            problems.push(format!("success_criteria[{i}] is not a string"));
            continue;
        };
        if !crate::runtime::conditions::valid_id(name) {
            problems.push(format!(
                "success_criteria[{i}] {name:?} is not a step name (lowercase letters, digits and underscores, \
                 starting with a letter, at most 32 characters)"
            ));
            continue;
        }
        if !names.contains(name) {
            let steps_list: Vec<&str> = names.iter().copied().collect();
            problems.push(format!(
                "success_criteria[{i}] {name:?} names no step of this procedure (effective steps: {})",
                steps_list.join(", ")
            ));
            continue;
        }
        if !seen.insert(name) {
            problems.push(format!("success_criteria[{i}] repeats {name:?}"));
        }
    }
    problems
}

/// One selection that can fold the written layer, with the job layer key (`job/<job>`) it compiles under.
#[derive(Debug, Clone)]
struct Candidate {
    selection: Selection,
    job: Option<String>,
}

/// Decode one stored selection value; `None` when it does not deserialize as a [`Selection`]. Such a selection
/// can never compile to a runtime effective procedure, so its candidate is skipped — one bad stored selection
/// must not turn every procedure write platform-wide into a 422.
fn parse_selection(value: &Value) -> Option<Selection> {
    crate::design::read::selection_of_value(value).ok()
}

/// Every selection shape that can fold a platform layer (Decision 3). Fetched inside the caller's
/// `agent_platform` transaction. A stored selection that does not decode is skipped per candidate.
async fn candidates(conn: &mut PgConnection, all_layers: &[Layer]) -> ApiResult<Vec<Candidate>> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: BTreeSet<(String, Option<String>)> = BTreeSet::new();
    let mut push = |selection: Selection, job: Option<String>| {
        let key = (
            serde_json::to_string(&selection).unwrap_or_default(),
            job.clone(),
        );
        if seen.insert(key) {
            out.push(Candidate { selection, job });
        }
    };

    // Every tenant job's stored selection (`agent_job_selections_all()`, migration 0305), with the job layer key
    // from the job's pins — exactly as `compile_pinned` reads the job layer. Decision 2 fallback: a job with no
    // stored `job_target.selection` uses its job layer's `template_selection`; with neither it has no candidate
    // (a write to its job layer then fails closed `validation_selection_underivable`).
    let jobs: Vec<(Uuid, Uuid, String, Option<Value>, Value)> = sqlx::query_as(
        "SELECT tenant_id, job_id, job_key, selection, pins FROM agent_job_selections_all() \
          ORDER BY tenant_id, job_key, job_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (_, _, _job_key, selection, pins) in jobs {
        let job = job_of_pins(&pins);
        let selected = match selection {
            Some(v) if !v.is_null() => Some(v),
            _ => job.as_deref().and_then(|j| {
                all_layers
                    .iter()
                    .find(|l| {
                        l.scope == "job" && l.dimension_key.is_none() && l.job.as_deref() == Some(j)
                    })
                    .and_then(|l| l.template_selection.clone())
                    .filter(|v| !v.is_null())
            }),
        };
        if let Some(v) = selected
            && let Some(sel) = parse_selection(&v)
        {
            push(sel, job);
        }
    }

    // Job head layers' and department layers' template selections (a template no tenant job uses yet)
    for l in all_layers {
        let Some(ts) = l.template_selection.as_ref().filter(|v| !v.is_null()) else {
            continue;
        };
        match l.scope.as_str() {
            "job" if l.dimension_key.is_none() => {
                if let (Some(job), Some(sel)) = (l.job.clone(), parse_selection(ts)) {
                    push(sel, Some(job));
                }
            }
            "industry_dept" if l.region.is_none() => {
                if let Some(sel) = parse_selection(ts) {
                    push(sel, None);
                }
            }
            _ => {}
        }
    }

    // Every department's own default selection
    for l in all_layers {
        if l.scope == "industry_dept" && l.region.is_none() && l.department.is_some() {
            let selection = Selection {
                industry: l.industry.clone().unwrap_or_default(),
                departments: vec![l.key.clone()],
                ..Selection::default()
            };
            push(selection, None);
        }
    }
    Ok(out)
}

/// Whether a folded procedure's fields are runnable: its `steps` decode to `ProcedureStep` bodies — the runtime's
/// [`crate::runtime::spaces::base_steps`] definition (legacy bare-count and prose-step rows are non-runnable).
fn folded_runnable(key: &str, fields: Option<&Map<String, Value>>) -> bool {
    fields.is_some_and(|f| !crate::runtime::spaces::base_steps(key, f).is_empty())
}

/// Whether a layer OTHER than `layer` that an orphan `base_dept/<a>` row depends on defines a procedure row for
/// the same key: any `base`, `profile` or `industry` layer (region sub-layers included), or a `base_dept`
/// region sub-layer of the same department. A row in any of those means the write depends on fold contexts this
/// stand-alone check cannot reproduce, so it fails closed.
fn other_layer_defines_key(
    all_layers: &[Layer],
    previous_rows: &[compile::Row],
    layer: &Layer,
    kind: Kind,
    key: &str,
) -> bool {
    let relevant: BTreeSet<String> = all_layers
        .iter()
        .filter(|l| {
            if l.id == layer.id {
                return false;
            }
            match l.scope.as_str() {
                "base" | "profile" | "industry" => true,
                "base_dept" => {
                    l.region.is_some() && l.department.is_some() && l.department == layer.department
                }
                _ => false,
            }
        })
        .map(|l| l.id.to_string())
        .collect();
    previous_rows
        .iter()
        .any(|r| r.kind == kind && r.key == key && relevant.contains(&r.layer_id))
}

/// Stand-alone validation of a written `base_dept/<a>` procedure row when no derived selection folds the layer
/// and no other layer defines a procedure row for the same key ([`other_layer_defines_key`]): validate the
/// layer's OWN row sequence. The write semantics match the authored route: an `add` needs no current row
/// (`duplicate_add` / `add_tombstoned` otherwise), a `patch` / `tombstone` needs a live current row
/// (`row_not_found` otherwise), and a tombstone removes the row. The after row is checked with the fold path's
/// `criteria_problems` and the runnable -> non-runnable rule.
fn standalone_base_dept_checks(
    previous_rows: &[compile::Row],
    layer: &Layer,
    prospective: &compile::Row,
    criteria: &mut BTreeSet<String>,
    runnability: &mut BTreeSet<String>,
) -> ApiResult<()> {
    let key = prospective.key.as_str();
    let layer_id = layer.id.to_string();
    let current = previous_rows
        .iter()
        .find(|r| r.layer_id == layer_id && r.kind == prospective.kind && r.key == prospective.key);
    match prospective.op {
        Op::Add => {
            if let Some(row) = current {
                let (code, message) = if row.op == Op::Tombstone {
                    (
                        "add_tombstoned",
                        format!(
                            "The {} {key} was retired here; its key cannot be added again.",
                            prospective.kind
                        ),
                    )
                } else {
                    (
                        "duplicate_add",
                        format!(
                            "The {} {key} already exists here; edit it instead.",
                            prospective.kind
                        ),
                    )
                };
                return Err(ApiError::Conflict(code, message).with("current_rev", row.rev));
            }
        }
        Op::Patch | Op::Tombstone => {
            if current.is_none_or(|r| r.op == Op::Tombstone) {
                return Err(ApiError::Missing(
                    "row_not_found",
                    format!("No current {} {key} here.", prospective.kind),
                ));
            }
        }
    }
    if prospective.op == Op::Tombstone {
        return Ok(());
    }
    let before_runnable = current
        .and_then(|r| r.fields.as_object())
        .is_some_and(|f| folded_runnable(key, Some(f)));
    let after = prospective.fields.as_object();
    if let Some(fields) = after {
        for problem in criteria_problems(key, fields) {
            criteria.insert(problem);
        }
    }
    let after_runnable = after.is_some_and(|f| folded_runnable(key, Some(f)));
    if !after_runnable && before_runnable {
        runnability.insert(
            "this write drops the procedure's typed steps and makes the effective procedure non-runnable \
             (the lower layers supply no decodable steps); send the full fields, including the typed \
             `steps` array"
                .to_owned(),
        );
    }
    Ok(())
}

/// Validate a `procedure` row write against the effective procedure of every selection that folds the written
/// layer. `prospective` is the row as it will be current after this revision (fields after the summary recompute,
/// `rev` = the new revision). Every write is validated (never gated on the request fields touching `steps` /
/// `success_criteria` — a label-only patch still defines the layer's row and changes the effective fold; a
/// tombstone can also change the fold when a higher layer holds an override patch). Errors, all 422: `invalid_row`
/// with `errors[]` for an invalid effective `success_criteria`, for a write that converts a previously runnable
/// effective procedure into a non-runnable one, or for a tombstone that leaves a non-runnable effective procedure
/// (`errors[].field = "steps"`); `validation_selection_underivable` when no derived selection folds the layer
/// (including a region sub-layer no stored selection names) — except a `base_dept/<a>` archetype layer whose
/// own row is validated stand-alone when no other layer defines the same key; `validation_incomplete` when the
/// fold inputs are unreadable (a malformed profile/axis-rule definition row anywhere in the head, or a derived
/// selection's fold failing). A stored selection that does not deserialize is skipped per candidate.
pub(crate) async fn validate_procedure_write(
    conn: &mut PgConnection,
    layer: &Layer,
    prospective: &compile::Row,
) -> ApiResult<()> {
    let key = prospective.key.as_str();
    let head = templates::head_model(&mut *conn).await?;
    if let Some(first) = head.errors.first() {
        return Err(ApiError::Unprocessable(
            "validation_incomplete",
            format!(
                "The procedure row {key} in {} cannot be validated: the platform model has unreadable definition \
                 rows ({}).",
                layer.key, first.message
            ),
        ));
    }
    let all_layers = layers::layers(&mut *conn).await?;
    // The effective fold BEFORE this write: `layer_head` as-is, including the written layer's previous current row.
    let before_input = head.input();
    // The row as this revision will leave it current (layer_head's view: one current row per (layer, kind, key)).
    let mut rows = head.rows.clone();
    rows.retain(|r| {
        !(r.layer_id == prospective.layer_id
            && r.kind == prospective.kind
            && r.key == prospective.key)
    });
    rows.push(prospective.clone());
    let after_input = CompileInput {
        layers: &head.layers,
        rows: &rows,
        rules: &head.rules,
        profiles: &head.profiles,
        departments: &head.departments,
    };
    let target_id = layer.id.to_string();
    let mut folded_any = false;
    let mut criteria: BTreeSet<String> = BTreeSet::new();
    let mut runnability: BTreeSet<String> = BTreeSet::new();
    for candidate in candidates(&mut *conn, &all_layers).await? {
        // D111: a region sub-layer folds only for a selection naming its region; candidates whose stored
        // selection names another region (or none) do not fold it (no synthesized region)
        if let Some(region) = &layer.region
            && candidate.selection.region.as_deref() != Some(region.as_str())
        {
            continue;
        }
        let selection = &candidate.selection;
        if !selection.is_base_only_preview(candidate.job.as_deref())
            && !selection.hierarchy_issues().is_empty()
        {
            // an incomplete selection never compiles to a runtime effective procedure
            continue;
        }
        let layers_for = match compile::folded_layer_ids(
            &after_input,
            selection,
            candidate.job.as_deref(),
        ) {
            Ok(ids) => ids,
            Err(errors)
                if errors
                    .iter()
                    .all(|e| e.code == compile::code::PROFILE_NOT_FOUND) =>
            {
                // a selection naming an unknown profile cannot compile (profile_not_found); it has no effective
                // procedure to validate
                continue;
            }
            Err(errors) => {
                let detail = errors
                    .iter()
                    .map(|e| format!("{}: {}", e.code, e.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(ApiError::Unprocessable(
                    "validation_incomplete",
                    format!(
                        "The procedure row {key} in {} cannot be validated: the effective fold failed ({detail}).",
                        layer.key
                    ),
                ));
            }
        };
        if !layers_for.iter().any(|id| id == &target_id) {
            continue; // this selection does not fold the written layer
        }
        let folded = match compile::fold_overlay_item(
            &after_input,
            selection,
            candidate.job.as_deref(),
            &target_id,
            Kind::Procedure,
            key,
        ) {
            Ok(f) => f,
            Err(errors) => {
                let detail = errors
                    .iter()
                    .map(|e| format!("{}: {}", e.code, e.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(ApiError::Unprocessable(
                    "validation_incomplete",
                    format!(
                        "The procedure row {key} in {} cannot be validated: the effective fold failed ({detail}).",
                        layer.key
                    ),
                ));
            }
        };
        folded_any = true;
        let after_runnable = folded_runnable(key, folded.fields.as_ref());
        // `criteria_problems` returns empty for a non-runnable effective procedure (legacy grandfathering), so
        // calling it for every write keeps legacy non-runnable rows editable while validating every runnable fold.
        if let Some(fields) = &folded.fields {
            for problem in criteria_problems(key, fields) {
                criteria.insert(problem);
            }
        }
        if prospective.op == Op::Tombstone {
            // A tombstone is a legitimate removal when the effective procedure disappears (fields None) or stays
            // runnable (a higher layer supplies it, already criteria-checked above). A higher layer's override
            // `patch` re-creates the entry from its own partial fields when the lower layer is gone
            // (`apply_overlay`: a patch with no entry below at rev > 1 acts as the add) — a non-runnable stub that
            // silently dropped the typed steps: refuse. (At rev == 1 the after fold already failed patch_missing
            // above -> validation_incomplete.)
            if folded.fields.is_some() && !after_runnable {
                runnability.insert(
                    "this tombstone leaves the effective procedure non-runnable: a higher layer's override patch \
                     re-creates it from its own fields without the typed `steps`; tombstone the higher layer's row \
                     first or send the full fields"
                        .to_owned(),
                );
            }
        } else if !after_runnable {
            // Never let a write silently convert a runnable effective procedure into a non-runnable one: a partial
            // patch at the layer that holds the typed steps folds over a lower layer whose legacy bare-count `steps`
            // do not decode, so `base_steps` becomes empty and criteria validation would grandfather the result.
            let before_runnable = match compile::fold_overlay_item(
                &before_input,
                selection,
                candidate.job.as_deref(),
                &target_id,
                Kind::Procedure,
                key,
            ) {
                Ok(before) => folded_runnable(key, before.fields.as_ref()),
                // the previous head does not fold for this selection — it was not a runnable effective procedure
                Err(_) => false,
            };
            if before_runnable {
                runnability.insert(
                    "this write drops the procedure's typed steps and makes the effective procedure non-runnable \
                     (the lower layers supply no decodable steps); send the full fields, including the typed \
                     `steps` array"
                        .to_owned(),
                );
            }
        }
    }
    if !folded_any {
        // A `base_dept/<a>` archetype layer no department extends (and no selection names) folds under no
        // derived selection: when NO other layer defines a procedure row for the same key, validate the
        // layer's own row sequence stand-alone (criteria + runnable -> non-runnable, authored-route write
        // semantics). Any other layer defining the key, and any other underivable layer (a job layer, a channel
        // layer, a region sub-layer no selection names), stays fail closed.
        if layer.scope == "base_dept" && layer.region.is_none() {
            if other_layer_defines_key(&all_layers, &head.rows, layer, prospective.kind, key) {
                return Err(ApiError::Unprocessable(
                    "validation_selection_underivable",
                    format!(
                        "The procedure row {key} in {} folds under no derived selection, and another \
                         base/profile/industry layer defines a procedure row for the same key, so the row \
                         cannot be validated stand-alone. A job selection, a job layer template_selection \
                         or a department that folds this layer is needed.",
                        layer.key
                    ),
                ));
            }
            standalone_base_dept_checks(
                &head.rows,
                layer,
                prospective,
                &mut criteria,
                &mut runnability,
            )?;
        } else {
            return Err(ApiError::Unprocessable(
                "validation_selection_underivable",
                format!(
                    "The procedure row {key} in {} folds under no derived selection, so its success_criteria \
                     cannot be validated. A job selection, a job layer template_selection or a department that \
                     folds this layer is needed.",
                    layer.key
                ),
            ));
        }
    }
    if runnability.is_empty() && criteria.is_empty() {
        return Ok(());
    }
    let mut problems: Vec<String> = Vec::new();
    let mut errors: Vec<FieldError> = Vec::new();
    for m in &runnability {
        problems.push(m.clone());
        errors.push(FieldError::new("invalid_value", Some("steps"), m.as_str()));
    }
    for m in &criteria {
        problems.push(m.clone());
        errors.push(FieldError::new(
            "invalid_value",
            Some("success_criteria"),
            m.as_str(),
        ));
    }
    let message = format!(
        "The procedure row {key} is not valid: {}",
        problems.join("; ")
    );
    Err(unprocessable(
        "invalid_row",
        message,
        serde_json::to_value(&errors).unwrap_or(Value::Null),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    fn step(n: u32, name: &str) -> Value {
        json!({
            "step_number": n, "phase": n - 1, "name": name, "operation": "order.read",
            "variant": null, "modality": "observe", "side_effect": "R", "identity_level": "0",
            "confirm_back": false, "gate": false, "args": {},
            "preconditions": [], "postconditions": [], "performed_by": null, "max_per_case": null
        })
    }

    fn fields(steps: Value, criteria: Option<Value>) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("label".into(), json!("P"));
        m.insert("steps".into(), steps);
        if let Some(c) = criteria {
            m.insert("success_criteria".into(), c);
        }
        m
    }

    #[test]
    fn empty_and_absent_criteria_are_valid_for_a_runnable_procedure() {
        let steps = json!([step(1, "order"), step(2, "handover")]);
        assert!(criteria_problems("p@1", &fields(steps.clone(), None)).is_empty());
        assert!(criteria_problems("p@1", &fields(steps.clone(), Some(json!([])))).is_empty());
        assert!(
            criteria_problems("p@1", &fields(steps, Some(json!(["order", "handover"])))).is_empty()
        );
    }

    #[test]
    fn prose_unknown_duplicate_and_invalid_ids_are_rejected() {
        let one = |criteria: Value| {
            let mut f = fields(json!([step(1, "order"), step(2, "handover")]), None);
            f.insert("success_criteria".into(), criteria);
            criteria_problems("p@1", &f)
        };
        let prose = one(json!(["the customer was told where the parcel is"]));
        assert_eq!(prose.len(), 1, "{prose:?}");
        assert!(prose[0].contains("not a step name"), "{prose:?}");

        let unknown = one(json!(["refund"]));
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert!(unknown[0].contains("names no step"), "{unknown:?}");

        let dup = one(json!(["order", "order"]));
        assert_eq!(dup.len(), 1, "{dup:?}");
        assert!(dup[0].contains("repeats"), "{dup:?}");

        let bad_id = one(json!(["Order", "a.b", "a-b", "1x", ""]));
        assert_eq!(bad_id.len(), 5, "{bad_id:?}");
        assert!(
            bad_id.iter().all(|m| m.contains("not a step name")),
            "{bad_id:?}"
        );

        let non_string = one(json!(["order", 7]));
        assert_eq!(non_string.len(), 1, "{non_string:?}");
        assert!(non_string[0].contains("not a string"), "{non_string:?}");

        let long = one(json!(["a".repeat(33)]));
        assert_eq!(long.len(), 1, "{long:?}");
        assert!(long[0].contains("not a step name"), "{long:?}");

        let not_list = one(json!({"order": true}));
        assert_eq!(not_list.len(), 1, "{not_list:?}");
        assert!(not_list[0].contains("must be an array"), "{not_list:?}");
    }

    #[test]
    fn legacy_non_runnable_rows_are_grandfathered() {
        // bare step count
        let count = fields(
            json!(4),
            Some(json!(["the customer was told where the parcel is"])),
        );
        assert!(criteria_problems("order_status@1", &count).is_empty());
        // prose steps (operation null) do not decode to ProcedureStep bodies
        let prose_steps = fields(
            json!([{"step_number": 1, "phase": 0, "name": "ask", "operation": null}]),
            Some(json!(["prose"])),
        );
        assert!(criteria_problems("x@1", &prose_steps).is_empty());
        // one undecodable step in an otherwise typed list -> all or nothing (runtime drops the bodies)
        let mixed = fields(
            json!([
                step(1, "order"),
                {"step_number": 2, "phase": 1, "name": "gate", "operation": null}
            ]),
            Some(json!(["prose"])),
        );
        assert!(criteria_problems("x@1", &mixed).is_empty());
    }
}

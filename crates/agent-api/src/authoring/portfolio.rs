//! Slice S5 — read-only portfolio analysis: combine/split/unbound_knowledge/low_volume_duplicate
//! recommendations over the tenant's own jobs (DESIGN.md §5.2 (e), @verify ja-portfolio.1/2).
//!
//! Read-only over job data: the only table written is `authoring_recommendation` (upserted in the
//! same tenant-scoped transaction as the reads; nothing else is inserted, updated or deleted).
//!
//! Data sources:
//! - jobs: `jobs` rows with `status <> 'archived'` (tenant RLS via `tenancy::begin_scoped`).
//! - selection: `job_target.selection`, parsed through `design::read::selection_of_value`
//!   (NULL/missing/unreadable falls back to the empty `Selection`).
//! - activities and objects: the job's pinned template journey grid
//!   (`journey::grid::load_at` per selected department — the read-only fold of the pinned
//!   `activity` / `activity_object` rows, no compiler/cache writes), merged with the tenant's
//!   `job_overlay_row` rows of object `activity` (extension/override add the activity key and any
//!   `objects` it names; tombstone hides it). Objects are canonical keys (`journey::model::object_key`,
//!   e.g. `case` for `case{return}`), plus the grid's `model_objects`.
//! - knowledge kinds: `job_knowledge_kind` through the readiness leaf-set machinery
//!   (`kinds::leaf_set` + `coverage::leaf_languages`): a required kind is unbound when neither its
//!   own row nor a `*|<kind>` wildcard row resolves it — a tenant leaf that exists (and is fed for
//!   `tenant_data` kinds), or, unless `tenant_data`, a pinned pack with live leaves.
//! - evidence counters: case volume (`agent_case`), gate questions, toolset narrowings,
//!   procedure versions, channel bindings (`connector_bindings`); a count query that fails
//!   propagates the error (never degrades to 0) so a failed transaction cannot poison the
//!   recommendation upsert.
//! - deterministic signals only; no network and no LLM call.
use std::collections::BTreeSet;

use agent_model::compile::{Selection, parse_department};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::store;
use super::types::AuthoringRecommendation;
use crate::design::read::selection_of_value;
use crate::design::{DesignOf, JobRef};
use crate::error::ApiResult;
use crate::journey::grid;
use crate::journey::model::object_key;
use crate::knowledge::coverage::leaf_languages;
use crate::knowledge::kinds::leaf_set;
use crate::platform::templates::TemplatePin;
use crate::state::AppState;
use crate::tenancy::begin_scoped;

/// Threshold for a combine recommendation: at least this many shared activities and at least
/// this Jaccard overlap, OR identical activity sets of at least [`IDENTICAL_MIN`] activities.
const COMBINE_MIN_SHARED: usize = 5;
const COMBINE_MIN_OVERLAP: f32 = 0.6;
const IDENTICAL_MIN: usize = 3;
/// A similar job at most 1/3 the case volume of its twin is a `low_volume_duplicate`.
const LOW_VOLUME_RATIO: i64 = 3;

/// One job's gathered facts for the portfolio signals.
struct JobFacts {
    id: Uuid,
    key: String,
    label: String,
    industry: String,
    departments: BTreeSet<String>,
    activities: BTreeSet<String>,
    objects: BTreeSet<String>,
    /// Required kinds that resolve nothing (`stage`, `kind`), mirroring knowledge readiness.
    unbound: Vec<(String, String)>,
    volume: i64,
    gates: i64,
    narrowings: i64,
    procedures: i64,
    bindings: i64,
}

/// A recommendation before it is upserted into `authoring_recommendation`.
struct NewRec {
    kind: &'static str,
    /// Canonical order (UUID ascending) so the UNIQUE (tenant_id, kind, job_ids) key and the
    /// stale-recommendation comparison are order-stable.
    job_ids: Vec<Uuid>,
    evidence: Value,
}

impl NewRec {
    fn new(kind: &'static str, mut job_ids: Vec<Uuid>, evidence: Value) -> Self {
        job_ids.sort();
        Self {
            kind,
            job_ids,
            evidence,
        }
    }
}

/// The `jobs` evidence array (`{id, key, label}`) in the same canonical order as `job_ids`.
fn job_refs(jobs: &[&JobFacts]) -> Vec<Value> {
    jobs.iter()
        .map(|j| json!({"id": j.id, "key": j.key, "label": j.label}))
        .collect()
}

fn jaccard(a: usize, b: usize, shared: usize) -> f32 {
    let union = a + b - shared;
    if union == 0 {
        0.0
    } else {
        shared as f32 / union as f32
    }
}

/// Gather one job's selection, effective activities/objects, knowledge gaps and evidence counters.
async fn gather(
    c: &mut PgConnection,
    st: &AppState,
    id: Uuid,
    key: String,
    label: String,
) -> ApiResult<JobFacts> {
    // Selection: job_target.selection (NULL/missing/unreadable -> empty selection).
    let selection: Selection = match sqlx::query_scalar::<_, Option<Value>>(
        "SELECT selection FROM job_target WHERE job_id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .flatten()
    {
        Some(v) if !v.is_null() => selection_of_value(&v).unwrap_or_default(),
        _ => Selection::default(),
    };

    let pins: Vec<TemplatePin> =
        sqlx::query_scalar::<_, Value>("SELECT pins FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *c)
            .await?
            .and_then(|v| serde_json::from_value::<Vec<TemplatePin>>(v).ok())
            .unwrap_or_default();

    let mut activities: BTreeSet<String> = BTreeSet::new();
    let mut objects: BTreeSet<String> = BTreeSet::new();
    if !selection.industry.is_empty() {
        for dept_key in &selection.departments {
            let Some((industry, department)) = parse_department(dept_key) else {
                continue;
            };
            if industry != selection.industry {
                continue;
            }
            // A pin/tag that is missing or refuses is skipped: the job still contributes its
            // overlays. The load runs under a savepoint so a failed statement does not abort the
            // surrounding transaction (the later upserts would then fail with 25P02).
            sqlx::query("SAVEPOINT portfolio_grid")
                .execute(&mut *c)
                .await?;
            let journey = grid::load_at(&mut *c, &pins, &selection, &department).await;
            let journey = match journey {
                Ok(j) => {
                    sqlx::query("RELEASE SAVEPOINT portfolio_grid")
                        .execute(&mut *c)
                        .await?;
                    Some(j)
                }
                Err(_) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT portfolio_grid")
                        .execute(&mut *c)
                        .await?;
                    sqlx::query("RELEASE SAVEPOINT portfolio_grid")
                        .execute(&mut *c)
                        .await?;
                    None
                }
            };
            if let Some(journey) = journey {
                for a in &journey.activities {
                    activities.insert(a.key.clone());
                    for o in &a.objects {
                        let canonical = object_key(&o.object);
                        if !canonical.is_empty() {
                            objects.insert(canonical.to_owned());
                        }
                    }
                }
                for o in &journey.model_objects {
                    if !o.is_empty() {
                        objects.insert(o.clone());
                    }
                }
            }
        }
    }

    // Tenant activity refinements over the template journey.
    let rows: Vec<(String, String, Option<Value>)> = sqlx::query_as(
        "SELECT key, kind, item FROM job_overlay_row \
          WHERE job_id = $1 AND object = 'activity' ORDER BY key",
    )
    .bind(id)
    .fetch_all(&mut *c)
    .await?;
    for (row_key, kind, item) in rows {
        match kind.as_str() {
            "tombstone" => {
                activities.remove(&row_key);
            }
            "override" | "extension" => {
                activities.insert(row_key);
                if let Some(Value::Object(map)) = item
                    && let Some(Value::Array(objs)) = map.get("objects")
                {
                    for o in objs {
                        let name = match o {
                            Value::String(s) => Some(s.as_str()),
                            Value::Object(m) => m.get("object").and_then(Value::as_str),
                            _ => None,
                        };
                        if let Some(name) = name
                            && !name.is_empty()
                        {
                            objects.insert(object_key(name).to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Required kinds nothing resolves: mirror knowledge readiness through the real leaf-set
    // machinery. A binding's tenant leaf resolves when it is an existing leaf store, and is
    // `tenant_fed` when `coverage::leaf_languages` reports documents; its packs resolve when at
    // least one pinned pack has live leaves (`PackLeaves::live`). `tenant_data` kinds need the
    // fed tenant leaf; other kinds resolve on the leaf or a live pack. The kind's own stage row
    // and a `*|<kind>` wildcard row are each tried; a binding whose leaf-set read fails resolves
    // nothing instead of failing the analysis.
    let kind_rows: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT stage, kind, required, tenant_data \
           FROM job_knowledge_kind WHERE job_id = $1 ORDER BY stage, kind",
    )
    .bind(id)
    .fetch_all(&mut *c)
    .await?;
    let job = JobRef {
        id,
        key: key.clone(),
    };
    let mut unbound: Vec<(String, String)> = Vec::new();
    for (stage, kind, required, tenant_data) in &kind_rows {
        if !*required {
            continue;
        }
        let mut tenant = false;
        let mut tenant_fed = false;
        let mut packs = false;
        let mut stages: Vec<&str> = vec![stage.as_str()];
        if stage != "*" && kind_rows.iter().any(|(s, k, _, _)| s == "*" && k == kind) {
            stages.push("*");
        }
        for binding_stage in stages {
            // A failed statement inside leaf_set aborts the transaction; isolate it in a
            // savepoint so that an unusable/stale binding resolves nothing.
            sqlx::query("SAVEPOINT portfolio_kind_binding")
                .execute(&mut *c)
                .await?;
            let binding = leaf_set(
                &mut *c,
                &st.design,
                &job,
                binding_stage,
                kind,
                &DesignOf::Draft,
            )
            .await;
            let binding = match binding {
                Ok(ls) => {
                    sqlx::query("RELEASE SAVEPOINT portfolio_kind_binding")
                        .execute(&mut *c)
                        .await?;
                    Some(ls)
                }
                Err(_) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT portfolio_kind_binding")
                        .execute(&mut *c)
                        .await?;
                    sqlx::query("RELEASE SAVEPOINT portfolio_kind_binding")
                        .execute(&mut *c)
                        .await?;
                    None
                }
            };
            let Some(ls) = binding else {
                continue;
            };
            packs |= ls.packs.iter().any(|p| p.live());
            if let Some(leaf) = ls.tenant_store {
                tenant = true;
                if !leaf_languages(&mut *c, leaf).await?.is_empty() {
                    tenant_fed = true;
                }
            }
        }
        let resolvable = if *tenant_data {
            tenant && tenant_fed
        } else {
            tenant || packs
        };
        if !resolvable {
            unbound.push((stage.clone(), kind.clone()));
        }
    }

    // Evidence counters. Errors propagate: Postgres aborts the whole transaction on any failed
    // statement, so "degrade to 0" would silently poison the later recommendation upsert.
    let volume: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_case WHERE job_id = $1")
        .bind(id)
        .fetch_one(&mut *c)
        .await?;
    let gates: i64 = sqlx::query_scalar("SELECT count(*) FROM job_gate_question WHERE job_id = $1")
        .bind(id)
        .fetch_one(&mut *c)
        .await?;
    let narrowings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM toolset_narrowing WHERE job_id = $1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
    let procedures: i64 =
        sqlx::query_scalar("SELECT count(*) FROM procedure_version WHERE job_id = $1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM connector_bindings WHERE job_id = $1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;

    Ok(JobFacts {
        id,
        key,
        label,
        industry: selection.industry,
        departments: selection.departments.into_iter().collect(),
        activities,
        objects,
        unbound,
        volume,
        gates,
        narrowings,
        procedures,
        bindings,
    })
}

/// Deterministic portfolio analysis over the tenant's non-archived jobs. Writes only
/// `authoring_recommendation` rows (upsert) and returns the tenant's open recommendations.
pub async fn analyse(
    db: &PgPool,
    st: &AppState,
    tenant: Uuid,
) -> ApiResult<Vec<AuthoringRecommendation>> {
    let mut tx = begin_scoped(db, tenant).await?;

    let job_rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, key, label FROM jobs WHERE status <> 'archived' ORDER BY key, id",
    )
    .fetch_all(&mut *tx)
    .await?;

    let mut jobs: Vec<JobFacts> = Vec::with_capacity(job_rows.len());
    for (id, key, label) in job_rows {
        jobs.push(gather(&mut tx, st, id, key, label).await?);
    }

    let mut recs: Vec<NewRec> = Vec::new();

    // ---- combine + low_volume_duplicate (pairs) ----
    for (i, a) in jobs.iter().enumerate() {
        for b in &jobs[i + 1..] {
            let shared_departments: Vec<String> = a
                .departments
                .intersection(&b.departments)
                .cloned()
                .collect();
            // DESIGN §5.2(e): overlapping departments + shared activities/objects. Disjoint
            // departments never combine (the old same-industry fallback is gone).
            if shared_departments.is_empty() {
                continue;
            }
            let same_industry = !a.industry.is_empty() && a.industry == b.industry;
            let shared_activities: Vec<String> =
                a.activities.intersection(&b.activities).cloned().collect();
            let shared_objects: Vec<String> = a.objects.intersection(&b.objects).cloned().collect();
            let activity_overlap = jaccard(
                a.activities.len(),
                b.activities.len(),
                shared_activities.len(),
            );
            let object_overlap = jaccard(a.objects.len(), b.objects.len(), shared_objects.len());
            let min_activities = a.activities.len().min(b.activities.len());
            let objects_ok =
                !shared_objects.is_empty() || (a.objects.is_empty() && b.objects.is_empty());
            let similar = objects_ok
                && ((shared_activities.len() >= COMBINE_MIN_SHARED
                    && activity_overlap >= COMBINE_MIN_OVERLAP)
                    || (min_activities >= IDENTICAL_MIN
                        && shared_activities.len() == min_activities));
            if !similar {
                continue;
            }
            // Canonical pair order (UUID ascending) for stored job_ids and the jobs evidence.
            let (first, second) = if a.id <= b.id { (a, b) } else { (b, a) };
            let jobs_evidence = job_refs(&[first, second]);
            recs.push(NewRec::new(
                "combine",
                vec![first.id, second.id],
                json!({
                    "shared_departments": &shared_departments,
                    "shared_activities": &shared_activities,
                    "shared_objects": &shared_objects,
                    "activity_overlap": activity_overlap,
                    "object_overlap": object_overlap,
                    "same_industry": same_industry,
                    "gates": [a.gates, b.gates],
                    "narrowings": [a.narrowings, b.narrowings],
                    "procedures": [a.procedures, b.procedures],
                    "bindings": [a.bindings, b.bindings],
                    "jobs": &jobs_evidence,
                }),
            ));
            // Similar jobs where one carries a much lower case volume. low/high follow volume for
            // the evidence; the stored job_ids stay canonical (ascending).
            let (low, high) = if a.volume <= b.volume { (a, b) } else { (b, a) };
            if high.volume > 0 && low.volume.saturating_mul(LOW_VOLUME_RATIO) <= high.volume {
                recs.push(NewRec::new(
                    "low_volume_duplicate",
                    vec![first.id, second.id],
                    json!({
                        "shared_departments": &shared_departments,
                        "shared_activities": &shared_activities,
                        "shared_objects": &shared_objects,
                        "activity_overlap": activity_overlap,
                        "object_overlap": object_overlap,
                        "low_job": low.key,
                        "high_job": high.key,
                        "low_volume": low.volume,
                        "high_volume": high.volume,
                        "reason": format!(
                            "{} has {} cases against {}'s {} with the same department and overlapping activities",
                            low.key, low.volume, high.key, high.volume
                        ),
                        "jobs": &jobs_evidence,
                    }),
                ));
            }
        }
    }

    // ---- split + unbound_knowledge (per job) ----
    for a in &jobs {
        // Split heuristic: one job spanning at least two departments and at least two distinct
        // activity stage groups (each activity key is `stage:name`, so stage groups are disjoint).
        let stages: BTreeSet<&str> = a
            .activities
            .iter()
            .filter_map(|k| k.split_once(':').map(|(stage, _)| stage))
            .collect();
        if a.departments.len() >= 2 && stages.len() >= 2 {
            let stage_count = stages.len();
            let stage_list: Vec<&str> = stages.into_iter().collect();
            recs.push(NewRec::new(
                "split",
                vec![a.id],
                json!({
                    "departments": &a.departments,
                    "stages": &stage_list,
                    "reason": format!(
                        "{} spans {} departments across {} independent activity stage groups",
                        a.key,
                        a.departments.len(),
                        stage_count
                    ),
                    "jobs": job_refs(&[a]),
                }),
            ));
        }
        if let Some((stage, kind)) = a.unbound.first() {
            let missing: Vec<Value> = a
                .unbound
                .iter()
                .map(|(s, k)| json!({"stage": s, "kind": k}))
                .collect();
            recs.push(NewRec::new(
                "unbound_knowledge",
                vec![a.id],
                json!({
                    "stage": stage,
                    "kind": kind,
                    "missing": missing,
                    "job": a.label,
                    "jobs": job_refs(&[a]),
                }),
            ));
        }
    }

    // Upsert the recommendations this analysis produces (re-opening a previously dismissed row),
    // and close the open ones it no longer produces so stale advice is not returned forever.
    // Only authoring_recommendation rows are touched; job data stays read-only.
    for rec in &recs {
        sqlx::query(
            "INSERT INTO authoring_recommendation (tenant_id, kind, job_ids, evidence) \
             VALUES (app_current_tenant(), $1, $2, $3) \
             ON CONFLICT (tenant_id, kind, job_ids) DO UPDATE \
                 SET evidence = EXCLUDED.evidence, status = 'open', updated_at = now()",
        )
        .bind(rec.kind)
        .bind(rec.job_ids.as_slice())
        .bind(&rec.evidence)
        .execute(&mut *tx)
        .await?;
    }
    let open: Vec<(Uuid, String, Vec<Uuid>)> = sqlx::query_as(
        "SELECT id, kind, job_ids FROM authoring_recommendation WHERE status = 'open'",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (id, kind, job_ids) in open {
        let still = recs
            .iter()
            .any(|r| r.kind == kind.as_str() && r.job_ids == job_ids);
        if !still {
            sqlx::query(
                "UPDATE authoring_recommendation SET status = 'dismissed', updated_at = now() \
                  WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
    }

    let out = store::list_recommendations(&mut *tx).await?;
    tx.commit().await?;
    Ok(out)
}

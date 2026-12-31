//! A run's derived report (adapted from conveyor `actions/eval/report.rs`).
//!
//! **Nothing here is stored.** There is no rollup column and no maintained counter: the report reads the run, its
//! declared metrics, every result row, every failed attempt and the `usage_event` ledger rows for the run, and
//! derives the numbers in Rust. The same rows therefore produce the same report twice.
//!
//! Three rules the numbers obey:
//! - **Per-case means, then the mean of means.** A run with uneven reps (a failed attempt leaves a gap) must not
//!   weight a case by how many of its reps succeeded.
//! - **A truncated or parked attempt is counted, never averaged.** `truncated` and `pending_label` rows are
//!   excluded from every mean and reported on their own; a mean that included them would inflate every regression.
//! - **The noise floor is the held-out sample's.** `1/sqrt(n·reps)` over the headline quality metric's test-split
//!   cases, falling back to all graded cases when the run has no test rows. A confidence interval narrower than
//!   that floor is not a result.
//!
//! Cost is priced from the `usage_event` rows (source `eval`, `eval_run_id`) with the version's `prices` document
//! (`{model: {in_cents_per_1k, out_cents_per_1k}}`): the subject calls, the judge calls and the billed failed
//! attempts. A ledger row the version cannot price is counted in [`CostOut::unpriced`], never silently free.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::Z_95;
use super::climb::paired_delta_ci;

/// `usage_event.use` labels the eval executor writes.
pub const USE_SUBJECT: &str = "eval_subject";
/// The judge calls' metering label.
pub const USE_JUDGE: &str = "eval_judge";
/// Billed failed attempts' metering label.
pub const USE_FAILED: &str = "eval_failed";

/// One declared metric as the report reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricDef {
    pub key: String,
    pub label: String,
    pub role: String,
    pub kind: String,
    pub better: String,
    pub unit: Option<String>,
}

/// One stored result slot.
#[derive(Clone, Debug, PartialEq)]
pub struct ResultRow {
    pub case_id: Uuid,
    pub rep: i32,
    pub status: String,
    pub grade: Value,
}

/// One append-only failed attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptRow {
    pub case_id: Uuid,
    pub rep: i32,
    pub failure_class: String,
}

/// What the report needs from the case row (never the answer key).
#[derive(Clone, Debug, PartialEq)]
pub struct CaseMeta {
    pub case_id: Uuid,
    /// First tag, or `"untagged"`.
    pub tag: String,
    /// `train | test | none`.
    pub split: String,
}

/// One `usage_event` row of the run.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRow {
    pub use_: String,
    pub model: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

/// The run header the report carries.
#[derive(Clone, Debug, PartialEq)]
pub struct ReportRun {
    pub id: Uuid,
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub variant: String,
    pub status: String,
    pub reps: i32,
}

/// One declared metric's numbers over the cases that carry a value.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct MetricStat {
    pub key: String,
    pub label: String,
    pub role: String,
    pub kind: String,
    pub better: String,
    pub unit: Option<String>,
    /// Cases carrying at least one scorable value.
    pub n: i64,
    /// Cases the run covered but this metric has no value for.
    pub missing: i64,
    /// The mean of the case means; `null` when nothing was scored.
    pub mean: Option<f64>,
    pub ci_low: Option<f64>,
    pub ci_high: Option<f64>,
}

/// One group of the per-tag or per-split breakdown.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct GroupStat {
    pub group: String,
    pub n: i64,
    pub metrics: Vec<MetricStat>,
}

/// The failed attempts a run produced, counted rather than averaged.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ErrorCounts {
    pub total: i64,
    pub failed_slots: i64,
    pub by_class: BTreeMap<String, i64>,
}

/// What the run spent, in the unit the version prices in.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CostOut {
    /// `cents` when the version prices its tokens, otherwise `tokens`.
    pub unit: String,
    pub subject: f64,
    pub judge: f64,
    pub failed: f64,
    pub total: f64,
    /// Ledger rows the version could not price (no rate for the model). Counted, never treated as free.
    pub unpriced: i64,
}

/// One run's report.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Report {
    pub run_id: Uuid,
    pub instrument_id: Uuid,
    pub version_id: Uuid,
    pub variant: String,
    pub status: String,
    pub reps: i32,
    pub cases: i64,
    /// Result slots that produced a scorable result.
    pub graded: i64,
    /// Result slots the subject cut at its token limit.
    pub truncated: i64,
    /// Result slots parked for a person (a `human` grader).
    pub pending_label: i64,
    pub errors: ErrorCounts,
    /// Every declared quality metric.
    pub metrics: Vec<MetricStat>,
    /// Every declared perf metric (measured, never graded).
    pub perf: Vec<MetricStat>,
    pub per_tag: Vec<GroupStat>,
    pub per_split: Vec<GroupStat>,
    /// `1/sqrt(n·reps)` for the headline quality metric; `null` when nothing was scored.
    pub noise_floor: Option<f64>,
    /// The headline binary metric's distance to its ceiling; `null` for a float/judge metric.
    pub headroom: Option<f64>,
    pub cost: CostOut,
}

fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    mean.is_finite().then_some(mean)
}

/// Per-case means for one metric over result rows (only `ok` rows count).
fn case_means(results: &[&ResultRow], key: &str) -> Vec<f64> {
    let mut per_case: BTreeMap<Uuid, Vec<f64>> = BTreeMap::new();
    for row in results {
        if row.status != "ok" {
            continue;
        }
        if let Some(value) = row.grade.get(key).and_then(Value::as_f64)
            && value.is_finite()
        {
            per_case.entry(row.case_id).or_default().push(value);
        }
    }
    per_case
        .values()
        .filter_map(|values| mean(values))
        .collect()
}

fn stat(metric: &MetricDef, results: &[&ResultRow], covered: i64) -> MetricStat {
    let means = case_means(results, &metric.key);
    let n = means.len() as i64;
    let (mean_value, ci_low, ci_high) = if means.is_empty() {
        (None, None, None)
    } else {
        let (mean, low, high) = paired_delta_ci(&means, Z_95);
        (Some(mean), Some(low), Some(high))
    };
    MetricStat {
        key: metric.key.clone(),
        label: metric.label.clone(),
        role: metric.role.clone(),
        kind: metric.kind.clone(),
        better: metric.better.clone(),
        unit: metric.unit.clone(),
        n,
        missing: (covered - n).max(0),
        mean: mean_value.filter(|value| value.is_finite()),
        ci_low: ci_low.filter(|value| value.is_finite()),
        ci_high: ci_high.filter(|value| value.is_finite()),
    }
}

fn grouped<'a>(
    results: &[&'a ResultRow],
    meta: &BTreeMap<Uuid, &CaseMeta>,
    group_by: &str,
) -> Vec<(String, Vec<&'a ResultRow>)> {
    let mut groups: BTreeMap<String, Vec<&ResultRow>> = BTreeMap::new();
    for row in results {
        let key = match meta.get(&row.case_id) {
            Some(m) if group_by == "split" => m.split.clone(),
            Some(m) => m.tag.clone(),
            None => "unknown".to_owned(),
        };
        groups.entry(key).or_default().push(row);
    }
    groups.into_iter().collect()
}

fn group_stats(
    metrics: &[MetricDef],
    results: &[&ResultRow],
    meta: &BTreeMap<Uuid, &CaseMeta>,
    group_by: &str,
) -> Vec<GroupStat> {
    grouped(results, meta, group_by)
        .into_iter()
        .map(|(group, rows)| {
            let covered = rows
                .iter()
                .map(|r| r.case_id)
                .collect::<BTreeSet<_>>()
                .len() as i64;
            GroupStat {
                group,
                n: covered,
                metrics: metrics
                    .iter()
                    .map(|metric| stat(metric, &rows, covered))
                    .collect(),
            }
        })
        .collect()
}

/// The headline quality metric: the first declared one.
fn headline(metrics: &[MetricDef]) -> Option<&MetricDef> {
    metrics.iter().find(|metric| metric.role == "quality")
}

/// How many cases carry a scorable value for `metric_key` (optionally narrowed to one split).
fn scored_cases(
    rows: &[&ResultRow],
    metric_key: &str,
    meta: &BTreeMap<Uuid, &CaseMeta>,
    split: Option<&str>,
) -> usize {
    let mut cases: BTreeSet<Uuid> = BTreeSet::new();
    for row in rows {
        if row.status != "ok" {
            continue;
        }
        let Some(meta) = meta.get(&row.case_id) else {
            continue;
        };
        if let Some(split) = split
            && meta.split != split
        {
            continue;
        }
        if row
            .grade
            .get(metric_key)
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        {
            cases.insert(row.case_id);
        }
    }
    cases.len()
}

/// The noise floor for `n` headline cases at `reps` repetitions, or `None` when nothing was scored.
pub fn noise_floor(n: usize, reps: i32) -> Option<f64> {
    if n == 0 || reps <= 0 {
        return None;
    }
    Some(1.0 / ((n as f64) * (reps as f64)).sqrt())
}

/// `prices` is `{model: {in_cents_per_1k, out_cents_per_1k}}`; non-empty means cents, empty means token counts.
pub fn price_usage(usage: &[UsageRow], prices: &Value) -> CostOut {
    let priced = prices.as_object().is_some_and(|m| !m.is_empty());
    let unit = if priced { "cents" } else { "tokens" }.to_owned();
    let mut subject = 0.0_f64;
    let mut judge = 0.0_f64;
    let mut failed = 0.0_f64;
    let mut unpriced = 0_i64;
    for row in usage {
        let add = if priced {
            let rate = prices.get(&row.model).and_then(Value::as_object);
            match rate {
                Some(rate) => {
                    let tin = rate
                        .get("in_cents_per_1k")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let tout = rate
                        .get("out_cents_per_1k")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    row.tokens_in.max(0) as f64 / 1000.0 * tin
                        + row.tokens_out.max(0) as f64 / 1000.0 * tout
                }
                None => {
                    unpriced += 1;
                    continue;
                }
            }
        } else {
            (row.tokens_in.max(0) + row.tokens_out.max(0)) as f64
        };
        match row.use_.as_str() {
            USE_JUDGE => judge += add,
            USE_FAILED => failed += add,
            _ => subject += add,
        }
    }
    CostOut {
        unit,
        subject,
        judge,
        failed,
        total: subject + judge + failed,
        unpriced,
    }
}

/// Build one run's report from its rows.
pub fn build_report(
    run: &ReportRun,
    cases: &[CaseMeta],
    metrics: &[MetricDef],
    results: &[ResultRow],
    attempts: &[AttemptRow],
    usage: &[UsageRow],
    prices: &Value,
) -> Report {
    let meta: BTreeMap<Uuid, &CaseMeta> = cases.iter().map(|c| (c.case_id, c)).collect();
    let rows: Vec<&ResultRow> = results.iter().collect();
    let covered = cases.len() as i64;

    let quality: Vec<MetricDef> = metrics
        .iter()
        .filter(|m| m.role == "quality")
        .cloned()
        .collect();
    let perf: Vec<MetricDef> = metrics
        .iter()
        .filter(|m| m.role == "perf")
        .cloned()
        .collect();

    let metric_stats: Vec<MetricStat> = quality
        .iter()
        .map(|metric| stat(metric, &rows, covered))
        .collect();

    let headline_stat = headline(metrics).and_then(|metric| {
        metric_stats
            .iter()
            .find(|stat| stat.key == metric.key)
            .map(|stat| (metric, stat))
    });

    let n = match headline(metrics) {
        Some(metric) => {
            let test_cases = scored_cases(&rows, &metric.key, &meta, Some("test"));
            if test_cases > 0 {
                test_cases
            } else {
                scored_cases(&rows, &metric.key, &meta, None)
            }
        }
        None => 0,
    };
    let noise_floor = noise_floor(n, run.reps);

    let headroom = headline_stat.and_then(|(metric, stat)| {
        if metric.kind != "binary" {
            return None;
        }
        let mean = stat.mean?;
        Some(if metric.better == "lower" {
            mean
        } else {
            1.0 - mean
        })
    });

    let graded = results.iter().filter(|r| r.status == "ok").count() as i64;
    let truncated = results.iter().filter(|r| r.status == "truncated").count() as i64;
    let pending_label = results
        .iter()
        .filter(|r| r.status == "pending_label")
        .count() as i64;

    let mut by_class: BTreeMap<String, i64> = BTreeMap::new();
    let mut slots: BTreeSet<(Uuid, i32)> = BTreeSet::new();
    for attempt in attempts {
        *by_class.entry(attempt.failure_class.clone()).or_insert(0) += 1;
        slots.insert((attempt.case_id, attempt.rep));
    }

    Report {
        run_id: run.id,
        instrument_id: run.instrument_id,
        version_id: run.version_id,
        variant: run.variant.clone(),
        status: run.status.clone(),
        reps: run.reps,
        cases: covered,
        graded,
        truncated,
        pending_label,
        errors: ErrorCounts {
            total: attempts.len() as i64,
            failed_slots: slots.len() as i64,
            by_class,
        },
        metrics: metric_stats,
        perf: perf
            .iter()
            .map(|metric| stat(metric, &rows, covered))
            .collect(),
        per_tag: group_stats(metrics, &rows, &meta, "tag"),
        per_split: group_stats(metrics, &rows, &meta, "split"),
        noise_floor,
        headroom,
        cost: price_usage(usage, prices),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run() -> ReportRun {
        ReportRun {
            id: Uuid::from_u128(100),
            instrument_id: Uuid::from_u128(1),
            version_id: Uuid::from_u128(2),
            variant: "baseline".into(),
            status: "complete".into(),
            reps: 2,
        }
    }

    fn metric(key: &str) -> MetricDef {
        MetricDef {
            key: key.into(),
            label: key.into(),
            role: "quality".into(),
            kind: "binary".into(),
            better: "higher".into(),
            unit: None,
        }
    }

    fn row(case: u128, rep: i32, status: &str, score: Option<f64>) -> ResultRow {
        ResultRow {
            case_id: Uuid::from_u128(case),
            rep,
            status: status.into(),
            grade: match score {
                Some(s) => json!({ "acc": s }),
                None => json!({}),
            },
        }
    }

    #[test]
    fn mean_of_means_does_not_weight_a_case_by_its_reps() {
        // case 1: reps [1, 0] → 0.5; case 2: one scored rep 1.0 → mean-of-means 0.75 (not 2/3).
        let results = vec![
            row(1, 0, "ok", Some(1.0)),
            row(1, 1, "ok", Some(0.0)),
            row(2, 0, "ok", Some(1.0)),
        ];
        let report = build_report(
            &run(),
            &[
                CaseMeta {
                    case_id: Uuid::from_u128(1),
                    tag: "a".into(),
                    split: "train".into(),
                },
                CaseMeta {
                    case_id: Uuid::from_u128(2),
                    tag: "a".into(),
                    split: "test".into(),
                },
            ],
            &[metric("acc")],
            &results,
            &[],
            &[],
            &json!({}),
        );
        let acc = &report.metrics[0];
        assert_eq!(acc.n, 2);
        assert_eq!(acc.mean, Some(0.75));
        assert_eq!(acc.missing, 0);
        // test-split has one case, reps 2 → noise floor 1/sqrt(2)
        assert!((report.noise_floor.expect("floor") - 1.0 / 2f64.sqrt()).abs() < 1e-12);
        // binary better=higher → headroom = 1 - mean
        assert_eq!(report.headroom, Some(0.25));
    }

    #[test]
    fn truncated_and_pending_are_excluded_from_means_and_counted_apart() {
        let results = vec![
            row(1, 0, "ok", Some(1.0)),
            row(1, 1, "truncated", Some(0.0)),
            row(2, 0, "pending_label", None),
            row(2, 1, "ok", Some(0.5)),
        ];
        let report = build_report(
            &run(),
            &[
                CaseMeta {
                    case_id: Uuid::from_u128(1),
                    tag: "a".into(),
                    split: "train".into(),
                },
                CaseMeta {
                    case_id: Uuid::from_u128(2),
                    tag: "b".into(),
                    split: "test".into(),
                },
            ],
            &[metric("acc")],
            &results,
            &[],
            &[],
            &json!({}),
        );
        assert_eq!(report.graded, 2);
        assert_eq!(report.truncated, 1);
        assert_eq!(report.pending_label, 1);
        assert_eq!(
            report.metrics[0].mean,
            Some(0.75),
            "truncated 0.0 is not averaged"
        );
        // test-split headline cases: case 2 has one ok row → n=1, reps 2 → 1/sqrt(2)
        assert!((report.noise_floor.expect("floor") - 1.0 / 2f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn noise_floor_falls_back_to_all_graded_cases_without_test_rows() {
        let results = vec![row(1, 0, "ok", Some(1.0)), row(2, 0, "ok", Some(0.0))];
        let report = build_report(
            &run(),
            &[
                CaseMeta {
                    case_id: Uuid::from_u128(1),
                    tag: "a".into(),
                    split: "train".into(),
                },
                CaseMeta {
                    case_id: Uuid::from_u128(2),
                    tag: "a".into(),
                    split: "train".into(),
                },
            ],
            &[metric("acc")],
            &results,
            &[],
            &[],
            &json!({}),
        );
        let floor = report.noise_floor.expect("floor");
        assert!(
            (floor - 1.0 / 4f64.sqrt()).abs() < 1e-12,
            "1/sqrt(n*reps) with n=2, reps=2"
        );
    }

    #[test]
    fn ci_is_a_normal_95_percent_interval_over_case_means() {
        let results = vec![row(1, 0, "ok", Some(0.0)), row(2, 0, "ok", Some(1.0))];
        let report = build_report(
            &run(),
            &[
                CaseMeta {
                    case_id: Uuid::from_u128(1),
                    tag: "a".into(),
                    split: "train".into(),
                },
                CaseMeta {
                    case_id: Uuid::from_u128(2),
                    tag: "a".into(),
                    split: "train".into(),
                },
            ],
            &[metric("acc")],
            &results,
            &[],
            &[],
            &json!({}),
        );
        let acc = &report.metrics[0];
        assert_eq!(acc.mean, Some(0.5));
        let low = acc.ci_low.expect("low");
        let high = acc.ci_high.expect("high");
        assert!(low < 0.5 && high > 0.5, "ci {low}..{high}");
    }

    #[test]
    fn per_tag_breakdown_and_error_counts() {
        let results = vec![
            row(1, 0, "ok", Some(1.0)),
            row(2, 0, "ok", Some(0.0)),
            row(3, 0, "ok", Some(1.0)),
        ];
        let attempts = vec![
            AttemptRow {
                case_id: Uuid::from_u128(1),
                rep: 1,
                failure_class: "harness".into(),
            },
            AttemptRow {
                case_id: Uuid::from_u128(1),
                rep: 1,
                failure_class: "harness".into(),
            },
            AttemptRow {
                case_id: Uuid::from_u128(2),
                rep: 0,
                failure_class: "grader".into(),
            },
        ];
        let report = build_report(
            &run(),
            &[
                CaseMeta {
                    case_id: Uuid::from_u128(1),
                    tag: "alpha".into(),
                    split: "train".into(),
                },
                CaseMeta {
                    case_id: Uuid::from_u128(2),
                    tag: "alpha".into(),
                    split: "train".into(),
                },
                CaseMeta {
                    case_id: Uuid::from_u128(3),
                    tag: "beta".into(),
                    split: "test".into(),
                },
            ],
            &[metric("acc")],
            &results,
            &attempts,
            &[],
            &json!({}),
        );
        assert_eq!(report.per_tag.len(), 2);
        let alpha = report
            .per_tag
            .iter()
            .find(|g| g.group == "alpha")
            .expect("alpha");
        assert_eq!(alpha.n, 2);
        assert_eq!(alpha.metrics[0].mean, Some(0.5));
        let beta = report
            .per_tag
            .iter()
            .find(|g| g.group == "beta")
            .expect("beta");
        assert_eq!(beta.metrics[0].mean, Some(1.0));
        assert_eq!(report.errors.total, 3);
        assert_eq!(report.errors.failed_slots, 2);
        assert_eq!(report.errors.by_class.get("harness"), Some(&2));
        assert_eq!(report.errors.by_class.get("grader"), Some(&1));
    }

    #[test]
    fn cost_is_derived_from_the_usage_rows_and_unpriced_rows_are_counted() {
        let prices = json!({"m1": {"in_cents_per_1k": 1.0, "out_cents_per_1k": 2.0}});
        let usage = vec![
            UsageRow {
                use_: USE_SUBJECT.into(),
                model: "m1".into(),
                tokens_in: 1000,
                tokens_out: 500,
            },
            UsageRow {
                use_: USE_JUDGE.into(),
                model: "m1".into(),
                tokens_in: 2000,
                tokens_out: 0,
            },
            UsageRow {
                use_: USE_FAILED.into(),
                model: "unknown-model".into(),
                tokens_in: 10,
                tokens_out: 10,
            },
        ];
        let cost = price_usage(&usage, &prices);
        assert_eq!(cost.unit, "cents");
        assert_eq!(cost.subject, 2.0, "1000 in @1/1k + 500 out @2/1k = 1 + 1");
        assert_eq!(cost.judge, 2.0);
        assert_eq!(cost.failed, 0.0, "unpriced rows contribute nothing");
        assert_eq!(cost.unpriced, 1);
        assert_eq!(cost.total, 4.0);

        let tokens = price_usage(&usage, &json!({}));
        assert_eq!(tokens.unit, "tokens");
        assert_eq!(tokens.subject, 1500.0);
        assert_eq!(tokens.judge, 2000.0);
        assert_eq!(tokens.failed, 20.0);
        assert_eq!(tokens.unpriced, 0);
    }

    #[test]
    fn an_empty_run_reports_no_means_and_no_floor() {
        let report = build_report(
            &run(),
            &[CaseMeta {
                case_id: Uuid::from_u128(1),
                tag: "a".into(),
                split: "train".into(),
            }],
            &[metric("acc")],
            &[],
            &[AttemptRow {
                case_id: Uuid::from_u128(1),
                rep: 0,
                failure_class: "harness".into(),
            }],
            &[],
            &json!({}),
        );
        assert_eq!(report.metrics[0].mean, None);
        assert_eq!(report.noise_floor, None);
        assert_eq!(report.metrics[0].missing, 1);
        assert_eq!(report.errors.total, 1);
    }
}

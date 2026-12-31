//! The evaluation platform: versioned eval instruments, graders, runs, reports, sign-offs and the hillclimb core
//! (docs/plans/agent-eval-platform.md). Modelled on conveyor's S19/S20 eval + climb subsystem
//! (conveyor `crates/actions/src/eval/*`, `crates/domain/src/eval/*`), scoped per tenant + job like every other
//! job-design aggregate and built on the agent platform's own ledgers (`usage_event` source `eval`) and people
//! (human-only sign-off decisions).
//!
//! Modules:
//! - [`store`] — the SQL data plane and the inline run executor (the subject path is one function,
//!   [`store::execute_slot`], supporting `scripted`, `chat_turn` and `gate_point`);
//! - [`grade`] — pure deterministic graders and the shared strict judge-verdict parser;
//! - [`judge`] — rubric/pairwise judge prompts, prompt hashes, the judge-is-not-the-subject guard and the live
//!   judge call ([`judge::invoke`]);
//! - [`split`] — the deterministic, stratified, locked train/test split;
//! - [`report`] — the derived report (mean-of-means, exclusions, noise floor, 95% CI, per-tag/split, cost);
//! - [`climb`] — the pure hillclimb core (keep/revert, stopping, triage, comparability, McNemar, delta floor);
//! - [`routes`] — the HTTP surface under `/api/jobs/{job}/evals`.
//!
//! Invariants this module keeps in one place:
//! - **The answer key is write-only.** `eval_case.expected` lives in its own row type and is never serialised; the
//!   API returns `store::CaseView`, which has no field for it.
//! - **Nothing derived is stored.** Cost is summed from `usage_event` at read time; the report is built in Rust;
//!   climb decisions are recomputed from the settled rows on every call.
//! - **A sign-off a machine can give is not a sign-off.** The decide route takes `JobRequires<role::TenantAdmin>`,
//!   which resolves a person's JWT only; a service token never resolves a `TenantCtx`.
//! - **One implementation of each pure rule** is shared by the runner, the report, the audit controls and climb.

pub mod audit;
pub mod climb;
pub mod grade;
pub mod judge;
pub mod report;
pub mod routes;
pub mod split;
pub mod store;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Lowercase hex SHA-256 of a JSON value's compact text. `serde_json::Value` object maps are ordered by key, so the
/// text is canonical for equal values.
pub fn json_sha256(value: &Value) -> String {
    sha256_hex(value.to_string().as_bytes())
}

/// The `eval_instrument.subject_kind` vocabulary (0315 CHECK).
pub const SUBJECT_KINDS: [&str; 7] = [
    "scripted",
    "chat_turn",
    "gate_point",
    "prompt",
    "instructions",
    "knowledge_retrieval",
    "release",
];

/// The subject kinds the run executor can execute: the deterministic `scripted` fixture, an isolated test turn
/// (`chat_turn`) and a gate-engine replay (`gate_point`). The rest (`prompt`, `instructions`,
/// `knowledge_retrieval`, `release`) are honestly refused at run start with `422 subject_not_wired`.
pub const WIRED_SUBJECT_KINDS: [&str; 3] = ["scripted", "chat_turn", "gate_point"];

/// Whether the run executor can execute `subject_kind`.
pub fn subject_wired(kind: &str) -> bool {
    WIRED_SUBJECT_KINDS.contains(&kind)
}

/// The gates a run start requires (approved at the current digest).
pub const SIGNAL_GATES: [&str; 2] = ["eval_inputs", "eval_grading"];
/// The gates recorded but not gating.
pub const RECORD_GATES: [&str; 2] = ["eval_cost", "eval_harness"];
/// Every gate an instrument sign-off may name.
pub const INSTRUMENT_GATES: [&str; 4] =
    ["eval_cost", "eval_grading", "eval_harness", "eval_inputs"];
/// The climb plan sign-off gate.
pub const CLIMB_PLAN_GATE: &str = "eval_climb_plan";
/// The climb round sign-off gate.
pub const CLIMB_ROUND_GATE: &str = "eval_climb_round";
/// Every gate the sign-off table accepts.
pub const ALL_GATES: [&str; 6] = [
    "eval_climb_plan",
    "eval_climb_round",
    "eval_cost",
    "eval_grading",
    "eval_harness",
    "eval_inputs",
];
/// The z-score of a 95 % normal interval.
pub const Z_95: f64 = 1.96;

/// One case as the instrument digest sees it (including the answer key: editing gold voids a sign-off).
#[derive(Clone, Debug, PartialEq)]
pub struct DigestCase {
    pub id: Uuid,
    pub ordinal: i32,
    pub input: Value,
    pub expected: Option<Value>,
    pub tags: Vec<String>,
    pub source: String,
    pub gold_provenance: String,
    pub split: String,
    pub meta: Value,
}

/// One metric as the instrument digest sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct DigestMetric {
    pub key: String,
    pub role: String,
    pub kind: String,
    pub better: String,
    pub label: String,
    pub unit: Option<String>,
    pub grader_kind: String,
    pub grader: Value,
    pub rubric: Option<String>,
    pub ordinal: i32,
}

/// Everything the digest covers. Recomputed from the current rows every time a version is created, a sign-off is
/// requested or decided, and a run starts — so any edit to a case, a metric, the grader, the prices, the split or
/// the instrument's own fields changes the digest and voids every sign-off taken at the old one.
#[derive(Clone, Debug, PartialEq)]
pub struct InstrumentDigest {
    pub subject_kind: String,
    pub entry_point: String,
    pub model_ref: String,
    pub prompt_ref: String,
    pub inputs_schema: Value,
    pub cases: Vec<DigestCase>,
    pub metrics: Vec<DigestMetric>,
    pub prices: Value,
    pub environment_pins: Value,
    pub split_sha256: Option<String>,
}

/// `"sha256:" + hex` over the instrument's canonical JSON. Cases sort by `(ordinal, id)`, metrics by `(ordinal, key)`
/// so row order never moves the digest.
pub fn instrument_digest(i: &InstrumentDigest) -> String {
    let mut cases: Vec<&DigestCase> = i.cases.iter().collect();
    cases.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.cmp(&b.id)));
    let mut metrics: Vec<&DigestMetric> = i.metrics.iter().collect();
    metrics.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.key.cmp(&b.key)));
    let cases = json!(
        cases
            .into_iter()
            .map(|c| json!({
                "id": c.id.to_string(),
                "ordinal": c.ordinal,
                "input": c.input,
                "expected": c.expected,
                "tags": c.tags,
                "source": c.source,
                "gold_provenance": c.gold_provenance,
                "split": c.split,
                "meta": c.meta,
            }))
            .collect::<Vec<_>>()
    );
    let metrics = json!(
        metrics
            .into_iter()
            .map(|m| json!({
                "key": m.key,
                "role": m.role,
                "kind": m.kind,
                "better": m.better,
                "label": m.label,
                "unit": m.unit,
                "grader_kind": m.grader_kind,
                "grader": m.grader,
                "rubric": m.rubric,
                "ordinal": m.ordinal,
            }))
            .collect::<Vec<_>>()
    );
    let doc = json!({
        "subject_kind": i.subject_kind,
        "entry_point": i.entry_point,
        "model_ref": i.model_ref,
        "prompt_ref": i.prompt_ref,
        "inputs_schema": i.inputs_schema,
        "cases": cases,
        "metrics": metrics,
        "prices": i.prices,
        "environment_pins": i.environment_pins,
        "split_sha256": i.split_sha256,
        "judge_prompts": {
            "rubric": judge::rubric_prompt_sha256(),
            "pairwise": judge::pairwise_prompt_sha256(),
        },
    });
    format!("sha256:{}", json_sha256(&doc))
}

/// The `eval_case.source` vocabulary.
pub const CASE_SOURCES: [&str; 5] = ["production", "ticket", "bdd", "handwritten", "synthesized"];
/// The `eval_case.gold_provenance` vocabulary.
pub const GOLD_PROVENANCES: [&str; 3] = ["human_written", "human_verified", "model"];

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> InstrumentDigest {
        InstrumentDigest {
            subject_kind: "scripted".into(),
            entry_point: String::new(),
            model_ref: String::new(),
            prompt_ref: String::new(),
            inputs_schema: json!({}),
            cases: vec![
                DigestCase {
                    id: Uuid::from_u128(2),
                    ordinal: 1,
                    input: json!({"message": "second"}),
                    expected: Some(json!("second answer")),
                    tags: vec!["b".into()],
                    source: "handwritten".into(),
                    gold_provenance: "human_written".into(),
                    split: "test".into(),
                    meta: json!({}),
                },
                DigestCase {
                    id: Uuid::from_u128(1),
                    ordinal: 0,
                    input: json!({"message": "first"}),
                    expected: Some(json!("first answer")),
                    tags: vec!["a".into()],
                    source: "handwritten".into(),
                    gold_provenance: "human_written".into(),
                    split: "train".into(),
                    meta: json!({}),
                },
            ],
            metrics: vec![DigestMetric {
                key: "answer_exact".into(),
                role: "quality".into(),
                kind: "binary".into(),
                better: "higher".into(),
                label: "Answer".into(),
                unit: None,
                grader_kind: "deterministic".into(),
                grader: json!({"check": "exact"}),
                rubric: None,
                ordinal: 0,
            }],
            prices: json!({}),
            environment_pins: json!({}),
            split_sha256: Some("a".repeat(64)),
        }
    }

    #[test]
    fn digest_is_stable_and_order_independent() {
        let a = instrument_digest(&sample());
        assert!(a.starts_with("sha256:"), "{a}");
        assert_eq!(a.len(), 7 + 64);
        let mut reversed = sample();
        reversed.cases.reverse();
        assert_eq!(
            instrument_digest(&reversed),
            a,
            "row order never moves the digest"
        );
        assert_eq!(instrument_digest(&sample()), a);
    }

    #[test]
    fn digest_changes_when_the_answer_key_or_grader_changes() {
        let base = instrument_digest(&sample());
        let mut edited = sample();
        edited.cases[0].expected = Some(json!("changed"));
        assert_ne!(instrument_digest(&edited), base, "editing gold voids");

        let mut edited = sample();
        edited.metrics[0].grader = json!({"check": "contains"});
        assert_ne!(instrument_digest(&edited), base, "editing a grader voids");

        let mut edited = sample();
        edited.metrics[0].rubric = Some("a rubric".into());
        assert_ne!(instrument_digest(&edited), base, "editing a rubric voids");

        let mut edited = sample();
        edited.split_sha256 = Some("b".repeat(64));
        assert_ne!(
            instrument_digest(&edited),
            base,
            "redrawing the split voids"
        );

        let mut edited = sample();
        edited.prices = json!({"llm": {"in_cents_per_1k": 0.1, "out_cents_per_1k": 0.2}});
        assert_ne!(
            instrument_digest(&edited),
            base,
            "prices are part of the instrument"
        );
    }
}

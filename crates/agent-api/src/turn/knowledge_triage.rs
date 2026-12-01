//! Grounded knowledge triage (a platform route, before the qualifier): a fresh customer turn that *asks a question*
//! and that a **knowledge space** of the job answers is qualified into that space and answered by the static
//! knowledge plan ([`knowledge_phases`](crate::runtime::orchestrator::knowledge_phases)) instead of the procedure
//! the template maps to the space, and before the qualifier model is asked.
//!
//! Why: the qualifier is an LLM classifier. Live (2026-11-29, the Demo Retail tenant) it routed "Who carries the risk
//! if a parcel is lost or damaged on the way?" into `retail:logistics:delivery_problem`, whose procedure needs
//! order state and failed (`tool_failed`), while the same space's own knowledge kind (`policy.shipping`) answers
//! the question at 0.95. A question the job's knowledge answers must not become a service case.
//!
//! The route is deterministic and design-driven, never tenant-specific:
//! - **candidates**: spaces with an area, knowledge kinds that resolve to the job's kinds ([`knowledge_scope`]),
//!   and no tenant-published procedure (a tenant's own procedure is their explicit flow and keeps precedence);
//! - **answerable**: the space's scope searched with the message; a hit at or above [`MIN_HIT_SCORE`] (the same
//!   floor the answer step applies, so a hit here is a grounded answer there) makes it a candidate;
//! - **chosen**: the candidate with the highest score, key order breaking a tie.
//!
//! The plan honours [`QualifiedRequest::knowledge_first`](crate::runtime::domain::QualifiedRequest): the static
//! knowledge answer runs before the space's mapped procedure. The honest limits: the probe is one extra retrieval
//! (bounded by [`PROBE_BUDGET`], retried once when a search itself failed — a failed search is not evidence the
//! question is unanswerable); a request phrased as a question ("Can you cancel my order?") is answered from
//! the knowledge when the corpus reaches the floor — the space's own kinds and the floor bound it; and a request
//! for a person never reaches the drain at all (`conversations::internal` asks
//! [`asks_for_person`](crate::conversations::human::asks_for_person) first).
use std::collections::BTreeMap;
use std::time::Duration;

use uuid::Uuid;

use crate::design::JobRef;
use crate::knowledge::kinds;
use crate::runtime::design::RuntimeDesign;
use crate::runtime::orchestrator::knowledge_scope;
use crate::runtime::runner::builtin::{self, MIN_HIT_SCORE};
use crate::state::AppState;
use crate::strata::rag::{Hit, Layer, QueryReq};

/// The whole probe's budget. The eventual `knowledge.answer` searches again (and calls the answer model), but the
/// probe must not hang a turn on a broken dependency. The first turn of a process can pay a cold draft pack refresh
/// (the pinned packs' leaves fetched from strata, observed at ~4 s for one kind); a 5 s cap aborted exactly that
/// refresh on the live Demo Retail turn, so the probe never saw the hit. 30 s leaves room for the refresh and stays
/// well inside the 120 s answer budget; a probe that still misses falls back to today's path, never an error.
pub const PROBE_BUDGET: Duration = Duration::from_secs(30);

/// The words a message can open with and still be a question without a `?` ("What is your returns policy").
const QUESTION_WORDS: &[&str] = &[
    "who", "what", "when", "where", "why", "which", "whose", "whom", "how", "is", "are", "am",
    "was", "were", "do", "does", "did", "can", "could", "will", "would", "shall", "should", "may",
    "might", "have", "has", "had",
];

/// Does `text` ask a question? `?` anywhere, or a question word as its first word (the `human::words` tokenizer:
/// lowercase, split on non-alphanumeric except `-`). Conservative on purpose: a statement ("My parcel arrived
/// damaged") is a request and takes the procedure path.
pub fn is_question(text: &str) -> bool {
    let t = text.trim();
    if t.contains('?') {
        return true;
    }
    crate::conversations::human::words(t)
        .first()
        .is_some_and(|w| QUESTION_WORDS.contains(&w.as_str()))
}

/// One candidate: the space key and the `(stage, kind)` scope its answer step would search.
pub type Candidate = (String, Vec<(String, String)>);

/// The knowledge spaces of `design`, in key order: an area, a knowledge scope, and no tenant-published procedure.
pub fn candidates(design: &RuntimeDesign) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for space in design.spaces.spaces() {
        if space.area.is_empty() {
            continue;
        }
        let tenant_procedure = design.procedures.iter().any(|p| {
            p.tenant
                && !p.step_defs.is_empty()
                && p.context_space.as_deref() == Some(space.key.as_str())
        });
        if tenant_procedure {
            continue;
        }
        let scope = knowledge_scope(design, &space.key);
        if scope.is_empty() {
            continue;
        }
        out.push((space.key.clone(), scope));
    }
    out
}

/// The candidate with the highest score at or above `floor`; key order (the input's order) breaks a tie. `None`
/// when nothing reaches the floor.
pub fn pick(scored: &[(String, Option<f32>)], floor: f32) -> Option<String> {
    let mut best: Option<(&String, f32)> = None;
    for (key, score) in scored {
        let Some(score) = *score else { continue };
        if score < floor {
            continue;
        }
        if best.is_none_or(|(_, b)| score > b) {
            best = Some((key, score));
        }
    }
    best.map(|(k, _)| k.clone())
}

/// The hit's rank across kinds (the answer step's own order: rerank, else dense, else lexical).
fn score(hit: &Hit) -> f32 {
    hit.scores
        .rerank
        .or(hit.scores.dense)
        .or(hit.scores.lexical)
        .unwrap_or(0.0)
}

/// The best hit score of one kind, counting only the hits the answer step counts (D109: the tenant's own, or a
/// platform hit from a searched pin), at or above [`MIN_HIT_SCORE`]. `Err` is a **failed search**, which must be
/// told apart from "searched, nothing reached the floor": live 2026-12-01 the same question scored 0.999 twice and
/// `none` once with no data change, and the turn fell into the qualifier/handover.
async fn best_for_kind(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    design: &RuntimeDesign,
    stage: &str,
    kind: &str,
    text: &str,
) -> Result<Option<f32>, ()> {
    let req = QueryReq {
        query: text.to_owned(),
        top_k: Some(3),
        ..QueryReq::default()
    };
    let answer = kinds::search(st, tenant, job, stage, kind, &design.of, &req)
        .await
        .map_err(|e| {
            // At the default level a failed probe was invisible, and it silently routes a knowledge question away.
            tracing::warn!(
                tenant = %tenant,
                job = %job.key,
                stage,
                kind,
                code = e.code(),
                "knowledge_triage_search_failed"
            );
        })?;
    let searched = answer.searched;
    let mut hits: Vec<Hit> = answer
        .resp
        .results
        .into_iter()
        .filter(|h| match h.layer {
            Layer::Tenant => true,
            Layer::Platform => h.pack.as_ref().is_some_and(|p| searched.contains(p)),
        })
        .collect();
    builtin::above_floor(&mut hits, MIN_HIT_SCORE);
    Ok(hits
        .iter()
        .map(score)
        .fold(None, |acc, s| Some(acc.map_or(s, |a: f32| a.max(s)))))
}

/// One full probe: every distinct `(stage, kind)` searched once, each space scored, the ceiling logged, and
/// whether any search errored — the fact that decides a retry.
async fn probe_once(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    design: &RuntimeDesign,
    candidates: &[Candidate],
    text: &str,
) -> (Option<String>, bool) {
    // one search per distinct `(stage, kind)`: several spaces can name the same kind
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (_, scope) in candidates {
        for pair in scope {
            if !pairs.contains(pair) {
                pairs.push(pair.clone());
            }
        }
    }
    let mut scores: BTreeMap<(String, String), Option<f32>> = BTreeMap::new();
    let mut errored = false;
    for (stage, kind) in &pairs {
        match best_for_kind(st, tenant, job, design, stage, kind, text).await {
            Ok(best) => {
                scores.insert((stage.clone(), kind.clone()), best);
            }
            Err(()) => {
                errored = true;
                scores.insert((stage.clone(), kind.clone()), None);
            }
        }
    }
    let scored: Vec<(String, Option<f32>)> = candidates
        .iter()
        .map(|(key, scope)| {
            let best = scope
                .iter()
                .filter_map(|pair| scores.get(pair).copied().flatten())
                .fold(None, |acc: Option<f32>, s: f32| {
                    Some(acc.map_or(s, |a| a.max(s)))
                });
            (key.clone(), best)
        })
        .collect();
    let report: Vec<String> = scored
        .iter()
        .map(|(key, score)| match score {
            Some(s) => format!("{key}={s:.3}"),
            None => format!("{key}=none"),
        })
        .collect();
    tracing::info!(
        tenant = %tenant,
        job = %job.key,
        scores = %report.join(","),
        "knowledge_triage_scored"
    );
    (pick(&scored, MIN_HIT_SCORE), errored)
}

/// The space the turn should be answered from, if any: the highest-scoring knowledge space whose scope answers
/// `text` at [`MIN_HIT_SCORE`], or `None` (today's path). Never fails a turn.
pub async fn answerable_space(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    design: &RuntimeDesign,
    text: &str,
) -> Option<String> {
    let candidates = candidates(design);
    if candidates.is_empty() {
        tracing::info!(
            tenant = %tenant,
            job = %job.key,
            "knowledge_triage_no_candidates"
        );
        return None;
    }
    let probe = async {
        let (first, errored) = probe_once(st, tenant, job, design, &candidates, text).await;
        if first.is_none() && errored {
            // A failed search is not evidence the question is unanswerable. One bounded retry keeps a transient
            // upstream failure from turning a knowledge question into a service case.
            tracing::warn!(
                tenant = %tenant,
                job = %job.key,
                "knowledge_triage_retry"
            );
            return probe_once(st, tenant, job, design, &candidates, text)
                .await
                .0;
        }
        first
    };
    match tokio::time::timeout(PROBE_BUDGET, probe).await {
        Ok(Some(space)) => {
            tracing::info!(
                tenant = %tenant,
                job = %job.key,
                space = %space,
                "turn_knowledge_triage"
            );
            Some(space)
        }
        Ok(None) => None,
        Err(_) => {
            tracing::debug!(tenant = %tenant, job = %job.key, "knowledge_triage_over_budget");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shared corpus also feeds the Lean model (proof/vectors/agent-vectors.json): drift fails one side.
    #[test]
    fn the_triage_corpus_matches_the_proof_vectors() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../../../proof/vectors/agent-vectors.json"))
                .unwrap();
        for c in v["triage"].as_array().unwrap() {
            let text = c["text"].as_str().unwrap();
            assert_eq!(
                is_question(text),
                c["expected"].as_bool().unwrap(),
                "{text}"
            );
        }
    }

    fn folded(stage: &str, kind: &str) -> agent_model::compile::FoldedKind {
        agent_model::compile::FoldedKind {
            stage: stage.into(),
            kind: kind.into(),
            label: kind.into(),
            description: String::new(),
            store_key: None,
            required: true,
            tenant_data: false,
            layer: "test".into(),
            set_by: "test".into(),
            departments: Vec::new(),
            row_id: format!("row-{kind}"),
        }
    }

    fn space(
        key: &str,
        area: &str,
        kinds: &[&str],
        slots: &[&str],
    ) -> crate::runtime::spaces::ContextSpace {
        crate::runtime::spaces::ContextSpace {
            key: key.into(),
            area: area.into(),
            knowledge_kinds: kinds.iter().map(|k| (*k).to_owned()).collect(),
            slots: slots.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn candidates_are_knowledge_spaces_a_tenant_procedure_does_not_serve() {
        let mut d = RuntimeDesign::blank(
            JobRef {
                id: Uuid::nil(),
                key: "j".into(),
            },
            crate::design::DesignOf::Draft,
        );
        d.spaces = crate::runtime::spaces::SpaceCatalog::new(vec![
            space("x:faq:shipping", "faq", &["policy.shipping"], &[]),
            space("x:faq:with_slot", "faq", &["k"], &["a"]),
            space("x:faq:served", "faq", &["k"], &[]),
            space("x:order-support:returns", "order-support", &["k"], &[]),
        ]);
        d.knowledge.kinds = vec![
            folded("delivery", "policy.shipping"),
            folded("support", "k"),
        ];
        // a tenant-published procedure for a space would run instead of the knowledge plan
        let step = serde_json::from_value(serde_json::json!({
            "step_number": 1, "phase": 0, "name": "s1", "operation": "knowledge.answer",
            "variant": null, "modality": "observe", "side_effect": "R", "identity_level": "0",
            "confirm_back": false, "gate": false, "args": {}
        }))
        .unwrap();
        d.procedures = vec![crate::runtime::spaces::TemplateProcedure {
            name: "served".into(),
            version: 1,
            label: "served".into(),
            uses_slots: Vec::new(),
            steps: 1,
            step_defs: vec![step],
            success_criteria: Vec::new(),
            tool_requirements: Vec::new(),
            context_space: Some("x:faq:served".into()),
            builtin_version: None,
            tenant: true,
        }];
        let got: Vec<String> = candidates(&d).into_iter().map(|(k, _)| k).collect();
        // slots and a built-in procedure no longer exclude a space; a tenant procedure does
        assert_eq!(
            got,
            [
                "x:faq:shipping",
                "x:faq:with_slot",
                "x:order-support:returns"
            ]
        );
        assert_eq!(
            candidates(&d)[0].1,
            [("delivery".to_owned(), "policy.shipping".to_owned())]
        );
    }

    #[test]
    fn pick_takes_the_highest_score_and_breaks_ties_by_key_order() {
        let scored = |xs: &[(&str, Option<f32>)]| -> Vec<(String, Option<f32>)> {
            xs.iter().map(|(k, s)| ((*k).to_owned(), *s)).collect()
        };
        assert_eq!(
            pick(
                &scored(&[("a", Some(0.4)), ("b", Some(0.9))]),
                MIN_HIT_SCORE
            ),
            Some("b".into())
        );
        // a tie keeps the first (key order)
        assert_eq!(
            pick(
                &scored(&[("a", Some(0.5)), ("b", Some(0.5))]),
                MIN_HIT_SCORE
            ),
            Some("a".into())
        );
        // below the floor or absent is no answer
        assert_eq!(
            pick(&scored(&[("a", Some(0.34)), ("b", None)]), MIN_HIT_SCORE),
            None
        );
        // the floor itself answers
        assert_eq!(
            pick(&scored(&[("a", Some(MIN_HIT_SCORE))]), MIN_HIT_SCORE),
            Some("a".into())
        );
    }
}

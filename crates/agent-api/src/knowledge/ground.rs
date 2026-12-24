//! The one grounding pipeline every knowledge answer runs through: the runtime's `knowledge.search` /
//! `knowledge.answer` (`crate::runtime::runner::builtin`) and the validation cut answerer
//! (`crate::validation::judge`) apply the same D109 pin rule, [`MIN_HIT_SCORE`] floor, ranking, chunk dedupe
//! and `top_k`, so validation can never be grounded on passages the live runtime would drop, or the reverse.
use uuid::Uuid;

use crate::knowledge::stores::LeafSetAnswer;
use crate::strata::rag::{Hit, Layer};

/// The lowest [`score_of`] a hit may have and still reach the model or the customer. Strata's `/api/query`
/// ignores its own `min_score` for `leaf_ids` queries (it only gates routing, and the leaf-set path never
/// routes), so the floor is applied here, on the hits strata returns. 0.35 is strata's own documented default
/// `min_score` (`strata_rag::query::d_min_score`); scores are normalised to roughly 0..1 (the platform penalty
/// is bounded to [0, 1] on the same scale). A job whose every hit falls below it has "no hits": the answer is
/// not grounded and the case hands over (`ANSWER_GROUNDED`), rather than a weak passage being presented as
/// knowledge.
pub const MIN_HIT_SCORE: f32 = 0.35;

/// A hit's rank across kinds: rerank, else dense, else lexical; a hit with no score at all counts as 0.
pub fn score_of(h: &Hit) -> f32 {
    h.scores
        .rerank
        .or(h.scores.dense)
        .or(h.scores.lexical)
        .unwrap_or(0.0)
}

/// Drops every hit scoring below `floor` (a hit with no score at all counts as 0 and goes; a NaN score is
/// below every floor and goes too).
pub fn above_floor(hits: &mut Vec<Hit>, floor: f32) {
    hits.retain(|h| score_of(h) >= floor);
}

/// D109: a tenant hit is always a passage of the job; a platform hit is one only when its `pack` names a pin
/// its own search reported in `searched` (the leaves of the job's leaf set that were actually searched).
pub fn permitted(h: &Hit, searched: &[String]) -> bool {
    match h.layer {
        Layer::Tenant => true,
        Layer::Platform => h.pack.as_ref().is_some_and(|p| searched.contains(p)),
    }
}

/// The hits a set of per-kind searches may ground an answer on: each answer's [`permitted`] hits, dropped
/// below [`MIN_HIT_SCORE`], ranked over every kind (highest [`score_of`] first), one hit per chunk, at most
/// `top_k`.
pub fn grounded_hits(answers: &[LeafSetAnswer], top_k: usize) -> Vec<Hit> {
    let raw: Vec<Hit> = answers
        .iter()
        .flat_map(|a| {
            a.resp
                .results
                .iter()
                .filter(|h| permitted(h, &a.searched))
                .cloned()
        })
        .collect();
    floor_and_rank(raw, top_k)
}

/// [`grounded_hits`]'s last steps over hits already collected (the runtime collects them per kind while it
/// records each platform hit's pack layer): the floor, one ranking over every kind, one hit per chunk, `top_k`.
pub fn floor_and_rank(mut hits: Vec<Hit>, top_k: usize) -> Vec<Hit> {
    // a passage with no text grounds nothing and must not take a `top_k` slot
    hits.retain(|h| !h.text.trim().is_empty());
    above_floor(&mut hits, MIN_HIT_SCORE);
    hits.sort_by(|a, b| score_of(b).total_cmp(&score_of(a)));
    let mut seen: Vec<Uuid> = Vec::new();
    hits.retain(|h| {
        let new = !seen.contains(&h.chunk_id);
        seen.push(h.chunk_id);
        new
    });
    hits.truncate(top_k);
    hits
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn hit(id: u128, layer: Layer, pack: Option<&str>, scores: serde_json::Value) -> Hit {
        let mut h: Hit = serde_json::from_value(json!({
            "chunk_id": Uuid::from_u128(id),
            "document_id": Uuid::from_u128(id + 1000),
            "text": format!("passage {id}"),
            "scores": scores,
        }))
        .expect("Hit");
        h.layer = layer;
        h.pack = pack.map(str::to_owned);
        h
    }

    fn answer(hits: Vec<Hit>, searched: &[&str]) -> LeafSetAnswer {
        LeafSetAnswer {
            resp: crate::strata::rag::QueryResp {
                results: hits,
                ..Default::default()
            },
            searched: searched.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn the_floor_drops_weak_and_nan_hits_by_the_score_that_ranks_them() {
        let mut nan = hit(7, Layer::Tenant, None, json!({}));
        nan.scores.dense = Some(f32::NAN);
        let mut hits = vec![
            hit(1, Layer::Tenant, None, json!({"dense": 0.9})),
            hit(2, Layer::Tenant, None, json!({"dense": 0.34})),
            hit(3, Layer::Tenant, None, json!({"dense": 0.9, "rerank": 0.2})),
            hit(4, Layer::Tenant, None, json!({"dense": 0.1, "rerank": 0.8})),
            hit(5, Layer::Tenant, None, json!({"dense": 0.35})),
            hit(6, Layer::Tenant, None, json!({})),
            nan,
        ];
        above_floor(&mut hits, MIN_HIT_SCORE);
        let kept: Vec<u128> = hits.iter().map(|h| h.chunk_id.as_u128()).collect();
        assert_eq!(kept, [1, 4, 5]);
    }

    #[test]
    fn a_platform_hit_must_name_a_searched_pin() {
        let pinned = hit(1, Layer::Platform, Some("policy@2"), json!({"dense": 0.9}));
        let unsearched = hit(2, Layer::Platform, Some("old@1"), json!({"dense": 0.9}));
        let tenant = hit(3, Layer::Tenant, None, json!({"dense": 0.5}));
        let a = answer(
            vec![pinned.clone(), unsearched, tenant.clone()],
            &["policy@2"],
        );
        assert!(permitted(&pinned, &a.searched));
        assert_eq!(
            grounded_hits(&[a], 5)
                .iter()
                .map(|h| h.chunk_id.as_u128())
                .collect::<Vec<_>>(),
            [1, 3]
        );
    }

    #[test]
    fn an_empty_passage_grounds_nothing_and_takes_no_slot() {
        let mut empty = hit(1, Layer::Tenant, None, json!({"dense": 0.99}));
        empty.text = "   ".into();
        let real = hit(2, Layer::Tenant, None, json!({"dense": 0.8}));
        let hits = grounded_hits(&[answer(vec![empty, real], &[])], 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id.as_u128(), 2);
    }

    #[test]
    fn one_hit_per_chunk_ranked_worst_kept_cut_and_floor() {
        let first = hit(
            1,
            Layer::Tenant,
            None,
            json!({"dense": 0.95, "rerank": 0.40}),
        );
        let second = hit(2, Layer::Tenant, None, json!({"dense": 0.50}));
        let duplicate = hit(2, Layer::Tenant, None, json!({"dense": 0.10}));
        let weak = hit(3, Layer::Tenant, None, json!({"dense": 0.20}));
        let a = answer(vec![first, second, duplicate, weak], &[]);
        let hits = grounded_hits(&[a], 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id.as_u128(), 2, "ranked by rerank; top_k 1");

        let a = answer(
            vec![
                hit(
                    10,
                    Layer::Tenant,
                    None,
                    json!({"dense": 0.9, "rerank": 0.45}),
                ),
                hit(11, Layer::Tenant, None, json!({"dense": 0.5})),
                hit(12, Layer::Tenant, None, json!({"dense": 0.4})),
            ],
            &[],
        );
        let hits = grounded_hits(&[a], 5);
        let ids: Vec<u128> = hits.iter().map(|h| h.chunk_id.as_u128()).collect();
        assert_eq!(ids, [11, 10, 12], "rerank wins over dense, descending");
    }
}

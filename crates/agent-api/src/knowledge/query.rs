//! Site-deictic query expansion for the knowledge retrieval (issue #294): a visitor question that refers to the
//! site itself ("this site", "your website", "you", "your company") names nothing a reranker can match.
//!
//! Measured 2026-12-28 against the live site stores (bge-reranker-v2-m3 on the deployment's rerank provider):
//! "What does this site offer?" scores 0.00-0.16 against every passage of the site's own knowledge — below
//! [`MIN_HIT_SCORE`] 0.35 — so the FAQ turn was ungrounded (`answer_grounding.dont_know`) and handed over on
//! nonagentic.ai, raisemytickets.com and merqi.nl, while the same question naming the site ("What does Non-Agentic
//! offer?", "What does RaiseMyTickets offer?", "What does Merqi offer?") scores 0.65-0.99. The visitor's words are
//! fine; the query is missing the site it is about.
//!
//! The job's own public name is in its folded `identity` instruction ("You are the assistant on nonagentic.ai, the
//! personal site of George Dekker — ..." / "You are the assistant on merqi.nl, the public website of Merqi — ..."):
//! the host after "the assistant on" and the brand after "site of". When the asked question finds no permitted hit
//! at or above the floor — or only a weak one below [`CONFIDENT_HIT_SCORE`] — [`search_for_question`] retries the
//! one kind search with the deictic phrase replaced by that name (`<Brand> (<host>)` when a brand is named, else
//! the host) and keeps the retry only when it is grounded and scores higher.
//! A question that already grounds confidently is never rewritten, and a question with no site reference is never
//! expanded.
//!
//! Measured live 2026-12-29 (deployed 6704011f): "What do you offer?" on nonagentic.ai found a 0.427 hit against
//! the asked text — above [`MIN_HIT_SCORE`] 0.35, so the retry never ran — and the answer model left it uncited on
//! 1 of 3 runs (`answer_grounding` `dont_know`, `success_criteria_unmet`, handover); the expanded text "What do
//! George Dekker (nonagentic.ai) offer?" scored 0.756 and grounded on every run. The expanded queries measured
//! 0.73–0.94 on the three public sites.

use crate::design::JobRef;
use crate::knowledge::ground::{self, MIN_HIT_SCORE};
use crate::knowledge::kinds;
use crate::knowledge::stores::LeafSetAnswer;
use crate::runtime::design::RuntimeDesign;
use crate::state::AppState;
use crate::strata::rag::QueryReq;
use uuid::Uuid;

/// A hit at or above this score is a confident match: a site-deictic question that already finds one is not
/// rewritten. Between [`MIN_HIT_SCORE`] (0.35, the floor) and this score the asked text found only a weak passage:
/// the answer model may leave it uncited (measured 0.427 on nonagentic.ai, uncited on 1 of 3 runs, handover) while
/// the site-name expansion scores 0.73–0.94 and grounds every time. 0.6 sits between the weak 0.427 and the lowest
/// confident expansion measured (0.728).
pub const CONFIDENT_HIT_SCORE: f32 = 0.6;

/// The job's public site name, read from its folded `identity` instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteName {
    /// The host the assistant is on ("nonagentic.ai", "raisemytickets.com", "merqi.nl").
    pub host: String,
    /// The brand the identity names after "site of" / "website of" ("Merqi", "RaiseMyTickets", "George Dekker"),
    /// when one is named.
    pub brand: Option<String>,
}

impl SiteName {
    /// The name substituted into an expanded query: `<Brand> (<host>)` when a brand is named, else the host.
    pub fn phrase(&self) -> String {
        match &self.brand {
            Some(b) => format!("{b} ({})", self.host),
            None => self.host.clone(),
        }
    }
}

/// The phrases that name the site itself. Longer phrases first, so "this website" is replaced whole before
/// "this site" could match inside it (it cannot: "website" has no word boundary before "site").
pub const SITE_PHRASES: &[&str] = &[
    "this website",
    "this web site",
    "this site",
    "this company",
    "this business",
    "this service",
    "this platform",
    "this page",
    "your website",
    "your web site",
    "your site",
    "your company",
    "your business",
    "your service",
    "your platform",
];

/// The question openers that make "you"/"your" refer to the site (and not to a task: "Can you reset my password?"
/// is a request and is left alone).
pub const QUESTION_TRIGGERS: &[&str] = &[
    "what do you",
    "what can you",
    "what are you",
    "who are you",
    "what services do you",
    "what does this",
    "what is this",
    "tell me about you",
    "tell me about this",
    "about you",
    "about your",
];

/// The site name of a folded `identity` instruction text; `None` when it does not name the site.
pub fn site_name_of(identity: &str) -> Option<SiteName> {
    let lower = identity.to_ascii_lowercase();
    let start = lower.find("the assistant on ")? + "the assistant on ".len();
    let rest = &identity[start..];
    let host = rest
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()?
        .trim()
        .trim_end_matches('.')
        .to_string();
    // a host names a dot (a bare word is not a site name)
    if host.is_empty() || !host.contains('.') || host.len() > 80 {
        return None;
    }
    let brand = ["website of ", "web site of ", "site of "]
        .iter()
        .find_map(|needle| {
            let idx = lower.find(needle)?;
            let tail = &identity[idx + needle.len()..];
            let end = tail
                .find(['—', '–', '.', ',', ';', '\n', '(', ')'])
                .unwrap_or(tail.len());
            let b = tail[..end].trim().trim_end_matches(['-', ' ']).trim();
            (!b.is_empty() && b.len() <= 60 && b.split_whitespace().count() <= 4)
                .then(|| b.to_string())
        });
    Some(SiteName { host, brand })
}

/// The job's site name from its folded `identity` instruction.
pub fn site_name(design: &RuntimeDesign) -> Option<SiteName> {
    design
        .instructions
        .iter()
        .find(|i| i.key == "identity")
        .and_then(|i| site_name_of(&i.text))
}

/// `hay` with every word-boundary occurrence of `needle` (ASCII case-insensitive) replaced by `with`.
fn replace_word_ci(hay: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return hay.to_string();
    }
    let lower = hay.to_ascii_lowercase();
    let n = needle.len();
    let mut out = String::with_capacity(hay.len());
    let mut at = 0usize;
    while let Some(pos) = lower[at..].find(needle) {
        let start = at + pos;
        let end = start + n;
        let before_ok = hay[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = hay[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        out.push_str(&hay[at..start]);
        if before_ok && after_ok {
            out.push_str(with);
        } else {
            out.push_str(&hay[start..end]);
        }
        at = end;
    }
    out.push_str(&hay[at..]);
    out
}

/// The expanded query for a site-deictic question, or `None` when `text` does not refer to the site itself.
/// A site phrase ("this site", "your website", …) is replaced whole; the pronouns ("your", "you", …) are replaced
/// on word boundaries. The caller retries the search with it only when the asked text found nothing grounded.
pub fn expansion(text: &str, site: &SiteName) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let triggered = SITE_PHRASES.iter().any(|p| lower.contains(p))
        || QUESTION_TRIGGERS.iter().any(|p| lower.contains(p));
    if !triggered {
        return None;
    }
    let name = site.phrase();
    let mut out = text.to_string();
    for p in SITE_PHRASES {
        out = replace_word_ci(&out, p, &name);
    }
    // "yourself"/"you're"/"yours" before "your" before "you": the shorter needle must not cut into the longer word
    for p in ["yourself", "you're", "yours", "your", "you"] {
        out = replace_word_ci(&out, p, &name);
    }
    let out = out.trim().to_string();
    (out != text.trim() && !out.is_empty()).then_some(out)
}

/// The best score among the permitted hits at or above [`MIN_HIT_SCORE`] (`None` when nothing is grounded) — the
/// same rule the triage and the answer step apply ([`ground::permitted`], [`ground::score_of`], the floor).
pub fn best_grounded_score(answer: &LeafSetAnswer) -> Option<f32> {
    answer
        .resp
        .results
        .iter()
        .filter(|h| ground::permitted(h, &answer.searched))
        .map(ground::score_of)
        .filter(|s| *s >= MIN_HIT_SCORE)
        .fold(None, |acc: Option<f32>, s| {
            Some(acc.map_or(s, |a| a.max(s)))
        })
}

/// One kind search for a visitor question: the asked text; when it has no permitted hit at or above
/// [`MIN_HIT_SCORE`] — or only a weak one below [`CONFIDENT_HIT_SCORE`] — and the question refers to the site
/// itself, one retry with the site's public name substituted ([`expansion`]), kept only when it is grounded and
/// scores higher. Returns the answer and the query that produced it. A failed retry is logged and never fails the
/// turn: the first answer stands.
#[allow(clippy::too_many_arguments)]
pub async fn search_for_question(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    design: &RuntimeDesign,
    stage: &str,
    kind: &str,
    text: &str,
    top_k: Option<usize>,
) -> crate::error::ApiResult<(LeafSetAnswer, String)> {
    let asked = QueryReq {
        query: text.to_owned(),
        top_k,
        ..QueryReq::default()
    };
    let first = kinds::search(st, tenant, job, stage, kind, &design.of, &asked).await?;
    if best_grounded_score(&first).is_some_and(|s| s >= CONFIDENT_HIT_SCORE) {
        return Ok((first, text.to_owned()));
    }
    let Some(expanded) = site_name(design).and_then(|site| expansion(text, &site)) else {
        return Ok((first, text.to_owned()));
    };
    let retry = QueryReq {
        query: expanded.clone(),
        top_k,
        ..QueryReq::default()
    };
    let second = match kinds::search(st, tenant, job, stage, kind, &design.of, &retry).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(
                tenant = %tenant,
                job = %job.key,
                stage,
                kind,
                code = e.code(),
                "knowledge_query_expansion_failed"
            );
            return Ok((first, text.to_owned()));
        }
    };
    let better = match (best_grounded_score(&first), best_grounded_score(&second)) {
        (None, Some(_)) => true,
        (Some(a), Some(b)) => b > a,
        _ => false,
    };
    if better {
        tracing::info!(
            tenant = %tenant,
            job = %job.key,
            stage,
            kind,
            "knowledge_query_expanded"
        );
        Ok((second, expanded))
    } else {
        Ok((first, text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_site_name_is_read_from_the_identity_instruction() {
        let merqi = site_name_of(
            "You are the assistant on merqi.nl, the public website of Merqi — governed go-to-market autonomy. \
             Merqi runs a company's whole revenue motion.",
        )
        .unwrap();
        assert_eq!(merqi.host, "merqi.nl");
        assert_eq!(merqi.brand.as_deref(), Some("Merqi"));
        assert_eq!(merqi.phrase(), "Merqi (merqi.nl)");

        let rmt = site_name_of(
            "You are the assistant on raisemytickets.com, the public website of RaiseMyTickets — AI ticket \
             intake for internal IT and HR requests.",
        )
        .unwrap();
        assert_eq!(rmt.host, "raisemytickets.com");
        assert_eq!(rmt.brand.as_deref(), Some("RaiseMyTickets"));
        assert_eq!(rmt.phrase(), "RaiseMyTickets (raisemytickets.com)");

        let na = site_name_of(
            "You are the assistant on nonagentic.ai, the personal site of George Dekker. You greet visitors, \
             answer questions about George's work.",
        )
        .unwrap();
        assert_eq!(na.host, "nonagentic.ai");
        assert_eq!(na.brand.as_deref(), Some("George Dekker"));
        assert_eq!(na.phrase(), "George Dekker (nonagentic.ai)");

        // an identity that does not name the site has no name to expand with
        assert!(site_name_of("You are a helpful assistant.").is_none());
        assert!(site_name_of("You are the assistant on the support desk.").is_none());
    }

    #[test]
    fn a_site_deictic_question_is_rewritten_with_the_site_name() {
        let site = SiteName {
            host: "nonagentic.ai".into(),
            brand: Some("Non-Agentic".into()),
        };
        let name = site.phrase();
        for (asked, want) in [
            (
                "What does this site offer?",
                format!("What does {name} offer?"),
            ),
            ("What do you offer?", format!("What do {name} offer?")),
            (
                "What is this website about?",
                format!("What is {name} about?"),
            ),
            (
                "Tell me about this company",
                format!("Tell me about {name}"),
            ),
            (
                "What services do you offer?",
                format!("What services do {name} offer?"),
            ),
            (
                "What can you help me with?",
                format!("What can {name} help me with?"),
            ),
            ("Who are you?", format!("Who are {name}?")),
            ("What do you do?", format!("What do {name} do?")),
            ("Tell me about this site", format!("Tell me about {name}")),
            (
                "What are your opening hours?",
                format!("What are {name} opening hours?"),
            ),
        ] {
            assert_eq!(
                expansion(asked, &site).as_deref(),
                Some(want.as_str()),
                "{asked}"
            );
        }
    }

    #[test]
    fn a_question_with_no_site_reference_is_never_expanded() {
        let site = SiteName {
            host: "nonagentic.ai".into(),
            brand: Some("Non-Agentic".into()),
        };
        for asked in [
            "How do I reset my password?",
            "Where is my order?",
            "What is the price of the Growth plan?",
            "Can you cancel my subscription?",
            "My parcel arrived damaged",
            "What does Conveyor do?",
        ] {
            assert_eq!(expansion(asked, &site), None, "{asked}");
        }
    }

    #[test]
    fn a_word_inside_another_word_is_not_replaced() {
        let site = SiteName {
            host: "merqi.nl".into(),
            brand: Some("Merqi".into()),
        };
        // "you" inside "young" / "your" inside "four" must not match
        let got = expansion("Is this site for young teams of four?", &site).unwrap();
        assert_eq!(got, "Is Merqi (merqi.nl) for young teams of four?");
    }
}

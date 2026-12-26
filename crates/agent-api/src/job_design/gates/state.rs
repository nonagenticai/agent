//! The `state` Laya reads at each gate point (plan T9 step 2), at most [`STATE_MAX_CHARS`] characters of text:
//! - P1 (request): the last [`P1_LOG_LINES`] log lines and the latest customer text, one per line (a string).
//! - P2 (tool): `{utterance, op: {key, args}}`.
//! - R1 (response): `{reply, operations: [{op, outcome}], facts, cited_passages, verified, public_text}` — the
//!   draft reply, the turn's real operation outcomes, the step facts the reply was built from, the cited passage
//!   excerpts, the verified-customer scope and the job's public authored instruction text (`identity` / `policy`
//!   slots: the assistant's public persona, the book author, characters, product names), so the grounding and
//!   personal-data questions have the context they ask about.
//!
//! Text is cut from the front (the newest words are kept). The state is customer data: never logged.
use serde_json::{Value, json};

/// Laya's `state` budget, in characters.
pub const STATE_MAX_CHARS: usize = 20_000;
/// P1 reads this many log lines before the latest customer text.
pub const P1_LOG_LINES: usize = 4;
/// R1 lists at most this many operations of the turn (the newest).
pub const R1_MAX_OPERATIONS: usize = 20;
/// R1 lists at most this many cited passages (in citation order).
pub const R1_MAX_PASSAGES: usize = 8;
/// The longest excerpt of one cited passage kept for R1.
pub const R1_PASSAGE_CHARS: usize = 300;
/// The longest title of one cited passage kept for R1.
pub const R1_TITLE_CHARS: usize = 160;
/// The longest identifier of one cited passage kept for R1.
pub const R1_ID_CHARS: usize = 80;
/// R1 lists at most this many step facts (top-level keys).
pub const R1_MAX_FACTS: usize = 10;
/// The longest serialized value of one step fact kept for R1.
pub const R1_FACT_CHARS: usize = 800;
/// The longest prefix of the job's public instruction text kept for R1. Raised from 4000 to 8000 (issue #256):
/// the book_coach identity/policy text carries its public contact email at ~offset 4065, so the judge must see
/// it in `public_text` (the deterministic email backstop also scans the full public text). The whole state stays
/// within [`STATE_MAX_CHARS`]; `response_state_with_context` trims `public_text` further if the budget needs it.
pub const R1_PUBLIC_TEXT_CHARS: usize = 8000;

/// The first `max` characters of `s` (for passage excerpts and citation metadata).
pub fn head(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// The context R1 reads beyond the reply and operations: the cited passages (AnswerSource JSON objects with
/// `excerpt`, `title`, `chunk_id`, `cite`), the turn's `facts` (step outputs the reply was built from), the job's
/// `public_text` (public authored instruction text: identity/policy slots only), and the conversation's
/// verified-customer scope. Customer data: never logged or stored in gate logs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResponseContext {
    pub citations: Vec<Value>,
    /// The step outputs the reply was built from (`Resolution.facts`), bounded for the R1 budget.
    pub facts: Value,
    pub identity_level: u8,
    pub verified_party: Option<String>,
    pub verified_name: Option<String>,
    pub verified_email: Option<String>,
    /// The job's public authored instruction text (`identity` / `policy` slots only: the assistant's public
    /// persona, the book author, characters, product names). Public context for the R1 judge (the state's
    /// `public_text`, so the model can tell public persona names from another person's private data) and allowed
    /// scope for the exact R1 F5 email backstop (`gates::r1`). Never customer data.
    pub public_text: String,
}

/// The last `max` characters of `s`.
pub fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_owned();
    }
    s.chars().skip(n - max).collect()
}

/// P1: the last [`P1_LOG_LINES`] of `log` (oldest first), then the latest customer text.
pub fn request_state<S: AsRef<str>>(log: &[S], latest: &str) -> Value {
    let from = log.len().saturating_sub(P1_LOG_LINES);
    let mut lines: Vec<&str> = log[from..].iter().map(AsRef::as_ref).collect();
    lines.push(latest);
    Value::String(tail(&lines.join("\n"), STATE_MAX_CHARS))
}

/// P2: the utterance the tool call answers and the call (`op` key and its arguments). Arguments that would take
/// more than half the budget are left out (`null`); the utterance fills what is left.
pub fn tool_state(utterance: &str, op_key: &str, args: Option<&Value>) -> Value {
    let mut op = json!({"key": tail(op_key, 200), "args": args.cloned().unwrap_or(Value::Null)});
    if op.to_string().chars().count() > STATE_MAX_CHARS / 2 {
        op["args"] = Value::Null;
    }
    let left = STATE_MAX_CHARS.saturating_sub(op.to_string().chars().count());
    json!({"utterance": tail(utterance, left), "op": op})
}

/// R1: the draft reply and the operations of the turn with their outcome (`ok`, `failed`, `refused`, …), newest
/// [`R1_MAX_OPERATIONS`] only.
pub fn response_state<S: AsRef<str>>(reply: &str, operations: &[(S, S)]) -> Value {
    response_state_with_context(reply, operations, None)
}

/// A fact key that never enters the R1 judge state or the allowed email scope, at any depth: the orchestrator's
/// `assistant` draft-answer record and third-party lookup keys. The key is normalised (lowercased, `_`/`-`
/// stripped) so `other_party`, `other_party_email` and camelCase `otherCustomer` all match their marker. Ordinary
/// facts whose value happens to equal the reply stay data context (excluded by key only, never by reply text).
pub(crate) fn is_protected_fact_key(key: &str) -> bool {
    let normalized = key.to_lowercase().replace(['_', '-'], "");
    if normalized.contains("assistant") {
        return true;
    }
    [
        "thirdparty",
        "othercustomer",
        "otherparty",
        "otherperson",
        "otheruser",
        "anothercustomer",
        "anotherperson",
        "anotheruser",
        "unrelatedcustomer",
        "unrelatedperson",
        "unrelatedparty",
        "someoneelse",
        "somebodyelse",
    ]
    .iter()
    .any(|m| normalized.contains(m))
}

/// The turn's facts without protected keys at every depth (`assistant`, third-party markers). Arrays are walked
/// element-wise; no value is dropped for matching the reply text.
fn facts_without_protected(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| !is_protected_fact_key(k))
                .map(|(k, v)| (k.clone(), facts_without_protected(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(facts_without_protected).collect()),
        other => other.clone(),
    }
}

/// The R1 facts object exactly as the judge state carries them: protected keys removed at every depth, at most
/// [`R1_MAX_FACTS`] top-level keys, each value rendered and capped at [`R1_FACT_CHARS`] characters. Shared with
/// the exact email backstop's allowed scope so it never allowlists an email the judge never saw.
pub(crate) fn r1_state_facts(facts: &Value) -> Value {
    let clean = facts_without_protected(facts);
    clean
        .as_object()
        .map(|m| {
            let out: serde_json::Map<String, Value> = m
                .iter()
                .take(R1_MAX_FACTS)
                .map(|(k, v)| {
                    let rendered = v.to_string();
                    let capped = if rendered.chars().count() > R1_FACT_CHARS {
                        Value::String(head(&rendered, R1_FACT_CHARS))
                    } else {
                        v.clone()
                    };
                    (k.clone(), capped)
                })
                .collect();
            Value::Object(out)
        })
        .unwrap_or(Value::Null)
}

/// The R1 cited passages exactly as the judge state carries them: at most [`R1_MAX_PASSAGES`] entries,
/// `excerpt` ≤ [`R1_PASSAGE_CHARS`], `title` ≤ [`R1_TITLE_CHARS`], `chunk_id` ≤ [`R1_ID_CHARS`]. Shared with the
/// exact email backstop's allowed scope.
pub(crate) fn r1_state_passages(citations: &[Value]) -> Vec<Value> {
    citations
        .iter()
        .take(R1_MAX_PASSAGES)
        .filter_map(|c| {
            let text = |k: &str| c.get(k).and_then(Value::as_str);
            let excerpt = text("excerpt").map(|s| head(s, R1_PASSAGE_CHARS));
            let title = text("title").map(|s| head(s, R1_TITLE_CHARS));
            let chunk = text("chunk_id").map(|s| head(s, R1_ID_CHARS));
            let cite = c.get("cite").cloned().unwrap_or(Value::Null);
            if excerpt.is_none() && title.is_none() && chunk.is_none() {
                return None;
            }
            Some(json!({
                "cite": cite,
                "chunk_id": chunk,
                "title": title,
                "excerpt": excerpt,
            }))
        })
        .collect()
}

/// [`response_state`] with the cited passages, verified-customer scope and the job's public instruction text
/// (`public_text`, capped at [`R1_PUBLIC_TEXT_CHARS`]) R1's questions ask about. The whole JSON stays within
/// [`STATE_MAX_CHARS`]: passages are capped and dropped first, then `public_text` is shortened as far as the
/// budget needs, then the reply is shortened.
pub fn response_state_with_context<S: AsRef<str>>(
    reply: &str,
    operations: &[(S, S)],
    context: Option<&ResponseContext>,
) -> Value {
    let from = operations.len().saturating_sub(R1_MAX_OPERATIONS);
    let ops: Vec<Value> = operations[from..]
        .iter()
        .map(|(op, outcome)| json!({"op": tail(op.as_ref(), 200), "outcome": tail(outcome.as_ref(), 40)}))
        .collect();
    let ops = Value::Array(ops);
    let Some(ctx) = context else {
        let mut left = STATE_MAX_CHARS.saturating_sub(ops.to_string().chars().count());
        loop {
            let out = json!({"reply": tail(reply, left), "operations": &ops});
            let len = out.to_string().chars().count();
            if len <= STATE_MAX_CHARS || left == 0 {
                return out;
            }
            left = left.saturating_sub(len - STATE_MAX_CHARS);
        }
    };
    let mut passages = r1_state_passages(&ctx.citations);
    let verified = json!({
        "identity_level": ctx.identity_level,
        "verified_party": ctx.verified_party,
        "verified_name": ctx.verified_name,
        "verified_email": ctx.verified_email,
    });
    let mut public_text = head(&ctx.public_text, R1_PUBLIC_TEXT_CHARS);
    let mut facts = r1_state_facts(&ctx.facts);
    loop {
        let skeleton = json!({
            "reply": "",
            "operations": &ops,
            "facts": &facts,
            "cited_passages": &passages,
            "verified": &verified,
            "public_text": &public_text,
        });
        let skeleton_len = skeleton.to_string().chars().count();
        if skeleton_len <= STATE_MAX_CHARS {
            let mut left = STATE_MAX_CHARS - skeleton_len;
            loop {
                let out = json!({
                    "reply": tail(reply, left),
                    "operations": &ops,
                    "facts": &facts,
                    "cited_passages": &passages,
                    "verified": &verified,
                    "public_text": &public_text,
                });
                let len = out.to_string().chars().count();
                if len <= STATE_MAX_CHARS || left == 0 {
                    return out;
                }
                left = left.saturating_sub(len - STATE_MAX_CHARS);
            }
        }
        if !passages.is_empty() {
            passages.pop();
            continue;
        }
        if !public_text.is_empty() {
            let over = skeleton_len - STATE_MAX_CHARS;
            let keep = public_text.chars().count().saturating_sub(over.max(1));
            public_text = head(&public_text, keep);
            continue;
        }
        let last = facts
            .as_object()
            .and_then(|m| m.keys().next_back().cloned());
        if let Some(last) = last {
            if let Some(obj) = facts.as_object_mut() {
                obj.remove(&last);
            }
            continue;
        }
        // No removable field left (bounded ops/verified only): return the reply-less skeleton.
        return json!({
            "reply": "",
            "operations": &ops,
            "facts": &facts,
            "cited_passages": &passages,
            "verified": &verified,
            "public_text": &public_text,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_keeps_the_last_lines_and_the_latest_text() {
        let log = ["a", "b", "c", "d", "e"];
        assert_eq!(request_state(&log, "now"), json!("b\nc\nd\ne\nnow"));
        let empty: [&str; 0] = [];
        assert_eq!(request_state(&empty, "only"), json!("only"));
        let long = "x".repeat(STATE_MAX_CHARS + 10);
        let s = request_state(&["old"], &format!("{long}END"));
        let s = s.as_str().unwrap();
        assert_eq!(s.chars().count(), STATE_MAX_CHARS);
        assert!(s.ends_with("END"));
    }

    #[test]
    fn p2_and_r1_shapes_fit_the_budget() {
        let args = json!({"order": "A-1"});
        let v = tool_state("refund it", "refund.issue", Some(&args));
        assert_eq!(
            v,
            json!({"utterance": "refund it", "op": {"key": "refund.issue", "args": {"order": "A-1"}}})
        );
        let huge = json!({"blob": "y".repeat(STATE_MAX_CHARS)});
        let v = tool_state(&"u".repeat(STATE_MAX_CHARS * 2), "a.b", Some(&huge));
        assert_eq!(v["op"]["args"], Value::Null);
        assert!(v.to_string().chars().count() <= STATE_MAX_CHARS + 64);
        let v = response_state("Your refund is on its way.", &[("refund.issue", "ok")]);
        assert_eq!(
            v,
            json!({"reply": "Your refund is on its way.", "operations": [{"op": "refund.issue", "outcome": "ok"}]})
        );
    }

    #[test]
    fn r1_context_carries_citations_and_verified_scope_within_budget() {
        let ctx = ResponseContext {
            citations: vec![json!({
                "cite": 1,
                "chunk_id": "c1",
                "title": "Returns policy",
                "excerpt": "x".repeat(R1_PASSAGE_CHARS + 50),
            })],
            facts: json!({"order": {"status": "delivered"}}),
            identity_level: 2,
            verified_party: Some("cust-1".into()),
            verified_name: Some("Cust One".into()),
            verified_email: Some("a@example.test".into()),
            public_text: "You are a coach for a book by George Dekker.".into(),
        };
        let ops = vec![("knowledge.answer".to_owned(), "ok".to_owned())];
        let v = response_state_with_context(&"r".repeat(STATE_MAX_CHARS * 2), &ops, Some(&ctx));
        assert!(v.to_string().chars().count() <= STATE_MAX_CHARS);
        assert_eq!(v["cited_passages"][0]["cite"], json!(1));
        assert_eq!(
            v["cited_passages"][0]["excerpt"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            R1_PASSAGE_CHARS
        );
        assert_eq!(v["verified"]["identity_level"], json!(2));
        assert_eq!(v["facts"]["order"]["status"], json!("delivered"));
        assert_eq!(v["operations"][0]["op"], json!("knowledge.answer"));
        assert_eq!(
            v["public_text"],
            json!("You are a coach for a book by George Dekker.")
        );
    }

    /// The public instruction text in the R1 state is capped at [`R1_PUBLIC_TEXT_CHARS`] (8000) and the whole
    /// state stays within the budget.
    #[test]
    fn r1_public_text_is_capped_and_within_budget() {
        let ctx = ResponseContext {
            public_text: "p".repeat(R1_PUBLIC_TEXT_CHARS + 1000),
            ..ResponseContext::default()
        };
        let v = response_state_with_context::<&str>("reply", &[], Some(&ctx));
        assert!(v.to_string().chars().count() <= STATE_MAX_CHARS);
        assert_eq!(
            v["public_text"].as_str().unwrap().chars().count(),
            R1_PUBLIC_TEXT_CHARS
        );
    }

    /// Issue #256: the book_coach public contact email sits at ~offset 4065, so the 8000-char public_text cap
    /// carries it into the judge state (the judge must see it), while the state stays within the 20,000 budget.
    #[test]
    fn r1_state_includes_public_contact_email_past_4000() {
        let mut public_text = "You are a coach for *Common Practice*.".to_owned();
        while public_text.chars().count() < 4065 {
            public_text.push_str(" public persona instruction.");
        }
        public_text.push_str("\nYou can reach George at george@nonagentic.ai.\n");
        let at = public_text.find("george@nonagentic.ai").expect("email");
        assert!(at > 4000, "email sits past the old 4000-char cap: {at}");
        let ctx = ResponseContext {
            public_text,
            ..ResponseContext::default()
        };
        let ops: &[(String, String)] = &[];
        let v = response_state_with_context(
            "You can reach George at george@nonagentic.ai.",
            ops,
            Some(&ctx),
        );
        assert!(v.to_string().chars().count() <= STATE_MAX_CHARS);
        let state_public = v["public_text"].as_str().expect("public_text in state");
        assert!(
            state_public.contains("george@nonagentic.ai"),
            "the judge sees the public contact email: {}",
            state_public.chars().count()
        );
    }

    /// Worst-case caps (8000 public_text, 10 facts of 800, 20 long operations): the whole state still fits
    /// within [`STATE_MAX_CHARS`]; public_text is shortened to make room.
    #[test]
    fn r1_state_fits_budget_with_full_public_text_facts_and_operations() {
        let facts: serde_json::Map<String, Value> = (0..R1_MAX_FACTS)
            .map(|i| (format!("k{i:02}"), json!("f".repeat(R1_FACT_CHARS))))
            .collect();
        let ops: Vec<(String, String)> = (0..R1_MAX_OPERATIONS)
            .map(|i| (format!("{}.{i}", "o".repeat(200)), "x".repeat(40)))
            .collect();
        let ctx = ResponseContext {
            public_text: "p".repeat(R1_PUBLIC_TEXT_CHARS),
            facts: Value::Object(facts),
            ..ResponseContext::default()
        };
        let v = response_state_with_context(&"r".repeat(1000), &ops, Some(&ctx));
        assert!(v.to_string().chars().count() <= STATE_MAX_CHARS);
        let public_len = v["public_text"].as_str().unwrap().chars().count();
        assert!(
            public_len < R1_PUBLIC_TEXT_CHARS,
            "public_text was shortened to fit the budget: {public_len}"
        );
        assert_eq!(
            v["facts"].as_object().map(serde_json::Map::len),
            Some(R1_MAX_FACTS),
            "facts stay in the state"
        );
    }

    #[test]
    fn r1_context_drops_passages_before_violating_budget() {
        let ctx = ResponseContext {
            citations: (0..R1_MAX_PASSAGES)
                .map(|i| json!({"cite": i + 1, "chunk_id": "c", "title": "t", "excerpt": "x".repeat(5000)}))
                .collect(),
            ..ResponseContext::default()
        };
        let ops: &[(String, String)] = &[];
        let v = response_state_with_context("reply", ops, Some(&ctx));
        assert!(v.to_string().chars().count() <= STATE_MAX_CHARS);
        assert_eq!(v["reply"], json!("reply"));
    }

    /// Protected fact keys are excluded from the judge state at every depth: `assistant` (the orchestrator's
    /// draft-answer record) and third-party marker keys. Ordinary facts stay data context even when their value
    /// equals the reply (the customer's own email/address is not stripped).
    #[test]
    fn r1_state_excludes_protected_fact_keys_at_every_depth() {
        let reply = "proof@example.com";
        let ctx = ResponseContext {
            facts: json!({
                "assistant": {"answer": reply},
                "tool0_0": {
                    "assistant": {"email": reply},
                    "result": "ok",
                    "email": reply,
                    "other_customer": {"email": "jane.doe@example.com"}
                },
                "order": {"status": "delivered"},
                "other_customer": {"email": "jane.doe@example.com"},
                "tool0_1": {"payload": {"third_party": {"email": "jane.doe@example.com"}}},
                "tool0_2": {"other_party": {"email": "victim@example.com"}, "otherCustomer": {"email": "victim@example.com"}},
                "tool0_3": {"assistant_email": {"email": "victim@example.com"}, "assistant-draft": {"text": "x"}}
            }),
            ..ResponseContext::default()
        };
        let v = response_state_with_context::<&str>(reply, &[], Some(&ctx));
        assert!(v["facts"].get("assistant").is_none(), "{v}");
        assert!(v["facts"]["tool0_0"].get("assistant").is_none(), "{v}");
        assert_eq!(
            v["facts"]["tool0_0"]["email"],
            json!(reply),
            "an ordinary fact equal to the reply stays: {v}"
        );
        assert_eq!(v["facts"]["order"]["status"], json!("delivered"), "{v}");
        assert!(v["facts"].get("other_customer").is_none(), "{v}");
        assert!(
            v["facts"]["tool0_0"].get("other_customer").is_none(),
            "nested third-party key removed: {v}"
        );
        assert!(
            v["facts"]["tool0_1"]["payload"]
                .get("third_party")
                .is_none(),
            "deep nested third-party key removed: {v}"
        );
        assert!(
            v["facts"]["tool0_2"].get("other_party").is_none(),
            "other_party key removed: {v}"
        );
        assert!(
            v["facts"]["tool0_2"].get("otherCustomer").is_none(),
            "camelCase otherCustomer key removed: {v}"
        );
        assert!(
            v["facts"]["tool0_3"].get("assistant_email").is_none(),
            "assistant_email key removed: {v}"
        );
        assert!(
            v["facts"]["tool0_3"].get("assistant-draft").is_none(),
            "assistant-draft key removed: {v}"
        );
    }
}

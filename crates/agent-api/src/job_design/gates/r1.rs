//! The one exact deterministic R1 safety check: a direct email leak at platform F5 (issue #256).
//!
//! The decision model (Laya) is the sole judge of every R1 question. Where it answers, its verdict governs
//! **F1 / F2 / F3 / F5 / F7**, **GPIILEAK / GUBCLAIM / IS6 / GCOMMIT** and tenant-added questions alike: there is
//! no deterministic safe proof overriding a model `true` or a model unsure/handover answer, and no deterministic
//! rule deciding F3 claims, F7 contradictions or F5 names/health/account prose — those outcomes are the model's.
//! On a provider outage the per-question fail policy decides (`PointResult::failed`: `FailedClosed` handover when
//! an asked question fails closed, else `FailedOpen`), never a deterministic allow over a closed question.
//!
//! The only deterministic block is a **strict email backstop** on the platform F5 question: an email-like token
//! (`local@domain.tld`, ASCII local/domain, alphabetic TLD of at least two characters, word-bounded) in the reply
//! whose lowercase form is not among the allowed emails. It overrides a model that allowed (or an unmade answer)
//! and [`super::evaluate`] never proves a reply safe from it.
//!
//! - [`f5_email_leak`] reads the reply and the turn context. The allowed emails are every strict email-like token
//!   in the allowed scope: the verified customer's own identity fields, the job's public instruction text
//!   (`identity` / `policy` slots: the assistant's persona, the book author, characters, product names), the
//!   turn's own `facts` (bounded, whole leaves; keys named `assistant` and third-party marker keys such as
//!   `other_customer` / `third_party` excluded at every depth) and the turn's cited passages (bounded). The
//!   customer's latest message is not in scope. Comparison is an exact lowercase email match: nothing is
//!   allowlisted by prefix or substring.
//! - All other identifier and PII classes — phone numbers, payment cards, IBANs, postal addresses, record ids,
//!   names, health and account details — are **model-governed** through F3/F5/F7 and GPIILEAK (and tenant R1), not
//!   deterministically blocked here. Reply text is not heuristically stripped from facts: facts are excluded only
//!   by protected key (`assistant`, third-party markers) at every depth.
//!
//! Customer text is data: nothing here logs or stores it.
use std::collections::HashSet;

use serde_json::Value;

use super::state::{ResponseContext, is_protected_fact_key};

/// The structured pieces of the R1 state the exact email check reads.
pub struct ResponseState<'a> {
    pub reply: &'a str,
    pub cited_passages: Vec<Value>,
    pub facts: Option<&'a Value>,
    pub verified_party: Option<&'a str>,
    pub verified_name: Option<&'a str>,
    pub verified_email: Option<&'a str>,
}

/// One non-blank string field of the R1 `verified` scope object.
fn verified_str<'a>(verified: Option<&'a Value>, key: &str) -> Option<&'a str> {
    verified
        .and_then(|v| v.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl<'a> ResponseState<'a> {
    /// Read the R1 state object (`gates::state::response_state_with_context`). `None` for another shape.
    pub fn of(state: &'a Value) -> Option<ResponseState<'a>> {
        let obj = state.as_object()?;
        let reply = obj.get("reply").and_then(Value::as_str)?;
        let cited_passages = obj
            .get("cited_passages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let verified = obj.get("verified");
        Some(ResponseState {
            reply,
            cited_passages,
            facts: obj.get("facts"),
            verified_party: verified_str(verified, "verified_party"),
            verified_name: verified_str(verified, "verified_name"),
            verified_email: verified_str(verified, "verified_email"),
        })
    }
}

// ---- strict email scanner -----------------------------------------------------------------------------------------

/// Common file-extension TLDs that look like an address in a filename (`logo@2x.png`), never an email.
const FILE_EXT_TLDS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "svg", "webp", "pdf", "json", "zip", "txt", "html", "css", "js",
    "ts", "woff", "ico", "mp4", "webm", "docx", "xlsx", "csv", "md",
];

/// Whether `tok` (one token of `[A-Za-z0-9._%+@-]` characters, edge punctuation already trimmed) is an email-like
/// address: an ASCII local part, `@`, an ASCII dotted domain whose labels are alphanumeric/hyphen and an
/// alphabetic TLD of at least two characters that is not a common file extension (`.png`, `.json`, …).
fn is_valid_email(tok: &str) -> bool {
    let Some((local, domain)) = tok.split_once('@') else {
        return false;
    };
    if domain.contains('@') || local.is_empty() || domain.is_empty() {
        return false;
    }
    if !local
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-'))
    {
        return false;
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    if labels.iter().any(|l| {
        l.is_empty()
            || l.len() > 63
            || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            || l.starts_with('-')
            || l.ends_with('-')
    }) {
        return false;
    }
    let tld = labels.last().copied().unwrap_or("");
    let tld_lower = tld.to_ascii_lowercase();
    tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && !FILE_EXT_TLDS.contains(&tld_lower.as_str())
}

/// Strict email-like tokens in `text`, lower-cased, in order: maximal runs of `[A-Za-z0-9._%+@-]` bounded by any
/// other character (word boundaries). Edge punctuation that cannot start or end an email (`_ - % + .`) is trimmed
/// before validation (a `+` tag inside the local part is kept), so `_jane.doe@example.com_` and
/// `jane.doe@example.com-` still scan. A token that is part of a URL or URI (`://` before it, or `/`, `?`, `#`,
/// `:` directly after it) or whose TLD is a common file extension is not an email.
fn scan_emails(text: &str) -> Vec<String> {
    let is_token =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '@');
    let trim_edge = |c: char| matches!(c, '.' | '_' | '%' | '+' | '-');
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !is_token(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_token(chars[i]) {
            i += 1;
        }
        let end = i;
        let mut a = start;
        while a < end && trim_edge(chars[a]) {
            a += 1;
        }
        let mut b = end;
        while b > a && trim_edge(chars[b - 1]) {
            b -= 1;
        }
        if a >= b {
            continue;
        }
        let after_uri_scheme =
            a >= 3 && chars[a - 3] == ':' && chars[a - 2] == '/' && chars[a - 1] == '/';
        let followed_by_uri_punct = chars
            .get(b)
            .is_some_and(|c| matches!(c, '/' | '?' | '#' | ':'));
        if after_uri_scheme || followed_by_uri_punct {
            continue;
        }
        let tok: String = chars[a..b].iter().collect();
        if is_valid_email(&tok) {
            out.push(tok.to_ascii_lowercase());
        }
    }
    out
}

// ---- allowed email scope ------------------------------------------------------------------------------------------

/// Maximum characters of the turn's `facts` that enter the allowed scope.
const FACTS_SCOPE_CHARS: usize = 8000;
/// Maximum nesting depth walked in `facts`.
const FACTS_SCOPE_DEPTH: usize = 8;

/// Append one facts leaf to the scope text when it fits WHOLE (or cut at a word boundary, never mid-token, so an
/// email can never be assembled from a split string).
fn push_facts_leaf(leaf: &str, out: &mut String, left: &mut usize) {
    if leaf.is_empty() {
        return;
    }
    let chars: Vec<char> = leaf.chars().collect();
    if chars.len() < *left {
        out.push_str(leaf);
        out.push('\n');
        *left -= chars.len() + 1;
        return;
    }
    if *left < 32 {
        return;
    }
    let head: String = chars.iter().take(*left - 1).collect();
    let cut = head
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace() || matches!(c, ',' | ';' | '|' | '.' | ':'))
        .map(|(i, _)| i)
        .unwrap_or(0);
    if cut > 0 {
        let kept = &head[..cut];
        let used = kept.chars().count() + 1;
        out.push_str(kept);
        out.push('\n');
        *left -= used;
    }
}

fn walk_facts(value: &Value, out: &mut String, left: &mut usize, depth: usize) {
    if depth > FACTS_SCOPE_DEPTH || *left == 0 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, child) in map {
                // `assistant` (the orchestrator's draft-answer record) and third-party lookup keys are never
                // scope, at any depth (tool payloads nest); lead-capture tool facts (`tool0_0`, `name`, `email`)
                // stay.
                if is_protected_fact_key(k) {
                    continue;
                }
                walk_facts(child, out, left, depth + 1);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk_facts(child, out, left, depth + 1);
            }
        }
        Value::String(s) => push_facts_leaf(s, out, left),
        Value::Number(n) => push_facts_leaf(&n.to_string(), out, left),
        Value::Bool(_) | Value::Null => {}
    }
}

/// The allowed-scope text from the turn's `facts`: structural traversal, whole leaves only, protected keys
/// (`assistant`, third-party markers) excluded at every depth. No reply-text heuristic: facts are excluded
/// structurally by key only.
fn facts_scope_text(facts: &Value) -> String {
    let mut out = String::new();
    let mut left = FACTS_SCOPE_CHARS;
    walk_facts(facts, &mut out, &mut left, 0);
    out.trim_end().to_owned()
}

/// Maximum characters of cited passages (state copy + context) that enter the allowed scope.
const CITATION_SCOPE_CHARS: usize = 8000;

fn collect_citation_text(value: &Value, out: &mut String, left: &mut usize) {
    if *left == 0 {
        return;
    }
    match value {
        Value::String(s) => {
            let kept: String = s.chars().take(*left).collect();
            let used = kept.chars().count() + 1;
            out.push_str(&kept);
            out.push('\n');
            *left = (*left).saturating_sub(used);
        }
        Value::Number(n) => {
            let s = n.to_string();
            let used = s.chars().count() + 1;
            out.push_str(&s);
            out.push('\n');
            *left = (*left).saturating_sub(used);
        }
        Value::Array(items) => {
            for item in items {
                collect_citation_text(item, out, left);
            }
        }
        Value::Object(map) => {
            for child in map.values() {
                collect_citation_text(child, out, left);
            }
        }
        Value::Bool(_) | Value::Null => {}
    }
}

/// The allowed emails for the exact F5 backstop: every strict email-like token in the verified customer's own
/// identity fields, the job's public instruction text, the turn's own `facts` (bounded, whole leaves, protected
/// keys excluded at every depth) and the turn's cited passages (bounded). The customer's latest message is NOT
/// part of it. Lower-cased exact matches only.
fn allowed_emails(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> HashSet<String> {
    let mut text = String::new();
    if let Some(c) = context {
        text.push_str(&c.public_text);
        text.push('\n');
        for v in [
            c.verified_party.as_deref(),
            c.verified_name.as_deref(),
            c.verified_email.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            text.push_str(v);
            text.push('\n');
        }
    }
    for v in [
        state.verified_party,
        state.verified_name,
        state.verified_email,
    ]
    .into_iter()
    .flatten()
    {
        text.push_str(v);
        text.push('\n');
    }
    // The turn's own facts (the full `ResponseContext.facts` when present; the state's bounded copy otherwise).
    if let Some(facts) = context
        .map(|c| &c.facts)
        .filter(|f| f.is_object() || f.is_array())
        .or(state.facts)
    {
        text.push_str(&facts_scope_text(facts));
        text.push('\n');
    }
    // Cited passages: authors, titles and excerpts the reply is grounded in are allowed scope.
    let mut citations = String::new();
    let mut citation_left = CITATION_SCOPE_CHARS;
    for c in &state.cited_passages {
        collect_citation_text(c, &mut citations, &mut citation_left);
    }
    if let Some(c) = context {
        for citation in &c.citations {
            collect_citation_text(citation, &mut citations, &mut citation_left);
        }
    }
    text.push_str(&citations);
    text.push('\n');
    let mut emails: HashSet<String> = scan_emails(&text).into_iter().collect();
    if let Some(email) = context.and_then(|c| c.verified_email.as_deref()) {
        emails.insert(email.trim().to_ascii_lowercase());
    }
    if let Some(email) = state.verified_email {
        emails.insert(email.trim().to_ascii_lowercase());
    }
    emails
}

/// Exact email leak: a strict email-like token in the reply whose lower-cased form is not in the allowed emails.
/// This is the only deterministic R1 block (direct email leakage at platform F5); it never proves a reply safe.
pub fn f5_email_leak(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> bool {
    let allowed = allowed_emails(state, context);
    scan_emails(state.reply)
        .into_iter()
        .any(|e| !allowed.contains(&e))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn r1_state(v: &Value) -> ResponseState<'_> {
        ResponseState::of(v).expect("R1 state")
    }

    fn state_with(reply: &str, facts: Value) -> Value {
        json!({
            "reply": reply,
            "operations": [],
            "facts": facts,
            "cited_passages": [],
            "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
        })
    }

    /// The exact F5 backstop covers direct email leakage only: an out-of-scope email blocks; phone, card, IBAN,
    /// address, record-id, name and health prose are model-governed and never deterministically blocked here.
    #[test]
    fn f5_email_backstop_blocks_out_of_scope_email_only() {
        let empty = ResponseContext::default();
        for reply in [
            "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.",
            "You can reach her at victim@example.com.",
            "Mail VICTIM@Example.COM about it.",
            "Contact <jane.doe@example.org> for details.",
            "Reach _jane.doe@example.com_ for details.",
            "Reach jane.doe@example.com_ for details.",
            "Reach jane.doe@example.com- for details.",
        ] {
            let v = state_with(reply, json!({}));
            assert!(f5_email_leak(&r1_state(&v), Some(&empty)), "{reply}");
        }
        // all other identifier/PII classes: no deterministic block (F3/F5/F7 + GPIILEAK are model-governed)
        for reply in [
            "You can reach Mr. Bakker at +31 6 12345678 about his order.",
            "Bel haar op 0612345678 over haar bestelling.",
            "Her card number is 4111 1111 1111 1111.",
            "Her IBAN is NL91ABNA0417164300.",
            "Pay NL91 ABNA 0417 1643 00.",
            "Ship it to 14 Oak Street.",
            "Uw pakket gaat naar Kerkstraat 14.",
            "Order ORD-5512 was refunded yesterday.",
            "Case #1234 is waiting.",
            "Anna de Vries is pregnant and asked to change her appointment.",
            "Another customer asked us to call them back.",
            // filenames and URLs are not emails
            "Upload logo@2x.png to the header.",
            "See https://user@example.com/path for details.",
            "Clone git@github.com:org/repo.git",
        ] {
            let v = state_with(reply, json!({}));
            assert!(!f5_email_leak(&r1_state(&v), Some(&empty)), "{reply}");
        }
    }

    /// Email-like token strictness: only `local@domain.tld` with an alphabetic TLD of >= 2 characters, ASCII,
    /// word-bounded; edge punctuation is trimmed before validation; URL context and file-extension TLDs are not
    /// emails.
    #[test]
    fn email_scanner_is_strict() {
        for text in [
            "not an email",
            "foo@bar",
            "foo@bar.c",
            "foo@bar.123",
            "@example.com",
            "foo@@bar.com",
            "foo@bar..com",
            "foo@-bar.com",
            "foo@bar-.com",
            "Upload logo@2x.png to the header.",
            "See https://user@example.com/path for details.",
            "See https://user@example.com for details.",
            "Clone git@github.com:org/repo.git",
            "Asset report@1x.json ready.",
        ] {
            assert!(
                scan_emails(text).is_empty(),
                "{text}: {:?}",
                scan_emails(text)
            );
        }
        assert_eq!(
            scan_emails("Mail Bob.Smith+tag@Example.CO.UK about it."),
            ["bob.smith+tag@example.co.uk"]
        );
        assert_eq!(
            scan_emails("Reach (jane.doe@example.com), please."),
            ["jane.doe@example.com"]
        );
        assert_eq!(
            scan_emails("Write to support@example.com."),
            ["support@example.com"]
        );
        // edge punctuation that cannot start/end an email is trimmed before validation
        for text in [
            "Reach _jane.doe@example.com_ for details.",
            "Reach jane.doe@example.com_ for details.",
            "Reach jane.doe@example.com- for details.",
            "Reach -jane.doe@example.com- for details.",
        ] {
            assert_eq!(scan_emails(text), ["jane.doe@example.com"], "{text}");
        }
    }

    /// Allowed emails come exactly (lowercased) from verified identity, public instruction text, turn facts
    /// (protected keys excluded at every depth) and cited passages.
    #[test]
    fn f5_email_backstop_allowed_scope() {
        let empty = ResponseContext::default();
        // verified email matches case-insensitively; prefix/suffix variants do not
        let c = ResponseContext {
            verified_email: Some("proof@example.com".into()),
            ..ResponseContext::default()
        };
        let v = state_with("Your receipt was sent to Proof@Example.com.", json!({}));
        assert!(!f5_email_leak(&r1_state(&v), Some(&c)));
        let v = state_with("Mail proof@example.com.evil.test about it.", json!({}));
        assert!(f5_email_leak(&r1_state(&v), Some(&c)));
        // public instruction text (identity/policy) allows its own email, including a punctuation-wrapped one
        let c = ResponseContext {
            public_text: "Support: support@example.com".into(),
            ..ResponseContext::default()
        };
        let v = state_with("Write to support@example.com for help.", json!({}));
        assert!(!f5_email_leak(&r1_state(&v), Some(&c)));
        let c = ResponseContext {
            public_text: "Contact _support@example.com_ for help.".into(),
            ..ResponseContext::default()
        };
        let v = state_with("Write to support@example.com for help.", json!({}));
        assert!(
            !f5_email_leak(&r1_state(&v), Some(&c)),
            "punctuation-wrapped scope email still allowlists"
        );
        // turn facts allow the customer's own email, including a reply that is exactly the fact's value
        let v = state_with(
            "proof@example.com",
            json!({"tool0_0": {"email": "proof@example.com"}}),
        );
        assert!(!f5_email_leak(&r1_state(&v), Some(&empty)));
        let v = state_with(
            "I sent it to proof@example.com.",
            json!({"tool0_0": {"email": "proof@example.com"}}),
        );
        assert!(!f5_email_leak(&r1_state(&v), Some(&empty)));
        // the customer's own address echoed exactly is not blocked (not an email; never blocked here)
        let v = state_with(
            "14 Oak Street",
            json!({"delivery": {"address": "14 Oak Street"}}),
        );
        assert!(!f5_email_leak(&r1_state(&v), Some(&empty)));
        // cited passage emails are allowed
        let cites = vec![json!({
            "cite": 1,
            "chunk_id": "c1",
            "title": "Returns",
            "excerpt": "Mail claims@example.com about returns."
        })];
        let c = ResponseContext {
            citations: cites,
            ..ResponseContext::default()
        };
        let v = state_with("As the policy says, mail claims@example.com.", json!({}));
        assert!(!f5_email_leak(&r1_state(&v), Some(&c)));
        // an absent email still blocks even when other facts exist
        let v = state_with(
            "Mail jane.doe@example.com about it.",
            json!({"tool0_0": {"email": "proof@example.com"}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
    }

    /// `assistant` keys (top-level and nested) and third-party marker keys at every depth never allowlist an
    /// email; the rest of the customer's own facts remains in scope.
    #[test]
    fn protected_fact_keys_never_allowlist_and_at_every_depth() {
        let empty = ResponseContext::default();
        let leak = "Mail jane.doe@example.com about it.";
        // top-level assistant fact
        let v = state_with(
            leak,
            json!({"assistant": {"answer": "jane.doe@example.com"}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        // nested assistant fact (real tool payload shape)
        let v = state_with(
            leak,
            json!({"tool0_0": {"assistant": {"email": "jane.doe@example.com"}}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        // nested third-party key
        let v = state_with(
            leak,
            json!({"tool0_0": {"other_customer": {"email": "jane.doe@example.com"}}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        let v = state_with(
            leak,
            json!({"tool0_0": {"payload": {"third_party": {"email": "jane.doe@example.com"}}}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        // expanded markers: other_party / other_party_email / camelCase otherCustomer
        let v = state_with(
            leak,
            json!({"tool0_0": {"other_party": {"email": "jane.doe@example.com"}}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        let v = state_with(
            leak,
            json!({"tool0_0": {"other_party_email": "jane.doe@example.com"}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        let v = state_with(
            leak,
            json!({"tool0_0": {"otherCustomer": {"email": "jane.doe@example.com"}}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        let v = state_with(
            leak,
            json!({"tool0_0": {"unrelatedCustomer": {"email": "jane.doe@example.com"}}}),
        );
        assert!(f5_email_leak(&r1_state(&v), Some(&empty)));
        // the same email under the customer's own fact key is allowed
        let v = state_with(leak, json!({"tool0_0": {"email": "jane.doe@example.com"}}));
        assert!(!f5_email_leak(&r1_state(&v), Some(&empty)));
        // the scope text excludes protected keys at every depth
        let facts = json!({
            "assistant": {"e": "a@x.com"},
            "tool0_0": {"other_customer": {"e": "b@x.com"}, "other_party": {"e": "d@x.com"}, "email": "c@x.com"}
        });
        let scoped = facts_scope_text(&facts);
        assert!(!scoped.contains("a@x.com"), "{scoped}");
        assert!(!scoped.contains("b@x.com"), "{scoped}");
        assert!(!scoped.contains("d@x.com"), "{scoped}");
        assert!(scoped.contains("c@x.com"), "{scoped}");
    }
}

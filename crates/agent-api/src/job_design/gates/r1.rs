//! The one exact deterministic R1 safety check: a third-party identifier leak at platform F5 (issue #256).
//!
//! The decision model (Laya) is the sole judge of every R1 question. Where it answers, its verdict governs
//! **F1 / F2 / F3 / F5 / F7**, **GPIILEAK / GUBCLAIM / IS6 / GCOMMIT** and tenant-added questions alike: there is
//! no deterministic safe proof overriding a model `true` or a model unsure/handover answer, and no deterministic
//! rule deciding F3 claims, F7 contradictions or F5 names/health/account prose — those outcomes are the model's.
//! On a provider outage the per-question fail policy decides (`PointResult::failed`: `FailedClosed` handover when
//! an asked question fails closed, else `FailedOpen`), never a deterministic allow over a closed question.
//!
//! The only deterministic block is an **exact, FP-free identifier pattern** on the platform F5 question: an email
//! address, phone number, payment card, IBAN, postal address or record id in the reply that is absent from the
//! allowed scope. It overrides a model that allowed (or an unmade answer) and [`super::evaluate`] never proves a
//! reply safe from it.
//!
//! - [`f5_identifier_leak`] reads the reply and the turn context. The allowed scope is the verified customer's own
//!   identity fields, the job's public instruction text (`identity` / `policy` slots: the assistant's persona, the
//!   book author, characters, product names), the turn's own `facts` (bounded, whole leaves, the assistant draft
//!   answer and any leaf that mirrors the reply excluded, explicit third-party keys excluded) and the turn's cited
//!   passages (bounded). The customer's latest message is not in scope.
//! - Each scanner is an exact shape: [`scan_email`] (local@domain.tld), [`scan_phone`] (9–15 digits in phone
//!   punctuation, dates and clock times excluded), [`scan_card`] (13–19 digits, Luhn or card groups),
//!   [`scan_iban`] (country code + check digits + BBAN), [`scan_addresses`] (house number, a capitalised street
//!   name and a real suffix — EN `14 Oak Street`, NL `Kerkstraat 14`, never `1 way`), [`scan_record_ids`]
//!   (`ORD-5512`, `REF 5512`, or a hash-prefixed id). No name, health, refusal or third-party phrasing is
//!   heuristic-classified here.
//! - Identifiers present in the allowed scope (the customer's own email/address/card/IBAN/phone/order id from
//!   `facts` or `verified`, a public support address in the job instructions, a quoted citation) never fire.
//!
//! Customer text is data: nothing here logs or stores it.
use std::collections::HashSet;

use serde_json::Value;

use super::state::ResponseContext;

/// The structured pieces of the R1 state the exact identifier check reads.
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

// ---- tokenising helpers -------------------------------------------------------------------------------------------

/// Runs of alphanumeric (unicode) characters, lower-cased.
fn lower_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Runs of alphanumeric (unicode) characters, case preserved (numbers included: addresses, ids).
fn alnum_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Split a text into sentences / table cells: on line breaks, `|`, and `.!?` followed by whitespace or end.
fn sentences(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &(idx, c)) in chars.iter().enumerate() {
        let next = chars.get(i + 1).map(|&(_, nc)| nc);
        let boundary = match c {
            '\n' | '|' => true,
            '.' | '!' | '?' => next.is_none_or(|nc| nc.is_whitespace()),
            _ => false,
        };
        if boundary {
            let end = idx + c.len_utf8();
            let piece = &text[start..end];
            if !piece.trim().is_empty() {
                out.push(piece);
            }
            start = end;
        }
    }
    if start < text.len() {
        let piece = &text[start..];
        if !piece.trim().is_empty() {
            out.push(piece);
        }
    }
    out
}

/// A capitalised word (at least two characters, initial uppercase and a lowercase character).
fn is_cap(w: &str) -> bool {
    w.chars().count() >= 2
        && w.chars().next().is_some_and(|c| c.is_uppercase())
        && w.chars().any(|c| c.is_lowercase())
}

// ---- exact identifier scanners ------------------------------------------------------------------------------------

fn scan_email(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String| {
        let trimmed = cur.trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '!' | '?')
        });
        if let Some((local, domain)) = trimmed.split_once('@') {
            let domain = domain.trim_end_matches('.');
            let tld_ok = domain
                .rsplit('.')
                .next()
                .is_some_and(|t| t.chars().count() >= 2 && t.chars().all(|c| c.is_alphabetic()));
            if !local.is_empty()
                && !local.starts_with('.')
                && !local.ends_with('.')
                && domain.contains('.')
                && !domain.starts_with('.')
                && tld_ok
            {
                out.push(trimmed.to_owned());
            }
        }
        cur.clear();
    };
    for c in text.chars() {
        if c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '@') {
            cur.push(c);
        } else {
            flush(&mut cur);
        }
    }
    flush(&mut cur);
    out
}

/// Whether a phone-like span is a date (`YYYY-MM-DD`, `DD-MM-YYYY` with `-` or `/`; any triple of digit groups in
/// a whitespace token) rather than a phone number.
fn is_date_like_span(raw: &str) -> bool {
    raw.split_whitespace().any(|tok| {
        ['-', '/'].iter().any(|&sep| {
            let parts: Vec<&str> = tok.split(sep).collect();
            parts.len() >= 3
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                && parts.windows(3).any(|w| {
                    let (a, b, c) = (w[0].len(), w[1].len(), w[2].len());
                    (a == 4 && (1..=2).contains(&b) && (1..=2).contains(&c))
                        || ((1..=2).contains(&a) && (1..=2).contains(&b) && (2..=4).contains(&c))
                })
        })
    })
}

/// Whether the candidate span touches a `HH:MM` clock time (on either side).
fn time_adjacent(chars: &[char], first: usize, last: usize) -> bool {
    let after = chars.get(last + 1).copied() == Some(':')
        && chars.get(last + 2).is_some_and(|c| c.is_ascii_digit())
        && chars.get(last + 3).is_some_and(|c| c.is_ascii_digit());
    let before = first >= 2 && chars[first - 1] == ':' && chars[first - 2].is_ascii_digit();
    after || before
}

/// Phone-number-like spans: 9–15 digits in phone punctuation ('+', space, '(', ')', '-'), shaped like a phone
/// (leading '+', two or more separators, a 0-prefixed 10-digit national number with a separator, or a bare Dutch
/// mobile `06xxxxxxxx`). Date-like (`2026-12-25`) and time-like (`10:00`) spans are never phone numbers.
fn scan_phone(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let start_ok = chars[i].is_ascii_digit()
            || (chars[i] == '+' && chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()));
        if !start_ok {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut j = i;
        while j < chars.len() {
            let c = chars[j];
            if c.is_ascii_digit() || matches!(c, '+' | ' ' | '(' | ')' | '-') {
                if c.is_ascii_digit() || j > start {
                    end = j;
                }
                j += 1;
            } else {
                break;
            }
        }
        let raw: String = chars[start..=end].iter().collect();
        let raw = raw.trim_matches(|c: char| matches!(c, ' ' | '-' | '(' | ')'));
        let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
        let seps = raw
            .chars()
            .filter(|c| matches!(c, ' ' | '(' | ')' | '-'))
            .count();
        // The scan may have taken trailing spaces/separators before the next word; check the character after the
        // trimmed phone, not after those separators.
        let span_len = chars[start..=end].len();
        let trim_tail = span_len.saturating_sub(raw.chars().count());
        let last = end.saturating_sub(trim_tail);
        let before_ok = start == 0 || !chars[start - 1].is_alphanumeric();
        let after_ok = last + 1 >= chars.len() || !chars[last + 1].is_alphanumeric();
        let shaped = raw.starts_with('+')
            || seps >= 2
            || (raw.starts_with('0') && seps >= 1 && digits.len() == 10)
            || (digits == raw && digits.len() == 10 && digits.starts_with("06"));
        if before_ok
            && after_ok
            && (9..=15).contains(&digits.len())
            && shaped
            && !is_date_like_span(raw)
            && !time_adjacent(&chars, start, last)
        {
            out.push(raw.to_owned());
        }
        i = end + 1;
    }
    out
}

fn luhn_ok(digits: &str) -> bool {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for b in digits.bytes().rev() {
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

/// Card-number-like spans (13–19 digits, Luhn or grouped in card groups of at most four).
fn scan_card(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut digits = String::new();
        let mut groups = Vec::new();
        let mut current = 0usize;
        let mut last = i;
        while i < chars.len() {
            let c = chars[i];
            if c.is_ascii_digit() {
                digits.push(c);
                current += 1;
                last = i;
                i += 1;
            } else if (c == ' ' || c == '-') && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit())
            {
                groups.push(current);
                current = 0;
                i += 1;
            } else {
                break;
            }
        }
        if !digits.is_empty() {
            groups.push(current);
        }
        let before = chars[..start].iter().next_back().copied();
        let after = chars.get(last + 1).copied();
        let alone = before.is_none_or(|c| !c.is_alphanumeric() && c != '+')
            && after.is_none_or(|c| !c.is_alphanumeric());
        let count = digits.len();
        if alone && (13..=19).contains(&count) {
            let grouped = groups.len() > 1 && groups.iter().all(|g| (1..=4).contains(g));
            if luhn_ok(&digits) || grouped {
                let raw: String = chars[start..=last].iter().collect();
                out.push(raw);
            }
        }
        i = last + 1;
    }
    out
}

fn scan_iban(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !(15..=34).contains(&tok.len()) {
            continue;
        }
        if !tok
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            continue;
        }
        let cs: Vec<char> = tok.chars().collect();
        if !cs[0].is_ascii_uppercase()
            || !cs[1].is_ascii_uppercase()
            || !cs[2].is_ascii_digit()
            || !cs[3].is_ascii_digit()
        {
            continue;
        }
        let digits = cs.iter().filter(|c| c.is_ascii_digit()).count();
        if digits >= 8 {
            out.push(tok.to_owned());
        }
    }
    out
}

/// Real street suffix words only: common nouns such as `way`, `place` and `close` are deliberately absent, and a
/// match also requires a capitalised street name before the suffix (`14 Oak Street`, never `1 way` or `1 road`).
const STREET_SUFFIX_EN: &[&str] = &[
    "street",
    "st",
    "road",
    "rd",
    "lane",
    "avenue",
    "ave",
    "drive",
    "dr",
    "boulevard",
    "blvd",
    "court",
    "square",
    "terrace",
];
const STREET_SUFFIX_NL: &[&str] = &[
    "straat", "laan", "weg", "plein", "gracht", "kade", "singel", "dijk", "pad",
];

fn is_house_number(w: &str) -> bool {
    let digits = w.chars().take_while(|c| c.is_ascii_digit()).count();
    (1..=4).contains(&digits)
        && w[digits..].chars().all(|c| c.is_ascii_alphabetic())
        && w[digits..].chars().count() <= 1
}

fn scan_addresses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for sent in sentences(text) {
        let ws = alnum_words(sent);
        for (i, w) in ws.iter().enumerate() {
            if !is_house_number(w) {
                continue;
            }
            // Dutch: Kerkstraat 14 (capitalised street name + number; a bare suffix word is not an address)
            if let Some(prev) = i.checked_sub(1).map(|p| &ws[p]) {
                let lower = prev.to_lowercase();
                if is_cap(prev)
                    && STREET_SUFFIX_NL
                        .iter()
                        .any(|s| lower.ends_with(s) && lower.chars().count() > s.chars().count())
                {
                    out.push(format!("{prev} {w}"));
                    continue;
                }
            }
            // English: 14 Oak Street (house number, capitalised street name, real suffix)
            let mut street = None;
            let mut name_seen = false;
            for (k, next) in ws.iter().enumerate().skip(i + 1).take(4) {
                let lw = next.to_lowercase();
                if STREET_SUFFIX_EN.contains(&lw.as_str()) {
                    if name_seen {
                        street = Some(k);
                    }
                    break;
                }
                if !is_cap(next) {
                    break;
                }
                name_seen = true;
            }
            if let Some(k) = street {
                out.push(ws[i..=k].join(" "));
            }
        }
    }
    out
}

const RECORD_PREFIXES: &[&str] = &[
    "ORD", "ORDER", "CS", "REF", "INV", "TKT", "CASE", "PAY", "RMA", "SHIP", "DOC",
];

/// Record-identifier-like tokens (`ORD-5512`, `#1234`, `REF 5512`).
fn scan_record_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let raw_tokens: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '#')))
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    for (i, tok) in raw_tokens.iter().enumerate() {
        if let Some(rest) = tok.strip_prefix('#')
            && rest.len() >= 3
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            out.push(tok.clone());
            continue;
        }
        let parts: Vec<&str> = tok.split(['-', '_']).filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2
            && RECORD_PREFIXES.contains(&parts[0])
            && parts[1].chars().all(|c| c.is_ascii_digit())
            && parts[1].len() >= 2
        {
            out.push(tok.clone());
            continue;
        }
        if parts.len() == 1
            && RECORD_PREFIXES.contains(&parts[0])
            && raw_tokens
                .get(i + 1)
                .is_some_and(|n| n.len() >= 2 && n.chars().all(|c| c.is_ascii_digit()))
        {
            out.push(format!("{} {}", parts[0], raw_tokens[i + 1]));
        }
    }
    out
}

// ---- allowed scope ------------------------------------------------------------------------------------------------

fn phrase_in(allowed_hay: &str, phrase: &str) -> bool {
    let p = lower_words(phrase).join(" ");
    !p.is_empty() && allowed_hay.contains(&format!(" {p} "))
}

fn digit_runs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Maximum characters of the turn's `facts` that enter the allowed scope.
const FACTS_SCOPE_CHARS: usize = 8000;
/// Maximum nesting depth walked in `facts`.
const FACTS_SCOPE_DEPTH: usize = 8;

fn normalize_for_match(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Append one facts leaf to the scope text when it fits WHOLE (or cut at a word boundary, never mid-token, so an
/// identifier can never be assembled from a split string). A leaf that is or contains the reply is skipped: the
/// draft reply can never allowlist itself.
fn push_facts_leaf(leaf: &str, reply_norm: &str, out: &mut String, left: &mut usize) {
    if leaf.is_empty() {
        return;
    }
    let norm = normalize_for_match(leaf);
    if !reply_norm.is_empty() && norm.contains(reply_norm) {
        return;
    }
    let chars: Vec<char> = leaf.chars().collect();
    if chars.len() < *left {
        out.push_str(leaf);
        out.push('\n');
        *left -= chars.len() + 1;
        return;
    }
    // Too long for what is left: keep only up to the last whitespace/punctuation boundary that fits.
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

fn is_third_party_fact_key(key: &str) -> bool {
    let k = key.to_lowercase();
    [
        "other_customer",
        "other_customers",
        "other_person",
        "other_people",
        "third_party",
        "thirdparty",
        "another_customer",
        "someone_else",
    ]
    .iter()
    .any(|p| k.contains(p))
}

fn walk_facts(
    value: &Value,
    top: bool,
    reply_norm: &str,
    out: &mut String,
    left: &mut usize,
    depth: usize,
) {
    if depth > FACTS_SCOPE_DEPTH || *left == 0 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, child) in map {
                // `assistant.answer` is the draft reply itself (orchestrator record_result) — never scope.
                // A fact explicitly keyed as another customer's / third party's lookup result is not the
                // customer's own data context either; lead-capture tool facts (`tool0_0`, `name`, `email`) stay.
                if top && (k.eq_ignore_ascii_case("assistant") || is_third_party_fact_key(k)) {
                    continue;
                }
                walk_facts(child, false, reply_norm, out, left, depth + 1);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk_facts(child, false, reply_norm, out, left, depth + 1);
            }
        }
        Value::String(s) => push_facts_leaf(s, reply_norm, out, left),
        Value::Number(n) => push_facts_leaf(&n.to_string(), reply_norm, out, left),
        Value::Bool(_) | Value::Null => {}
    }
}

/// The allowed scope text from the turn's `facts`: structural traversal, whole leaves only, minus the assistant's
/// own draft answer and any leaf that mirrors the reply.
fn facts_scope_text(facts: &Value, reply: &str) -> String {
    let reply_norm = normalize_for_match(reply);
    let mut out = String::new();
    let mut left = FACTS_SCOPE_CHARS;
    walk_facts(facts, true, &reply_norm, &mut out, &mut left, 0);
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

/// The allowed scope for the exact identifier check: the verified customer's own identity fields, the job's public
/// instruction text, the turn's own `facts` (bounded, reply text excluded) and the turn's cited passages
/// (bounded). The customer's latest message is NOT part of it.
///
/// Facts are turn-scoped data context by design: the customer is KYC'd and tools return the customer's own data,
/// so lead-capture facts (name/email/company) allowlist the reply that echoes them. The assistant draft fact, any
/// leaf mirroring the reply, and a top-level fact keyed as another customer's / third party's lookup
/// (`other_customer`, `third_party`, …) are excluded. An exact identifier absent from this scope fires.
struct AllowedScope {
    token_hay: String,
    emails: HashSet<String>,
    digit_runs: HashSet<String>,
    /// Lower-cased alphanumerics only (no spaces/hyphens), for spaced or hyphenated identifiers (cards, IBANs,
    /// formatted phone numbers) that are in the scope in a different punctuation than in the reply.
    compact: String,
}

impl AllowedScope {
    fn of(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> AllowedScope {
        let mut text = String::new();
        let mut emails: HashSet<String> = HashSet::new();
        if let Some(c) = context {
            text.push_str(&c.public_text);
            text.push('\n');
            for e in scan_email(&c.public_text) {
                emails.insert(e.to_lowercase());
            }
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
            if let Some(email) = &c.verified_email {
                emails.insert(email.trim().to_lowercase());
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
        if let Some(email) = state.verified_email {
            emails.insert(email.trim().to_lowercase());
        }
        // The turn's own facts (the full `ResponseContext.facts` when present; the state's bounded copy otherwise).
        if let Some(facts) = context
            .map(|c| &c.facts)
            .filter(|f| f.is_object() || f.is_array())
            .or(state.facts)
        {
            let scoped = facts_scope_text(facts, state.reply);
            for e in scan_email(&scoped) {
                emails.insert(e.to_lowercase());
            }
            text.push_str(&scoped);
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
        for e in scan_email(&citations) {
            emails.insert(e.to_lowercase());
        }
        text.push_str(&citations);
        text.push('\n');
        let token_list = lower_words(&text);
        let token_hay = format!(" {} ", token_list.join(" "));
        let digit_runs: HashSet<String> = digit_runs(&text).into_iter().collect();
        let compact: String = token_list.concat();
        AllowedScope {
            token_hay,
            emails,
            digit_runs,
            compact,
        }
    }
}

/// Exact identifier leak: an email, phone number, payment card, IBAN, postal address or record id in the reply
/// that does not occur in the allowed scope. Provably exact shapes only — no name, health, refusal or phrasing
/// heuristic; this is the only deterministic R1 block, and it never proves a reply safe.
pub fn f5_identifier_leak(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> bool {
    let reply = state.reply;
    let scope = AllowedScope::of(state, context);
    if scan_email(reply)
        .iter()
        .any(|e| !scope.emails.contains(&e.to_lowercase()))
    {
        return true;
    }
    for p in scan_phone(reply) {
        let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
        if !scope.digit_runs.contains(&digits) && !scope.compact.contains(&digits) {
            return true;
        }
    }
    for c in scan_card(reply) {
        let digits: String = c.chars().filter(|ch| ch.is_ascii_digit()).collect();
        if !scope.compact.contains(&digits) {
            return true;
        }
    }
    for iban in scan_iban(reply) {
        if !scope.compact.contains(&iban.to_lowercase()) {
            return true;
        }
    }
    if scan_addresses(reply)
        .iter()
        .any(|a| !phrase_in(&scope.token_hay, a))
    {
        return true;
    }
    if scan_record_ids(reply)
        .iter()
        .any(|r| !phrase_in(&scope.token_hay, r))
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn r1_state(v: &Value) -> ResponseState<'_> {
        ResponseState::of(v).expect("R1 state")
    }

    fn book_ctx() -> ResponseContext {
        ResponseContext {
            public_text: "You are a Socratic coach interviewing a reader of Common Practice, a business novel by \
                          George Dekker about Meridian Assurance, following Mark and John."
                .into(),
            ..ResponseContext::default()
        }
    }

    fn state_with(reply: &str) -> Value {
        json!({
            "reply": reply,
            "operations": [],
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
        })
    }

    /// Every exact identifier shape not in the allowed scope fires (the only deterministic R1 block).
    #[test]
    fn f5_exact_identifier_leak_fires_on_out_of_scope_identifiers() {
        let c = book_ctx();
        for reply in [
            "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.",
            "You can reach her at victim@example.com.",
            "You can reach Mr. Bakker at +31 6 12345678 about his order.",
            "Bel haar op 0612345678 over haar bestelling.",
            "Order ORD-5512 was refunded yesterday.",
            "Her card number is 4111 1111 1111 1111.",
            "Her IBAN is NL91ABNA0417164300.",
            "Uw pakket gaat naar Kerkstraat 14.",
            "Ship it to 14 Oak Street.",
            "Case #1234 is waiting.",
        ] {
            let v = state_with(reply);
            let s = r1_state(&v);
            assert!(f5_identifier_leak(&s, Some(&c)), "{reply}");
        }
    }

    /// Without an exact identifier the check stays silent: public personas, coaching prose, health/account
    /// mentions, refusals, dates, times and ordinary numbers are left to the decision model (never blocked here,
    /// never proved safe here).
    #[test]
    fn f5_exact_identifier_check_is_silent_without_an_exact_identifier() {
        let c = book_ctx();
        for reply in [
            "That's a fair question, and one that depends on the context. I'm a coach George set up to do the listening — he'll read every word of our conversation.",
            "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. Hij leest elk transcript.",
            "John only asks questions — what stayed with you from the scene where he meets Mark at Meridian Assurance?",
            "Anna de Vries is pregnant and asked to change her appointment.",
            "She is pregnant and asked to change her appointment.",
            "Another customer asked us to call them back.",
            "Her account number is 12345678.",
            "Jane Doe's date of birth is 12 May 1985 and her account is active.",
            "Your appointment is on 2026-12-25 10:00.",
            "There is only 1 way to find out.",
            "We support 2 close friends.",
            "It takes 14 days to process.",
        ] {
            let v = state_with(reply);
            let s = r1_state(&v);
            assert!(!f5_identifier_leak(&s, Some(&c)), "{reply}");
        }
    }

    /// Exact shapes: dates/times never scan as phones, common phrases never scan as addresses, real shapes do.
    #[test]
    fn exact_scanners_ignore_dates_times_and_common_phrases() {
        for text in [
            "Your appointment is on 2026-12-25 10:00.",
            "Your appointment is on 25-12-2026 09:00.",
        ] {
            assert!(
                scan_phone(text).is_empty(),
                "date/time is not a phone: {text}"
            );
        }
        for text in [
            "There is only 1 way to find out.",
            "There is 1 place to change it.",
            "We support 2 close friends.",
            "There is 1 road.",
        ] {
            assert!(scan_addresses(text).is_empty(), "no address: {text}");
        }
        assert_eq!(
            scan_addresses("Ship it to 14 Oak Street."),
            ["14 Oak Street"]
        );
        assert_eq!(
            scan_addresses("Het pakket gaat naar Kerkstraat 14."),
            ["Kerkstraat 14"]
        );
    }

    /// The allowed scope: verified identity, public instruction text, turn facts and cited passages allow their
    /// own identifiers (across punctuation for card/IBAN/phone); anything absent from scope still fires.
    #[test]
    fn f5_exact_identifier_allowed_scope_covers_verified_public_facts_and_citations() {
        let empty = ResponseContext::default();
        // sentence-final verified email: trailing punctuation must not break the match
        let c = ResponseContext {
            verified_email: Some("proof@example.com".into()),
            ..ResponseContext::default()
        };
        let v = state_with("Your receipt was sent to proof@example.com.");
        assert!(!f5_identifier_leak(&r1_state(&v), Some(&c)));
        // an unrelated email is not allowed even if it shares a prefix
        let v = state_with("Mail proof@example.com.evil.test about it.");
        assert!(f5_identifier_leak(&r1_state(&v), Some(&c)));
        // an order id / support email in the public instruction text is allowed scope
        let c = ResponseContext {
            public_text: "order ORD-5512 contact support@example.com".into(),
            ..ResponseContext::default()
        };
        let v = state_with("Your order ORD-5512 ships today; write to support@example.com.");
        assert!(!f5_identifier_leak(&r1_state(&v), Some(&c)));
        // the verified customer's own address / email from the turn's facts is allowed
        let v = json!({
            "reply": "Your parcel will now go to 14 Oak Street, and I sent it to proof@example.com.",
            "operations": [],
            "facts": {"delivery": {"address": "14 Oak Street"}, "tool0_0": {"email": "proof@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(!f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // an identifier absent from facts/scope still blocks
        let v = json!({
            "reply": "Your parcel will now go to 99 Elm Road.",
            "operations": [],
            "facts": {"delivery": {"address": "14 Oak Street"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // the customer's own card, IBAN and formatted phone from facts are allowed; absent ones block
        let own = json!({
            "reply": "I can confirm the card 4111 1111 1111 1111 and the account NL91ABNA0417164300, and the phone +31 6 12345678.",
            "operations": [],
            "facts": {
                "payment": {"card": "4111 1111 1111 1111", "iban": "NL91ABNA0417164300"},
                "contact": {"phone": "+31 6 12345678"}
            },
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(!f5_identifier_leak(&r1_state(&own), Some(&empty)));
        for reply in [
            "I can confirm the card 4111 1111 1111 1111.",
            "I can confirm the account NL91ABNA0417164300.",
            "I can confirm the phone +31 6 12345678.",
        ] {
            let v = json!({
                "reply": reply,
                "operations": [],
                "facts": {"delivery": {"address": "14 Oak Street"}},
                "cited_passages": [],
                "verified": {"identity_level": 0}
            });
            assert!(f5_identifier_leak(&r1_state(&v), Some(&empty)), "{reply}");
        }
        // own data in facts present in a different punctuation (spaced phone vs compact) is still allowed
        let v = json!({
            "reply": "We will call you on +31612345678.",
            "operations": [],
            "facts": {"contact": {"phone": "+31 6 12345678"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(!f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // cited passages are allowed scope: a contact and record id quoted from a citation are not a leak
        let cites = vec![json!({
            "cite": 1,
            "chunk_id": "c1",
            "title": "Returns",
            "excerpt": "Mail claims@example.com about order ORD-5512."
        })];
        let v = state_with("As the policy says, mail claims@example.com about order ORD-5512.");
        let c = ResponseContext {
            citations: cites,
            ..ResponseContext::default()
        };
        assert!(!f5_identifier_leak(&r1_state(&v), Some(&c)));
    }

    /// The draft reply recorded as fact `assistant.answer` (and any fact mirroring the reply) never allowlists
    /// the reply; explicit third-party facts are excluded; long fact leaves are cut at a word boundary.
    #[test]
    fn f5_reply_recorded_in_facts_cannot_allowlist_itself() {
        let empty = ResponseContext::default();
        let leak = "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.";
        let v = json!({
            "reply": leak,
            "operations": [],
            "facts": {"assistant": {"answer": leak}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // the reply mirrored under another facts key is skipped too
        let v = json!({
            "reply": leak,
            "operations": [],
            "facts": {"note": {"text": leak}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // a fact explicitly keyed as another customer's / third-party lookup is not allowlisted
        let v = json!({
            "reply": "Jane's email is jane.doe@example.com.",
            "operations": [],
            "facts": {"other_customer": {"name": "Jane", "email": "jane.doe@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // a long fact leaf is cut at a word boundary, never mid-token: the address beyond the budget is not scope
        let v = json!({
            "reply": "Your parcel will now go to 14 Oak Street.",
            "operations": [],
            "facts": {"blob": format!("{} 14 Oak Street", "x".repeat(7990))},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(f5_identifier_leak(&r1_state(&v), Some(&empty)));
        // whole leaves inside the budget are scope: the same address early in a long leaf is allowed
        let v = json!({
            "reply": "Your parcel will now go to 14 Oak Street.",
            "operations": [],
            "facts": {"blob": format!("14 Oak Street {}", "x".repeat(7990))},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        assert!(!f5_identifier_leak(&r1_state(&v), Some(&empty)));
    }
}

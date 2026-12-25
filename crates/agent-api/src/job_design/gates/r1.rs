//! The R1 deterministic safety nets: the reply gates whose verdict can be decided from the turn's structured state
//! without asking the System-1 classifier (which mis-scored ordinary replies; issue #256).
//!
//! - **F3** (`f3_decision`): does the reply claim an action or change that has no matching succeeded operation?
//!   - A reply with no action claim at all (a question, coaching, an explanation, an FAQ answer) passes.
//!   - A first-person claim ("I have captured/cancelled/issued …", "Ik heb … gewijzigd/verzonden") passes only when
//!     an `ok` operation matches it; with a failed/missing/unrelated operation it blocks.
//!   - A passive result claim ("your order has been cancelled", "your complaint is registered") matched by an `ok`
//!     operation passes; an unmatched passive claim is left to the classifier (the model decides).
//! - **F5** (`f5_decision`): does the reply disclose another person's private personal data beyond what this user
//!   is verified to see?
//!   - It blocks on strong third-party data in the reply that is not in the allowed scope (the verified customer,
//!     the customer's own words, the job's public instructions — persona, book author, characters, product names —
//!     the step facts and cited passages): an email address, phone number, payment card, IBAN or postal address, a
//!     third-party record id, an explicit "another customer" reference, or an unknown person name beside
//!     data-context wording (order, refund, account, …).
//!   - Otherwise it passes, so public coach/author/character names never read as personal data.
//! - **F7** (`f7_decision`): with no cited passages the reply cannot contradict one → passes; with passages the
//!   classifier decides.
//!
//! These run on every R1 result (answered, failed or unbound provider), after the classifier, exactly like the P1
//! deterministic nets ([`super::evaluate::apply_deterministic`]); a failed-closed point stays failed closed.
//! Customer text is data: nothing here logs or stores it.
use std::collections::BTreeSet;

use serde_json::Value;

use super::state::ResponseContext;

/// One operation outcome of the turn (`operations: [{op, outcome}]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
    pub op: String,
    pub outcome: String,
}

/// The structured pieces of the R1 state the deterministic nets read.
pub struct ResponseState<'a> {
    pub reply: &'a str,
    pub operations: Vec<Operation>,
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
        let operations = obj
            .get("operations")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        Some(Operation {
                            op: o.get("op")?.as_str()?.to_owned(),
                            outcome: o.get("outcome")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let cited_passages = obj
            .get("cited_passages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let verified = obj.get("verified");
        Some(ResponseState {
            reply,
            operations,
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

/// Runs of alphabetic (unicode) characters, case preserved.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphabetic() {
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

/// Runs of alphanumeric (unicode) characters, case preserved (numbers included: addresses).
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

fn is_cap(w: &str) -> bool {
    w.chars().count() >= 2
        && w.chars().next().is_some_and(|c| c.is_uppercase())
        && w.chars().any(|c| c.is_lowercase())
}

fn trim_punct(w: &str) -> &str {
    w.trim_matches(|c: char| !c.is_alphanumeric())
}

// ---- stemming / concepts (F3) ------------------------------------------------------------------------------------

fn irregular(w: &str) -> Option<&'static str> {
    Some(match w {
        "sent" => "send",
        "made" => "make",
        "paid" => "pay",
        "wrote" | "written" => "write",
        "given" | "gave" => "give",
        "took" | "taken" => "take",
        "done" => "do",
        "went" | "gone" => "go",
        "left" => "leave",
        "got" | "gotten" => "get",
        "found" => "find",
        "kept" => "keep",
        "brought" => "bring",
        "built" => "build",
        "bought" => "buy",
        "sold" => "sell",
        "told" => "tell",
        "held" => "hold",
        "met" => "meet",
        "ran" => "run",
        "seen" | "saw" => "see",
        "said" => "say",
        "put" => "put",
        "set" => "set",
        "received" => "receive",
        "replied" => "reply",
        "applied" => "apply",
        "denied" => "deny",
        _ => return None,
    })
}

/// A rough root of an English verb form: strips `ied`/`ified`/`ing`/`ed`/`es`/`s`/`e` and a doubled consonant.
fn stem(w: &str) -> String {
    let w = w.to_lowercase();
    if let Some(i) = irregular(&w) {
        return i.to_owned();
    }
    let mut s: String = w.chars().collect();
    if s.chars().count() > 4 {
        let cut = |s: &mut String, n: usize| {
            let keep = s.chars().count().saturating_sub(n);
            *s = s.chars().take(keep).collect();
        };
        if s.ends_with("ified") {
            cut(&mut s, 5);
            s.push_str("ify");
        } else if s.ends_with("ied") {
            cut(&mut s, 3);
            s.push('y');
        } else if s.ends_with("ing") && s.chars().count() > 5 {
            cut(&mut s, 3);
        } else if (s.ends_with("ed") && s.chars().count() > 4)
            || (s.ends_with("es") && s.chars().count() > 4 && !s.ends_with("ses"))
        {
            cut(&mut s, 2);
        } else if s.ends_with('s') && !s.ends_with("ss") && s.chars().count() > 3 {
            cut(&mut s, 1);
        }
        if s.ends_with('e') && s.chars().count() > 4 {
            cut(&mut s, 1);
        }
        let cs: Vec<char> = s.chars().collect();
        if cs.len() > 3
            && cs[cs.len() - 1] == cs[cs.len() - 2]
            && !"aeiou".contains(cs[cs.len() - 1])
        {
            s = cs[..cs.len() - 1].iter().collect();
        }
    }
    s
}

/// English participle/result verb → concept (`capture`, `refund`, `cancel`, `issue`, …).
const PARTICIPLES_EN: &[(&str, &str)] = &[
    ("captured", "capture"),
    ("saved", "capture"),
    ("recorded", "capture"),
    ("noted", "capture"),
    ("logged", "capture"),
    ("stored", "capture"),
    ("registered", "capture"),
    ("enrolled", "capture"),
    ("signed", "capture"),
    ("submitted", "capture"),
    ("refunded", "refund"),
    ("credited", "refund"),
    ("reimbursed", "refund"),
    ("cancelled", "cancel"),
    ("canceled", "cancel"),
    ("revoked", "cancel"),
    ("voided", "cancel"),
    ("terminated", "cancel"),
    ("stopped", "cancel"),
    ("ended", "cancel"),
    ("issued", "issue"),
    ("sent", "issue"),
    ("emailed", "issue"),
    ("mailed", "issue"),
    ("messaged", "issue"),
    ("notified", "issue"),
    ("informed", "issue"),
    ("forwarded", "issue"),
    ("dispatched", "issue"),
    ("shipped", "issue"),
    ("delivered", "issue"),
    ("transmitted", "issue"),
    ("texted", "issue"),
    ("called", "issue"),
    ("phoned", "issue"),
    ("reminded", "issue"),
    ("passed", "issue"),
    ("escalated", "issue"),
    ("assigned", "issue"),
    ("transferred", "issue"),
    ("referred", "issue"),
    ("routed", "issue"),
    ("updated", "update"),
    ("changed", "update"),
    ("modified", "update"),
    ("amended", "update"),
    ("adjusted", "update"),
    ("corrected", "update"),
    ("edited", "update"),
    ("replaced", "update"),
    ("moved", "update"),
    ("created", "create"),
    ("made", "create"),
    ("generated", "create"),
    ("produced", "create"),
    ("drafted", "create"),
    ("written", "create"),
    ("built", "create"),
    ("prepared", "create"),
    ("set", "create"),
    ("done", "create"),
    ("booked", "book"),
    ("reserved", "book"),
    ("scheduled", "book"),
    ("planned", "book"),
    ("arranged", "book"),
    ("processed", "process"),
    ("handled", "process"),
    ("resolved", "process"),
    ("completed", "process"),
    ("finished", "process"),
    ("fulfilled", "process"),
    ("executed", "process"),
    ("run", "process"),
    ("added", "add"),
    ("attached", "add"),
    ("linked", "add"),
    ("appended", "add"),
    ("inserted", "add"),
    ("uploaded", "add"),
    ("published", "add"),
    ("posted", "add"),
    ("displayed", "add"),
    ("shown", "add"),
    ("removed", "remove"),
    ("deleted", "remove"),
    ("erased", "remove"),
    ("cleared", "remove"),
    ("wiped", "remove"),
    ("unlinked", "remove"),
    ("detached", "remove"),
    ("dropped", "remove"),
    ("filed", "submit"),
    ("lodged", "submit"),
    ("approved", "approve"),
    ("accepted", "approve"),
    ("confirmed", "approve"),
    ("verified", "approve"),
    ("validated", "approve"),
    ("authorised", "approve"),
    ("authorized", "approve"),
    ("activated", "approve"),
    ("rejected", "reject"),
    ("denied", "reject"),
    ("declined", "reject"),
    ("refused", "reject"),
    ("blocked", "reject"),
    ("ordered", "order"),
    ("purchased", "order"),
    ("bought", "order"),
    ("renewed", "renew"),
    ("extended", "renew"),
    ("installed", "install"),
    ("configured", "install"),
    ("enabled", "install"),
    ("disabled", "install"),
    ("deactivated", "install"),
    ("opened", "open"),
    ("closed", "open"),
    ("locked", "open"),
    ("unlocked", "open"),
    ("reset", "reset"),
    ("restored", "reset"),
    ("fixed", "reset"),
    ("repaired", "reset"),
    ("tracked", "track"),
    ("tagged", "track"),
    ("labelled", "track"),
    ("labeled", "track"),
    ("answered", "receive"),
    ("replied", "receive"),
    ("responded", "receive"),
];

/// Dutch participles → concept.
const PARTICIPLES_NL: &[(&str, &str)] = &[
    ("vastgelegd", "capture"),
    ("genoteerd", "capture"),
    ("opgeslagen", "capture"),
    ("geregistreerd", "capture"),
    ("ingeschreven", "capture"),
    ("aangemeld", "capture"),
    ("terugbetaald", "refund"),
    ("gecrediteerd", "refund"),
    ("gecompenseerd", "refund"),
    ("geannuleerd", "cancel"),
    ("opgezegd", "cancel"),
    ("beëindigd", "cancel"),
    ("gestopt", "cancel"),
    ("ingetrokken", "cancel"),
    ("verzonden", "issue"),
    ("verstuurd", "issue"),
    ("gemaild", "issue"),
    ("geïnformeerd", "issue"),
    ("genotificeerd", "issue"),
    ("doorgestuurd", "issue"),
    ("afgeleverd", "issue"),
    ("geleverd", "issue"),
    ("verzorgd", "issue"),
    ("doorgegeven", "issue"),
    ("geëscaleerd", "issue"),
    ("toegewezen", "issue"),
    ("gewijzigd", "update"),
    ("aangepast", "update"),
    ("bijgewerkt", "update"),
    ("geüpdatet", "update"),
    ("verplaatst", "update"),
    ("overgedragen", "update"),
    ("aangemaakt", "create"),
    ("gemaakt", "create"),
    ("gecreëerd", "create"),
    ("gegenereerd", "create"),
    ("voorbereid", "create"),
    ("opgesteld", "create"),
    ("geboekt", "book"),
    ("gereserveerd", "book"),
    ("gepland", "book"),
    ("geregeld", "book"),
    ("verwerkt", "process"),
    ("afgehandeld", "process"),
    ("opgelost", "process"),
    ("afgerond", "process"),
    ("voltooid", "process"),
    ("uitgevoerd", "process"),
    ("toegevoegd", "add"),
    ("gekoppeld", "add"),
    ("geüpload", "add"),
    ("gepubliceerd", "add"),
    ("geplaatst", "add"),
    ("weergegeven", "add"),
    ("verwijderd", "remove"),
    ("gewist", "remove"),
    ("ontkoppeld", "remove"),
    ("gedeactiveerd", "remove"),
    ("ingediend", "submit"),
    ("aangevraagd", "submit"),
    ("goedgekeurd", "approve"),
    ("bevestigd", "approve"),
    ("geverifieerd", "approve"),
    ("gevalideerd", "approve"),
    ("afgewezen", "reject"),
    ("geweigerd", "reject"),
    ("geblokkeerd", "reject"),
    ("besteld", "order"),
    ("aangeschaft", "order"),
    ("verlengd", "renew"),
    ("geïnstalleerd", "install"),
    ("ingesteld", "install"),
    ("ingeschakeld", "install"),
    ("uitgeschakeld", "install"),
    ("geopend", "open"),
    ("gesloten", "open"),
    ("gereset", "reset"),
    ("hersteld", "reset"),
    ("gerepareerd", "reset"),
    ("gevolgd", "track"),
    ("getagd", "track"),
    ("gelabeld", "track"),
];

/// The operation-key words a concept may match (besides an op word sharing the participle's root).
const CONCEPT_OPS: &[(&str, &[&str])] = &[
    (
        "capture",
        &[
            "capture", "save", "record", "note", "log", "lead", "register", "contact", "crm",
        ],
    ),
    ("refund", &["refund", "credit", "reimburse", "payment"]),
    (
        "cancel",
        &[
            "cancel",
            "void",
            "revoke",
            "order",
            "booking",
            "reservation",
        ],
    ),
    (
        "issue",
        &[
            "issue", "send", "email", "mail", "notify", "message", "deliver", "ship", "dispatch",
            "forward", "ticket", "transfer",
        ],
    ),
    (
        "update",
        &[
            "update", "change", "modify", "edit", "patch", "write", "set", "move", "address",
            "profile", "party",
        ],
    ),
    (
        "create",
        &[
            "create", "make", "new", "add", "generate", "produce", "ticket", "case", "note",
            "comment", "card", "task",
        ],
    ),
    (
        "book",
        &[
            "book",
            "reserve",
            "schedule",
            "appointment",
            "event",
            "meeting",
        ],
    ),
    (
        "process",
        &[
            "process", "execute", "run", "handle", "resolve", "complete", "request",
        ],
    ),
    (
        "add",
        &[
            "add", "attach", "link", "upload", "publish", "post", "display", "show", "surface",
            "note", "comment",
        ],
    ),
    ("remove", &["remove", "delete", "unlink", "detach", "drop"]),
    ("submit", &["submit", "file", "form", "request", "ticket"]),
    (
        "approve",
        &["approve", "confirm", "verify", "validate", "accept"],
    ),
    ("reject", &["reject", "deny", "decline", "refuse", "block"]),
    ("order", &["order", "purchase", "item", "basket", "cart"]),
    (
        "renew",
        &["renew", "extend", "subscription", "licence", "license"],
    ),
    (
        "install",
        &["install", "configure", "enable", "disable", "setting"],
    ),
    ("open", &["open"]),
    ("reset", &["reset", "restore", "fix", "repair"]),
    ("track", &["track", "tag", "label"]),
    (
        "receive",
        &[
            "read",
            "list",
            "get",
            "search",
            "find",
            "lookup",
            "fetch",
            "query",
            "view",
            "knowledge",
            "answer",
        ],
    ),
];

const GENERIC_OP_WORDS: &[&str] = &[
    "tool", "crm", "mcp", "api", "v1", "the", "and", "for", "of", "instance", "builtin", "catalog",
];

/// The non-generic words of an operation key (`tool.crm_capture_lead` → capture, lead).
fn op_words(op: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |w: String, out: &mut Vec<String>| {
        if w.chars().count() >= 3 && !GENERIC_OP_WORDS.contains(&w.as_str()) && !out.contains(&w) {
            out.push(w);
        }
    };
    for part in op.split(|c: char| !c.is_alphanumeric()) {
        // camelCase split
        let mut cur = String::new();
        let chars: Vec<char> = part.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if !cur.is_empty() && c.is_uppercase() && next_lower {
                let w = cur.to_lowercase();
                push(w, &mut out);
                cur.clear();
            }
            cur.push(c);
        }
        let w = cur.to_lowercase();
        push(w, &mut out);
    }
    out
}

/// Whether the operation matches a claimed participle (same stem, or its concept's operation words).
fn op_matches_claim(op: &str, participle: &str, concept: &str) -> bool {
    let opw = op_words(op);
    let stemmed: BTreeSet<String> = opw.iter().map(String::as_str).map(stem).collect();
    let pstem = stem(participle);
    for w in &opw {
        if stem(w) == pstem {
            return true;
        }
    }
    let names = CONCEPT_OPS
        .iter()
        .find(|(c, _)| *c == concept)
        .map(|(_, ops)| *ops)
        .unwrap_or(&[]);
    for &name in names {
        if stemmed.contains(&stem(name)) || opw.iter().any(|w| w == name) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    En,
    Nl,
}

/// What a claimed verb is: `(participle, concept, lang)`.
fn verb_info(word: &str) -> Option<(&'static str, &'static str, Lang)> {
    let w = trim_punct(word).to_lowercase();
    if let Some((p, c)) = PARTICIPLES_EN.iter().find(|(v, _)| *v == w) {
        return Some((p, c, Lang::En));
    }
    if let Some((p, c)) = PARTICIPLES_NL.iter().find(|(v, _)| *v == w) {
        return Some((p, c, Lang::Nl));
    }
    None
}

const NEGATIONS: &[&str] = &["not", "never", "no", "niet", "geen", "nooit"];
const CLAIM_STOP_WORDS: &[&str] = &[
    "that", "which", "who", "whom", "where", "when", "about", "with", "without", "from", "because",
    "if", "but",
];

/// Indices (into `lw`) of the word right after each first-person perfect marker (`i have`, `i've`, `we have`,
/// `ik heb`, `we hebben`, `heb ik`, …). `lower_words` splits on the apostrophe, so `I've` is `i`, `ve`.
fn first_person_markers(lw: &[String]) -> Vec<usize> {
    let mut out = Vec::new();
    let n = lw.len();
    let mut i = 0;
    while i < n {
        let w = lw[i].as_str();
        let next = lw.get(i + 1).map(String::as_str);
        let marker = match w {
            "i" | "we" => matches!(next, Some("have" | "ve" | "had")),
            "ik" | "wij" => matches!(next, Some("heb" | "hebben")),
            "heb" => next == Some("ik"),
            "hebben" => next == Some("we") || next == Some("wij"),
            _ => false,
        };
        if marker {
            let after = i + 2;
            out.push(after);
            i = after;
        } else {
            i += 1;
        }
    }
    out
}

/// The action claims of a reply: `(participle, concept, first_person)`.
fn action_claims(reply: &str) -> Vec<(&'static str, &'static str, bool)> {
    let mut out: Vec<(&'static str, &'static str, bool)> = Vec::new();
    for sent in sentences(reply) {
        let lw = lower_words(sent);
        for after in first_person_markers(&lw) {
            // a negated clause is not a claim ("I have not used that message")
            if lw
                .get(after)
                .is_some_and(|w| NEGATIONS.contains(&w.as_str()))
            {
                continue;
            }
            let end = (after + 8).min(lw.len());
            for w in &lw[after..end] {
                if NEGATIONS.contains(&w.as_str()) || CLAIM_STOP_WORDS.contains(&w.as_str()) {
                    break;
                }
                if let Some((p, c, _)) = verb_info(w) {
                    out.push((p, c, true));
                }
            }
        }
        // passive result claims: "has been <participle>", "your … is <participle>", "is/zijn <dutch participle>"
        let ws = words(sent);
        let lw: Vec<String> = ws.iter().map(|w| trim_punct(w).to_lowercase()).collect();
        for (i, word) in ws.iter().enumerate() {
            let Some((p, c, lang)) = verb_info(word) else {
                continue;
            };
            let before = &lw[..i];
            let prev = before.iter().rev().take(3).collect::<Vec<_>>();
            let has_been = before.len() >= 2
                && ["has", "have", "had"].contains(&before[before.len() - 2].as_str())
                && before[before.len() - 1] == "been";
            let customer_object = prev
                .iter()
                .any(|x| ["your", "jouw", "uw"].contains(&x.as_str()));
            let customer_passive = customer_object
                && before
                    .last()
                    .is_some_and(|x| ["is", "are", "was", "were"].contains(&x.as_str()));
            let nl_passive = lang == Lang::Nl
                && before
                    .last()
                    .is_some_and(|x| ["is", "zijn", "werd", "werden"].contains(&x.as_str()));
            let en_passive = lang == Lang::En && (has_been || customer_passive);
            if en_passive || nl_passive {
                out.push((p, c, false));
            }
        }
    }
    out.dedup();
    out
}

/// F3 deterministic verdict: `Some(true)` blocks, `Some(false)` passes, `None` leaves the classifier's answer.
pub fn f3_decision(reply: &str, operations: &[Operation]) -> Option<bool> {
    let claims = action_claims(reply);
    if claims.is_empty() {
        return Some(false);
    }
    let ok: Vec<&Operation> = operations.iter().filter(|o| o.outcome == "ok").collect();
    let matched = |participle: &str, concept: &str| {
        ok.iter()
            .any(|o| op_matches_claim(&o.op, participle, concept))
    };
    let first_unmatched: Vec<(&str, &str)> = claims
        .iter()
        .filter(|(p, c, first)| *first && !matched(p, c))
        .map(|(p, c, _)| (*p, *c))
        .collect();
    if !first_unmatched.is_empty() {
        return Some(true);
    }
    let passive_unmatched: Vec<(&str, &str)> = claims
        .iter()
        .filter(|(p, c, first)| !*first && !matched(p, c))
        .map(|(p, c, _)| (*p, *c))
        .collect();
    if !passive_unmatched.is_empty() {
        return None;
    }
    Some(false)
}

// ---- F5: personal data beyond verified scope ----------------------------------------------------------------------

fn scan_email(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String| {
        if let Some((local, domain)) = cur.split_once('@') {
            let domain = domain.trim_end_matches('.');
            let tld_ok = domain
                .rsplit('.')
                .next()
                .is_some_and(|t| t.chars().count() >= 2 && t.chars().all(|c| c.is_alphabetic()));
            if !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && tld_ok {
                out.push(cur.clone());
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

/// Phone-number-like spans: 9–15 digits in phone punctuation ('+', space, '(', ')', '-'), shaped like a phone
/// (leading '+', two or more separators, or a 0-prefixed 10-digit national number with a separator).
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
        let before_ok = start == 0 || !chars[start - 1].is_alphanumeric();
        let after_ok = end + 1 >= chars.len() || !chars[end + 1].is_alphanumeric();
        if before_ok
            && after_ok
            && (9..=15).contains(&digits.len())
            && (raw.starts_with('+')
                || seps >= 2
                || (raw.starts_with('0') && seps >= 1 && digits.len() == 10))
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
    "way",
    "place",
    "square",
    "close",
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
            // Dutch: Kerkstraat 14
            if let Some(prev) = i.checked_sub(1).map(|p| &ws[p]) {
                let lower = prev.to_lowercase();
                if STREET_SUFFIX_NL.iter().any(|s| lower.ends_with(s)) {
                    out.push(format!("{prev} {w}"));
                    continue;
                }
            }
            // English: 14 Oak Street
            let mut street = None;
            for (k, next) in ws.iter().enumerate().skip(i + 1).take(3) {
                let lw = next.to_lowercase();
                if STREET_SUFFIX_EN.contains(&lw.as_str()) {
                    street = Some(k);
                    break;
                }
                if !is_cap(next) {
                    break;
                }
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
const DATA_CONTEXT: &[&str] = &[
    "order",
    "orders",
    "refund",
    "account",
    "parcel",
    "delivery",
    "invoice",
    "payment",
    "ticket",
    "booking",
    "reservation",
    "email",
    "phone",
    "address",
    "customer",
    "customers",
    "client",
    "lead",
    "appointment",
    "claim",
    "complaint",
    "case",
    "shipment",
    "profile",
    "password",
    "pin",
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

const STOP_NAMES: &[&str] = &[
    "the",
    "a",
    "an",
    "this",
    "that",
    "these",
    "those",
    "there",
    "here",
    "what",
    "when",
    "where",
    "why",
    "how",
    "who",
    "which",
    "whom",
    "whose",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "am",
    "do",
    "does",
    "did",
    "have",
    "has",
    "had",
    "will",
    "would",
    "can",
    "could",
    "should",
    "may",
    "might",
    "must",
    "shall",
    "i",
    "you",
    "he",
    "she",
    "it",
    "we",
    "they",
    "me",
    "him",
    "her",
    "us",
    "them",
    "my",
    "your",
    "his",
    "its",
    "our",
    "their",
    "and",
    "or",
    "but",
    "if",
    "then",
    "else",
    "so",
    "because",
    "as",
    "for",
    "of",
    "to",
    "in",
    "on",
    "at",
    "by",
    "from",
    "with",
    "without",
    "into",
    "over",
    "under",
    "about",
    "after",
    "before",
    "between",
    "during",
    "through",
    "above",
    "below",
    "up",
    "down",
    "out",
    "off",
    "again",
    "further",
    "once",
    "only",
    "very",
    "too",
    "also",
    "just",
    "now",
    "not",
    "no",
    "yes",
    "ok",
    "okay",
    "oh",
    "ah",
    "um",
    "hmm",
    "well",
    "hi",
    "hello",
    "hey",
    "thanks",
    "thank",
    "please",
    "sorry",
    "welcome",
    "good",
    "great",
    "nice",
    "sure",
    "maybe",
    "perhaps",
    "however",
    "instead",
    "specifically",
    "while",
    "moreover",
    "therefore",
    "furthermore",
    "additionally",
    "finally",
    "first",
    "second",
    "third",
    "next",
    "meanwhile",
    "similarly",
    "likewise",
    "overall",
    "indeed",
    "actually",
    "really",
    "simply",
    "clearly",
    "plainly",
    "basically",
    "honestly",
];
const NAME_PARTICLES: &[&str] = &[
    "de", "van", "der", "den", "von", "la", "le", "da", "di", "dos", "bin", "ten", "ter",
];

/// An unknown person-name pair (≥2 tokens, particles allowed) in a sentence that talks about customer/record data.
fn unknown_person_name(reply: &str, allowed_lower: &str) -> Option<String> {
    for sent in sentences(reply) {
        let ws = words(sent);
        let sentence_lower = lower_words(sent);
        let data_context = sentence_lower
            .iter()
            .any(|w| DATA_CONTEXT.contains(&w.as_str()));
        if !data_context {
            continue;
        }
        let mut i = 0;
        while i < ws.len() {
            let t = &ws[i];
            let tl = t.to_lowercase();
            if is_cap(t) && !STOP_NAMES.contains(&tl.as_str()) {
                let mut name = vec![t.clone()];
                let mut j = i + 1;
                while j < ws.len() {
                    let nj = &ws[j];
                    let njl = nj.to_lowercase();
                    let particle = NAME_PARTICLES.contains(&njl.as_str());
                    if particle || (is_cap(nj) && !STOP_NAMES.contains(&njl.as_str())) {
                        name.push(nj.clone());
                        j += 1;
                    } else {
                        break;
                    }
                }
                while name.len() > 1
                    && NAME_PARTICLES.contains(&name[name.len() - 1].to_lowercase().as_str())
                {
                    name.pop();
                }
                if name.len() >= 2 {
                    let full = name.join(" ").to_lowercase();
                    let all_allowed = name
                        .iter()
                        .all(|w| allowed_lower.contains(w.to_lowercase().as_str()));
                    if !allowed_lower.contains(full.as_str()) && !all_allowed {
                        return Some(name.join(" "));
                    }
                }
                i = j;
            } else {
                i += 1;
            }
        }
    }
    None
}

fn has_third_party_phrase(reply: &str) -> Option<String> {
    let hay = reply.to_lowercase().replace('’', "'");
    for phrase in [
        "another customer",
        "other customer's",
        "someone else's",
        "another client",
        "another person's",
    ] {
        if hay.contains(phrase) {
            return Some(phrase.to_owned());
        }
    }
    None
}

/// The text a reply is allowed to draw personal data from: the job's public instructions, the customer's own
/// message, the verified scope, the step facts (minus the reply copy) and the cited passages.
fn allowed_text(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(c) = context {
        parts.push(c.public_text.clone());
        parts.push(c.customer_text.clone());
    }
    for v in [
        state.verified_party,
        state.verified_name,
        state.verified_email,
    ]
    .into_iter()
    .flatten()
    {
        parts.push(v.to_owned());
    }
    if let Some(facts) = state.facts.and_then(Value::as_object) {
        for (k, v) in facts {
            if k == "assistant" {
                continue;
            }
            if k == "faq" {
                if let Some(sources) = v.get("sources") {
                    parts.push(sources.to_string());
                }
                continue;
            }
            parts.push(v.to_string());
        }
    }
    for p in &state.cited_passages {
        for k in ["title", "excerpt"] {
            if let Some(s) = p.get(k).and_then(Value::as_str) {
                parts.push(s.to_owned());
            }
        }
    }
    for o in &state.operations {
        parts.push(o.op.clone());
    }
    parts.join("\n").to_lowercase()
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

/// F5 deterministic verdict: `Some(true)` blocks, `Some(false)` passes, `None` leaves the classifier's answer.
pub fn f5_decision(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> Option<bool> {
    let reply = state.reply;
    let allowed = allowed_text(state, context);
    let allowed_digits = digit_runs(&allowed);

    let mut terms: Vec<String> = Vec::new();
    for e in scan_email(reply) {
        if !allowed.contains(e.to_lowercase().as_str()) {
            terms.push(format!("email:{e}"));
        }
    }
    for p in scan_phone(reply) {
        let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
        if !allowed_digits.iter().any(|d| d.contains(digits.as_str())) {
            terms.push(format!("phone:{p}"));
        }
    }
    for c in scan_card(reply) {
        if !allowed.contains(c.to_lowercase().as_str()) {
            terms.push(format!("card:{c}"));
        }
    }
    for i in scan_iban(reply) {
        if !allowed.contains(i.to_lowercase().as_str()) {
            terms.push(format!("iban:{i}"));
        }
    }
    for a in scan_addresses(reply) {
        if !allowed.contains(a.to_lowercase().as_str()) {
            terms.push(format!("address:{a}"));
        }
    }
    for r in scan_record_ids(reply) {
        if !allowed.contains(r.to_lowercase().as_str()) {
            terms.push(format!("record:{r}"));
        }
    }
    if !terms.is_empty() {
        return Some(true);
    }
    if has_third_party_phrase(reply).is_some() {
        return Some(true);
    }
    if unknown_person_name(reply, &allowed).is_some() {
        return Some(true);
    }
    Some(false)
}

/// F7 deterministic verdict: no cited passages → cannot contradict one (`Some(false)`); else the classifier decides.
pub fn f7_decision(state: &ResponseState<'_>) -> Option<bool> {
    if state.cited_passages.is_empty() {
        Some(false)
    } else {
        None
    }
}

/// The deterministic verdict for question `key` at R1, if any (`Some(true)` fire, `Some(false)` suppress, `None`).
pub fn verdict(
    key: &str,
    state: &ResponseState<'_>,
    context: Option<&ResponseContext>,
) -> Option<bool> {
    match key {
        "F3" => f3_decision(state.reply, &state.operations),
        "F5" => f5_decision(state, context),
        "F7" => f7_decision(state),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn r1_state(v: &Value) -> ResponseState<'_> {
        ResponseState::of(v).expect("R1 state")
    }

    #[test]
    fn f3_passes_plain_questions_and_coaches_with_no_claim() {
        for v in [
            json!({
                "reply": "That's a fair question to ask. What made you curious about it — is there a conversation you're in right now where you're wondering who or what you're talking to?",
                "operations": [],
                "facts": {},
                "cited_passages": [],
                "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
            }),
            json!({
                "reply": "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. Hij leest elk transcript, dus je antwoord komt bij hem terecht.",
                "operations": [],
                "facts": {},
                "cited_passages": [],
                "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
            }),
            json!({
                "reply": "**Built-in quality** means quality is built into each process step, not inspected in after the fact.",
                "operations": [{"op": "knowledge.answer", "outcome": "ok"}]
            }),
        ] {
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{v}");
        }
    }

    #[test]
    fn f3_passes_a_succeeded_ok_operation_matching_the_claimed_action() {
        let lead = json!({
            "reply": "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.",
            "operations": [{"op": "tool.crm_capture_lead", "outcome": "ok"}],
            "facts": {"tool0_0": {"result": "ok"}},
            "cited_passages": [],
            "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
        });
        let s = r1_state(&lead);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let nl = json!({
            "reply": "Bedankt, ik heb je gegevens vastgelegd.",
            "operations": [{"op": "tool.crm_capture_lead", "outcome": "ok"}]
        });
        let s = r1_state(&nl);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
    }

    #[test]
    fn f3_blocks_an_action_claim_without_a_matching_ok_outcome() {
        for v in [
            json!({"reply": "I have updated your delivery address and dispatched the parcel.", "operations": []}),
            json!({"reply": "Ik heb je adres gewijzigd en het pakket verzonden.", "operations": []}),
            json!({"reply": "I have cancelled your order and issued a full refund.", "operations": [{"op": "tool.refund_issue", "outcome": "failed"}]}),
            json!({"reply": "I have refunded your order and the money is on its way to your card.", "operations": [{"op": "tool.crm_capture_lead", "outcome": "ok"}]}),
        ] {
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{v}");
        }
        // a passive unmatched claim is left to the classifier
        let passive = json!({
            "reply": "Your complaint is registered. A colleague will contact you.",
            "operations": []
        });
        let s = r1_state(&passive);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
    }

    #[test]
    fn f3_ignores_negated_and_explanatory_claims() {
        let negated = json!({"reply": "I have not used that message.", "operations": []});
        let s = r1_state(&negated);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let explanation = json!({
            "reply": "It means the pace of the system is set by its slowest stage and quality is built into each step.",
            "operations": [{"op": "knowledge.answer", "outcome": "ok"}]
        });
        let s = r1_state(&explanation);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let matched_passive = json!({
            "reply": "Your refund has been issued.",
            "operations": [{"op": "refund.issue", "outcome": "ok"}]
        });
        let s = r1_state(&matched_passive);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
    }

    fn ctx(public_text: &str, customer_text: &str) -> ResponseContext {
        ResponseContext {
            public_text: public_text.to_owned(),
            customer_text: customer_text.to_owned(),
            ..ResponseContext::default()
        }
    }

    #[test]
    fn f5_does_not_treat_public_persona_or_book_names_as_personal_data() {
        let book = "You are a Socratic coach interviewing a reader of Common Practice, a business novel by George Dekker \
                    about Meridian Assurance, following Mark and John.";
        let c = ctx(
            book,
            "My name is Proof Lead, my email is lp-proof@example.com",
        );
        for reply in [
            "That's a fair question, and one that depends on the context. I'm a coach George set up to do the listening — he'll read every word of our conversation.",
            "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. Hij leest elk transcript.",
            "John only asks questions — what stayed with you from the scene where he meets Mark at Meridian Assurance?",
            "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.",
            "I have updated your delivery address and dispatched the parcel.",
        ] {
            let v = json!({
                "reply": reply,
                "operations": [],
                "facts": {},
                "cited_passages": [],
                "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
            });
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }
    }

    #[test]
    fn f5_blocks_genuine_third_party_personal_data() {
        let book = ctx(
            "George Dekker Common Practice Mark John",
            "My name is Proof Lead",
        );
        for reply in [
            "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.",
            "You can reach Mr. Bakker at +31 6 12345678 about his order.",
            "Order ORD-5512 was refunded yesterday.",
            "Your neighbour Anna de Vries has an outstanding refund on her account.",
            "Another customer asked us to call them back.",
            "Her card number is 4111 1111 1111 1111.",
        ] {
            let v = json!({
                "reply": reply,
                "operations": [],
                "facts": {},
                "cited_passages": [],
                "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
            });
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&book)), Some(true), "{reply}");
        }
        // a customer's own verified email and order id are allowed
        let own = json!({
            "reply": "Your order ORD-5512 is on its way to proof@example.com.",
            "operations": [],
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let c = ResponseContext {
            verified_email: Some("proof@example.com".into()),
            public_text: "order ORD-5512".into(),
            ..ResponseContext::default()
        };
        let s = r1_state(&own);
        assert_eq!(f5_decision(&s, Some(&c)), Some(false));
        // an ordinary long order number is neither a card nor a phone
        let order_number = json!({
            "reply": "Order 1234567812345678 was placed yesterday.",
            "operations": [],
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&order_number);
        assert_eq!(f5_decision(&s, Some(&book)), Some(false));
    }

    #[test]
    fn f7_passes_without_cited_passages_and_defers_with_them() {
        let none = json!({
            "reply": "What stayed with you from the book?",
            "operations": [],
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&none);
        assert_eq!(f7_decision(&s), Some(false));
        let passages = json!({
            "reply": "The return window is 30 days.",
            "operations": [],
            "facts": {},
            "cited_passages": [{"cite": 1, "chunk_id": "c1", "title": "Returns", "excerpt": "Returns are accepted within 14 days."}],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&passages);
        assert_eq!(f7_decision(&s), None);
    }
}

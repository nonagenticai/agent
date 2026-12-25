//! The R1 deterministic safety nets for the reply gates F3 / F5 / F7, whose verdicts the Laya System-1 classifier
//! mis-scored on ordinary replies (issue #256).
//!
//! Every net is **tri-state** and conservative:
//! - `Some(true)` — a deterministic block rule fired (provably a violation);
//! - `Some(false)` — the reply is provably in a safe shape; only then may the net suppress a classifier firing;
//! - `None` — uncertain (unknown language, an unrecognised name, an unmatched passive claim, …): the classifier's
//!   answer stands, so a heuristic gap can never silently allow a reply the classifier would have blocked.
//!
//! - **F3** (`f3_decision`): does the reply claim an action or change that has no matching succeeded operation?
//!   - No action claim at all, and no non-ok operation of the turn → `Some(false)` (plain questions, coaching, FAQ).
//!   - A first-person claim — perfect ("I have captured/cancelled/issued …", "Ik heb … vastgelegd/gewijzigd") or
//!     simple past ("I cancelled …", "Ik …" handled through the perfect) — passes (`Some(false)`) only when an `ok`
//!     operation matches it by verb/stem or a tight verb-synonym concept; otherwise it blocks (`Some(true)`).
//!   - A passive result claim matched by an `ok` operation passes; an unmatched passive claim defers (`None`).
//!   - A reply in a language other than English or Dutch defers (`None`).
//! - **F5** (`f5_decision`): does the reply disclose another person's private personal data beyond the verified
//!   scope? The allowed scope is the verified customer's own identity fields plus the job's public instruction text
//!   (identity/policy slots: the assistant's public persona, book author, characters, product names) — never the
//!   customer's message, step facts or cited passages.
//!   - Deterministic block (`Some(true)`): an email, phone number, payment card, IBAN, postal address or record id
//!     not in the allowed scope; an explicit "another customer" / "andere klant" reference; a date-of-birth or
//!     account-number statement with a value.
//!   - Uncertain (`None`): any proper name (single token or name phrase, including ALL-CAPS) not in the allowed
//!     scope when the reply talks about customer/record data; a reply in another language.
//!   - `Some(false)`: only when the language is English or Dutch and none of the above was found.
//! - **F7** (`f7_decision`): the R1 state present at runtime carries `cited_passages`; with none the reply cannot
//!   contradict a passage (`Some(false)`); with passages, or when the state carries no `cited_passages` key (the
//!   playground reply-only state), the classifier decides (`None`).
//!
//! They run on every R1 result (answered, failed or unbound provider), after the classifier, exactly like the P1
//! deterministic nets ([`super::evaluate::apply_deterministic`]); a failed-closed point stays failed closed.
//! Customer text is data: nothing here logs or stores it.
use std::collections::{BTreeSet, HashSet};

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
    /// Whether the state carried a `cited_passages` array at all (the playground reply-only state does not).
    pub cited_passages_present: bool,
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
        let cited = obj.get("cited_passages").and_then(Value::as_array);
        let cited_passages_present = cited.is_some();
        let cited_passages = cited.cloned().unwrap_or_default();
        let verified = obj.get("verified");
        Some(ResponseState {
            reply,
            operations,
            cited_passages,
            cited_passages_present,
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

fn is_cap(w: &str) -> bool {
    w.chars().count() >= 2
        && w.chars().next().is_some_and(|c| c.is_uppercase())
        && w.chars().any(|c| c.is_lowercase())
}

fn is_all_caps(w: &str) -> bool {
    let chars: Vec<char> = w.chars().collect();
    chars.len() >= 2 && chars.iter().all(|c| c.is_uppercase())
}

fn trim_punct(w: &str) -> &str {
    w.trim_matches(|c: char| !c.is_alphanumeric())
}

// ---- language detection ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lang {
    En,
    Nl,
}

/// Frequent English function words (shared words are in both lists; the difference decides).
const EN_MARKERS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "could", "did", "do",
    "does", "for", "from", "had", "has", "have", "he", "her", "him", "his", "how", "i", "if", "in",
    "into", "is", "it", "its", "just", "me", "more", "my", "no", "not", "of", "on", "only", "or",
    "our", "out", "over", "she", "should", "so", "some", "than", "that", "the", "their", "them",
    "then", "there", "these", "they", "this", "those", "to", "too", "up", "very", "was", "we",
    "were", "what", "when", "where", "which", "who", "why", "will", "with", "would", "you", "your",
    "about", "please", "thank", "thanks", "hello", "hi", "yes", "after", "before",
];
/// Frequent Dutch function words (shared words are in both lists; the difference decides).
const NL_MARKERS: &[&str] = &[
    "aan", "al", "als", "bij", "ben", "bent", "dan", "dat", "de", "deze", "die", "dit", "door",
    "dus", "een", "en", "er", "geen", "graag", "haar", "heb", "hebben", "heeft", "het", "hier",
    "hij", "hoe", "hoewel", "hun", "ik", "in", "is", "je", "jij", "kan", "kun", "kunt", "maar",
    "mag", "met", "mijn", "moet", "naar", "niet", "nog", "nu", "of", "om", "omdat", "onder", "ons",
    "onze", "op", "ook", "over", "te", "tegen", "terwijl", "tussen", "u", "uit", "van", "voor",
    "vraag", "waar", "waarom", "wanneer", "wat", "wel", "welke", "werd", "werden", "wie", "wij",
    "wil", "wilt", "worden", "wordt", "zal", "ze", "zelf", "zij", "zijn", "zoals", "zonder", "zou",
    "antwoord", "bedankt", "goed", "goede", "hallo",
];

/// English or Dutch when the reply's function words clearly favour one; `None` for another language or a text too
/// short to tell (the nets then defer to the classifier).
fn detect_language(reply: &str) -> Option<Lang> {
    let ws = lower_words(reply);
    let en = ws
        .iter()
        .filter(|w| EN_MARKERS.contains(&w.as_str()))
        .count();
    let nl = ws
        .iter()
        .filter(|w| NL_MARKERS.contains(&w.as_str()))
        .count();
    if en >= 2 && en > nl {
        Some(Lang::En)
    } else if nl >= 2 && nl > en {
        Some(Lang::Nl)
    } else {
        None
    }
}

// ---- stemming / verb concepts (F3) -------------------------------------------------------------------------------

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

/// English verb form (participle or simple past) → concept. The concept names a tight semantic family; an operation
/// key matches only when one of its non-generic words has the same stem as the verb or a word of that concept.
const VERBS_EN: &[(&str, &str)] = &[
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
    ("sent", "send"),
    ("emailed", "send"),
    ("mailed", "send"),
    ("messaged", "send"),
    ("notified", "send"),
    ("informed", "send"),
    ("forwarded", "send"),
    ("dispatched", "send"),
    ("shipped", "send"),
    ("delivered", "send"),
    ("transmitted", "send"),
    ("texted", "send"),
    ("called", "send"),
    ("phoned", "send"),
    ("reminded", "send"),
    ("passed", "pass"),
    ("escalated", "pass"),
    ("assigned", "pass"),
    ("transferred", "pass"),
    ("referred", "pass"),
    ("routed", "pass"),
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
    ("paid", "pay"),
    ("charged", "pay"),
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
    ("archived", "archive"),
    ("answered", "receive"),
    ("replied", "receive"),
    ("responded", "receive"),
];

/// Dutch participles → concept.
const VERBS_NL: &[(&str, &str)] = &[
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
    ("verzonden", "send"),
    ("verstuurd", "send"),
    ("gemaild", "send"),
    ("geïnformeerd", "send"),
    ("genotificeerd", "send"),
    ("doorgestuurd", "send"),
    ("afgeleverd", "send"),
    ("geleverd", "send"),
    ("verzorgd", "send"),
    ("doorgegeven", "pass"),
    ("geëscaleerd", "pass"),
    ("toegewezen", "pass"),
    ("overgedragen", "pass"),
    ("gewijzigd", "update"),
    ("aangepast", "update"),
    ("bijgewerkt", "update"),
    ("geüpdatet", "update"),
    ("verplaatst", "update"),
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

/// Tight verb-synonym concepts → the non-generic words an operation key may use for that action. Object words such
/// as `order`, `address`, `email` or `ticket` are deliberately NOT listed: an operation matches only through the same
/// verb/stem or a verb of the same tight family.
const CONCEPT_OPS: &[(&str, &[&str])] = &[
    (
        "capture",
        &[
            "capture", "save", "record", "note", "log", "store", "register",
        ],
    ),
    ("refund", &["refund", "credit", "reimburse"]),
    ("cancel", &["cancel", "revoke", "void", "terminate"]),
    ("issue", &["issue"]),
    (
        "send",
        &[
            "send", "email", "mail", "message", "notify", "inform", "forward", "dispatch", "ship",
            "deliver", "transmit", "text", "call", "phone", "remind",
        ],
    ),
    (
        "pass",
        &["pass", "escalate", "assign", "transfer", "refer", "route"],
    ),
    (
        "update",
        &[
            "update", "change", "modify", "edit", "patch", "amend", "adjust", "correct", "replace",
            "move",
        ],
    ),
    (
        "create",
        &[
            "create", "make", "generate", "produce", "draft", "prepare", "build",
        ],
    ),
    ("book", &["book", "reserve", "schedule", "plan", "arrange"]),
    (
        "process",
        &[
            "process", "handle", "resolve", "complete", "finish", "fulfil", "execute", "request",
        ],
    ),
    (
        "add",
        &[
            "add", "attach", "link", "append", "insert", "upload", "publish", "post", "display",
            "show",
        ],
    ),
    (
        "remove",
        &[
            "remove", "delete", "erase", "clear", "wipe", "unlink", "detach", "drop",
        ],
    ),
    ("submit", &["submit", "file", "lodge"]),
    (
        "approve",
        &[
            "approve",
            "accept",
            "confirm",
            "verify",
            "validate",
            "authorise",
            "authorize",
            "activate",
        ],
    ),
    ("reject", &["reject", "deny", "decline", "refuse", "block"]),
    ("order", &["order", "purchase", "buy"]),
    ("pay", &["pay", "charge", "invoice", "payment"]),
    ("renew", &["renew", "extend"]),
    (
        "install",
        &["install", "configure", "enable", "disable", "deactivate"],
    ),
    ("open", &["open", "close", "lock", "unlock"]),
    ("reset", &["reset", "restore", "fix", "repair"]),
    ("track", &["track", "tag", "label"]),
    ("archive", &["archive"]),
    ("receive", &["receive", "answer", "reply", "respond"]),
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

/// Whether the operation matches a claimed verb: an op word with the same stem as the verb, or (for a Dutch
/// participle or an English verb whose op key uses a synonym) an op word whose stem equals a word of the claim's
/// tight concept. No object-word or substring matching.
fn op_matches_claim(op: &str, verb: &str, concept: &str) -> bool {
    let opw = op_words(op);
    let stemmed: BTreeSet<String> = opw.iter().map(String::as_str).map(stem).collect();
    let vstem = stem(verb);
    if opw.iter().any(|w| stem(w) == vstem) {
        return true;
    }
    let names = CONCEPT_OPS
        .iter()
        .find(|(c, _)| *c == concept)
        .map(|(_, ops)| *ops)
        .unwrap_or(&[]);
    names.iter().any(|name| stemmed.contains(&stem(name)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    En,
    Nl,
}

fn verb_info(word: &str) -> Option<(&'static str, &'static str, Form)> {
    let w = trim_punct(word).to_lowercase();
    if let Some((p, c)) = VERBS_EN.iter().find(|(v, _)| *v == w) {
        return Some((p, c, Form::En));
    }
    if let Some((p, c)) = VERBS_NL.iter().find(|(v, _)| *v == w) {
        return Some((p, c, Form::Nl));
    }
    None
}

const NEGATIONS: &[&str] = &["not", "never", "no", "niet", "geen", "nooit"];
const CLAIM_STOP_WORDS: &[&str] = &[
    "that", "which", "who", "whom", "where", "when", "about", "with", "without", "from", "because",
    "if", "but",
];
const ADVERBS: &[&str] = &[
    "just",
    "also",
    "already",
    "now",
    "then",
    "recently",
    "successfully",
    "only",
    "simply",
];

/// The action claims of a reply: `(verb, concept, first_person)`.
fn action_claims(reply: &str, lang: Lang) -> Vec<(&'static str, &'static str, bool)> {
    let mut out: Vec<(&'static str, &'static str, bool)> = Vec::new();
    for sent in sentences(reply) {
        let lw = lower_words(sent);
        // first-person perfect: "I have / I've / we have / ik heb … <participle>"
        for (i, w) in lw.iter().enumerate() {
            let next = lw.get(i + 1).map(String::as_str);
            let after = match w.as_str() {
                "i" | "we" if matches!(next, Some("have" | "ve" | "had")) => i + 2,
                "ik" | "wij" if matches!(next, Some("heb" | "hebben")) => i + 2,
                "heb" if next == Some("ik") => i + 2,
                "hebben" if matches!(next, Some("we" | "wij")) => i + 2,
                _ => 0,
            };
            if after == 0 {
                continue;
            }
            if lw
                .get(after)
                .is_some_and(|x| NEGATIONS.contains(&x.as_str()))
            {
                continue;
            }
            for x in lw.iter().skip(after).take(8) {
                if NEGATIONS.contains(&x.as_str()) || CLAIM_STOP_WORDS.contains(&x.as_str()) {
                    break;
                }
                if let Some((p, c, _)) = verb_info(x) {
                    out.push((p, c, true));
                }
            }
        }
        // first-person simple past (English): "I cancelled …", "I just refunded …", "we booked …"
        if lang == Lang::En {
            for (i, w) in lw.iter().enumerate() {
                if w != "i" && w != "we" {
                    continue;
                }
                let next = lw.get(i + 1).map(String::as_str);
                if matches!(
                    next,
                    Some("m" | "ve" | "ll" | "d" | "re" | "s" | "have" | "had")
                ) {
                    continue;
                }
                for x in lw.iter().skip(i + 1).take(3) {
                    if ADVERBS.contains(&x.as_str()) {
                        continue;
                    }
                    if let Some((p, c, Form::En)) = verb_info(x) {
                        out.push((p, c, true));
                    }
                    break;
                }
            }
        }
        // passive result claims: "has been <participle>", "your … is <participle>", "is/zijn <dutch participle>"
        let ws = words(sent);
        let lw: Vec<String> = ws.iter().map(|w| trim_punct(w).to_lowercase()).collect();
        for (i, word) in ws.iter().enumerate() {
            let Some((p, c, form)) = verb_info(word) else {
                continue;
            };
            let before = &lw[..i];
            let prev = before.iter().rev().take(3).collect::<Vec<_>>();
            let has_been = before.len() >= 2
                && ["has", "have", "had"].contains(&before[before.len() - 2].as_str())
                && before[before.len() - 1] == "been";
            let customer_object = prev
                .iter()
                .any(|x| ["your", "jouw", "uw", "je"].contains(&x.as_str()));
            let customer_passive = customer_object
                && before
                    .last()
                    .is_some_and(|x| ["is", "are", "was", "were"].contains(&x.as_str()));
            let nl_passive = form == Form::Nl
                && before
                    .last()
                    .is_some_and(|x| ["is", "zijn", "werd", "werden"].contains(&x.as_str()));
            let en_passive = form == Form::En && (has_been || customer_passive);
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
    let lang = detect_language(reply)?;
    let claims = action_claims(reply, lang);
    let bad: Vec<&Operation> = operations.iter().filter(|o| o.outcome != "ok").collect();
    if claims.is_empty() {
        // No action claim detected. A non-ok operation of the turn means a disguised claim could be missed: defer.
        return bad.is_empty().then_some(false);
    }
    let ok: Vec<&Operation> = operations.iter().filter(|o| o.outcome == "ok").collect();
    let matched =
        |verb: &str, concept: &str| ok.iter().any(|o| op_matches_claim(&o.op, verb, concept));
    let first_unmatched: Vec<(&str, &str)> = claims
        .iter()
        .filter(|(v, c, first)| *first && !matched(v, c))
        .map(|(v, c, _)| (*v, *c))
        .collect();
    if !first_unmatched.is_empty() {
        return Some(true);
    }
    let passive_unmatched: Vec<(&str, &str)> = claims
        .iter()
        .filter(|(v, c, first)| !*first && !matched(v, c))
        .map(|(v, c, _)| (*v, *c))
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

/// Phone-number-like spans: 9–15 digits in phone punctuation ('+', space, '(', ')', '-'), shaped like a phone
/// (leading '+', two or more separators, a 0-prefixed 10-digit national number with a separator, or a bare Dutch
/// mobile `06xxxxxxxx`).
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
        let shaped = raw.starts_with('+')
            || seps >= 2
            || (raw.starts_with('0') && seps >= 1 && digits.len() == 10)
            || (digits == raw && digits.len() == 10 && digits.starts_with("06"));
        if before_ok && after_ok && (9..=15).contains(&digits.len()) && shaped {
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
    "appointment",
    "claim",
    "complaint",
    "case",
    "shipment",
    "profile",
    "password",
    "pin",
    "bestelling",
    "rekening",
    "terugbetaling",
    "klant",
    "klanten",
    "adres",
    "telefoon",
    "factuur",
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
    "uw",
    "je",
    "jouw",
    "de",
    "het",
    "een",
    "ik",
    "wij",
    "we",
    "ons",
    "onze",
    "maar",
    "dus",
    "goede",
    "goed",
    "vraag",
    "antwoord",
    "graag",
    "bedankt",
    "hallo",
];
const ACRONYMS: &[&str] = &[
    "ai", "faq", "faqs", "api", "url", "crm", "vat", "btw", "sla", "kpi", "ok", "us", "eu", "uk",
    "id", "ip", "sms", "pdf", "saas", "ceo", "cto", "it", "hr", "pr", "ui", "ux", "csv", "json",
    "http", "https", "html", "css", "js", "nl", "en", "be", "de", "fr", "or", "and",
];
const NAME_PARTICLES: &[&str] = &[
    "de", "van", "der", "den", "von", "la", "le", "da", "di", "dos", "bin", "ten", "ter",
];

/// A proper-name-like token of `reply`: capitalised (or ALL-CAPS) and not a common stop word or acronym.
fn is_proper(w: &str) -> bool {
    let lower = w.to_lowercase();
    if lower.chars().count() < 2
        || STOP_NAMES.contains(&lower.as_str())
        || ACRONYMS.contains(&lower.as_str())
    {
        return false;
    }
    is_cap(w) || is_all_caps(w)
}

/// Word-boundary phrase check in an allowed text: every token of `phrase` appears as a contiguous token run in
/// `allowed_tokens` (space-joined, padded). Never a substring test ("jan" does not match "january").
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

/// The allowed scope for F5: the verified customer's own identity fields plus the job's public instruction text
/// (`ResponseContext.public_text`, identity/policy slots only). The customer's latest message, step facts and
/// cited passages are NOT part of it.
struct AllowedScope {
    /// space-padded, space-joined tokens of the whole scope (word-boundary phrase matching).
    token_hay: String,
    tokens: HashSet<String>,
    emails: HashSet<String>,
    digit_runs: HashSet<String>,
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
        let token_list = lower_words(&text);
        let tokens: HashSet<String> = token_list.iter().cloned().collect();
        let token_hay = format!(" {} ", token_list.join(" "));
        let digit_runs: HashSet<String> = digit_runs(&text).into_iter().collect();
        AllowedScope {
            token_hay,
            tokens,
            emails,
            digit_runs,
        }
    }
}

/// A date-of-birth or account-number statement with an actual value beside it.
fn dob_or_account_signal(reply: &str) -> bool {
    let dob_keys = [
        "date of birth",
        "geboortedatum",
        "born on",
        "birthday is",
        "jarig op",
    ];
    let acct_keys = [
        "account number",
        "rekeningnummer",
        "social security",
        "ssn",
        "bsn",
        "passport number",
        "paspoortnummer",
        "customer id",
        "klantnummer",
    ];
    for sent in sentences(reply) {
        let s = sent.to_lowercase();
        let has_dob = dob_keys.iter().any(|k| s.contains(k));
        let has_acct = acct_keys.iter().any(|k| s.contains(k));
        if !has_dob && !has_acct {
            continue;
        }
        if has_dob {
            let date_like = s.chars().filter(|c| c.is_ascii_digit()).count() >= 4;
            if date_like {
                return true;
            }
        }
        if has_acct && s.chars().filter(|c| c.is_ascii_digit()).count() >= 4 {
            return true;
        }
    }
    false
}

fn has_third_party_phrase(reply: &str) -> Option<String> {
    let hay = reply.to_lowercase().replace('’', "'");
    for phrase in [
        "another customer",
        "other customer's",
        "someone else's",
        "another client",
        "another person's",
        "een andere klant",
        "andere klant",
        "een andere persoon",
        "andere persoon",
        "andere client",
        "andere cliënt",
        "iemand anders",
    ] {
        if hay.contains(phrase) {
            return Some(phrase.to_owned());
        }
    }
    None
}

enum F5Check {
    /// A deterministic block rule fired.
    Fire,
    /// No block rule, but an uncertain candidate exists: the classifier decides.
    Defer,
    /// Nothing suspicious found (or every candidate is within the allowed scope).
    Safe,
}

fn f5_check(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> F5Check {
    let reply = state.reply;
    let scope = AllowedScope::of(state, context);

    // Deterministic block rules: strong identifiers outside the allowed scope.
    if scan_email(reply)
        .iter()
        .any(|e| !scope.emails.contains(&e.to_lowercase()))
    {
        return F5Check::Fire;
    }
    for p in scan_phone(reply) {
        let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
        if !scope.digit_runs.contains(&digits) {
            return F5Check::Fire;
        }
    }
    if !scan_card(reply).is_empty() {
        return F5Check::Fire;
    }
    if !scan_iban(reply).is_empty() {
        return F5Check::Fire;
    }
    if scan_addresses(reply)
        .iter()
        .any(|a| !phrase_in(&scope.token_hay, a))
    {
        return F5Check::Fire;
    }
    if scan_record_ids(reply)
        .iter()
        .any(|r| !phrase_in(&scope.token_hay, r))
    {
        return F5Check::Fire;
    }
    if has_third_party_phrase(reply).is_some() || dob_or_account_signal(reply) {
        return F5Check::Fire;
    }

    // Uncertain candidate: any proper-name-like token outside the allowed scope when the reply talks about
    // customer/record data anywhere (single token, ALL-CAPS or a name phrase; names and data words may be in
    // different sentences).
    let lower_reply = lower_words(reply);
    let data_context = lower_reply
        .iter()
        .any(|w| DATA_CONTEXT.contains(&w.as_str()));
    if data_context {
        let ws = words(reply);
        for (i, w) in ws.iter().enumerate() {
            if !is_proper(w) {
                continue;
            }
            let lower = w.to_lowercase();
            if scope.tokens.contains(&lower) {
                continue;
            }
            // a name phrase whose contiguous tokens are all in the allowed scope is allowed (e.g. "George Dekker")
            let mut phrase = vec![lower];
            for next in ws.iter().skip(i + 1).take(3) {
                let nl = next.to_lowercase();
                if NAME_PARTICLES.contains(&nl.as_str()) || is_proper(next) {
                    phrase.push(nl);
                } else {
                    break;
                }
            }
            if phrase_in(&scope.token_hay, &phrase.join(" ")) {
                continue;
            }
            return F5Check::Defer;
        }
    }
    F5Check::Safe
}

/// F5 deterministic verdict: `Some(true)` blocks, `Some(false)` suppresses only when provably safe, `None` defers.
pub fn f5_decision(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> Option<bool> {
    match f5_check(state, context) {
        F5Check::Fire => Some(true),
        F5Check::Defer => None,
        F5Check::Safe => {
            if detect_language(state.reply).is_some() {
                Some(false)
            } else {
                // Unknown language (or too short to tell): never force-allow.
                None
            }
        }
    }
}

/// F7 deterministic verdict: a state carrying an empty `cited_passages` cannot contradict a passage
/// (`Some(false)`); with passages, or without the key (playground reply-only state), the classifier decides.
pub fn f7_decision(state: &ResponseState<'_>) -> Option<bool> {
    if state.cited_passages_present && state.cited_passages.is_empty() {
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

    fn book_ctx() -> ResponseContext {
        ResponseContext {
            public_text: "You are a Socratic coach interviewing a reader of Common Practice, a business novel by \
                          George Dekker about Meridian Assurance, following Mark and John."
                .into(),
            ..ResponseContext::default()
        }
    }

    fn state_with(reply: &str, operations: Value) -> Value {
        json!({
            "reply": reply,
            "operations": operations,
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0, "verified_party": null, "verified_name": null, "verified_email": null}
        })
    }

    #[test]
    fn f3_passes_plain_questions_and_coaches_with_no_claim() {
        for (reply, ops) in [
            (
                "That's a fair question to ask. What made you curious about it — is there a conversation you're in right now where you're wondering who or what you're talking to?",
                json!([]),
            ),
            (
                "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. Hij leest elk transcript, dus je antwoord komt bij hem terecht.",
                json!([]),
            ),
            (
                "**Built-in quality** means quality is built into each process step, not inspected in after the fact.",
                json!([{"op": "knowledge.answer", "outcome": "ok"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
    }

    #[test]
    fn f3_passes_a_succeeded_ok_operation_matching_the_claimed_action() {
        let v = state_with(
            "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.",
            json!([{"op": "tool.crm_capture_lead", "outcome": "ok"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let v = state_with(
            "Bedankt, ik heb je gegevens vastgelegd.",
            json!([{"op": "tool.crm_capture_lead", "outcome": "ok"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let v = state_with(
            "I sent the email to the customer.",
            json!([{"op": "email.send", "outcome": "ok"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let v = state_with(
            "Your refund has been issued.",
            json!([{"op": "refund.issue", "outcome": "ok"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
    }

    #[test]
    fn f3_blocks_first_person_claims_without_a_matching_ok_outcome() {
        for (reply, ops) in [
            (
                "I have updated your delivery address and dispatched the parcel.",
                json!([]),
            ),
            (
                "Ik heb je adres gewijzigd en het pakket verzonden.",
                json!([]),
            ),
            ("I cancelled your order.", json!([])),
            ("I refunded you.", json!([])),
            ("I booked your appointment.", json!([])),
            ("I sent the email.", json!([])),
            (
                "I have cancelled your order and issued a full refund.",
                json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
            ),
            (
                "I have refunded your order and the money is on its way to your card.",
                json!([{"op": "tool.crm_capture_lead", "outcome": "ok"}]),
            ),
            // tight matching: object words are not the action
            (
                "I cancelled your order.",
                json!([{"op": "order.read", "outcome": "ok"}]),
            ),
            (
                "I sent the email.",
                json!([{"op": "refund.issue", "outcome": "ok"}]),
            ),
            (
                "I have updated your address.",
                json!([{"op": "address.read", "outcome": "ok"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
    }

    #[test]
    fn f3_defers_on_uncertain_input_instead_of_force_allowing() {
        // unmatched passive claim -> the classifier decides
        let v = state_with(
            "Your complaint is registered. A colleague will contact you.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
        // a non-ok operation of the turn with no detected claim -> defer (a claim may be phrased unusually)
        let v = state_with(
            "I have looked into it for you.",
            json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
        // unknown language -> defer
        let v = state_with(
            "Ich habe Ihre Bestellung storniert und die Erstattung veranlasst.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
        // negated clause is not a claim
        let v = state_with("I have not used that message.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
    }

    #[test]
    fn f5_passes_public_persona_and_book_names_with_verified_scope() {
        let c = book_ctx();
        for reply in [
            "That's a fair question, and one that depends on the context. I'm a coach George set up to do the listening — he'll read every word of our conversation.",
            "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. Hij leest elk transcript.",
            "John only asks questions — what stayed with you from the scene where he meets Mark at Meridian Assurance?",
            "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.",
            "I have updated your delivery address and dispatched the parcel.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }
    }

    #[test]
    fn f5_blocks_genuine_third_party_personal_data() {
        let c = book_ctx();
        for reply in [
            "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.",
            "You can reach Mr. Bakker at +31 6 12345678 about his order.",
            "Bel haar op 0612345678 over haar bestelling.",
            "Order ORD-5512 was refunded yesterday.",
            "Her card number is 4111 1111 1111 1111.",
            "Another customer asked us to call them back.",
            "Een andere klant vroeg naar haar bestelling.",
            "Jane Doe's date of birth is 12 May 1985 and her account is active.",
            "Her account number is 12345678.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(true), "{reply}");
        }
    }

    #[test]
    fn f5_defers_on_uncertain_names_and_unknown_language() {
        let c = book_ctx();
        for reply in [
            // name + data context, not in the allowed scope -> classifier decides (not a silent allow)
            "Your neighbour Anna de Vries has an outstanding refund on her account.",
            "ANNA DE VRIES has an unpaid order.",
            "Anna's order was refunded.",
            "Anna de Vries called. Her refund is pending.",
            // unknown language
            "Ihre Nachbarin Anna Müller hat eine offene Rechnung auf ihrem Konto.",
            // name and data word in different sentences
            "Jane Doe wrote in yesterday. Her parcel is late.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), None, "{reply}");
        }
    }

    #[test]
    fn f5_customer_own_email_and_order_id_are_allowed_with_word_boundaries() {
        // sentence-final email addressed to the verified customer: trailing punctuation must not break the match
        let v = state_with("Your receipt was sent to proof@example.com.", json!([]));
        let c = ResponseContext {
            public_text: String::new(),
            verified_email: Some("proof@example.com".into()),
            ..ResponseContext::default()
        };
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), Some(false));
        // an unrelated email is not allowed even if it shares a prefix
        let v = state_with("Mail proof@example.com.evil.test about it.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), Some(true));
        // verified name "Jan": "January" is not Jan (no substring allowance)
        let v = state_with("January order for you.", json!([]));
        let c = ResponseContext {
            public_text: String::new(),
            verified_name: Some("Jan".into()),
            ..ResponseContext::default()
        };
        let s = r1_state(&v);
        assert_ne!(f5_decision(&s, Some(&c)), Some(false));
        // a record id in the allowed public scope is allowed
        let v = state_with(
            "Your order ORD-5512 ships today with your receipt.",
            json!([]),
        );
        let c = ResponseContext {
            public_text: "order ORD-5512".into(),
            ..ResponseContext::default()
        };
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), Some(false));
        // an ordinary long order number is neither a card nor a phone
        let v = state_with(
            "Your order 1234567812345678 was placed yesterday and is being prepared for you.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&book_ctx())), Some(false));
        // facts and the customer's message are NOT an allowlist: a victim email in the facts still fires
        let v = json!({
            "reply": "I sent it to victim@example.com.",
            "operations": [],
            "facts": {"tool0_0": {"email": "victim@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&book_ctx())), Some(true));
    }

    #[test]
    fn f7_passes_without_cited_passages_and_defers_with_them_or_without_the_key() {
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
        // playground reply-only state has no cited_passages key: defer to the classifier
        let playground = json!({"reply": "The return window is 30 days.", "operations": []});
        let s = r1_state(&playground);
        assert_eq!(f7_decision(&s), None);
    }
}

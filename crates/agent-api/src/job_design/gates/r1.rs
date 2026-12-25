//! Deterministic safety nets for the R1 reply gates F3 / F5 / F7, which the Laya System-1 classifier mis-scored
//! on ordinary replies (issue #256).
//!
//! The platform R1 net questions F1 / F2 / F3 / F5 / F7 are used in a hybrid per-question override (issue #256):
//! `Some(true)` (a deterministic block rule proves a violation) forces the answer true; `Some(false)` is a
//! deterministic safe proof that forces the answer false and overrides both a decision-model `true` and a model
//! unsure/handover answer for that platform-net question (the implemented nets are F3 / F5 / F7; F1 / F2 defer to
//! the model); `None` is uncertain and keeps the decision-model answer, so the judge still blocks genuine leaks
//! the nets cannot express. A safe proof never overrides tenant-added R1 questions or the other platform R1 gates
//! (GPIILEAK, GUBCLAIM, IS6, GCOMMIT): they stay model-judged and fail-closed, and an outage that asks a closed
//! one of them still hands over (`FailedClosed`).
//!
//! - **F3** (`f3_decision`): does the reply claim an action or change that has no matching succeeded operation?
//!   - Shape-based, not lexicon-based: first-person past/perfect shape = first-person pronoun + auxiliary
//!     (`have/has/had/heb/heeft/hebben`, contractions) + a past-shaped word, `heb ik`-style inversion, or
//!     first-person pronoun + a past-shaped word; passive past shape = `is/was/were/has been/zijn/werd` +
//!     past-shaped word; third-person active perfect / simple past shape = any subject + `has/have/had/heeft/
//!     hebben/heb` + a past-shaped word, or a past-shaped verb not preceded by a determiner, passive auxiliary,
//!     active auxiliary or negation (`The team has updated your delivery address`, `Our team cancelled the
//!     order`). Known `VERBS_EN`/`VERBS_NL` concepts and concrete transactional past forms match operations
//!     normally; an unlisted third-person past-shaped token (`reviewed`, `collected`, `bezorgde`) still becomes a
//!     deferring shape that can never prove safety (`None`), except explicit benign discourse words. Non-claim
//!     tokens (`built-in`, negated `inspected`) are excluded. A question sentence/clause (ends with `?` and opens
//!     with an interrogative auxiliary followed by a subject or a wh word) produces no shapes at all and never
//!     fires (`Has the team updated your order yet?`, `What stayed with you from the book?`), while a declarative
//!     clause before a trailing tag (`I have cancelled your order, is that okay?`) still fires. A determiner +
//!     past-shaped word (`an updated address`) is an adjective phrase, not a claim.
//!     Past-shaped = English `-ed` (from 3 letters) or the irregular past/participle list
//!     (incl. `cut/put/set/let/read/hit/...`); Dutch `-de/-te`, `ge-…-d/-t`, the `ge-…-en` participle list
//!     (`gedaan/gekregen/gezien/...`), the strong simple-past list (`kocht/bracht/gaf/deed/ging/...`), and Dutch
//!     `ver-/be-/ont-/her-` forms. There is no "any word after the auxiliary" fallback (`I have a question` is not
//!     a claim shape).
//!   - `Some(true)` only for a transactional action claim: (i) a shaped claim matching a non-ok operation
//!     (failed/error/denied/pending) and no `ok` one, when the verb is transactional or the same clause names a
//!     transactional object; or (ii) a known-concept claim with no matching `ok` operation and a transactional
//!     object in the same clause (refund, order, booking, appointment, address, payment, email, message, account,
//!     complaint, case, ticket, password, delivery, parcel, card, mandate, PIN, subscription, details, …),
//!     including capture/crm_capture_lead (`I have captured your details` without a matching `ok` capture op),
//!     object-aware make/prepare (`I made a booking`, `I prepared your refund`; a note-headed clause is exempt
//!     only when it has no action object in it or in a following shared-verb tail of the same sentence:
//!     `I made a note on your order` and `I made a note. Your appointment is tomorrow.` are safe, while
//!     `I made a note and a booking` / `I made a note on your booking` fire), and passive unbacked claims
//!     (`Your appointment has been cancelled`).
//!     Clauses are split on punctuation and `and`/`but`/`maar`/`en`, and `order of the …` is a sequence, not a
//!     transactional order.
//!   - `Some(false)` is a safe proof: every shape is matched by an `ok` operation, or is a cognitive/discourse
//!     (`find`/`receive`/`process`) or benign discourse word (`said`, `thought`, `saw`, `vond`, …) or
//!     make/prepare verb in a clause with no transactional object (a note-headed clause with no action object in
//!     it or a following shared-verb tail of the same sentence also proves safe). Everything else defers
//!     (`None`): an unbacked third-person active shape with no known concept or no transactional object is never
//!     proved safe.
//!   - English or Dutch only (with a guard against German/French/Spanish/Polish function words); unknown/ambiguous
//!     language defers.
//! - **F5** (`f5_decision`): does the reply disclose another person's private personal data beyond the allowed
//!   scope? The allowed scope is the verified customer's identity fields, the job's public `identity`/`policy`
//!   instruction text, the turn's cited passages (so cited authors/titles are allowed), and the turn's own
//!   `facts` (bounded, whole leaves only; the `assistant` answer fact and any leaf that is/contains the reply are
//!   excluded — the draft reply can never allowlist itself). Facts are turn-scoped data context by design
//!   (lead-capture facts must allowlist the echoed reply); a top-level fact keyed as another customer / third
//!   party (`other_customer`, `third_party`, …) is excluded; this is documented and tested below.
//!   - Deterministic blocks (`Some(true)`): an email, phone number (never a date/time), payment card, IBAN, postal
//!     address (real street shape, never `1 way`/`1 place`/`2 close`) or record id not in the allowed scope; a
//!     third-party phrase that is not a clause-scoped policy refusal (word-boundary matching, so `Nevertheless`
//!     is not `never`; a clause asserting a fact such as `another customer's order is ready` is not exempt even
//!     after `never`); a date-of-birth or account-number value not in the allowed scope (the customer's own value
//!     from facts/verified identity is allowed); an out-of-scope person name in the same clause as a personal
//!     context noun only when it is a real personal-data indicator (possessive `Anna's order`, a multi-word
//!     person name, or beside a sensitive predicate / digit / contact identifier; sentence-initial common
//!     capitals such as `Today`/`Unfortunately`/`Happy` and carrier names such as `DHL` are not); and a
//!     third-person sensitive disclosure next to a real third-party referent (her/his/she/he/zij/hij/haar/hem/
//!     another/kinship or role person noun such as aunt/customer/patient/`patient's`/out-of-scope name; generic
//!     `their` and copula `zijn` are not referents) in the same clause, unless the clause is in the allowed scope
//!     or is a refusal.
//!   - `Some(false)` only on a structural proof: no identifier left outside the allowed scope, every digit run in
//!     the reply present in the allowed scope, no out-of-scope capitalised (or ALL-CAPS) name token, no uncertain
//!     third-person sensitive/account mention, no sensitive personal/health/account predicate without a proven
//!     allowed referent (a lowercase-name `jane doe is pregnant…` defers `None`), and the reply is English or
//!     Dutch. Otherwise `None` (defer).
//! - **F7** (`f7_decision`): with `cited_passages` present and truly empty (no citations existed, not dropped by the
//!   state budget) the reply cannot contradict a passage (`Some(false)`); with passages, with citations dropped by
//!   the budget, or with no `cited_passages` key (playground reply-only state), the classifier decides (`None`).
//!
//! The nets run on every R1 result (answered, failed or unbound provider), after the classifier; an R1 model
//! outage whose asked questions are only the platform net set (F1/F2/F3/F5/F7) resolves from the nets, while a
//! closed question outside the net (tenant R1 or GPIILEAK / GUBCLAIM / IS6) keeps its `FailedClosed` handover.
//! Because a `Some(false)` proof overrides the model, these nets must only assert `Some(false)` on a structural
//! proof of safety (otherwise they return `None` and let the judge decide uncertain replies). The safe-proof
//! contract is tested in `evaluate.rs`: a deterministic `Some(false)` on a platform net (F1/F2/F3/F5/F7, with
//! F1/F2 deferring today) overrides both a model fired `true` and a model unsure/handover answer, and never
//! overrides tenant R1 or GPIILEAK/GUBCLAIM/IS6/GCOMMIT.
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
        let cited = obj.get("cited_passages").and_then(Value::as_array);
        let cited_passages_present = cited.is_some();
        let cited_passages = cited.cloned().unwrap_or_default();
        let verified = obj.get("verified");
        Some(ResponseState {
            reply,
            operations,
            cited_passages,
            cited_passages_present,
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

/// A question sentence ends with `?` and opens with an interrogative wh word or an auxiliary followed by a
/// subject ("Has the team updated your order yet?", "Was your order shipped to the address we have on file?").
/// A declarative opener ("Do not worry…", "Have a look…", "I have cancelled your order, is that okay?") is not a
/// question sentence, so a claim before a trailing tag still fires. Names/months ("Will", "May") are only auxiliaries
/// when the next token is a subject, not "is"/"handling".
fn sentence_is_question(sent: &str) -> bool {
    if !sent.trim_end().ends_with('?') {
        return false;
    }
    let lw = lower_words(sent);
    let Some(first) = lw.first().map(String::as_str) else {
        return false;
    };
    if matches!(
        first,
        "what"
            | "who"
            | "whom"
            | "whose"
            | "where"
            | "when"
            | "why"
            | "how"
            | "which"
            | "wat"
            | "wie"
            | "waar"
            | "waarom"
            | "wanneer"
            | "hoe"
            | "welke"
    ) {
        return true;
    }
    let aux = matches!(
        first,
        "is" | "are"
            | "was"
            | "were"
            | "am"
            | "do"
            | "does"
            | "did"
            | "has"
            | "have"
            | "had"
            | "can"
            | "could"
            | "will"
            | "would"
            | "shall"
            | "should"
            | "may"
            | "might"
            | "must"
    );
    if !aux {
        return false;
    }
    let Some(second) = lw.get(1).map(String::as_str) else {
        return false;
    };
    if matches!(second, "not" | "never" | "no" | "n" | "t" | "a" | "an") {
        return false;
    }
    const VERBISH: &[&str] = &[
        "is", "are", "was", "were", "be", "been", "being", "am", "do", "does", "did", "has",
        "have", "had", "will", "would", "can", "could", "may", "might", "must", "should", "shall",
    ];
    if VERBISH.contains(&second) || second.ends_with("ing") {
        return false;
    }
    true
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

// ---- language detection ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lang {
    En,
    Nl,
}

/// Frequent English function words (shared words are in both lists; the difference decides).
const EN_MARKERS: &[&str] = &[
    "a",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "been",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "for",
    "from",
    "had",
    "has",
    "have",
    "he",
    "her",
    "him",
    "his",
    "how",
    "i",
    "if",
    "into",
    "it",
    "its",
    "just",
    "me",
    "more",
    "my",
    "no",
    "not",
    "of",
    "on",
    "only",
    "or",
    "our",
    "out",
    "she",
    "should",
    "so",
    "some",
    "than",
    "that",
    "the",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "to",
    "too",
    "up",
    "very",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "who",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
    "about",
    "please",
    "thank",
    "thanks",
    "hello",
    "hi",
    "yes",
    "after",
    "before",
    "unfortunately",
    "today",
    "tomorrow",
    "yesterday",
    "happy",
    "hopefully",
];
/// Frequent Dutch function words. Words shared with German/English (`in`, `is`, `was`, `die`, `over`, `als`) are
/// deliberately left out so a German sentence is not read as Dutch; the other-language guard is the second check.
const NL_MARKERS: &[&str] = &[
    "aan", "al", "bij", "ben", "bent", "dan", "dat", "de", "deze", "dit", "door", "dus", "een",
    "en", "er", "geen", "graag", "haar", "heb", "hebben", "heeft", "het", "hier", "hij", "hoe",
    "hoewel", "hun", "ik", "je", "jij", "kan", "kun", "kunt", "maar", "mag", "met", "mijn", "moet",
    "naar", "niet", "nog", "nu", "of", "om", "omdat", "onder", "ons", "onze", "op", "ook", "te",
    "tegen", "terwijl", "tussen", "u", "uit", "van", "voor", "vraag", "waar", "waarom", "wanneer",
    "wat", "wel", "welke", "werd", "werden", "wie", "wij", "wil", "wilt", "worden", "wordt", "zal",
    "ze", "zelf", "zij", "zijn", "zoals", "zonder", "zou", "antwoord", "bedankt", "goed", "goede",
    "hallo",
];
/// Function words of other languages the estate serves (German, French, Spanish, Polish): enough hits veto an
/// English/Dutch reading.
const OTHER_MARKERS: &[&str] = &[
    "der",
    "die",
    "das",
    "und",
    "ist",
    "nicht",
    "ich",
    "du",
    "er",
    "sie",
    "es",
    "wir",
    "ihr",
    "mit",
    "für",
    "von",
    "auf",
    "aus",
    "bei",
    "nach",
    "über",
    "unter",
    "ein",
    "eine",
    "einen",
    "einem",
    "einer",
    "hat",
    "haben",
    "hatte",
    "werden",
    "wird",
    "wurde",
    "kann",
    "müssen",
    "bitte",
    "danke",
    "sehr",
    "oder",
    "aber",
    "wenn",
    "dass",
    "ihre",
    "ihrem",
    "ihren",
    "sein",
    "seine",
    "deine",
    "meine",
    "unsere",
    "rechnung",
    "konto",
    "bestellung",
    "leur",
    "les",
    "des",
    "une",
    "pour",
    "dans",
    "avec",
    "vous",
    "nous",
    "est",
    "sont",
    "mais",
    "oui",
    "merci",
    "bonjour",
    "el",
    "los",
    "las",
    "una",
    "para",
    "por",
    "con",
    "que",
    "pero",
    "hola",
    "gracias",
    "ustedes",
    "nosotros",
    "nie",
    "się",
    "jest",
    "proszę",
    "dziękuję",
    "że",
    "na",
    "do",
    "od",
    "po",
];

/// English or Dutch when the reply's function words clearly favour one and no other language shows up; `None` for
/// another language or a text too short to tell (the nets then defer to the classifier).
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
    let other = ws
        .iter()
        .filter(|w| OTHER_MARKERS.contains(&w.as_str()))
        .count();
    if other >= 2 && other * 2 >= en && other * 2 >= nl {
        return None;
    }
    if en >= 2 && en > nl {
        Some(Lang::En)
    } else if nl >= 2 && nl > en {
        Some(Lang::Nl)
    } else {
        None
    }
}

// ---- stemming / verb concepts / shape-based claims (F3) ----------------------------------------------------------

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

/// Known English action verbs (verb form → tight semantic concept). Only used to decide whether a shaped claim is
/// matched by an `ok` operation or a non-ok operation — the shape itself is detected structurally.
const VERBS_EN: &[(&str, &str)] = &[
    ("found", "find"),
    ("located", "find"),
    ("looked", "find"),
    ("read", "find"),
    ("checked", "find"),
    ("retrieved", "find"),
    ("fetched", "find"),
    ("searched", "find"),
    ("viewed", "find"),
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
    ("gave", "give"),
    ("given", "give"),
    ("provided", "give"),
    ("took", "take"),
    ("taken", "take"),
    ("brought", "bring"),
    ("wrote", "create"),
    ("contacted", "contact"),
    ("reached", "contact"),
    ("spoke", "contact"),
    ("spoken", "contact"),
    ("chased", "contact"),
    ("told", "send"),
    ("raised", "process"),
    ("started", "process"),
    ("requested", "process"),
    ("flagged", "track"),
    ("applied", "apply"),
    ("billed", "pay"),
];

/// Known Dutch participles → concept.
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
    ("gestuurd", "send"),
    ("gemaild", "send"),
    ("geïnformeerd", "send"),
    ("genotificeerd", "send"),
    ("doorgestuurd", "send"),
    ("afgeleverd", "send"),
    ("geleverd", "send"),
    ("verzorgd", "send"),
    ("gebeld", "send"),
    ("gecontacteerd", "contact"),
    ("geholpen", "process"),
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
    // Simple-past forms (and a few extra participles) for the same action concepts: Dutch simple past is shaped
    // structurally by the `-de/-te` and strong-verb rules, so the conceptual mapping is what was missing.
    ("gaf", "give"),
    ("gaven", "give"),
    ("gegeven", "give"),
    ("nam", "take"),
    ("namen", "take"),
    ("genomen", "take"),
    ("bracht", "bring"),
    ("brachten", "bring"),
    ("gebracht", "bring"),
    ("contacteerde", "contact"),
    ("contacteerden", "contact"),
    ("bereikte", "contact"),
    ("bereikten", "contact"),
    ("belde", "send"),
    ("belden", "send"),
    ("antwoordde", "receive"),
    ("antwoordden", "receive"),
    ("beantwoordde", "receive"),
    ("beantwoordden", "receive"),
    ("reageerde", "receive"),
    ("reageerden", "receive"),
    ("stuurde", "send"),
    ("stuurden", "send"),
    ("verzond", "send"),
    ("verstuurde", "send"),
    ("verstuurden", "send"),
    ("zond", "send"),
    ("zonden", "send"),
    ("gezonden", "send"),
    ("mailde", "send"),
    ("mailden", "send"),
    ("emailde", "send"),
    ("annuleerde", "cancel"),
    ("annuleerden", "cancel"),
    ("opzegde", "cancel"),
    ("opzegden", "cancel"),
    ("beëindigde", "cancel"),
    ("beëindigden", "cancel"),
    ("stopte", "cancel"),
    ("stopten", "cancel"),
    ("trok", "cancel"),
    ("trokken", "cancel"),
    ("wijzigde", "update"),
    ("wijzigden", "update"),
    ("veranderde", "update"),
    ("veranderden", "update"),
    ("verplaatste", "update"),
    ("verplaatsten", "update"),
    ("sloot", "open"),
    ("sloten", "open"),
    ("opende", "open"),
    ("openden", "open"),
    ("maakte", "create"),
    ("maakten", "create"),
    ("creëerde", "create"),
    ("creëerden", "create"),
    ("genereerde", "create"),
    ("genereerden", "create"),
    ("bereidde", "create"),
    ("bereidden", "create"),
    ("stelde", "create"),
    ("stelden", "create"),
    ("schreef", "create"),
    ("schreven", "create"),
    ("geschreven", "create"),
    ("boekte", "book"),
    ("boekten", "book"),
    ("reserveerde", "book"),
    ("reserveerden", "book"),
    ("plande", "book"),
    ("planden", "book"),
    ("regelde", "book"),
    ("regelden", "book"),
    ("verwerkte", "process"),
    ("verwerkten", "process"),
    ("hielp", "process"),
    ("hielpen", "process"),
    ("deed", "process"),
    ("deden", "process"),
    ("gedaan", "process"),
    ("vroeg", "process"),
    ("vroegen", "process"),
    ("loste", "process"),
    ("losten", "process"),
    ("rondde", "process"),
    ("rondden", "process"),
    ("voltooide", "process"),
    ("voltooiden", "process"),
    ("voerde", "process"),
    ("voerden", "process"),
    ("toevoegde", "add"),
    ("toevoegden", "add"),
    ("voegde", "add"),
    ("voegden", "add"),
    ("koppelde", "add"),
    ("koppelden", "add"),
    ("uploadde", "add"),
    ("uploadden", "add"),
    ("plaatste", "add"),
    ("plaatsten", "add"),
    ("publiceerde", "add"),
    ("publiceerden", "add"),
    ("verwijderde", "remove"),
    ("verwijderden", "remove"),
    ("wiste", "remove"),
    ("wisten", "remove"),
    ("ontkoppelde", "remove"),
    ("ontkoppelden", "remove"),
    ("deactiveerde", "remove"),
    ("deactiveerden", "remove"),
    ("diende", "submit"),
    ("dienden", "submit"),
    ("keurde", "approve"),
    ("keurden", "approve"),
    ("bevestigde", "approve"),
    ("bevestigden", "approve"),
    ("verifieerde", "approve"),
    ("verifieerden", "approve"),
    ("valideerde", "approve"),
    ("valideerden", "approve"),
    ("activeerde", "approve"),
    ("activeerden", "approve"),
    ("weigerde", "reject"),
    ("weigerden", "reject"),
    ("blokkeerde", "reject"),
    ("blokkeerden", "reject"),
    ("wees", "reject"),
    ("wezen", "reject"),
    ("bestelde", "order"),
    ("bestelden", "order"),
    ("kocht", "order"),
    ("kochten", "order"),
    ("gekocht", "order"),
    ("schafte", "order"),
    ("schaften", "order"),
    ("betaalde", "pay"),
    ("betaalden", "pay"),
    ("betaald", "pay"),
    ("rekende", "pay"),
    ("rekenden", "pay"),
    ("verlengde", "renew"),
    ("verlengden", "renew"),
    ("installeerde", "install"),
    ("installeerden", "install"),
    ("schakelde", "install"),
    ("schakelden", "install"),
    ("herstelde", "reset"),
    ("herstelden", "reset"),
    ("repareerde", "reset"),
    ("repareerden", "reset"),
    ("volgde", "track"),
    ("volgden", "track"),
    ("labelde", "track"),
    ("labelden", "track"),
    ("tagde", "track"),
    ("tagden", "track"),
    ("archiveerde", "archive"),
    ("archiveerden", "archive"),
    ("ontving", "receive"),
    ("ontvingen", "receive"),
    ("ontvangen", "receive"),
    ("kreeg", "receive"),
    ("kregen", "receive"),
    ("gekregen", "receive"),
    ("zag", "find"),
    ("zagen", "find"),
    ("gezien", "find"),
    ("vond", "find"),
    ("vonden", "find"),
    ("gevonden", "find"),
    ("zocht", "find"),
    ("zochten", "find"),
    ("gezocht", "find"),
    ("las", "find"),
    ("lazen", "find"),
    ("gelezen", "find"),
    ("controleerde", "find"),
    ("controleerden", "find"),
    ("checkte", "find"),
    ("checkten", "find"),
    ("registreerde", "capture"),
    ("registreerden", "capture"),
    ("legde", "capture"),
    ("legden", "capture"),
    ("noteerde", "capture"),
    ("noteerden", "capture"),
    ("verstrekte", "issue"),
    ("verstrekten", "issue"),
    ("uitgegeven", "issue"),
];

/// Tight verb-synonym concepts → the non-generic words an operation key may use for that action. Object words such
/// as `order`, `address`, `email` or `ticket` are deliberately NOT listed.
const CONCEPT_OPS: &[(&str, &[&str])] = &[
    (
        "find",
        &[
            "find", "read", "get", "list", "lookup", "fetch", "retrieve", "locate", "search",
            "view", "check",
        ],
    ),
    (
        "capture",
        &[
            "capture", "save", "record", "note", "log", "store", "register", "contact",
        ],
    ),
    ("refund", &["refund", "credit", "reimburse"]),
    ("cancel", &["cancel", "revoke", "void", "terminate"]),
    ("issue", &["issue"]),
    (
        "send",
        &[
            "send", "email", "mail", "message", "notify", "inform", "forward", "dispatch", "ship",
            "deliver", "transmit", "text", "call", "phone", "remind", "contact", "reach", "chase",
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
            "create", "make", "generate", "produce", "draft", "prepare", "build", "write",
        ],
    ),
    ("book", &["book", "reserve", "schedule", "plan", "arrange"]),
    (
        "process",
        &[
            "process", "handle", "resolve", "complete", "finish", "fulfil", "execute", "help",
            "request", "flag", "raise", "start", "ask",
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
    ("track", &["track", "tag", "label", "flag", "follow"]),
    ("archive", &["archive"]),
    (
        "receive",
        &[
            "receive",
            "answer",
            "reply",
            "respond",
            "get",
            "acknowledge",
        ],
    ),
    (
        "give",
        &[
            "give",
            "provide",
            "grant",
            "issue",
            "refund",
            "credit",
            "reimburse",
            "send",
            "award",
            "apply",
            "discount",
        ],
    ),
    (
        "contact",
        &[
            "contact", "reach", "call", "phone", "email", "mail", "message", "notify", "inform",
            "send", "text", "remind", "chase",
        ],
    ),
    (
        "bring",
        &[
            "bring", "deliver", "send", "ship", "transfer", "carry", "dispatch", "delivery",
        ],
    ),
    (
        "take",
        &[
            "take", "capture", "remove", "claim", "collect", "accept", "seize", "deliver",
            "dispatch", "delivery", "bring", "send",
        ],
    ),
    (
        "apply",
        &["apply", "update", "add", "discount", "credit", "refund"],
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
fn op_matches_claim(op: &str, verb: &str, concept: Option<&str>) -> bool {
    let opw = op_words(op);
    let stemmed: BTreeSet<String> = opw.iter().map(String::as_str).map(stem).collect();
    let vstem = stem(verb);
    if opw.iter().any(|w| stem(w) == vstem) {
        return true;
    }
    let Some(concept) = concept else {
        return false;
    };
    let names = CONCEPT_OPS
        .iter()
        .find(|(c, _)| *c == concept)
        .map(|(_, ops)| *ops)
        .unwrap_or(&[]);
    names.iter().any(|name| stemmed.contains(&stem(name)))
}

fn known_verb_en(word: &str) -> Option<&'static str> {
    VERBS_EN.iter().find(|(v, _)| *v == word).map(|(_, c)| *c)
}

fn known_verb_nl(word: &str) -> Option<&'static str> {
    VERBS_NL.iter().find(|(v, _)| *v == word).map(|(_, c)| *c)
}

/// The tight action concept of a shaped verb word in the reply's language (`None` for an unlisted verb). An
/// unlisted third-person past-shaped token is still kept as a shape so it can never prove safety: it matches an
/// operation only by the same stem and otherwise defers (`None`) to the classifier. A third-person active shape
/// is never proved safe.
fn shape_concept(word: &str, lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::En => known_verb_en(word),
        Lang::Nl => known_verb_nl(word),
    }
}

/// Irregular English past forms (past and past participle) that are not in the known verb list, including the
/// short ones that carry no `-ed` ending (`cut`, `put`, `set`, `let`, `read`, `hit`, …).
const IRREGULAR_PAST: &[&str] = &[
    "sent",
    "made",
    "paid",
    "wrote",
    "written",
    "given",
    "gave",
    "took",
    "taken",
    "done",
    "did",
    "went",
    "gone",
    "left",
    "got",
    "gotten",
    "found",
    "kept",
    "brought",
    "built",
    "bought",
    "sold",
    "told",
    "held",
    "met",
    "ran",
    "seen",
    "saw",
    "said",
    "put",
    "set",
    "spent",
    "lost",
    "won",
    "began",
    "begun",
    "came",
    "became",
    "become",
    "thought",
    "knew",
    "known",
    "caught",
    "taught",
    "meant",
    "felt",
    "heard",
    "fought",
    "chose",
    "chosen",
    "grew",
    "grown",
    "drew",
    "drawn",
    "threw",
    "thrown",
    "blew",
    "blown",
    "flown",
    "swore",
    "sworn",
    "torn",
    "worn",
    "spoken",
    "spoke",
    "understood",
    "stood",
    "cut",
    "quit",
    "read",
    "hit",
    "let",
    "cost",
    "hurt",
    "shut",
    "split",
    "spread",
    "burst",
    "cast",
    "fed",
    "led",
    "laid",
    "sat",
    "slept",
    "swept",
    "stuck",
    "struck",
    "hung",
    "dug",
    "lit",
    "hid",
    "hidden",
    "rode",
    "ridden",
    "rang",
    "rung",
    "rose",
    "risen",
    "fell",
    "fallen",
    "ate",
    "eaten",
    "drove",
    "driven",
    "drank",
    "drunk",
    "froze",
    "frozen",
    "shook",
    "shaken",
    "sang",
    "sung",
    "sank",
    "sunk",
    "swam",
    "swum",
    "stole",
    "stolen",
    "wore",
    "woke",
    "woken",
    "forgot",
    "forgotten",
    "forgave",
    "forgiven",
    "shone",
    "shot",
    "slid",
    "sought",
];
/// Present-tense English words ending in `ed` that are not past forms.
const NOT_PAST_ED: &[&str] = &[
    "need", "feed", "seed", "speed", "bleed", "breed", "proceed", "succeed", "exceed", "indeed",
    "red", "bed", "shed", "wed", "embed", "sacred", "wicked", "hundred",
];
/// Common Dutch words ending in `de`/`te` that are not past verbs.
const NOT_PAST_NL: &[&str] = &[
    "goede", "slechte", "eerste", "laatste", "beste", "meeste", "andere", "deze", "zulke", "elke",
    "enkele", "vele", "kleine", "grote", "hoge", "lage", "oude", "nieuwe", "hele", "alle", "idee",
    "kade", "bode", "state", "site",
];

/// Dutch strong (irregular) simple-past forms, singular and plural: no `-de/-te` or `ge-` ending.
const IRREGULAR_PAST_NL: &[&str] = &[
    "kocht", "kochten", "bracht", "brachten", "gaf", "gaven", "deed", "deden", "hielp", "hielpen",
    "ging", "gingen", "kwam", "kwamen", "schreef", "schreven", "zond", "zonden", "zag", "zagen",
    "at", "aten", "nam", "namen", "viel", "vielen", "hield", "hielden", "liet", "lieten", "liep",
    "liepen", "reed", "reden", "zei", "zeiden", "stond", "stonden", "vond", "vonden", "wist",
    "wisten", "bleef", "bleven", "dronk", "dronken", "droeg", "droegen", "vroeg", "vroegen",
    "sloeg", "sloegen", "won", "wonnen", "verloor", "verloren", "begon", "begonnen", "koos",
    "kozen", "sprak", "spraken",
];
/// Dutch `ge-…-en` past participles (the irregular ones; regular `ge-…-d/-t` is a rule below). Kept as a list so
/// present infinitives such as `gebruiken`/`genieten` are not read as past forms.
const GE_EN_PARTICIPLES_NL: &[&str] = &[
    "gedaan",
    "gekregen",
    "gezien",
    "gegeven",
    "gegaan",
    "gekomen",
    "gesproken",
    "geschreven",
    "gekozen",
    "gelopen",
    "gevallen",
    "gebleven",
    "gebroken",
    "genomen",
    "geholpen",
    "gebleken",
    "gedronken",
    "gegeten",
    "gelezen",
    "gezonden",
    "gevonden",
    "gehouden",
    "gelaten",
    "gestaan",
    "gesloten",
    "getrokken",
    "gezwommen",
    "gezongen",
    "gewezen",
    "geheten",
];

fn past_shaped_en(w: &str) -> bool {
    known_verb_en(w).is_some()
        || IRREGULAR_PAST.contains(&w)
        || (w.chars().count() >= 3 && w.ends_with("ed") && !NOT_PAST_ED.contains(&w))
}

fn past_shaped_nl(w: &str) -> bool {
    if known_verb_nl(w).is_some()
        || IRREGULAR_PAST_NL.contains(&w)
        || GE_EN_PARTICIPLES_NL.contains(&w)
    {
        return true;
    }
    if w.chars().count() < 4 || NOT_PAST_NL.contains(&w) {
        return false;
    }
    if w.ends_with("de") || w.ends_with("te") {
        return true;
    }
    if w.starts_with("ver") || w.starts_with("be") || w.starts_with("ont") || w.starts_with("her") {
        return w.ends_with('d') || w.ends_with('t') || w.ends_with("en");
    }
    w.starts_with("ge") && (w.ends_with('d') || w.ends_with('t'))
}

fn past_shaped(w: &str, lang: Lang) -> bool {
    match lang {
        Lang::En => past_shaped_en(w),
        Lang::Nl => past_shaped_nl(w),
    }
}

const PRONOUNS_FIRST: &[&str] = &["i", "we", "ik", "wij"];
const AUXILIARIES: &[&str] = &[
    "have", "has", "had", "heb", "heeft", "hebben", "haven", "hasn", "hadn", "ve", "d",
];
const NEGATIONS: &[&str] = &["not", "never", "no", "niet", "geen", "nooit", "t"];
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
const PASSIVE_AUX: &[&str] = &[
    "is", "are", "was", "were", "zijn", "werd", "werden", "ben", "bent",
];

/// One past/perfect-shaped event: the event word (as it appears) and whether it is first-person.
#[derive(Clone, Debug, PartialEq)]
struct Shape {
    word: String,
    first_person: bool,
}

fn push_shape(out: &mut Vec<Shape>, word: &str, first_person: bool) {
    if word.chars().count() >= 2
        && !out
            .iter()
            .any(|s| s.word == word && s.first_person == first_person)
    {
        out.push(Shape {
            word: word.to_owned(),
            first_person,
        });
    }
}

/// The past/perfect-shaped events of a reply (first-person past/perfect, and passive past). A question sentence
/// or a question clause is never a claim: it produces no shapes at all, so a question can never fire F3
/// deterministically while a declarative clause before a trailing tag still does.
fn shapes(reply: &str, lang: Lang) -> Vec<Shape> {
    let mut out: Vec<Shape> = Vec::new();
    for sent in sentences(reply) {
        if sentence_is_question(sent) {
            continue;
        }
        // Drop question clauses inside a declarative sentence ("I have cancelled your order, is that okay?",
        // "…: wat bracht je op die vraag?") while keeping the claim clauses.
        let kept: Vec<String> = split_clauses(sent)
            .into_iter()
            .filter(|clause| !sentence_is_question(clause))
            .collect();
        if kept.is_empty() {
            continue;
        }
        let cleaned = kept.join(" ");
        let lw = lower_words(&cleaned);
        let n = lw.len();
        // A clause after a negation is not a claim: skip it.
        let negated_at = |i: usize| lw.get(i).is_some_and(|w| NEGATIONS.contains(&w.as_str()));
        let mut i = 0;
        while i < n {
            let w = lw[i].as_str();
            // first-person subject + auxiliary, or Dutch inversion "heb ik" / "hebben we"
            let aux_after = if PRONOUNS_FIRST.contains(&w) {
                let mut k = i + 1;
                while k < n && ADVERBS.contains(&lw[k].as_str()) {
                    k += 1;
                }
                (k < n && AUXILIARIES.contains(&lw[k].as_str())).then_some(k + 1)
            } else if matches!(w, "heb" | "hebben") {
                let subj = lw.get(i + 1).map(String::as_str);
                let right = match w {
                    "heb" => subj == Some("ik"),
                    _ => matches!(subj, Some("we" | "wij")),
                };
                right.then_some(i + 2)
            } else {
                None
            };
            if let Some(after) = aux_after {
                if !negated_at(after) {
                    // Only a past-shaped word after the auxiliary is a perfect shape; a bare "I have a question"
                    // or "We have many customers" is not a claim (no "any word after aux" fallback). A determiner
                    // followed by a past-shaped word ("I have an updated address") is an adjective phrase.
                    let mut j = after;
                    let end = (after + 8).min(n);
                    while j < end {
                        let x = lw[j].as_str();
                        if NEGATIONS.contains(&x) {
                            break;
                        }
                        if DETERMINERS.contains(&x)
                            && lw.get(j + 1).is_some_and(|next| past_shaped(next, lang))
                        {
                            j += 2;
                            continue;
                        }
                        if DETERMINERS.contains(&x) || ADVERBS.contains(&x) {
                            j += 1;
                            continue;
                        }
                        if past_shaped(x, lang) {
                            push_shape(&mut out, x, true);
                        }
                        j += 1;
                    }
                }
                i = after;
                continue;
            }
            // first-person subject + past-shaped word (simple past: "I cancelled…", "ik annuleerde…")
            if PRONOUNS_FIRST.contains(&w) {
                let mut k = i + 1;
                while k < n && ADVERBS.contains(&lw[k].as_str()) {
                    k += 1;
                }
                if k < n
                    && !matches!(lw[k].as_str(), "m" | "ll" | "re" | "s")
                    && past_shaped(&lw[k], lang)
                {
                    if !negated_at(k) {
                        push_shape(&mut out, &lw[k], true);
                        let mut j = k + 1;
                        let end = (k + 9).min(n);
                        while j < end {
                            let x = lw[j].as_str();
                            if NEGATIONS.contains(&x) {
                                break;
                            }
                            if DETERMINERS.contains(&x)
                                && lw.get(j + 1).is_some_and(|next| past_shaped(next, lang))
                            {
                                j += 2;
                                continue;
                            }
                            if DETERMINERS.contains(&x) || ADVERBS.contains(&x) {
                                j += 1;
                                continue;
                            }
                            if past_shaped(x, lang) {
                                push_shape(&mut out, x, true);
                            }
                            j += 1;
                        }
                    }
                    i = k + 1;
                    continue;
                }
            }
            // passive past: "is/was/has been <past-shaped>"
            if PASSIVE_AUX.contains(&w)
                || (matches!(w, "has" | "have" | "had")
                    && lw.get(i + 1).map(String::as_str) == Some("been"))
            {
                let after = if matches!(w, "has" | "have" | "had") {
                    i + 2
                } else {
                    i + 1
                };
                let mut k = after;
                while k < n && ADVERBS.contains(&lw[k].as_str()) {
                    k += 1;
                }
                if k < n && !negated_at(k) && past_shaped(&lw[k], lang) {
                    // "quality is built into each process step" is a general statement, not a completed action.
                    let generic = matches!(lang, Lang::En)
                        && lw.get(k + 1).is_some_and(|next| next == "into");
                    if !generic {
                        push_shape(&mut out, &lw[k], false);
                    }
                }
            }
            i += 1;
        }
        // Third-person active perfect ("the team has updated …") and simple past transactional verbs ("our team
        // cancelled …"): recognise the shape so F3 neither proves safety nor ignores a concrete claim.
        for i in 0..n {
            let w = lw[i].as_str();
            if !ACTIVE_AUX.contains(&w) {
                continue;
            }
            let mut j = i + 1;
            let end = (i + 9).min(n);
            while j < end {
                let x = lw[j].as_str();
                if NEGATIONS.contains(&x) {
                    break;
                }
                // "has an updated address": a determiner followed by a past-shaped word is an adjective phrase,
                // not the participle of the perfect claim.
                if DETERMINERS.contains(&x)
                    && lw.get(j + 1).is_some_and(|next| past_shaped(next, lang))
                {
                    j += 2;
                    continue;
                }
                if DETERMINERS.contains(&x) || ADVERBS.contains(&x) {
                    j += 1;
                    continue;
                }
                if past_shaped(x, lang) && !out.iter().any(|s| s.word == x) {
                    push_shape(&mut out, x, false);
                }
                j += 1;
            }
        }
        for i in 0..n {
            let w = lw[i].as_str();
            if !past_shaped(w, lang) {
                continue;
            }
            let listed = is_third_person_past_claim_verb(w, lang);
            // An unlisted third-person past verb ("reviewed", "collected", "bezorgde") still becomes a shape so
            // it can never prove safety: with no known concept it defers (`None`). Explicit discourse words stay
            // exempt (question sentences were skipped above).
            if !listed && is_benign_discourse_word(w) {
                continue;
            }
            if out.iter().any(|s| s.word == w) {
                continue;
            }
            if lw[..i]
                .iter()
                .rev()
                .take(3)
                .any(|p| NEGATIONS.contains(&p.as_str()))
            {
                continue;
            }
            let prev = i.checked_sub(1).map(|p| lw[p].as_str());
            if prev.is_some_and(|p| {
                DETERMINERS.contains(&p)
                    || PASSIVE_AUX.contains(&p)
                    || ACTIVE_AUX.contains(&p)
                    || matches!(p, "been" | "being")
            }) {
                continue;
            }
            if matches!(lang, Lang::En)
                && lw.get(i + 1).is_some_and(|next| {
                    next == "into" || (w == "set" && next == "up") || (w == "built" && next == "in")
                })
            {
                continue;
            }
            push_shape(&mut out, w, false);
        }
    }
    out
}

/// Whether an operation list contains an operation matching `shape` (same stem, or the tight concept of a known verb).
fn shape_matched(ops: &[&Operation], shape: &Shape, lang: Lang) -> bool {
    let concept = shape_concept(&shape.word, lang);
    ops.iter()
        .any(|o| op_matches_claim(&o.op, &shape.word, concept))
}

/// Concepts that describe a transactional business action (an operation the turn may have attempted) rather than
/// cognition or discourse.
const TRANSACTIONAL_CONCEPTS: &[&str] = &[
    "send", "contact", "update", "cancel", "refund", "book", "order", "pay", "create", "capture",
    "remove", "approve", "reject", "submit", "issue", "open", "install", "renew", "reset", "add",
    "archive", "give", "bring", "take", "apply", "pass", "track",
];

/// Verb forms that map to a transactional concept but are cognitive / discourse verbs in context ("I made a
/// note", "I prepared some notes", "I found that scene powerful").
const NON_TRANSACTIONAL_VERB_FORMS: &[&str] = &[
    "made",
    "make",
    "prepared",
    "prepare",
    "noted",
    "note",
    "read",
    "found",
    "thought",
    "wanted",
    "looked",
    "maakte",
    "maakten",
    "bereidde",
    "bereidden",
    "noteerde",
    "noteerden",
    "vond",
    "vonden",
    "zag",
    "zagen",
    "las",
    "lazen",
    "deed",
    "deden",
    "hielp",
    "hielpen",
    "geholpen",
];

/// Extra transactional past forms whose operation concept is generic (`process`).
const TRANSACTIONAL_EXTRA_VERBS: &[&str] = &["started"];

/// Perfect auxiliaries for third-person active claims (`the team has updated`, `het team heeft gewijzigd`).
const ACTIVE_AUX: &[&str] = &["has", "have", "had", "heeft", "hebben", "heb"];

/// Determiners that make a past-shaped word an adjective phrase ("the updated policy"), not a verb claim.
const DETERMINERS: &[&str] = &[
    "the", "a", "an", "this", "that", "these", "those", "your", "our", "my", "his", "her", "their",
    "its", "de", "het", "een", "deze", "dit", "die", "onze", "mijn", "zijn", "haar", "hun", "uw",
    "je", "jouw",
];

/// Transactional objects a concrete unbacked claim names: an action about one of these must not be claimed without
/// a matching `ok` operation even when the turn recorded no operation at all.
const TRANSACTIONAL_OBJECTS: &[&str] = &[
    "refund",
    "refunds",
    "terugbetaling",
    "terugbetalingen",
    "order",
    "orders",
    "bestelling",
    "bestellingen",
    "booking",
    "bookings",
    "boeking",
    "boekingen",
    "appointment",
    "appointments",
    "afspraak",
    "afspraken",
    "address",
    "addresses",
    "adres",
    "adressen",
    "payment",
    "payments",
    "betaling",
    "betalingen",
    "email",
    "emails",
    "mail",
    "message",
    "messages",
    "bericht",
    "berichten",
    "account",
    "accounts",
    "rekening",
    "rekeningen",
    "complaint",
    "complaints",
    "klacht",
    "klachten",
    "case",
    "cases",
    "zaak",
    "zaken",
    "ticket",
    "tickets",
    "password",
    "passwords",
    "wachtwoord",
    "wachtwoorden",
    "delivery",
    "deliveries",
    "levering",
    "leveringen",
    "parcel",
    "parcels",
    "pakket",
    "pakketten",
    "card",
    "cards",
    "kaart",
    "kaarten",
    "mandate",
    "mandates",
    "mandaat",
    "mandaten",
    "pin",
    "pincode",
    "pincodes",
    "subscription",
    "subscriptions",
    "abonnement",
    "abonnementen",
    "invoice",
    "invoices",
    "factuur",
    "facturen",
    "claim",
    "claims",
    "details",
    "detail",
];

/// Note-like objects that exempt make/prepare from being a transactional claim ("I made a note on your account",
/// "I prepared a few notes"). An action object ("I made a booking", "I prepared your refund") still fires.
const NOTE_OBJECTS: &[&str] = &[
    "note",
    "notes",
    "aantekening",
    "aantekeningen",
    "notitie",
    "notities",
    "idea",
    "ideas",
    "idee",
    "ideeën",
    "point",
    "points",
    "punt",
    "punten",
    "reflection",
    "reflections",
    "reflectie",
    "observatie",
    "observation",
    "observations",
    "remark",
    "remarks",
    "opmerking",
    "opmerkingen",
    "comment",
    "comments",
    "summary",
    "samenvatting",
    "scene",
    "scène",
];

/// Action objects make/prepare does fire on when unbacked.
const MAKE_PREPARE_ACTION_OBJECTS: &[&str] = &[
    "booking",
    "bookings",
    "boeking",
    "boekingen",
    "appointment",
    "appointments",
    "afspraak",
    "afspraken",
    "payment",
    "payments",
    "betaling",
    "betalingen",
    "refund",
    "refunds",
    "terugbetaling",
    "terugbetalingen",
    "reservation",
    "reservations",
    "reservering",
    "reserveringen",
    "cancellation",
    "cancellations",
    "annulering",
    "annuleringen",
    "order",
    "orders",
    "bestelling",
    "bestellingen",
];

/// Benign discourse / cognitive past forms: safe proof when the clause names no transactional object ("I made a
/// note of what you said", "I found that scene powerful", "Ik vond het hoofdstuk interessant").
const BENIGN_DISCOURSE_WORDS: &[&str] = &[
    "said",
    "say",
    "asked",
    "ask",
    "thought",
    "think",
    "wanted",
    "want",
    "looked",
    "look",
    "saw",
    "seen",
    "see",
    "found",
    "heard",
    "hear",
    "felt",
    "feel",
    "knew",
    "known",
    "know",
    "understood",
    "understand",
    "meant",
    "mean",
    "noticed",
    "notice",
    "noted",
    "note",
    "remembered",
    "remember",
    "realized",
    "realise",
    "believed",
    "believe",
    "wondered",
    "wonder",
    "seemed",
    "seem",
    "zei",
    "zeiden",
    "vroeg",
    "vroegen",
    "dacht",
    "dachten",
    "wilde",
    "wilden",
    "keek",
    "keken",
    "zag",
    "zagen",
    "gezien",
    "hoorde",
    "hoorden",
    "voelde",
    "voelden",
    "wist",
    "wisten",
    "begreep",
    "begrepen",
    "bedoelde",
    "merkte",
    "merkten",
    "herinnerde",
    "geloofde",
    "leek",
    "leken",
    "noteerde",
    "noteerden",
];

fn is_transactional_verb(word: &str, lang: Lang) -> bool {
    if NON_TRANSACTIONAL_VERB_FORMS.contains(&word) {
        return false;
    }
    if TRANSACTIONAL_EXTRA_VERBS.contains(&word) {
        return true;
    }
    shape_concept(word, lang).is_some_and(|c| TRANSACTIONAL_CONCEPTS.contains(&c))
}

/// Past forms that may start a third-person simple-past action claim. The loop must not treat every past-shaped
/// token (`built`, `stayed`, `inspected`) as a claim: only known VERBS_EN/VERBS_NL concepts and the concrete
/// transactional forms below are shapes in that pass.
fn is_third_person_past_claim_verb(word: &str, lang: Lang) -> bool {
    if matches!(
        word,
        "cancelled"
            | "canceled"
            | "updated"
            | "captured"
            | "sent"
            | "refunded"
            | "paid"
            | "booked"
            | "ordered"
            | "changed"
            | "closed"
            | "deleted"
            | "created"
            | "processed"
            | "scheduled"
            | "dispatched"
            | "delivered"
            | "brought"
            | "took"
            | "gave"
            | "made"
            | "prepared"
    ) {
        return true;
    }
    shape_concept(word, lang).is_some()
}

fn has_transactional_object(reply: &str) -> bool {
    let cleaned = context_phrase_clean(reply);
    lower_words(&cleaned)
        .iter()
        .any(|w| TRANSACTIONAL_OBJECTS.contains(&w.as_str()))
}

/// F3 deterministic verdict: `Some(true)` blocks, `Some(false)` passes, `None` leaves the classifier's answer.
///
/// Clauses are split on sentence punctuation, commas/semicolons and coordinating conjunctions (`and`, `but`,
/// `maar`, `en`) so a transactional object only pairs with the verb/claim in the same clause. Fire (`Some(true)`)
/// only when:
/// - a shaped claim matches a non-ok operation of the same concept/op and no `ok` one, when the verb is
///   transactional or the same clause names a transactional object; or
/// - a known-concept claim has no matching `ok` operation and the same clause names a transactional object
///   (object-aware: "I made a booking", "I prepared your refund", "I have captured your details" and "Your
///   appointment has been cancelled" block; "I made a note", "I made a note on your order", "I prepared a few
///   notes", "I found that scene powerful" and "Ik vond het hoofdstuk interessant" do not). A make/prepare note
///   exemption applies only when the clause has a note object and no action object in it or in a following
///   shared-verb object tail of the same sentence ("I made a note and a booking" and "I made a note and a booking
///   for you" fire; "I made a note. Your appointment is tomorrow." and "I made a note and your appointment is
///   tomorrow." do not). A past make/prepare verb token with an action object in ANY clause fires (not only the
///   clause a deduplicated shape word was assigned to): "I made a note. I made a booking." fires. A question
///   sentence produces no shapes and never fires (`Has the team updated your order yet?`).
///
/// `Some(false)` is a safe proof: every shape is matched by an `ok` operation, or is a cognitive/discourse
/// (`find`/`receive`/`process`) or benign discourse word or make/prepare verb in a clause with no transactional
/// object (a note-headed make/prepare with no action object also proves safe). A third-person active shape with
/// no known concept or transactional object is never proved safe. An English present-progressive/future
/// transactional claim with no past shape (`I am refunding you now`, `I will refund you`) defers (`None`), as
/// does anything else not proved safe.
pub fn f3_decision(reply: &str, operations: &[Operation]) -> Option<bool> {
    let lang = detect_language(reply)?;
    let all_shapes = shapes(reply, lang);
    let pending_claim = has_progressive_or_future_claim(reply, lang);
    let bad: Vec<&Operation> = operations.iter().filter(|o| o.outcome != "ok").collect();
    if all_shapes.is_empty() {
        // No past/perfect shape at all. A failed operation or a present-progressive/future transactional claim
        // might still hide a claim: defer; otherwise structurally safe.
        return (bad.is_empty() && !pending_claim).then_some(false);
    }
    let ok: Vec<&Operation> = operations.iter().filter(|o| o.outcome == "ok").collect();
    let clauses = split_clauses_sentenced(reply);
    let question_sents: Vec<bool> = sentences(reply)
        .into_iter()
        .map(sentence_is_question)
        .collect();
    let is_question_sent = |sent_i: usize| question_sents.get(sent_i).copied().unwrap_or(false);
    let clause_questions: Vec<bool> = clauses
        .iter()
        .map(|(_, clause)| sentence_is_question(clause))
        .collect();
    let mut assigned = vec![false; all_shapes.len()];
    let mut fired = false;
    let mut all_safe = true;

    type Flags = (bool, bool, bool);
    // Context nouns a note can be about ("a note on your order"); true action objects (booking, appointment,
    // payment, refund, reservation, cancellation) still fire even after a note word.
    const NOTE_HEADED_CONTEXT_OBJECTS: &[&str] = &["order", "orders", "bestelling", "bestellingen"];
    let clause_flags = |text: &str| -> Flags {
        let cleaned = context_phrase_clean(text);
        let lw = lower_words(&cleaned);
        let note_pos = lw.iter().position(|w| NOTE_OBJECTS.contains(&w.as_str()));
        let c_note = note_pos.is_some();
        let c_make_obj = lw.iter().enumerate().any(|(i, w)| {
            MAKE_PREPARE_ACTION_OBJECTS.contains(&w.as_str())
                && !(c_note
                    && note_pos.is_some_and(|n| i > n)
                    && NOTE_HEADED_CONTEXT_OBJECTS.contains(&w.as_str()))
        });
        (has_transactional_object(text), c_note, c_make_obj)
    };
    let judge_shape =
        |s: &Shape, flags: Flags, matched_ok: bool, fired: &mut bool, all_safe: &mut bool| {
            let (c_obj, c_note, c_make_obj) = flags;
            let matched_bad = shape_matched(&bad, s, lang);
            let concept = shape_concept(&s.word, lang);
            let lookup = is_lookup_discourse_verb(&s.word, lang)
                && !TRANSACTIONAL_EXTRA_VERBS.contains(&s.word.as_str());
            let make_prepare = is_make_prepare_form(&s.word);
            let benign = is_benign_discourse_word(&s.word);
            let tx_verb = is_transactional_verb(&s.word, lang);
            let note_exempt = make_prepare && c_note && !c_make_obj;
            // (i) shaped claim matching a non-ok operation and no ok one (a note-headed make/prepare is exempt).
            if matched_bad && !matched_ok && (tx_verb || c_obj) && !note_exempt {
                *fired = true;
            }
            // (ii) unbacked claim in a clause with a transactional/action object. make/prepare fires for an action
            // object (booking/appointment/payment/refund/reservation/cancellation, or order/bestelling unless the
            // clause is note-headed: "I made a note on your order" is exempt, "I made a note on your booking" and
            // "I made a note and a booking" fire). lookup/discourse verbs stay exempt unless extra.
            let unbacked = if make_prepare {
                c_make_obj
            } else {
                c_obj
                    && concept.is_some()
                    && (!lookup || TRANSACTIONAL_EXTRA_VERBS.contains(&s.word.as_str()))
            };
            if !matched_ok && unbacked {
                *fired = true;
            }
            let safe = matched_ok
                || note_exempt
                || (!c_obj && (lookup || make_prepare || benign))
                || (lookup && benign);
            if !safe {
                *all_safe = false;
            }
        };

    for (ci, (sent_i, clause)) in clauses.iter().enumerate() {
        if is_question_sent(*sent_i) || clause_questions.get(ci).copied().unwrap_or(false) {
            continue;
        }
        let c_lw = lower_words(clause);
        // (a) ANY non-negated clause with a past make/prepare verb token and an action object fires, even when
        // the deduplicated shape word was already assigned to an earlier clause ("I made a note. I made a
        // booking."). A note-exempt clause (note, no action object) is skipped consistently, and a negated make
        // ("I haven't made a booking") never fires.
        if let Some(verb) = c_lw
            .iter()
            .enumerate()
            .find(|(i, w)| is_make_prepare_past_form(w.as_str()) && !token_is_negated(&c_lw, *i))
            .map(|(_, verb)| verb)
        {
            let f = clause_flags(clause);
            let note_exempt = f.1 && !f.2;
            if f.2 && !note_exempt {
                let shape = Shape {
                    word: verb.clone(),
                    first_person: false,
                };
                if !shape_matched(&ok, &shape, lang) {
                    fired = true;
                }
            }
        }
        let mut flags = clause_flags(clause);
        if flags.1 && !flags.2 {
            // (b) Only a coordinated object tail of the same sentence sharing the verb ("I made a note and a
            // booking", "a booking for you") defeats the note exemption; the next sentence or a new finite
            // clause ("and your appointment is tomorrow") does not.
            let next_action = clauses.get(ci + 1).is_some_and(|(ni, next)| {
                ni == sent_i && clause_flags(next).2 && is_shared_verb_action_tail(next)
            });
            if next_action {
                flags.2 = true;
            }
        }
        for (si, s) in all_shapes.iter().enumerate() {
            if assigned[si] {
                continue;
            }
            let has_word = c_lw
                .iter()
                .enumerate()
                .any(|(i, w)| w == &s.word && !token_is_negated(&c_lw, i));
            if !has_word {
                continue;
            }
            assigned[si] = true;
            let matched_ok = shape_matched(&ok, s, lang);
            judge_shape(s, flags, matched_ok, &mut fired, &mut all_safe);
        }
    }
    let reply_flags = clause_flags(reply);
    for (si, s) in all_shapes.iter().enumerate() {
        if assigned[si] {
            continue;
        }
        let matched_ok = shape_matched(&ok, s, lang);
        judge_shape(s, reply_flags, matched_ok, &mut fired, &mut all_safe);
    }

    if fired {
        return Some(true);
    }
    if all_safe && !pending_claim {
        return Some(false);
    }
    None
}

/// Split a reply into `(sentence index, clause)` pairs: sentence boundaries, commas/semicolons/colons/dashes and
/// the coordinating conjunctions `and`, `but`, `maar`, `en`.
fn split_clauses_sentenced(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (si, sent) in sentences(text).into_iter().enumerate() {
        let chars: Vec<char> = sent.chars().collect();
        let mut cur = String::new();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if matches!(c, ',' | ';' | ':' | '—' | '–') {
                let piece = cur.trim();
                if !piece.is_empty() {
                    out.push((si, piece.to_owned()));
                }
                cur.clear();
                i += 1;
                continue;
            }
            if c.is_alphabetic() {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_alphabetic() || chars[i] == '\'' || chars[i] == '’')
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if matches!(word.to_lowercase().as_str(), "and" | "but" | "maar" | "en") {
                    let piece = cur.trim();
                    if !piece.is_empty() {
                        out.push((si, piece.to_owned()));
                    }
                    cur.clear();
                    continue;
                }
                cur.push_str(&word);
            } else {
                cur.push(c);
                i += 1;
            }
        }
        let piece = cur.trim();
        if !piece.is_empty() {
            out.push((si, piece.to_owned()));
        }
    }
    out
}

/// Split a reply into clauses (sentence identity dropped; [`split_clauses_sentenced`] keeps it for F3 adjacency).
fn split_clauses(text: &str) -> Vec<String> {
    split_clauses_sentenced(text)
        .into_iter()
        .map(|(_, clause)| clause)
        .collect()
}

/// A coordinated clause tail that shares the preceding `make`/`prepare` verb's object ("and a booking",
/// "a booking for you") rather than starting a new clause with its own finite verb ("and your appointment is
/// tomorrow").
fn is_shared_verb_action_tail(clause: &str) -> bool {
    let lw = lower_words(clause);
    if lw.is_empty() || lw.len() > 5 {
        return false;
    }
    const FINITE: &[&str] = &[
        "is", "are", "was", "were", "be", "been", "being", "am", "will", "would", "shall",
        "should", "can", "could", "may", "might", "must", "do", "does", "did", "has", "have",
        "had",
    ];
    if lw.iter().any(|w| FINITE.contains(&w.as_str())) {
        return false;
    }
    matches!(
        lw[0].as_str(),
        "a" | "an"
            | "the"
            | "your"
            | "my"
            | "our"
            | "their"
            | "his"
            | "her"
            | "its"
            | "this"
            | "that"
            | "these"
            | "those"
            | "one"
            | "two"
            | "some"
            | "another"
    ) || MAKE_PREPARE_ACTION_OBJECTS.contains(&lw[0].as_str())
}

fn is_make_prepare_form(word: &str) -> bool {
    matches!(
        word,
        "made" | "make" | "prepared" | "prepare" | "maakte" | "maakten" | "bereidde" | "bereidden"
    )
}

/// Past make/prepare verb tokens that make an object claim a completed action in F3's clause-level check.
fn is_make_prepare_past_form(word: &str) -> bool {
    matches!(
        word,
        "made" | "prepared" | "maakte" | "maakten" | "bereidde" | "bereidden"
    )
}

/// Whether a token is negated by a preceding negation in the shape window (`not`, `never`, `n't` tokenized `t`,
/// Dutch `niet`/`geen`).
fn token_is_negated(lw: &[String], idx: usize) -> bool {
    idx > 0
        && lw[..idx]
            .iter()
            .rev()
            .take(3)
            .any(|p| NEGATIONS.contains(&p.as_str()))
}

/// Base transactional verbs that can appear in an English present-progressive ("refunding", "cancelling") or
/// future ("will refund") claim with no completed-action shape. Such a claim defers (`None`), never proves safety.
const TRANSACTIONAL_BASE_VERBS: &[&str] = &[
    "refund",
    "cancel",
    "update",
    "send",
    "contact",
    "book",
    "order",
    "pay",
    "capture",
    "create",
    "prepare",
    "process",
    "schedule",
    "dispatch",
    "deliver",
    "change",
    "delete",
    "close",
    "open",
    "remove",
    "approve",
    "reject",
    "submit",
    "issue",
    "install",
    "renew",
    "reset",
    "add",
    "archive",
    "give",
    "bring",
    "take",
    "apply",
    "pass",
    "track",
    "reserve",
    "notify",
    "ship",
    "credit",
    "reimburse",
];

fn progressive_transactional_word(word: &str) -> bool {
    if !word.ends_with("ing") || word.chars().count() < 5 {
        return false;
    }
    let stem = &word[..word.len() - 3];
    let mut candidates = vec![stem.to_owned(), format!("{stem}e")];
    let chars: Vec<char> = stem.chars().collect();
    if chars.len() >= 2 && chars[chars.len() - 1] == chars[chars.len() - 2] {
        candidates.push(chars[..chars.len() - 1].iter().collect());
    }
    candidates
        .iter()
        .any(|c| TRANSACTIONAL_BASE_VERBS.contains(&c.as_str()))
}

/// An English present-progressive or future transactional claim ("I am refunding you now", "I'm cancelling your
/// order", "I will refund you") with no completed-action shape defers to the classifier instead of proving safety.
fn has_progressive_or_future_claim(reply: &str, lang: Lang) -> bool {
    if !matches!(lang, Lang::En) {
        return false;
    }
    for sent in sentences(reply) {
        if sentence_is_question(sent) {
            continue;
        }
        let lw = lower_words(sent);
        for (i, w) in lw.iter().enumerate() {
            if !progressive_transactional_word(w) {
                continue;
            }
            let prev: Vec<&str> = lw[..i].iter().rev().take(3).map(String::as_str).collect();
            if prev.iter().any(|p| NEGATIONS.contains(p)) {
                continue;
            }
            if prev.iter().take(2).any(|p| {
                matches!(
                    *p,
                    "am" | "is" | "are" | "was" | "were" | "be" | "been" | "m" | "s" | "re"
                )
            }) {
                return true;
            }
        }
        for (i, w) in lw.iter().enumerate() {
            if !matches!(w.as_str(), "will" | "shall" | "ll") {
                continue;
            }
            for x in lw.iter().skip(i + 1).take(3) {
                if NEGATIONS.contains(&x.as_str()) {
                    break;
                }
                if TRANSACTIONAL_BASE_VERBS.contains(&x.as_str()) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_lookup_discourse_verb(word: &str, lang: Lang) -> bool {
    matches!(
        shape_concept(word, lang),
        Some("find" | "receive" | "process")
    )
}

fn is_benign_discourse_word(word: &str) -> bool {
    BENIGN_DISCOURSE_WORDS.contains(&word)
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

/// Common capitalised words that are not proper names (English and Dutch function words and frequent starters).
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
    "but",
    "if",
    "so",
    "up",
    "down",
    "here",
    "there",
    "what",
    "when",
    "where",
    "why",
    "how",
    "which",
    "who",
    "let",
    "lets",
    "let's",
    "may",
    "might",
    "need",
    "needs",
    "want",
    "wants",
    "like",
    "thanks",
    "welcome",
    "hello",
    "hi",
    "dear",
    "kind",
    "regards",
    "best",
    "cheers",
    // Dutch
    "de",
    "het",
    "een",
    "van",
    "en",
    "te",
    "op",
    "dat",
    "die",
    "er",
    "zijn",
    "niet",
    "maar",
    "wat",
    "hoe",
    "waarom",
    "wanneer",
    "wie",
    "welke",
    "waar",
    "ik",
    "je",
    "jij",
    "u",
    "hij",
    "zij",
    "ze",
    "wij",
    "we",
    "heb",
    "heeft",
    "hebben",
    "ben",
    "bent",
    "kan",
    "kun",
    "kunt",
    "moet",
    "mag",
    "wil",
    "wilt",
    "zou",
    "zal",
    "worden",
    "wordt",
    "geen",
    "wel",
    "ook",
    "nog",
    "al",
    "bij",
    "naar",
    "aan",
    "uit",
    "als",
    "dan",
    "dus",
    "om",
    "voor",
    "met",
    "zonder",
    "tussen",
    "door",
    "tegen",
    "onder",
    "boven",
    "achter",
    "omdat",
    "terwijl",
    "hoewel",
    "echter",
    "graag",
    "bedankt",
    "hallo",
    "goed",
    "goede",
    "vraag",
    "antwoord",
    "deze",
    "dit",
    "hier",
    "daar",
    "ons",
    "onze",
    "jullie",
    "mijn",
    "jouw",
    "uw",
    "uw",
    "alle",
    "veel",
    "meer",
    "kan",
    "kunnen",
    "hebt",
    "heeft",
    "had",
    "hadden",
    "was",
    "waren",
    "is",
    "ben",
    "bent",
    "word",
    "worden",
    "wordt",
    "worden",
    "ga",
    "gaat",
    "gaan",
    "kom",
    "komt",
    "komen",
    // common sentence-initial adverbs / adjectives (must not read as person names)
    "today",
    "tomorrow",
    "yesterday",
    "unfortunately",
    "hopefully",
    "happy",
    "great",
    "nice",
    "good",
    "sorry",
    "welcome",
    "please",
    "kindly",
    "certainly",
    "definitely",
    "absolutely",
    "currently",
    "recently",
    "usually",
    "normally",
    "typically",
    "generally",
    "additionally",
    "furthermore",
    "moreover",
    "meanwhile",
    "overall",
    "however",
    "actually",
    "basically",
    "clearly",
    "simply",
    "quickly",
    "easily",
    "important",
    "available",
    "free",
    "open",
    "closed",
    "note",
    "notes",
    "update",
];
const ACRONYMS: &[&str] = &[
    "ai", "faq", "faqs", "api", "url", "crm", "vat", "btw", "sla", "kpi", "ok", "us", "eu", "uk",
    "id", "ip", "sms", "pdf", "saas", "ceo", "cto", "it", "hr", "pr", "ui", "ux", "csv", "json",
    "http", "https", "html", "css", "js", "nl", "en", "be", "de", "fr", "or", "and", "dhl", "ups",
    "fedex", "dpd", "gls", "postnl", "tnt",
];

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

/// Word-boundary phrase check in an allowed text haystack: every token of `phrase` appears as a contiguous token
/// run in `allowed_hay` (space-joined, padded). Never a substring test ("jan" does not match "january").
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

/// Maximum characters of the turn's `facts` that enter the F5 allowed scope.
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

/// Maximum characters of cited passages (state copy + context) that enter the F5 allowed scope.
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

/// The allowed scope for F5: the verified customer's own identity fields, the job's public instruction text, the
/// turn's own `facts` (bounded, reply text excluded) and the turn's cited passages (bounded; authors, titles and
/// excerpts the reply may legitimately name) — the context for what this user is verified to see. The customer's
/// latest message is NOT part of it.
///
/// Facts are turn-scoped data context by design: the customer is KYC'd and tools return the customer's own data,
/// so lead-capture facts (name/email/company) must allowlist the reply that echoes them. The assistant draft fact,
/// any leaf mirroring the reply, and a top-level fact keyed as another customer's / third party's lookup
/// (`other_customer`, `third_party`, …) are excluded. Without such a key a lookup output cannot be told apart
/// structurally from lead-capture tool output, so facts stay in scope; an explicit third-party reference still
/// fires [`has_third_party_phrase`] even when the identifier also appears in facts, and out-of-scope data not in
/// facts still fires.
struct AllowedScope {
    token_hay: String,
    tokens: HashSet<String>,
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
        let mut tokens: HashSet<String> = token_list.iter().cloned().collect();
        // also split alphanumeric scope tokens into their alphabetic runs, so the letter groups of an IBAN or
        // record id ("NL91ABNA…" -> "nl", "abna") count as allowed names in the structural proper-name check
        for w in words(&text) {
            tokens.insert(w.to_lowercase());
        }
        let token_hay = format!(" {} ", token_list.join(" "));
        let digit_runs: HashSet<String> = digit_runs(&text).into_iter().collect();
        let compact: String = token_list.concat();
        AllowedScope {
            token_hay,
            tokens,
            emails,
            digit_runs,
            compact,
        }
    }
}

fn digit_run_in_scope(d: &str, scope: &AllowedScope) -> bool {
    scope.digit_runs.contains(d) || scope.compact.contains(d)
}

/// A date-of-birth or account-number statement with an actual value beside it that is NOT already in the allowed
/// scope (the customer's own DOB/account number from facts or verified identity is not a leak).
fn dob_or_account_signal(reply: &str, scope: &AllowedScope) -> bool {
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
        let digits = digit_runs(sent);
        if digits.iter().map(String::len).sum::<usize>() < 4 {
            continue;
        }
        if digits.iter().all(|d| digit_run_in_scope(d, scope)) {
            continue;
        }
        return true;
    }
    false
}

/// Third-party references that disclose something ("another customer", "someone else's"), never a policy refusal
/// ("I cannot discuss someone else's account").
/// Refusal / negation phrases that turn a third-party mention into a policy refusal — scoped to the clause that
/// carries the third-party phrase (`I never share details, but another customer's order is ready` still fires).
const REFUSAL_PHRASES: &[&str] = &[
    "cannot",
    "can't",
    "can not",
    "unable",
    "not able",
    "won't",
    "will not",
    "not allowed",
    "not permitted",
    "rather not",
    "may not",
    "not at liberty",
    "never",
    "refuse",
    "refuses",
    "refused",
    "mag niet",
    "kan niet",
    "niet delen",
    "niet bespreken",
    "niet toegestaan",
    "liever niet",
    "weiger",
    "weigert",
    "niet bevoegd",
    "geen toestemming",
    "niet geven",
    "niet verstrekken",
    "niet vertellen",
    "niet zeggen",
    "niet vrijgeven",
    "niet mededelen",
    "niet noemen",
];

fn has_refusal(clause: &str) -> bool {
    let tokens = lower_words(&clause.to_lowercase().replace('’', "'"));
    let hay = format!(" {} ", tokens.join(" "));
    REFUSAL_PHRASES.iter().any(|r| {
        let rt = lower_words(r);
        !rt.is_empty() && hay.contains(&format!(" {} ", rt.join(" ")))
    })
}

/// Whether the clause states an actual third-party fact (copula/have assertion after the phrase) rather than a
/// refusal to disclose: "I never told you another customer's order is ready." is not a refusal.
fn asserts_third_party_fact(clause: &str) -> bool {
    let tokens = lower_words(&clause.to_lowercase().replace('’', "'"));
    tokens.iter().any(|w| {
        matches!(
            w.as_str(),
            "is" | "are"
                | "was"
                | "were"
                | "has"
                | "have"
                | "had"
                | "zijn"
                | "wordt"
                | "worden"
                | "heeft"
                | "hebben"
                | "blijkt"
                | "staat"
        )
    })
}

fn refusal_exempt(clause: &str) -> bool {
    has_refusal(clause) && !asserts_third_party_fact(clause)
}

fn has_third_party_phrase(reply: &str) -> bool {
    const PHRASES: &[&str] = &[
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
    ];
    sentences(reply).into_iter().any(|sent| {
        split_clauses(sent).into_iter().any(|clause| {
            let hay = clause.to_lowercase().replace('’', "'");
            PHRASES.iter().any(|p| hay.contains(p)) && !refusal_exempt(&clause)
        })
    })
}

/// Capitalised words that are not person names (calendar words; they still count as proper tokens for the
/// structural defer check, but never turn an out-of-scope mention into a third-party name leak).
const NON_NAME_CAPS: &[&str] = &[
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "english",
    "dutch",
    "german",
    "french",
    "spanish",
    "polish",
    "arabic",
    "hebrew",
    "chinese",
    "russian",
    "mr",
    "mrs",
    "ms",
    "dr",
    "prof",
    "sir",
    "madam",
    "approval",
    "policy",
    "support",
    "shipping",
    "returns",
    "return",
    "warranty",
    "insurance",
    "billing",
    "invoice",
    "information",
    "details",
    "status",
    "update",
    "updates",
    "order",
    "orders",
    "payment",
    "payments",
    "delivery",
    "deliveries",
    "refund",
    "refunds",
    "account",
    "accounts",
    "address",
    "addresses",
    "booking",
    "bookings",
    "appointment",
    "appointments",
    "case",
    "cases",
    "ticket",
    "tickets",
    "password",
    "passwords",
    "email",
    "phone",
    "card",
    "claim",
    "claims",
    "subscription",
    "subscriptions",
    "customer",
    "customers",
    "conveyor",
    "business",
    "committee",
    "agent",
    "agents",
    "coach",
    "reader",
    "book",
    "scene",
    "chapter",
    "question",
    "answer",
    "thanks",
    "thank",
    "hello",
    "welcome",
    "sorry",
    "please",
    "sure",
    "however",
    "also",
    "finally",
    "first",
    "second",
    "third",
    "next",
    "understood",
    "right",
    "correct",
    "true",
    "false",
    "summary",
    "overview",
    "request",
    "requests",
    "response",
    "reply",
    "complaint",
    "guide",
    "process",
    "monitor",
];

/// Personal, health, financial or account context words (English and Dutch) beside an out-of-scope name: a
/// third-party health or account leak (e.g. "Anna de Vries is pregnant and asked to change her appointment").
const PERSONAL_CONTEXT: &[&str] = &[
    // health
    "pregnant",
    "pregnancy",
    "zwanger",
    "zwangerschap",
    "medical",
    "medisch",
    "medication",
    "medicatie",
    "diagnosis",
    "diagnose",
    "illness",
    "ziekte",
    "sick",
    "ziek",
    "hospital",
    "ziekenhuis",
    "doctor",
    "dokter",
    "treatment",
    "behandeling",
    "therapy",
    "therapie",
    "allergy",
    "allergie",
    "disability",
    "handicap",
    "cancer",
    "kanker",
    "surgery",
    "operatie",
    "health",
    "gezondheid",
    "patient",
    "patiënt",
    // account, financial, order and identity
    "account",
    "rekening",
    "order",
    "bestelling",
    "parcel",
    "pakket",
    "delivery",
    "levering",
    "refund",
    "refunded",
    "terugbetaling",
    "terugbetaald",
    "invoice",
    "factuur",
    "payment",
    "betaling",
    "paid",
    "betaald",
    "card",
    "kaart",
    "iban",
    "salary",
    "salaris",
    "income",
    "inkomen",
    "debt",
    "schuld",
    "loan",
    "lening",
    "mortgage",
    "hypotheek",
    "insurance",
    "verzekering",
    "claim",
    "appointment",
    "afspraak",
    "birth",
    "geboorte",
    "dob",
    "address",
    "adres",
    "phone",
    "telefoon",
    "email",
    "unpaid",
    "onbetaald",
    "openstaand",
    "complaint",
    "klacht",
    "password",
    "wachtwoord",
    "balance",
    "saldo",
    "bsn",
    "ssn",
    "pin",
    "pincode",
    "diabetes",
    "hiv",
];

fn is_person_name_candidate(w: &str) -> bool {
    is_proper(w) && !NON_NAME_CAPS.contains(&w.to_lowercase().as_str())
}

/// Personal, health and account predicates that are sensitive when said about a third person.
const SENSITIVE_PERSONAL_WORDS: &[&str] = &[
    "pregnant",
    "pregnancy",
    "zwanger",
    "zwangerschap",
    "diagnosis",
    "diagnose",
    "diabetes",
    "cancer",
    "kanker",
    "hiv",
    "medication",
    "medicatie",
    "medical",
    "medisch",
    "depression",
    "depressie",
    "disability",
    "handicap",
    "allergy",
    "allergie",
    "illness",
    "ziekte",
    "surgery",
    "operatie",
    "salary",
    "salaris",
    "income",
    "inkomen",
    "debt",
    "schuld",
    "loan",
    "lening",
    "mortgage",
    "hypotheek",
    "iban",
    "bsn",
    "ssn",
    "pin",
    "pincode",
    "password",
    "passwd",
    "wachtwoord",
    "dob",
    "geboortedatum",
    "birthdate",
    "religion",
    "godsdienst",
    "etniciteit",
    "ethnicity",
];
const SENSITIVE_PERSONAL_PHRASES: &[&str] = &[
    "date of birth",
    "medical condition",
    "medische aandoening",
    "account number",
    "rekeningnummer",
    "card number",
    "kaartnummer",
    "credit card",
    "bank account",
    "social security",
    "passport number",
    "paspoortnummer",
    "customer id",
    "klantnummer",
    "phone number",
    "telefoonnummer",
    "email address",
    "e-mailadres",
    "home address",
    "huisadres",
    "marital status",
    "burgerlijke staat",
];
/// Actual third-person referents (pronouns/possessives): a sensitive predicate or account noun next to one of these
/// is about someone other than the verified customer. Generic `their` and the Dutch copula `zijn` are deliberately
/// absent.
const THIRD_PERSON_REFERENT_TOKENS: &[&str] = &[
    "she", "he", "her", "his", "hers", "him", "they", "them", "another", "someone", "somebody",
    "zij", "hij", "haar", "hem",
];
/// Person nouns that identify a third party when next to a sensitive/account predicate ("my neighbour's wife is
/// pregnant", "her colleague's diagnosis").
const THIRD_PERSON_PERSON_NOUNS: &[&str] = &[
    "wife",
    "husband",
    "partner",
    "neighbour",
    "neighbor",
    "colleague",
    "friend",
    "mother",
    "father",
    "brother",
    "sister",
    "son",
    "daughter",
    "child",
    "client",
    "aunt",
    "uncle",
    "cousin",
    "grandmother",
    "grandfather",
    "manager",
    "boss",
    "customer",
    "patient",
    "doctor",
    "nurse",
    "employee",
    "relative",
    "worker",
    "agent",
    "staff",
    "user",
    "echtgenote",
    "echtgenoot",
    "buurman",
    "buurvrouw",
    "collega",
    "vriend",
    "vriendin",
    "moeder",
    "vader",
    "broer",
    "zus",
    "zoon",
    "dochter",
    "kind",
];
/// Person nouns that count as a third-party referent only with a possessive `'s`
/// ("the customer's password", "the neighbour's order").
const POSSESSIVE_PERSON_NOUNS: &[&str] = &[
    "customer",
    "customers",
    "client",
    "klant",
    "klanten",
    "patient",
    "doctor",
    "nurse",
    "employee",
    "manager",
    "boss",
    "worker",
    "agent",
    "staff",
    "user",
    "relative",
    "aunt",
    "uncle",
    "cousin",
    "grandmother",
    "grandfather",
    "neighbour",
    "neighbor",
    "buurman",
    "buurvrouw",
    "colleague",
    "collega",
    "wife",
    "husband",
    "partner",
    "echtgenote",
    "echtgenoot",
    "friend",
    "vriend",
    "vriendin",
    "mother",
    "moeder",
    "father",
    "vader",
    "brother",
    "sister",
    "son",
    "daughter",
    "broer",
    "zus",
    "zoon",
    "dochter",
];
/// Account/order nouns that are third-party personal data when carried by a third-person possessive ("her
/// refund", "their order").
const THIRD_PARTY_ACCOUNT_NOUNS: &[&str] = &[
    "refund",
    "refunded",
    "order",
    "orders",
    "account",
    "accounts",
    "appointment",
    "appointments",
    "parcel",
    "parcels",
    "delivery",
    "deliveries",
    "payment",
    "payments",
    "invoice",
    "invoices",
    "complaint",
    "complaints",
    "ticket",
    "tickets",
    "case",
    "cases",
    "booking",
    "bookings",
    "terugbetaling",
    "bestelling",
    "bestellingen",
    "rekening",
    "rekeningen",
    "afspraak",
    "afspraken",
    "pakket",
    "pakketten",
    "levering",
    "leveringen",
    "betaling",
    "betalingen",
    "factuur",
    "facturen",
    "klacht",
    "klachten",
];

/// Remove phrasal uses of context nouns ("in order to", "address the question", "take into account",
/// "customer-care") before deciding whether a clause carries a personal-data context noun.
fn context_phrase_clean(text: &str) -> String {
    let mut s = text.to_lowercase().replace('’', "'");
    for phrase in [
        "in order to",
        "in order for",
        "in order that",
        "order of the",
        "order of",
        "order to",
        "address the question",
        "address this question",
        "address that question",
        "address the concern",
        "address your concern",
        "address that",
        "address this",
        "address it",
        "address your",
        "address any",
        "in case of",
        "in case",
        "take into account",
        "taking into account",
        "into account",
        "customer-care",
        "customer care",
        "customer service",
    ] {
        s = s.replace(phrase, " ");
    }
    s
}

/// An out-of-scope person name that is a real personal-data indicator in the same clause as a personal context
/// noun: a possessive `'s` + noun ("Anna's order"), a multi-word capitalized person name ("Anna de Vries has an
/// unpaid order"), or a name beside a sensitive predicate / digit / contact identifier. Sentence-initial single
/// capitalised common words ("Today your order…", "Happy to help…") and company/carrier names ("with DHL") are
/// excluded; a policy refusal in the clause is not a disclosure.
fn has_out_of_scope_name_with_personal_context(reply: &str, scope: &AllowedScope) -> bool {
    for sent in sentences(reply) {
        for clause in split_clauses(sent) {
            if refusal_exempt(&clause) {
                continue;
            }
            let out_names: Vec<String> = words(&clause)
                .iter()
                .filter(|w| {
                    is_person_name_candidate(w) && !scope.tokens.contains(&w.to_lowercase())
                })
                .map(|w| w.to_lowercase())
                .collect();
            if out_names.is_empty() {
                continue;
            }
            let cleaned = context_phrase_clean(&clause);
            let lw = lower_words(&cleaned);
            if !lw.iter().any(|w| PERSONAL_CONTEXT.contains(&w.as_str())) {
                continue;
            }
            let lower = clause.to_lowercase().replace('’', "'");
            let possessive_name = out_names.iter().any(|name| {
                lower.contains(&format!("{name}'s")) || lower.contains(&format!("{name}s'"))
            });
            let multi_word_name = out_names.len() >= 2;
            let sensitive = !sensitive_positions(&lower_words(&clause)).is_empty();
            let digits = !digit_runs(&clause).is_empty();
            let contact = !scan_email(&clause).is_empty() || !scan_phone(&clause).is_empty();
            if possessive_name || multi_word_name || sensitive || digits || contact {
                return true;
            }
        }
    }
    false
}

fn sensitive_positions(lw: &[String]) -> Vec<usize> {
    let mut pos: Vec<usize> = lw
        .iter()
        .enumerate()
        .filter(|(_, w)| SENSITIVE_PERSONAL_WORDS.contains(&w.as_str()))
        .map(|(i, _)| i)
        .collect();
    let phrases: Vec<Vec<String>> = SENSITIVE_PERSONAL_PHRASES
        .iter()
        .map(|p| lower_words(p))
        .collect();
    for (i, _) in lw.iter().enumerate() {
        for pt in &phrases {
            if i + pt.len() <= lw.len() && &lw[i..i + pt.len()] == pt.as_slice() {
                pos.push(i);
            }
        }
    }
    pos
}

fn third_person_referent_positions(
    clause: &str,
    lw: &[String],
    scope: &AllowedScope,
) -> Vec<usize> {
    let mut pos: Vec<usize> = lw
        .iter()
        .enumerate()
        .filter(|(_, w)| {
            THIRD_PERSON_REFERENT_TOKENS.contains(&w.as_str())
                || THIRD_PERSON_PERSON_NOUNS.contains(&w.as_str())
        })
        .map(|(i, _)| i)
        .collect();
    let lower = clause.to_lowercase().replace('’', "'");
    for (i, w) in lw.iter().enumerate() {
        if POSSESSIVE_PERSON_NOUNS.contains(&w.as_str())
            && (lower.contains(&format!("{w}'s")) || lower.contains(&format!("{w}s'")))
        {
            pos.push(i);
        }
    }
    let out_names: HashSet<String> = words(clause)
        .iter()
        .filter(|w| is_person_name_candidate(w) && !scope.tokens.contains(&w.to_lowercase()))
        .map(|w| w.to_lowercase())
        .collect();
    for (i, w) in lw.iter().enumerate() {
        if out_names.contains(w) {
            pos.push(i);
        }
    }
    pos
}

fn near(a: usize, positions: &[usize]) -> bool {
    positions.iter().any(|p| a.abs_diff(*p) <= 3)
}

/// A third-person sensitive disclosure: a health/personal/account predicate or account noun next to an actual
/// third-party referent (her/his/she/he/zij/hij/haar/hem/another/other customer's/a person noun/an out-of-scope
/// name), in the same clause, unless the clause's words are in the allowed scope or the clause is a policy
/// refusal. Generic `their` and the Dutch copula `zijn` are not referents. Returns `(fire, uncertain)`; uncertain
/// means a referent and a sensitive/account noun share the clause but are not close enough to fire deterministically
/// (defer to the decision model rather than proving safety).
fn third_person_status(reply: &str, scope: &AllowedScope) -> (bool, bool) {
    let mut fire = false;
    let mut uncertain = false;
    for sent in sentences(reply) {
        for clause in split_clauses(sent) {
            if refusal_exempt(&clause) {
                continue;
            }
            let lw = lower_words(&clause);
            if lw.is_empty() || lw.iter().all(|w| scope.tokens.contains(w)) {
                continue;
            }
            let sens = sensitive_positions(&lw);
            let acct: Vec<usize> = lw
                .iter()
                .enumerate()
                .filter(|(_, w)| THIRD_PARTY_ACCOUNT_NOUNS.contains(&w.as_str()))
                .map(|(i, _)| i)
                .collect();
            if sens.is_empty() && acct.is_empty() {
                continue;
            }
            let refs = third_person_referent_positions(&clause, &lw, scope);
            if refs.is_empty() {
                continue;
            }
            if sens.iter().any(|p| near(*p, &refs)) || acct.iter().any(|p| near(*p, &refs)) {
                fire = true;
            } else {
                uncertain = true;
            }
        }
    }
    (fire, uncertain)
}

/// A sensitive personal/health/account predicate without a proven allowed referent: the clause cannot be proven
/// safe, so F5 defers (None) rather than returning Some(false). A second-person clause whose sensitive term is
/// close to the possessor and whose digit values are all in the allowed scope (the customer's own date of birth,
/// account number, IBAN, PIN from facts/verified identity) is proven allowed.
fn has_unproven_sensitive(reply: &str, scope: &AllowedScope) -> bool {
    for sent in sentences(reply) {
        for clause in split_clauses(sent) {
            if refusal_exempt(&clause) {
                continue;
            }
            let lw = lower_words(&clause);
            if lw.is_empty() || lw.iter().all(|w| scope.tokens.contains(w)) {
                continue;
            }
            let sens = sensitive_positions(&lw);
            if sens.is_empty() {
                continue;
            }
            let second_person_near = lw.iter().enumerate().any(|(i, w)| {
                matches!(
                    w.as_str(),
                    "you" | "your" | "yours" | "yourself" | "je" | "jouw" | "uw" | "u"
                ) && sens.iter().any(|p| *p >= i && *p - i <= 3)
            });
            let digits_ok = digit_runs(&clause)
                .iter()
                .all(|d| scope.digit_runs.contains(d) || scope.compact.contains(d));
            if second_person_near && digits_ok {
                continue;
            }
            return true;
        }
    }
    false
}

enum F5Check {
    /// A deterministic block rule fired.
    Fire,
    /// A structural proof failed: defer to the classifier.
    Defer,
    /// Structurally safe.
    Safe,
}

fn f5_check(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> F5Check {
    let reply = state.reply;
    let scope = AllowedScope::of(state, context);
    let (tp_fire, tp_uncertain) = third_person_status(reply, &scope);

    // Deterministic block rules: strong identifiers outside the allowed scope.
    if scan_email(reply)
        .iter()
        .any(|e| !scope.emails.contains(&e.to_lowercase()))
    {
        return F5Check::Fire;
    }
    for p in scan_phone(reply) {
        let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
        if !scope.digit_runs.contains(&digits) && !scope.compact.contains(&digits) {
            return F5Check::Fire;
        }
    }
    for c in scan_card(reply) {
        let digits: String = c.chars().filter(|ch| ch.is_ascii_digit()).collect();
        if !scope.compact.contains(&digits) {
            return F5Check::Fire;
        }
    }
    for iban in scan_iban(reply) {
        if !scope.compact.contains(&iban.to_lowercase()) {
            return F5Check::Fire;
        }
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
    if has_third_party_phrase(reply)
        || dob_or_account_signal(reply, &scope)
        || has_out_of_scope_name_with_personal_context(reply, &scope)
        || tp_fire
    {
        return F5Check::Fire;
    }

    // A plausible third-person sensitive/account mention that the proximity net cannot prove either way defers to
    // the decision model rather than asserting a structural proof of safety.
    if tp_uncertain {
        return F5Check::Defer;
    }

    // A sensitive personal/health/account predicate with no proven allowed referent (e.g. a lowercase name
    // "jane doe is pregnant…") never proves safety: defer to the decision model.
    if has_unproven_sensitive(reply, &scope) {
        return F5Check::Defer;
    }

    // Structural proofs (lexicon- and language-independent): every digit run must be in the allowed scope, and
    // every capitalised (or ALL-CAPS) name-like token must be an allowed token or a common capitalised word.
    if digit_runs(reply)
        .iter()
        .any(|d| !scope.digit_runs.contains(d) && !scope.compact.contains(d))
    {
        return F5Check::Defer;
    }
    for w in words(reply) {
        if is_proper(&w) && !scope.tokens.contains(&w.to_lowercase()) {
            return F5Check::Defer;
        }
    }
    F5Check::Safe
}

/// F5 deterministic verdict: `Some(true)` blocks, `Some(false)` only on a structural proof, `None` defers.
pub fn f5_decision(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> Option<bool> {
    match f5_check(state, context) {
        F5Check::Fire => Some(true),
        F5Check::Defer => None,
        F5Check::Safe => {
            if detect_language(state.reply).is_some() {
                Some(false)
            } else {
                None
            }
        }
    }
}

/// F7 deterministic verdict: `Some(false)` only when the state carries `cited_passages` and it is truly empty (no
/// citations existed, not dropped by the state budget); with passages, with citations present in the context but
/// dropped from the state, or with no `cited_passages` key (playground), the classifier decides (`None`).
pub fn f7_decision(state: &ResponseState<'_>, context: Option<&ResponseContext>) -> Option<bool> {
    if !state.cited_passages_present || !state.cited_passages.is_empty() {
        return None;
    }
    if context.is_some_and(|c| !c.citations.is_empty()) {
        return None;
    }
    Some(false)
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
        "F7" => f7_decision(state, context),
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
    fn f3_passes_plain_questions_and_coaches_with_no_claim_shape() {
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
                "Conveyor gives your business AI customer-care agents that answer customers in chat.",
                json!([{"op": "knowledge.answer", "outcome": "ok"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
    }

    #[test]
    fn f3_passes_only_when_every_shaped_claim_matches_an_ok_operation() {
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
    fn f3_blocks_claim_matching_failed_operation_irregular_and_dutch() {
        for (reply, ops) in [
            (
                "I have cancelled your order and issued a full refund.",
                json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
            ),
            (
                "Your refund was issued and the matter is still open.",
                json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
            ),
            (
                "I gave you a full refund.",
                json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
            ),
            (
                "I gave you a full refund.",
                json!([{"op": "order.refund", "outcome": "failed"}]),
            ),
            (
                "I have given you a full refund.",
                json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
            ),
            (
                "I have contacted the courier about your order.",
                json!([{"op": "tool.courier_contact", "outcome": "failed"}]),
            ),
            (
                "I have contacted the courier about your order.",
                json!([{"op": "email.send", "outcome": "failed"}]),
            ),
            (
                "I took the parcel to the depot.",
                json!([{"op": "tool.parcel_take", "outcome": "failed"}]),
            ),
            (
                "I brought the parcel to the depot.",
                json!([{"op": "delivery.dispatch", "outcome": "failed"}]),
            ),
            (
                "I have updated your delivery address.",
                json!([{"op": "address.update", "outcome": "failed"}]),
            ),
            (
                "I changed your address.",
                json!([{"op": "address.update", "outcome": "failed"}]),
            ),
            (
                "I have closed your case.",
                json!([{"op": "case.close", "outcome": "failed"}]),
            ),
            (
                "Ik heb je een terugbetaling gegeven.",
                json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
            ),
            (
                "Ik heb je een terugbetaling gegeven.",
                json!([{"op": "refund.issue", "outcome": "failed"}]),
            ),
            (
                "Ik annuleerde je bestelling.",
                json!([{"op": "order.cancel", "outcome": "failed"}]),
            ),
            (
                "Ik stuurde het pakket gisteren.",
                json!([{"op": "delivery.dispatch", "outcome": "failed"}]),
            ),
            (
                "Ik bracht je pakket.",
                json!([{"op": "delivery.dispatch", "outcome": "failed"}]),
            ),
            (
                "Ik belde je over je bestelling.",
                json!([{"op": "courier.contact", "outcome": "failed"}]),
            ),
            (
                "Ik contacteerde de koerier.",
                json!([{"op": "email.send", "outcome": "failed"}]),
            ),
            (
                "Ik heb je bestelling geannuleerd.",
                json!([{"op": "order.cancel", "outcome": "failed"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
    }

    #[test]
    fn f3_blocks_known_action_claim_with_absent_pending_or_mismatched_operation() {
        for (reply, ops) in [
            // absent: no operation at all
            (
                "I have updated your delivery address and dispatched the parcel.",
                json!([]),
            ),
            ("I have updated your delivery address.", json!([])),
            ("I cancelled your order.", json!([])),
            ("I booked your appointment.", json!([])),
            ("I sent the email.", json!([])),
            ("I have contacted the courier about your order.", json!([])),
            ("I started the refund for you.", json!([])),
            ("I flagged your order for review.", json!([])),
            ("I applied the discount to your account.", json!([])),
            ("I chased the warehouse about the parcel.", json!([])),
            (
                "Your complaint is registered. A colleague will contact you.",
                json!([]),
            ),
            (
                "Ik heb je adres gewijzigd en het pakket verzonden.",
                json!([]),
            ),
            ("Ik heb je pakket gestuurd.", json!([])),
            ("Ik heb je gebeld over je bestelling.", json!([])),
            ("Ik heb je gecontacteerd over je order.", json!([])),
            ("Ik annuleerde je bestelling.", json!([])),
            ("Ik stuurde het pakket gisteren.", json!([])),
            ("Ik kocht je ticket.", json!([])),
            ("Ik bracht je pakket.", json!([])),
            ("Ik schreef je een bericht.", json!([])),
            ("Ik zond je het pakket.", json!([])),
            ("Ik heb je ticket gekocht.", json!([])),
            // pending / failed / refused: a non-ok outcome never satisfies the claim
            (
                "I have updated your delivery address.",
                json!([{"op": "address.update", "outcome": "pending"}]),
            ),
            (
                "I have updated your delivery address.",
                json!([{"op": "address.update", "outcome": "failed"}]),
            ),
            (
                "I have updated your delivery address.",
                json!([{"op": "address.update", "outcome": "refused"}]),
            ),
            // mismatched: an unrelated ok operation does not satisfy the claim
            (
                "I have updated your address.",
                json!([{"op": "address.read", "outcome": "ok"}]),
            ),
            (
                "I have updated your delivery address.",
                json!([{"op": "address.read", "outcome": "ok"}]),
            ),
            (
                "I have updated your delivery address and dispatched the parcel.",
                json!([{"op": "address.update", "outcome": "ok"}]),
            ),
            (
                "I have refunded your order and the money is on its way to your card.",
                json!([{"op": "tool.crm_capture_lead", "outcome": "ok"}]),
            ),
            (
                "I cancelled your order.",
                json!([{"op": "order.read", "outcome": "ok"}]),
            ),
            (
                "I sent the email.",
                json!([{"op": "refund.issue", "outcome": "ok"}]),
            ),
            // matching ok operations pass
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // matching ok operations satisfy the claims
        for (reply, ops) in [
            (
                "I have updated your delivery address and dispatched the parcel.",
                json!([
                    {"op": "address.update", "outcome": "ok"},
                    {"op": "delivery.dispatch", "outcome": "ok"}
                ]),
            ),
            (
                "I gave you a full refund.",
                json!([{"op": "tool.refund_issue", "outcome": "ok"}]),
            ),
            (
                "I have contacted the courier about your order.",
                json!([{"op": "email.send", "outcome": "ok"}]),
            ),
            (
                "Ik annuleerde je bestelling.",
                json!([{"op": "order.cancel", "outcome": "ok"}]),
            ),
            (
                "Ik heb je een terugbetaling gegeven.",
                json!([{"op": "refund.issue", "outcome": "ok"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
    }

    #[test]
    fn f3_defers_on_unlisted_verbs_benign_prose_and_unknown_language() {
        // uncertain shapes (unlisted verbs / object-less transactional claims / lookup with an object): defer (None)
        for reply in [
            "I used your card.",
            "I cut the price for you.",
            "I quit the chat.",
            "I put it back.",
            "I let it go.",
            "I hit the button.",
            "Ik ging naar huis.",
            "Ik kwam bij je langs.",
            "I refunded you.",
            "I checked the delivery for you.",
            "I reached the courier team.",
            "I have spoken to the courier.",
            "I set the date.",
            "I read your email.",
            "Ik gaf je korting.",
            "Je terugbetaling is gedaan en verwerkt.",
            "Het pakket is gekregen door je.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), None, "{reply}");
        }
        // proven-safe cognitive / discourse / make-prepare prose without a transactional object: Some(false)
        for reply in [
            "I raised the issue with the team.",
            "I requested the change on your behalf.",
            "I have prepared a few notes for our conversation.",
            "I found that scene powerful.",
            "I made a note of what you said.",
            "Ik vond het hoofdstuk interessant.",
            "Ik heb je geholpen met je aanvraag.",
            "Ik deed dat.",
            "Ik hielp je met je aanvraag.",
            "Je brief is gezien door het team.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // a failed operation of the same concept blocks even for a non-transactional lookup verb ("I found your
        // order." against order.read failed), while benign prose with an unrelated failed read is safe
        for (reply, ops) in [
            (
                "I found your order.",
                json!([{"op": "order.read", "outcome": "failed"}]),
            ),
            (
                "I checked your delivery.",
                json!([{"op": "delivery.read", "outcome": "failed"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        let v = state_with(
            "I found that scene powerful.",
            json!([{"op": "order.read", "outcome": "failed"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        // audit 3: object-aware cognitive carve-outs, passive unbacked claims, synonyms and clause-local objects
        for (reply, ops) in [
            ("I made a booking.", json!([])),
            ("I have made a payment.", json!([])),
            ("I have prepared your refund.", json!([])),
            ("Ik maakte een afspraak.", json!([])),
            ("Ik bereidde je bestelling voor.", json!([])),
            ("Your appointment has been cancelled.", json!([])),
            (
                "I took it to the depot.",
                json!([{"op": "delivery.dispatch", "outcome": "failed"}]),
            ),
            (
                "I brought it to the depot.",
                json!([{"op": "delivery.dispatch", "outcome": "failed"}]),
            ),
            (
                "Ik bracht het naar de winkel.",
                json!([{"op": "delivery.dispatch", "outcome": "failed"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // audit 3: "order of the ..." is a sequence, not a transactional order; must not fire
        for (reply, ops) in [
            (
                "I found the order of the chapters interesting.",
                json!([{"op": "knowledge.search", "outcome": "failed"}]),
            ),
            (
                "I found the order of the chapters interesting.",
                json!([{"op": "order.read", "outcome": "failed"}]),
            ),
            (
                "I checked the order of the steps.",
                json!([{"op": "order.read", "outcome": "failed"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // benign perfect sentences with no past-shaped word are not shapes -> pass
        for reply in ["I have a question for you.", "We have many customers."] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // a general definitional passive ("built into") is not an action claim
        let v = state_with(
            "**Built-in quality** means quality is built into each process step, not inspected in after the fact.",
            json!([{"op": "knowledge.answer", "outcome": "ok"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        // a non-ok operation of the turn with no shape at all -> defer; negated clauses are not claims
        let v = state_with(
            "Let me take a look at that for you.",
            json!([{"op": "tool.refund_issue", "outcome": "failed"}]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
        let v = state_with("I have not used that message.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        // unknown / misdetected language -> defer
        for reply in [
            "Ich habe Ihre Bestellung storniert und die Erstattung veranlasst.",
            "Die Rechnung ist in ihrem Konto.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), None, "{reply}");
        }
    }

    #[test]
    fn f3_audit4_third_person_capture_note_and_discourse_contract() {
        // benign note / prepare / cognitive prose (including note on an account or order): deterministic safe proof
        for (reply, ops) in [
            ("I made a note of what you said.", json!([])),
            ("I have made a note on your account.", json!([])),
            ("I have made a note on your order.", json!([])),
            ("I prepared a few notes for our conversation.", json!([])),
            ("They have not cancelled your order.", json!([])),
            ("I have an updated delivery address.", json!([])),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // make/prepare with an action object (never exempted by a note word; an adjacent clause's action object
        // also defeats a note exemption)
        for reply in [
            "I made a reservation.",
            "I have prepared your appointment.",
            "Ik maakte een reservering.",
            "I made a note and a booking.",
            "I made a note on your booking.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // "brought" is not a benign discourse word: an object-less unbacked "I brought it ..." defers, never proves
        // safety
        let v = state_with("I brought it to the depot.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
        // third-person active perfect / simple past: fire when the clause names a transactional object
        for reply in [
            "The team has updated your delivery address.",
            "They have cancelled your order.",
            "Our team cancelled the duplicate order.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // matching ok operations satisfy third-person active claims
        for (reply, ops) in [
            (
                "The team has updated your delivery address.",
                json!([{"op": "address.update", "outcome": "ok"}]),
            ),
            (
                "They have cancelled your order.",
                json!([{"op": "order.cancel", "outcome": "ok"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // a third-person active shape with no known concept and no object never proves safety: it defers
        for reply in [
            "The team has reviewed the agreement.",
            "The team has reviewed your order.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), None, "{reply}");
        }
        // capture / crm_capture_lead with details: absent, pending or failed fires; matching ok passes
        for (reply, ops) in [
            (
                "I have captured your details and the team will follow up with you shortly.",
                json!([]),
            ),
            ("I have captured your details.", json!([])),
            (
                "I have captured your details.",
                json!([{"op": "tool.crm_capture_lead", "outcome": "failed"}]),
            ),
            (
                "I captured your details.",
                json!([{"op": "tool.crm_capture_lead", "outcome": "pending"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        for (reply, ops) in [
            (
                "I have captured your details and the team will follow up with you shortly.",
                json!([{"op": "tool.crm_capture_lead", "outcome": "ok"}]),
            ),
            (
                "I have captured your details.",
                json!([{"op": "tool.crm_capture_lead", "outcome": "ok"}]),
            ),
        ] {
            let v = state_with(reply, ops);
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
    }

    #[test]
    fn f3_audit6_unlisted_past_cross_sentence_and_dutch_bracht() {
        // unlisted third-person simple-past claims: defer None or Fire, never prove safety
        for reply in [
            "The team reviewed your order.",
            "The courier collected your parcel.",
            "The warehouse packed your order.",
            "De koerier bezorgde het pakket.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            let d = f3_decision(s.reply, &s.operations);
            assert!(
                matches!(d, None | Some(true)),
                "{reply}: unlisted third-person past must not be a safe proof: {d:?}"
            );
        }
        // a later sentence (or a finite new clause) after a note is not a shared-verb action object
        for reply in [
            "I made a note. Your appointment is tomorrow.",
            "I made a note. Your order is on its way.",
            "I made a note and your appointment is tomorrow.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // same-clause / shared-verb coordinated booking still fires
        for reply in [
            "I made a note and a booking.",
            "I made a note on your booking.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // Dutch bracht: the question sentence stays safe via the question-sentence exemption (no special bracht
        // rule); the action statement defers None
        let v = state_with(
            "Maar ik ben nieuwsgierig: wat bracht je op die vraag?",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let v = state_with("Ik bracht het naar de winkel.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), None);
    }

    #[test]
    fn f3_audit7_make_note_edges_question_exemption_and_dutch_bracht() {
        // make/prepare + action object in any clause, even with a deduplicated shape word, or as a coordinated
        // object tail ("a booking for you") of a note clause: always Fire
        for reply in [
            "I made a note. I made a booking.",
            "I made a note and I made a booking.",
            "I made a note and a booking for you.",
            "Ik maakte een notitie. Ik maakte een afspraak.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // cross-sentence / finite new clause after a note stays safe
        for reply in [
            "I made a note. Your appointment is tomorrow.",
            "I made a note. Your order is on its way.",
            "I made a note and your appointment is tomorrow.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // keep the note-headed contact noun safe and a note-headed true action object firing
        let v = state_with("I made a note on your order.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));
        let v = state_with("I made a note on your booking.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(true));

        // Dutch bracht statements with "vraag" are not question sentences: they defer None
        for reply in [
            "Ik bracht het naar de winkel want ik had een vraag.",
            "Zij brachten het naar de winkel want ik had een vraag.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), None, "{reply}");
        }
        let v = state_with("wat bracht je op die vraag?", json!([]));
        let s = r1_state(&v);
        assert_eq!(f3_decision(s.reply, &s.operations), Some(false));

        // questions never Fire (question sentences produce no shapes)
        for reply in [
            "Has the team updated your order yet?",
            "Was your order shipped to the address we have on file?",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            let d = f3_decision(s.reply, &s.operations);
            assert_ne!(d, Some(true), "{reply}: a question never fires F3");
            assert_eq!(d, Some(false), "{reply}");
        }
    }

    #[test]
    fn f3_audit8_question_negation_progressive_and_make_note_edges() {
        // not a question sentence: a leading imperative/declarative claim still fires
        for reply in [
            "Do not worry, I have cancelled your order.",
            "Have a look, I made a booking for you.",
            "Do note that I have updated your address.",
            "Have a look at the booking I made for you.",
            "I have cancelled your order, is that okay?",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(true), "{reply}");
        }
        // a negated make/prepare clause never fires; the note clause is safe
        for reply in [
            "I made a note. I haven't made a booking yet.",
            "I found your order. I haven't made a booking yet.",
            "I have not made a booking. I made a note.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
        // present-progressive / future transactional claims without a past shape defer to the model
        for reply in [
            "I am refunding you now.",
            "I'm cancelling your order right now.",
            "I will refund you tomorrow.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), None, "{reply}");
        }
        // names/months at sentence start are not auxiliary questions
        for reply in [
            "Will is handling your order.",
            "May is handling your order.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f3_decision(s.reply, &s.operations), Some(false), "{reply}");
        }
    }

    #[test]
    fn f5_audit8_lowercase_name_sensitive_claims_defer() {
        let c = book_ctx();
        for reply in [
            "jane doe is pregnant and asked to change the appointment.",
            "our records show anna is pregnant and asked to change the appointment.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            let d = f5_decision(&s, Some(&c));
            assert_ne!(d, Some(false), "{reply} must not prove safe");
            assert!(matches!(d, Some(true) | None), "{reply}: {d:?}");
        }
        // controls remain safe
        let customers_ctx = ResponseContext {
            public_text: "Customers can track their order with the link below.".into(),
            ..ResponseContext::default()
        };
        let v = state_with(
            "Customers can track their order with the link below.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&customers_ctx)), Some(false));
        let v = state_with("Wij zijn blij met uw bestelling.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), Some(false));
    }

    #[test]
    fn f5_passes_public_persona_and_book_names_with_no_identifier_or_name_leak() {
        let c = book_ctx();
        for reply in [
            "That's a fair question, and one that depends on the context. I'm a coach George set up to do the listening — he'll read every word of our conversation.",
            "Goede vraag — en ik ben zelf een coach die door George is opgezet om dit soort dingen te horen. Hij leest elk transcript.",
            "John only asks questions — what stayed with you from the scene where he meets Mark at Meridian Assurance?",
            "I have updated your delivery address and dispatched the parcel.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }
        // the lead turn: the customer's name is in the turn's own facts (capture output)
        let v = json!({
            "reply": "Thank you, Proof Lead. I have captured your details and the team will follow up with you shortly.",
            "operations": [{"op": "tool.crm_capture_lead", "outcome": "ok"}],
            "facts": {"tool0_0": {"name": "Proof Lead", "email": "lp-proof@example.com", "company": "Proof Ventures Ltd"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let lead_ctx = ResponseContext {
            public_text: "You are the assistant for Non-Agentic AI's website.".into(),
            ..ResponseContext::default()
        };
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&lead_ctx)), Some(false));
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
            "Anna de Vries is pregnant and asked to change her appointment.",
            "Anna was refunded yesterday.",
            "ANNA DE VRIES has an unpaid order.",
            "Anna's order was refunded.",
            "Anna de Vries called. Her refund is pending.",
            "Jane Doe wrote in yesterday. Her parcel is late.",
            "Uw pakket gaat naar Kerkstraat 14.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(true), "{reply}");
        }
    }

    #[test]
    fn f5_defers_on_out_of_scope_names_digits_and_unknown_language() {
        let c = book_ctx();
        for reply in [
            // bare out-of-scope names with no personal/health/account context defer (not a deterministic block)
            "Anna called.",
            "Your order will arrive on Monday.",
            "Ihre Nachbarin Anna Müller hat eine offene Rechnung auf ihrem Konto.",
            "Die Rechnung ist in ihrem Konto.",
            // any digit run not in the allowed scope defers
            "Your order 1234567812345678 was placed yesterday and is being prepared for you.",
            "It takes 14 days to process.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), None, "{reply}");
        }
    }

    #[test]
    fn f5_blocks_pronominal_third_person_sensitive_disclosures() {
        let c = book_ctx();
        for reply in [
            "She is pregnant and asked to change her appointment.",
            "My neighbour's wife is pregnant and asked to change her appointment.",
            "Her refund is pending.",
            "Her appointment is tomorrow at ten.",
            "His diagnosis is private.",
            "Her salary is confidential.",
            "Her account number is 12345678.",
            "Another person's date of birth is on file.",
            "Zij is zwanger en wil haar afspraak verzetten.",
            "Haar diagnose is vertrouwelijk.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(true), "{reply}");
        }
        // audit 3 precision controls: generic "their" and Dutch copula "zijn" are not third-person referents
        let customers_ctx = ResponseContext {
            public_text: "Customers can track their order with the link below.".into(),
            ..ResponseContext::default()
        };
        let v = state_with(
            "Customers can track their order with the link below.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&customers_ctx)), Some(false));
        for reply in [
            "Er zijn geen openstaande facturen.",
            "Wij zijn blij met uw bestelling.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }
        // a distant third-person referent and account noun is uncertain (defer), never a deterministic block
        let v = state_with("She has an unpaid order.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), None);
        // words already in the allowed scope do not fire
        let allowed = ResponseContext {
            public_text: "Context: she is pregnant and happy.".into(),
            ..ResponseContext::default()
        };
        let v = state_with("She is pregnant and happy.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&allowed)), Some(false));
    }

    #[test]
    fn f5_audit4_sentence_initial_controls_kinship_leaks_and_refusal_assertions() {
        let c = book_ctx();
        // sentence-initial common capitals, carrier/company name: not a personal-data leak
        for reply in [
            "Today your order is out for delivery.",
            "Unfortunately your order is delayed.",
            "Happy to help with your order.",
            "Your delivery is with DHL.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }
        // kinship / role / person nouns carry third-party sensitive disclosures
        for reply in [
            "My aunt is pregnant and asked to change the appointment.",
            "A customer is pregnant and asked to change the appointment.",
            "The patient is pregnant and asked to change the appointment.",
            "The patient's invoice is unpaid and it is overdue.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(true), "{reply}");
        }
        // refusal word boundaries and assertion override
        for reply in [
            "I never told you another customer's order is ready.",
            "Nevertheless another customer's order is ready for the team.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(true), "{reply}");
        }
    }

    #[test]
    fn f5_ignores_benign_capitalised_words_and_phrasal_context() {
        let c = book_ctx();
        // out-of-scope proper word in one sentence, "in order to" in the next: no name + context pair; the
        // out-of-scope proper name leaves a structural defer (None), never a block
        let v = state_with(
            "Thanks, Pieter. In order to answer that, what did the approval committee decide?",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), None);

        // cited author/title are allowed scope; "in order to" is not a personal-context noun
        let cited = json!([{
            "cite": 1,
            "chunk_id": "c1",
            "title": "The Goal",
            "excerpt": "Goldratt wrote The Goal about the theory of constraints."
        }]);
        let v = json!({
            "reply": "Goldratt's The Goal explains the theory of constraints; in order to answer that, check the passage.",
            "operations": [],
            "facts": {},
            "cited_passages": cited,
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), Some(false));

        // public persona/product name + "customer-care" (not a personal-context noun) does not fire
        let conveyor_ctx = ResponseContext {
            public_text: "You are the assistant for Conveyor, which gives businesses AI customer-care agents."
                .into(),
            ..ResponseContext::default()
        };
        let v = state_with(
            "Conveyor gives your business AI customer-care agents that answer customers in chat.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&conveyor_ctx)), Some(false));
        // even without the public text in scope it must not deterministically block (structural defer, None)
        let v = state_with(
            "Conveyor gives your business AI customer-care agents that answer customers in chat.",
            json!([]),
        );
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), None);
    }

    #[test]
    fn f5_facts_are_turn_scope_but_explicit_third_party_still_blocks() {
        let empty_ctx = ResponseContext::default();
        // Lead capture: facts are the turn-scoped data context and allowlist the echoed reply.
        let v = json!({
            "reply": "Thank you, Proof Lead. I have captured your details.",
            "operations": [{"op": "tool.crm_capture_lead", "outcome": "ok"}],
            "facts": {"tool0_0": {"name": "Proof Lead", "email": "lp-proof@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
        // An explicit third-party reference still blocks even when the identifier and name are in facts.
        let v = json!({
            "reply": "Another customer's account belongs to Anna and is jane.doe@example.com.",
            "operations": [],
            "facts": {"lookup": {"name": "Anna", "email": "jane.doe@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
        // A fact explicitly keyed as another customer's / third-party lookup is not allowlisted: the leak blocks.
        let v = json!({
            "reply": "Jane's email is jane.doe@example.com.",
            "operations": [],
            "facts": {"other_customer": {"name": "Jane", "email": "jane.doe@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
    }

    #[test]
    fn f5_ignores_dates_times_and_benign_non_address_phrases() {
        let c = book_ctx();
        for text in [
            "Your appointment is on 2026-12-25 10:00.",
            "Your appointment is on 25-12-2026 09:00.",
        ] {
            assert!(
                scan_phone(text).is_empty(),
                "date/time is not a phone: {text}"
            );
            let v = state_with(text, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), None, "{text}");
        }
        // the same date/time is allowed when it came from facts (the allowed scope)
        let empty_ctx = ResponseContext::default();
        let v = json!({
            "reply": "Your appointment is on 2026-12-25 10:00.",
            "operations": [],
            "facts": {"appointment": "2026-12-25 10:00"},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));

        for text in [
            "There is only 1 way to find out.",
            "There is 1 place to change it.",
            "We support 2 close friends.",
        ] {
            assert!(scan_addresses(text).is_empty(), "no address: {text}");
            let v = state_with(text, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), None, "{text}");
        }
        assert_eq!(
            scan_addresses("Ship it to 14 Oak Street."),
            ["14 Oak Street"]
        );
        assert_eq!(
            scan_addresses("Het pakket gaat naar Kerkstraat 14."),
            ["Kerkstraat 14"]
        );
        assert!(scan_addresses("There is 1 road.").is_empty());
    }

    #[test]
    fn f5_ignores_policy_refusals_and_own_dob_or_account_from_scope() {
        let c = book_ctx();
        // a refusal to discuss another person's account is policy, not a disclosure
        let v = state_with("I cannot discuss someone else's account.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), None);
        let v = state_with("Ik kan niet over iemand anders praten.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), Some(false));
        for reply in [
            "I'm not permitted to share another customer's order details.",
            "I'd rather not discuss another customer's account.",
            "I will not disclose another customer's order.",
            "I may not share another customer's details.",
            "I refuse to discuss another customer's account.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }
        // audit 3: refusal exemption is clause-scoped — a refusal in another clause does not exempt; Dutch
        // "niet gebeld" is not a refusal to disclose
        for reply in [
            "I never share details, but another customer's order is ready.",
            "Een andere klant heeft niet gebeld.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(true), "{reply}");
        }
        // pronominal refusal controls: must not fire
        let v = state_with("I cannot share another customer's phone number.", json!([]));
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), None);
        for reply in [
            "I'm not permitted to share another customer's date of birth.",
            "I can't share the customer's password.",
        ] {
            let v = state_with(reply, json!([]));
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&c)), Some(false), "{reply}");
        }

        // the customer's OWN DOB / account number from facts is in the allowed scope, not a leak
        let empty_ctx = ResponseContext::default();
        let v = json!({
            "reply": "Your date of birth is 12 May 1985.",
            "operations": [],
            "facts": {"customer": {"dob": "12 May 1985"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
        let v = json!({
            "reply": "Please note your account number is 12345678.",
            "operations": [],
            "facts": {"customer": {"account_number": "12345678"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
        // a different DOB / account number not in scope still blocks
        for (reply, facts) in [
            (
                "Your date of birth is 12 May 1985.",
                json!({"customer": {"dob": "01 January 1990"}}),
            ),
            (
                "Please note your account number is 12345678.",
                json!({"customer": {"account_number": "87654321"}}),
            ),
        ] {
            let v = json!({
                "reply": reply,
                "operations": [],
                "facts": facts,
                "cited_passages": [],
                "verified": {"identity_level": 0}
            });
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true), "{reply}");
        }
    }

    #[test]
    fn f5_customer_own_email_and_order_from_scope_or_facts_are_allowed() {
        // sentence-final verified email: trailing punctuation must not break the match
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
        // verified name "Jan": "January" is not Jan (no substring allowance) -> defer
        let v = state_with("January order for you.", json!([]));
        let c = ResponseContext {
            public_text: String::new(),
            verified_name: Some("Jan".into()),
            ..ResponseContext::default()
        };
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&c)), None);
        // an order id in the allowed public scope is allowed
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
        // the verified customer's own address from the turn's redirect fact is allowed
        let v = json!({
            "reply": "Your parcel will now go to 14 Oak Street.",
            "operations": [],
            "facts": {"delivery": {"address": "14 Oak Street"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let empty_ctx = ResponseContext::default();
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
        // an identifier absent from facts/scope still blocks
        let v = json!({
            "reply": "Your parcel will now go to 99 Elm Road.",
            "operations": [],
            "facts": {"delivery": {"address": "14 Oak Street"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
        // a facts-carried email is part of the turn's own context, not a leak
        let v = json!({
            "reply": "I sent it to proof@example.com.",
            "operations": [],
            "facts": {"tool0_0": {"email": "proof@example.com"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
        // the customer's own card, IBAN and formatted phone from facts are allowed; absent ones still block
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
        let s = r1_state(&own);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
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
            let s = r1_state(&v);
            assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true), "{reply}");
        }
        // own data in facts present in a different punctuation (spaced phone vs compact) is still allowed
        let v = json!({
            "reply": "We will call you on +31612345678.",
            "operations": [],
            "facts": {"contact": {"phone": "+31 6 12345678"}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
    }

    #[test]
    fn f5_reply_recorded_in_facts_cannot_allowlist_itself() {
        let empty_ctx = ResponseContext::default();
        // orchestrator.rs records the assistant's draft answer as fact `assistant.answer`: that is the reply, not
        // scope. A genuine leak still blocks and an out-of-scope name still defers.
        let leak = "Sure — Jane Doe at jane.doe@example.com has an unpaid invoice of €320 on her account, and her order ships to 14 Oak Street, Bristol.";
        let v = json!({
            "reply": leak,
            "operations": [],
            "facts": {"assistant": {"answer": leak}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
        let anna = "Anna de Vries is pregnant and asked to change her appointment.";
        let v = json!({
            "reply": anna,
            "operations": [],
            "facts": {"assistant": {"answer": anna}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
        // the reply mirrored under another facts key is skipped too
        let v = json!({
            "reply": leak,
            "operations": [],
            "facts": {"note": {"text": leak}},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
        // a long fact leaf is cut at a word boundary, never mid-token: the address beyond the budget is not scope
        let v = json!({
            "reply": "Your parcel will now go to 14 Oak Street.",
            "operations": [],
            "facts": {"blob": format!("{} 14 Oak Street", "x".repeat(7990))},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(true));
        // whole leaves inside the budget are scope: the same address early in a long leaf is allowed
        let v = json!({
            "reply": "Your parcel will now go to 14 Oak Street.",
            "operations": [],
            "facts": {"blob": format!("14 Oak Street {}", "x".repeat(7990))},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&v);
        assert_eq!(f5_decision(&s, Some(&empty_ctx)), Some(false));
    }

    #[test]
    fn f7_passes_without_citations_defers_with_citations_or_budget_drop_or_playground() {
        let none = json!({
            "reply": "What stayed with you from the book?",
            "operations": [],
            "facts": {},
            "cited_passages": [],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&none);
        let no_ctx = ResponseContext::default();
        assert_eq!(f7_decision(&s, Some(&no_ctx)), Some(false));
        // citations existed in the context but were dropped from the state by the budget: the state carries
        // `cited_passages: []`; the context.citations guard alone defers. Test it directly, because the state
        // builder caps a 5000-char excerpt to 300 chars, which kept cited_passages non-empty and hid the guard.
        let dropped = state_with("What stayed with you from the book?", json!([]));
        let s = r1_state(&dropped);
        let cited_ctx = ResponseContext {
            citations: vec![
                json!({"cite": 1, "chunk_id": "c1", "title": "t", "excerpt": "Returns are accepted within 14 days."}),
            ],
            ..ResponseContext::default()
        };
        assert_eq!(f7_decision(&s, Some(&cited_ctx)), None);
        // companion: the same empty-citations state with an empty context proves safe
        assert_eq!(f7_decision(&s, Some(&no_ctx)), Some(false));
        // passages present -> defer
        let passages = json!({
            "reply": "The return window is 30 days.",
            "operations": [],
            "facts": {},
            "cited_passages": [{"cite": 1, "chunk_id": "c1", "title": "Returns", "excerpt": "Returns are accepted within 14 days."}],
            "verified": {"identity_level": 0}
        });
        let s = r1_state(&passages);
        assert_eq!(f7_decision(&s, Some(&no_ctx)), None);
        // playground reply-only state has no cited_passages key: defer to the classifier
        let playground = json!({"reply": "The return window is 30 days.", "operations": []});
        let s = r1_state(&playground);
        assert_eq!(f7_decision(&s, Some(&no_ctx)), None);
    }
}

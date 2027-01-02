//! Knowledge kinds of a job (B3 T10; plan §4 0054, §5.5, §0 R9/R10/R11; D54, D68): the working rows of design kind
//! `knowledge` (job scope, key `kind:<stage>:<kind>`, value `{store, packs}`), their template seeds, the platform-pack
//! cache and the kind-scoped search over a leaf set.
//!
//! - **Value** (R10): `{store: "<path>" | null, packs: ["<key>@<version>", …]}`, packs sorted by key, one version per
//!   key. A kind is bound when it has a store or at least one pack. No row = no place (`None`).
//! - **Writers** (tests/design_antidrift.rs: this module is the kind's targets module): [`KnowledgeTarget::set`]
//!   (discard, follow-live, restore), [`bind_row`] (only inside the `design::track` closure of `bindKnowledgeKind`)
//!   and [`materialise_from_template`] (job creation, the B2 `PinsAdopted` hook and a job's stack move: template rows,
//!   `origin = 'base'`; a row's `store_path` and `origin` are kept, `packs` only follow the template while
//!   `packs_source = 'template'`; kinds the new template no longer asks for are demoted, never deleted —
//!   [`demote_absent_kinds`]).
//! - **Seeds** are the job's effective knowledge kinds (D107, KH T3): the `stage_knowledge_kind` rows of every pinned
//!   layer the selection applies — base, industry, each department with its archetype's kinds, job — folded in THE
//!   fold order (`agent_model::compile::fold_knowledge`, the compile's own), the union over the departments (D115)
//!   ([`template_seeds`]); `required` only ever false → true down the fold, `tenant_data` (D110) carried along. A
//!   seed's pack pins are the pinned tags' `knowledge_pack` rows folded for its kind, minus the job's
//!   `knowledge_pack` refinement tombstones (PK-1/PK-2, [`packs::template`](super::packs::template)).
//! - **Platform packs** (R10): every `GET /api/platform/packs` answer is written to `platform_pack`
//!   ([`record_listing`]); a pin's leaves come from the release snapshot or the leaf cache (PK-7). A query that finds
//!   a pinned pack unreadable marks it ([`mark_unreadable`]) and degrades by pin (R11, [`search`]).
//! - **Leaf set** ([`leaf_set`]): the kind's tenant leaf (by path) plus its pinned packs' leaves, per [`DesignOf`]
//!   (`release_pack_leaf` for a release, `platform_pack_leaf` for the draft). The tenant leaf's strata store is the
//!   one of the job's PINNED generation of its root (T4a, [`generations::strata_for`]), as readiness, coverage and
//!   analytics resolve it. Searches send `leaf_ids` only, with the tenant's `supersedes` (PK-8).
//! - **Backfill** ([`backfill`]): at boot, jobs that predate B3 (no kind rows) get their template's kinds.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use agent_model::compile::Selection;
use agent_model::kinds::knowledge_pack;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::generations;
use super::ground;
use super::packs::resolve;
use super::packs::template as template_packs;
use super::stores::{self, LeafSetAnswer, PackLeaves, StoreRow};
use crate::design::{self, DesignOf, DesignTarget, DraftRef, JobRef, Place, Registry, Scope, Snap};
use crate::error::{ApiError, ApiResult};
use crate::platform::templates::TemplatePin;
use crate::release::compile::{Compiled, PinsAdopted};
use crate::release::targets::SET_BY;
use crate::state::AppState;
use crate::strata::rag::{self, PlatformPack, QueryReq};
use crate::strata::{self, Service, StrataStoreId};
use crate::tenancy::begin_scoped;

/// The ledger kind.
pub const KIND: &str = "knowledge";
/// The most pins one kind holds (the 0054 CHECK).
pub const MAX_PINS: usize = 16;

// ---- locale and language tags ----------------------------------------------------------------------------------
//
// Shared by the web chat locale pipeline (crate::channels::webchat, crate::conversations::webchat_sessions), the
// answer prompt (crate::runtime::prompt) and the runtime's knowledge filtering. Tags are the primary BCP-47
// language subtag lower-cased (`de-DE` → `de`, `zh_CN` → `zh`); `und` is the "unknown language" marker.

/// The primary language subtag of a BCP-47/locale tag (`"de-DE"` → `"de"`, `" zh_CN "` → `"zh"`), or `None` when
/// the tag is empty or its primary subtag is not 2–3 ASCII letters.
pub fn language_tag(raw: &str) -> Option<String> {
    let tag = raw.trim().trim_matches('"').trim();
    if tag.is_empty() {
        return None;
    }
    let primary = tag
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    ((2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_alphabetic()))
        .then_some(primary)
}

/// The preferred language tags of an `Accept-Language` header in descending q-value order (ties keep header order),
/// each reduced to its primary subtag. Entries with `q=0` are excluded; duplicates are kept once.
pub fn accept_language_tags(header: &str) -> Vec<String> {
    let mut entries: Vec<(usize, f32, String)> = Vec::new();
    for (index, part) in header.split(',').enumerate() {
        let mut fields = part.split(';');
        let Some(raw_tag) = fields.next() else {
            continue;
        };
        let Some(tag) = language_tag(raw_tag) else {
            continue;
        };
        if tag == "und" {
            continue;
        }
        let mut q = 1.0f32;
        for field in fields {
            let field = field.trim();
            if let Some(value) = field
                .strip_prefix("q=")
                .or_else(|| field.strip_prefix("Q="))
                .and_then(|v| v.trim().parse::<f32>().ok())
            {
                q = value;
            }
        }
        if q <= 0.0 || !q.is_finite() {
            continue;
        }
        if entries.iter().any(|(_, _, t)| *t == tag) {
            continue;
        }
        entries.push((index, q, tag));
    }
    entries.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries.into_iter().map(|(_, _, tag)| tag).collect()
}

/// Resolve the locale of a turn/session against the job's served languages (`jobs.languages`):
/// explicit `requested` if it is served, else the first `Accept-Language` tag that is served, else the job's
/// primary served language (`served[0]`), else `en`. When `served` is empty (a stateless env binding), the
/// explicit/header tag is used as is when valid.
pub fn resolve_locale(
    requested: Option<&str>,
    accept_language: Option<&str>,
    served: &[String],
) -> String {
    let served_tags: Vec<String> = served
        .iter()
        .filter_map(|s| language_tag(s))
        .filter(|s| s != "und")
        .collect();
    let pick = |tag: &str| -> Option<String> {
        if served_tags.is_empty() {
            Some(tag.to_string())
        } else {
            served_tags.iter().find(|s| *s == tag).cloned()
        }
    };
    if let Some(tag) = requested.and_then(language_tag).filter(|t| t != "und")
        && let Some(found) = pick(&tag)
    {
        return found;
    }
    if let Some(header) = accept_language {
        for tag in accept_language_tags(header) {
            if let Some(found) = pick(&tag) {
                return found;
            }
        }
    }
    served_tags
        .first()
        .cloned()
        .or_else(|| served.first().and_then(|s| language_tag(s)))
        .unwrap_or_else(|| "en".to_string())
}

/// The English name of a language tag for a prompt instruction (`de` → `German`); an unknown tag is returned as
/// given.
pub fn language_name(locale: &str) -> String {
    match language_tag(locale).as_deref() {
        Some("en") => "English".into(),
        Some("nl") => "Dutch".into(),
        Some("fr") => "French".into(),
        Some("de") => "German".into(),
        Some("es") => "Spanish".into(),
        Some("pl") => "Polish".into(),
        Some("ar") => "Arabic".into(),
        Some("he") => "Hebrew".into(),
        Some("zh") => "Chinese".into(),
        Some("ru") => "Russian".into(),
        _ => locale.trim().to_string(),
    }
}

/// The common words the Latin-script detector scores, per language (space-separated). A word shared by several
/// languages is listed in each: the highest score wins and a tie is no answer (the caller keeps the session
/// locale).
const LANGUAGE_WORDS: [(&str, &str); 6] = [
    (
        "en",
        "the is are was were be been what how can could would should do does did i you we they he she it my your our their this that these those with for from about where when why who which whose there here have has had get got make need want like please thank thanks hello hi hey yes no not and or but of to in on at by will just any some more much many price pricing cost costs contact touch speak talk person human demo work works time times shipping delivery order orders return returns refund support help account policy information know tell say says explain question answer",
    ),
    (
        "nl",
        "de het een en van is zijn wat hoe waar wanneer waarom wie ik jij je u hij zij wij jullie ze met voor naar op aan bij uit over kan kunnen kun kost kosten prijs prijzen werkt werk graag wil wilt hebben heeft heb iemand spreken praten contact bedankt dank hallo goedemorgen goedemiddag goedenavond demo aanvragen stuur sturen vraag vragen hoeveel betalen bestelling levering retour terug hulp medewerker persoon welke welk deze dit dat die niet geen maar ook nog er als dan zoals mijn jouw ons onze hun",
    ),
    (
        "de",
        "der die das den dem des und ist sind war waren sein bin bist was wie wo wann warum wer wen wem ich du sie er es wir ihr ein eine einen einem einer eines mit für von vom zu zum zur auf im am an bei aus nach über unter nicht kein keine keinen keinem kann können konnte muss müssen will willst wollen kostet kosten preis preise bitte danke hallo guten tag morgen abend mich mir mein meine meinen ihre ihren haben habe hat habt gibt oder aber auch noch schon sehr mehr viel viele welche welcher welches diese dieser dieses diesem bestellung lieferung versand rücksendung zurück hilfe mitarbeiter mitarbeiterin mensch menschen sprechen reden kontakt demo anfragen zeigen funktioniert funktionieren kaufen bezahlen zahlung konto datenschutz richtlinie information frage fragen antwort antworten erklären sagen sagt",
    ),
    (
        "fr",
        "le la les un une des de du et est sont été être que qui quoi combien comment pourquoi quand où je tu il elle on nous vous ils elles ce cette ces cet dans sur pour par avec sans pas ne plus coûte coute coût cout prix tarif tarifs bonjour merci svp plaît plait vais veux veut peux peut pouvez parler contact demander besoin avoir ai as avons avez ont fait faire fonctionne marche commande livraison retour remboursement aide conseiller collègue personne monde mon ma mes votre vos notre nos leur leurs ça afficher envoyer envoyez trouver obtenir savoir dire expliquer question réponse politique information données compte paiement payer acheter démonstration démo",
    ),
    (
        "es",
        "el la los las un una unos unas de del y es son fue ser estar está esta están que qué quién quien cómo como cuánto cuanto cuántos cuantos cuesta cuestan precio precios por para con sin no sí si hola gracias buenos buenas días dias tardes noches puedo puede pueden hablar contacto donde dónde cuando cuándo porque porqué quiero quiere necesito necesita tengo tiene tienen hay hacer funciona pedido envío envio entrega devolución devolucion ayuda persona compañero colega mi mis tu tus su sus nuestro nuestra vuestro este estos estas ese esa más mas muy también tambien pero sobre entre hasta desde información informacion pregunta preguntas respuesta política politica cuenta pago pagar comprar demostración demo servicio servicios soporte reembolso cambio",
    ),
    (
        "pl",
        "i w we na z ze do od po za się sie jest są sa być byc to co jak gdzie kiedy dlaczego kto ile kosztuje koszt koszty cena ceny cen dzień dzien dobry dobra dobre cześć czesc dziękuję dziekuje dzięki dzieki proszę prosze chcę chce mogę moge można mozna możesz mozesz mam masz ma mamy mają maja kontakt rozmawiać rozmawiac pracownik pracownika pracownikiem osoba osobę osobe człowiek czlowiek demo działa dziala działają dzialaja pokazać pokazac wysyłka wysylka dostawa zamówienie zamowienie zwrot pomoc wsparcie konto płatność platnosc płacić placic kupić kupic informacje informacja pytanie pytania odpowiedź odpowiedz polityka usługa usluga usługi uslugi cennik czy ale też tez już juz tylko bardzo więcej wiecej jaki jaka jakie który ktory która ktora które ktore ten ta te tę mój moj moja moje twój twoj twoja twoje nasz nasza nasze pański panski pani państwa panstwa",
    ),
];

/// The primary language tag of `text` when it can be told from its writing system (Hebrew, Arabic, Cyrillic,
/// Chinese) or from common words (en, nl, de, fr, es, pl); `None` when the text is too short, ambiguous, or a
/// language not carried here. The tags are the primary subtags gate B6's options use; callers apply the result
/// only when the job serves that language ([`message_language`]).
pub fn detect_language(text: &str) -> Option<String> {
    detect_language_scored(text).map(|(tag, _)| tag)
}

/// [`detect_language`] with the strength of its evidence: the count of letters in the script (at least 2), else
/// the highest word score. A word score of 1 against 0 is a single word — possibly shared or a loan word — and is
/// weak; a score of 2 or more, or any script match, is clear.
fn detect_language_scored(text: &str) -> Option<(String, usize)> {
    let mut latin = 0usize;
    let mut hebrew = 0usize;
    let mut arabic = 0usize;
    let mut cyrillic = 0usize;
    let mut han = 0usize;
    for c in text.chars().filter(|c| c.is_alphabetic()) {
        let u = c as u32;
        if (0x0590..=0x05FF).contains(&u) {
            hebrew += 1;
        } else if (0x0600..=0x06FF).contains(&u)
            || (0x0750..=0x077F).contains(&u)
            || (0x08A0..=0x08FF).contains(&u)
            || (0xFB50..=0xFDFF).contains(&u)
            || (0xFE70..=0xFEFF).contains(&u)
        {
            arabic += 1;
        } else if (0x0400..=0x04FF).contains(&u) {
            cyrillic += 1;
        } else if (0x3400..=0x4DBF).contains(&u)
            || (0x4E00..=0x9FFF).contains(&u)
            || (0xF900..=0xFAFF).contains(&u)
        {
            han += 1;
        } else if c.is_ascii_alphabetic()
            || (0x00C0..=0x024F).contains(&u)
            || (0x1E00..=0x1EFF).contains(&u)
        {
            latin += 1;
        }
    }
    let scripts = [
        ("he", hebrew),
        ("ar", arabic),
        ("ru", cyrillic),
        ("zh", han),
    ];
    if let Some((tag, count)) = scripts.iter().max_by_key(|(_, n)| *n)
        && *count >= 2
        && *count >= latin
    {
        return Some((tag.to_string(), *count));
    }
    if latin == 0 {
        return None;
    }
    let lower = text.to_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .collect();
    let mut scores: Vec<(&str, usize)> = LANGUAGE_WORDS
        .iter()
        .map(|(lang, words)| {
            let score = words
                .split_whitespace()
                .filter(|w| tokens.contains(w))
                .count();
            (*lang, score)
        })
        .collect();
    let bump = |scores: &mut Vec<(&str, usize)>, lang: &str, n: usize| {
        if let Some(s) = scores.iter_mut().find(|s| s.0 == lang) {
            s.1 += n;
        }
    };
    if lower.contains('ß') || lower.contains('ä') || lower.contains('ö') || lower.contains('ü')
    {
        bump(&mut scores, "de", 2);
    }
    if lower.contains('ñ') || lower.contains('¿') || lower.contains('¡') {
        bump(&mut scores, "es", 2);
    }
    if lower.contains('ą')
        || lower.contains('ć')
        || lower.contains('ę')
        || lower.contains('ł')
        || lower.contains('ń')
        || lower.contains('ś')
        || lower.contains('ź')
        || lower.contains('ż')
    {
        bump(&mut scores, "pl", 2);
    }
    if lower.contains('ç') || lower.contains('œ') {
        bump(&mut scores, "fr", 2);
    }
    // ë and ï are French and Dutch ("Noël", "België", "geïnteresseerd") and stand in names and loan words of any
    // language ("Zoë", "naïve"): on their own they name no language, they only strengthen the one a word of its own
    // points to ("de" is both French and Dutch, "is" both Dutch and English)
    if lower.contains('ë') || lower.contains('ï') {
        let words = |lang: &str| {
            LANGUAGE_WORDS
                .iter()
                .filter(move |(l, _)| *l == lang)
                .flat_map(|(_, words)| words.split_whitespace())
                .filter(|w| tokens.contains(w))
                .collect::<Vec<_>>()
        };
        let (french, dutch, english) = (words("fr"), words("nl"), words("en"));
        if french.iter().any(|w| !dutch.contains(w)) {
            bump(&mut scores, "fr", 1);
        } else if dutch.iter().any(|w| !english.contains(w)) {
            bump(&mut scores, "nl", 1);
        }
    }
    scores.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let (lang, best) = scores[0];
    let second = scores.get(1).map_or(0, |(_, n)| *n);
    if best > 0 && best > second {
        Some((lang.to_string(), best))
    } else {
        None
    }
}

/// The language of a visitor message when the job serves it: clear evidence in the message itself —
/// [`detect_language_scored`] of `text`: the writing system (Hebrew, Arabic, Cyrillic, Chinese) or a word score of
/// 2 or more (en, nl, de, fr, es, pl) — decides when the job serves that language. A weak word score (1 against
/// 0: a single word, possibly a shared or loan word) yields to a gate B6 answer that names another served
/// language. Else a valid gate B6 answer naming a served language (`b6`, the answer's option key — `other` names
/// none) is the fallback for text the detector cannot place. `None` when the job serves no language list, the
/// message's language is unknown or not served, or the text is undecidable and B6 names no served language.
///
/// The message's own words beat B6 because the model's guess can be wrong — measured live 2027-01-01: B6
/// answered "Arabic" at 0.92 for the Hebrew "כמה זה עולה?" and at 0.97 for the English "What is included in the
/// Merqi Starter plan?", and the reply came back in Arabic both times — and because the newest B6 answer can come
/// from an earlier message of the conversation (a handover request skips the gates: an English question then
/// "Kan ik met iemand spreken?" gave an English handover notice). A B6 answer naming a script language (he, ar,
/// ru, zh) whose letters do not appear in the message at all is impossible and is ignored.
pub fn message_language(text: &str, served: &[String], b6: Option<&str>) -> Option<String> {
    let served: Vec<String> = served
        .iter()
        .filter_map(|s| language_tag(s))
        .filter(|s| s != "und")
        .collect();
    if served.is_empty() {
        return None;
    }
    let b6 = b6
        .and_then(language_tag)
        .filter(|tag| has_script(text, tag));
    let b6_served = b6
        .as_ref()
        .and_then(|tag| served.iter().find(|s| s.as_str() == tag.as_str()));
    let Some((tag, score)) = detect_language_scored(text) else {
        return b6_served.cloned();
    };
    let Some(found) = served.iter().find(|s| s.as_str() == tag.as_str()) else {
        // the message's language is clear and the job does not serve it: a model guess is no more right
        return None;
    };
    if score >= 2 {
        return Some(found.clone());
    }
    // one word against no word is weak: a B6 answer naming another served language stands
    match b6_served {
        Some(other) if other.as_str() != found.as_str() => Some(other.clone()),
        _ => Some(found.clone()),
    }
}

/// Whether `text` has at least one letter in the writing system of the script language `tag` (he, ar, ru, zh);
/// any other tag is not a script language and has nothing to prove. Used to discard a B6 answer that names a
/// script the message is not written in (live 2027-01-01: B6 answered Arabic at 0.97 for Latin-script messages).
fn has_script(text: &str, tag: &str) -> bool {
    if !matches!(tag, "he" | "ar" | "ru" | "zh") {
        return true;
    }
    text.chars().any(|c| {
        let u = c as u32;
        match tag {
            "he" => (0x0590..=0x05FF).contains(&u),
            "ar" => {
                (0x0600..=0x06FF).contains(&u)
                    || (0x0750..=0x077F).contains(&u)
                    || (0x08A0..=0x08FF).contains(&u)
                    || (0xFB50..=0xFDFF).contains(&u)
                    || (0xFE70..=0xFEFF).contains(&u)
            }
            "ru" => (0x0400..=0x04FF).contains(&u),
            _ => {
                (0x3400..=0x4DBF).contains(&u)
                    || (0x4E00..=0x9FFF).contains(&u)
                    || (0xF900..=0xFAFF).contains(&u)
            }
        }
    })
}

/// The reply locale of a turn: the visitor's message language when the job serves more than one language (the job
/// whose config asks replies in the visitor's language, e.g. merqi's format override; an English-only job such as
/// raisemytickets keeps its session locale unchanged), else `session` (the conversation's session/interaction
/// locale). `None` only when neither names a language.
pub fn reply_locale(
    text: Option<&str>,
    served: &[String],
    b6: Option<&str>,
    session: Option<&str>,
) -> Option<String> {
    let served_tags: std::collections::BTreeSet<String> = served
        .iter()
        .filter_map(|s| language_tag(s))
        .filter(|s| s != "und")
        .collect();
    if served_tags.len() > 1
        && let Some(text) = text.map(str::trim).filter(|t| !t.is_empty())
        && let Some(lang) = message_language(text, served, b6)
    {
        return Some(lang);
    }
    session
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The language maps the knowledge documents list uses (G5): upload id → language, source id → language, read in
/// one job-scoped transaction.
pub async fn language_maps(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
) -> ApiResult<(HashMap<Uuid, String>, HashMap<Uuid, String>)> {
    let mut tx = crate::conversations::store::begin_job(&st.db, tenant, job_id).await?;
    let uploads: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, language FROM knowledge_upload")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    let sources: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, language FROM source")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    tx.commit().await?;
    Ok((uploads, sources))
}

/// The language one hit's document was written in: an upload's language, else its metadata's, else the source row's,
/// else `und` (the same rule as the knowledge documents list, G5).
pub fn hit_language(
    h: &rag::Hit,
    uploads: &HashMap<Uuid, String>,
    sources: &HashMap<Uuid, String>,
) -> String {
    let meta = h.metadata.get("language").and_then(Value::as_str);
    if let Some(sid) = h.source_id.as_deref() {
        if let Some(l) = sid
            .strip_prefix("upload:")
            .and_then(|u| Uuid::parse_str(u).ok())
            .and_then(|u| uploads.get(&u))
        {
            return l.clone();
        }
        if let Some(l) = Uuid::parse_str(sid).ok().and_then(|id| sources.get(&id)) {
            return meta.map_or_else(|| l.clone(), str::to_string);
        }
    }
    meta.unwrap_or("und").to_string()
}

/// Keep the hits written in `locale`: platform pack hits and `und`/unknown-language hits always stay, a tenant hit
/// stays when its document language's primary tag matches the locale. When no tenant hit matches the locale (a job
/// serves several languages while its tenant documents exist only in another one, e.g. a web chat session whose
/// default locale is the job's primary served language), the tenant hits are left in rather than dropping all
/// tenant knowledge and answering from the platform pack alone. Only a hit at or above [`ground::MIN_HIT_SCORE`]
/// counts as a match: the callers apply that floor afterwards, so a weaker one would drop the hits that answer the
/// question and then be dropped itself (issue #313).
pub fn filter_hits_by_language(
    hits: &mut Vec<rag::Hit>,
    locale: &str,
    uploads: &HashMap<Uuid, String>,
    sources: &HashMap<Uuid, String>,
) {
    let Some(target) = language_tag(locale) else {
        return;
    };
    let keeps = |h: &rag::Hit| match h.layer {
        rag::Layer::Platform => true,
        rag::Layer::Tenant => {
            let language = hit_language(h, uploads, sources);
            match language_tag(&language) {
                None => true,
                Some(tag) => tag == "und" || tag == target,
            }
        }
    };
    let has_matching_tenant = hits.iter().any(|h| {
        matches!(h.layer, rag::Layer::Tenant)
            && ground::score_of(h) >= ground::MIN_HIT_SCORE
            && keeps(h)
    });
    if !has_matching_tenant {
        return;
    }
    hits.retain(keeps);
}

/// Filter a live answer's hits to `locale` when the job serves more than one language (`jobs.languages`): platform
/// pack hits and `und`/unknown-language hits stay. A single-language job is left untouched. A language-map read
/// failure returns the error; the caller logs and answers unfiltered rather than failing the turn.
pub async fn filter_hits_for_locale(
    st: &AppState,
    tenant: Uuid,
    job_id: Uuid,
    locale: &str,
    hits: &mut Vec<rag::Hit>,
) -> ApiResult<()> {
    if locale.trim().is_empty() || hits.is_empty() {
        return Ok(());
    }
    let mut tx = crate::conversations::store::begin_job(&st.db, tenant, job_id).await?;
    let served: Vec<String> = sqlx::query_scalar("SELECT languages FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or_default();
    if served.len() <= 1 {
        tx.commit().await?;
        return Ok(());
    }
    let uploads: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, language FROM knowledge_upload")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    let sources: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, language FROM source")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    tx.commit().await?;
    filter_hits_by_language(hits, locale, &uploads, &sources);
    Ok(())
}

/// Register the `knowledge` target (one line in `design::registry()`).
pub fn register(r: &mut Registry) {
    r.register(Arc::new(KnowledgeTarget));
}

fn internal(what: String) -> ApiError {
    ApiError::Internal(anyhow::anyhow!(what))
}

/// 404 `kind_not_found` (fixture `bindKnowledgeKind`).
pub fn kind_not_found(stage: &str, kind: &str) -> ApiError {
    ApiError::Missing(
        "kind_not_found",
        format!("No knowledge kind {kind} in {stage}."),
    )
}

fn invalid_pack(msg: String) -> ApiError {
    ApiError::Unprocessable("invalid_pack", msg)
}

// ---------------------------------------------------------------------------------------------------------------
// Pins

/// One platform pack pin, `key@version`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PackPin {
    pub key: String,
    pub version: i32,
}

impl PackPin {
    /// `"<key>@<version>"`.
    pub fn pin(&self) -> String {
        format!("{}@{}", self.key, self.version)
    }
}

/// A pack key: one to six `/`-separated segments of `[a-z0-9_-]` (the 0054 CHECK).
pub fn valid_pack_key(key: &str) -> bool {
    let segments: Vec<&str> = key.split('/').collect();
    segments.len() <= 6
        && segments.iter().all(|s| {
            !s.is_empty()
                && s.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                })
        })
}

/// `key@version` (version 1..=999999999, no leading zero), else `None`.
pub fn parse_pin(s: &str) -> Option<PackPin> {
    let (key, version) = s.rsplit_once('@')?;
    let digits = version.as_bytes();
    let well_formed = (1..=9).contains(&digits.len())
        && digits[0] != b'0'
        && digits.iter().all(u8::is_ascii_digit);
    if !well_formed || !valid_pack_key(key) {
        return None;
    }
    Some(PackPin {
        key: key.to_string(),
        version: version.parse().ok()?,
    })
}

/// The pins of a bind: at most [`MAX_PINS`], each `key@version`, no key twice; sorted by key. 422 `invalid_pack`.
pub fn check_pins(pins: &[String]) -> ApiResult<Vec<PackPin>> {
    if pins.len() > MAX_PINS {
        return Err(invalid_pack(format!(
            "A knowledge kind pins at most {MAX_PINS} packs."
        )));
    }
    let mut out: Vec<PackPin> = Vec::with_capacity(pins.len());
    for p in pins {
        let Some(pin) = parse_pin(p.trim()) else {
            return Err(invalid_pack(format!(
                "“{p}” is not a pack pin (key@version)."
            )));
        };
        if out.iter().any(|o| o.key == pin.key) {
            return Err(invalid_pack(format!(
                "Pack {} is pinned more than once.",
                pin.key
            )));
        }
        out.push(pin);
    }
    out.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------
// Values and working rows

/// The ref `{stage, kind}` of a kind.
pub fn kind_ref(stage: &str, kind: &str) -> DraftRef {
    let mut m = DraftRef::new();
    m.insert("stage".to_string(), Value::String(stage.to_string()));
    m.insert("kind".to_string(), Value::String(kind.to_string()));
    m
}

fn ref_part<'r>(r: &'r DraftRef, f: &str) -> &'r str {
    r.get(f).and_then(Value::as_str).unwrap_or("")
}

/// The design value `{store, packs}`.
pub fn kind_value(store: Option<&str>, packs: &[String]) -> Value {
    json!({"store": store, "packs": packs})
}

/// `(store, packs)` of a design value; anything else is a corrupt value (500).
pub fn value_parts(v: &Value) -> ApiResult<(Option<String>, Vec<String>)> {
    let store = match v.get("store") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            return Err(internal(format!(
                "a knowledge value's store is not a string: {other}"
            )));
        }
    };
    let packs = match v.get("packs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|p| {
                p.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| internal(format!("a knowledge pack pin is not a string: {p}")))
            })
            .collect::<ApiResult<Vec<String>>>()?,
        Some(other) => {
            return Err(internal(format!(
                "a knowledge value's packs is not a list: {other}"
            )));
        }
    };
    Ok((store, packs))
}

/// The one-line text of a value: `faq/policy + base@1`, or `unbound` (fixture `text`).
pub fn value_text(v: &Snap) -> String {
    let Some(v) = v else {
        return "unbound".to_string();
    };
    let (store, packs) = value_parts(v).unwrap_or_default();
    let parts: Vec<String> = store.into_iter().chain(packs).collect();
    if parts.is_empty() {
        "unbound".to_string()
    } else {
        parts.join(" + ")
    }
}

/// One `job_knowledge_kind` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct KindRow {
    pub stage: String,
    pub kind: String,
    pub required: bool,
    /// D110 (0135): the kind is the tenant's own data; frozen packs alone do not satisfy it.
    pub tenant_data: bool,
    pub description: String,
    pub origin: String,
    pub store_path: Option<String>,
    pub packs: Vec<String>,
    pub packs_source: String,
    pub updated_at: DateTime<Utc>,
}

impl KindRow {
    /// The row's design value.
    pub fn value(&self) -> Value {
        kind_value(self.store_path.as_deref(), &self.packs)
    }
}

const KIND_COLUMNS: &str = "SELECT stage, kind, required, tenant_data, description, origin, store_path, packs, \
     packs_source, updated_at FROM job_knowledge_kind";

/// Every kind of the job (scoped tenant), by stage then kind.
pub async fn rows(c: &mut PgConnection, job: Uuid) -> ApiResult<Vec<KindRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{KIND_COLUMNS} WHERE job_id = $1 ORDER BY stage, kind"
    )))
    .bind(job)
    .fetch_all(&mut *c)
    .await?)
}

/// One kind of the job.
pub async fn row(
    c: &mut PgConnection,
    job: Uuid,
    stage: &str,
    kind: &str,
) -> ApiResult<Option<KindRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{KIND_COLUMNS} WHERE job_id = $1 AND stage = $2 AND kind = $3"
    )))
    .bind(job)
    .bind(stage)
    .bind(kind)
    .fetch_optional(&mut *c)
    .await?)
}

/// `bindKnowledgeKind`'s write: `store` absent = keep, `Some(None)` = unbind the tenant leaf; `packs` absent = keep,
/// given = these pins (`packs_source = 'binding'`). Only inside the `design::track` closure of the bind.
pub async fn bind_row(
    c: &mut PgConnection,
    job: Uuid,
    stage: &str,
    kind: &str,
    store: Option<Option<String>>,
    packs: Option<Vec<String>>,
    by: &str,
) -> ApiResult<()> {
    let set_store = store.is_some();
    let n = sqlx::query(
        "UPDATE job_knowledge_kind \
            SET store_path = CASE WHEN $4 THEN $5 ELSE store_path END, \
                packs = coalesce($6::text[], packs), \
                packs_source = CASE WHEN $6::text[] IS NULL THEN packs_source ELSE 'binding' END, \
                updated_by = $7, updated_at = clock_timestamp() \
          WHERE job_id = $1 AND stage = $2 AND kind = $3",
    )
    .bind(job)
    .bind(stage)
    .bind(kind)
    .bind(set_store)
    .bind(store.flatten())
    .bind(packs)
    .bind(by)
    .execute(&mut *c)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(kind_not_found(stage, kind));
    }
    Ok(())
}

/// Restore path of [`KnowledgeTarget::set`]: the row holds exactly `(store, packs)` (created as a tenant row when
/// missing). `packs_source` turns `binding` when the pins change.
async fn upsert_value(
    c: &mut PgConnection,
    job: Uuid,
    stage: &str,
    kind: &str,
    store: Option<&str>,
    packs: &[String],
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO job_knowledge_kind (job_id, stage, kind, store_path, packs, updated_by) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (tenant_id, job_id, stage, kind) DO UPDATE \
            SET store_path = EXCLUDED.store_path, packs = EXCLUDED.packs, \
                packs_source = CASE WHEN job_knowledge_kind.packs = EXCLUDED.packs \
                                    THEN job_knowledge_kind.packs_source ELSE 'binding' END, \
                updated_by = EXCLUDED.updated_by, updated_at = clock_timestamp()",
    )
    .bind(job)
    .bind(stage)
    .bind(kind)
    .bind(store)
    .bind(packs)
    .bind(SET_BY)
    .execute(&mut *c)
    .await?;
    Ok(())
}

async fn delete_row(c: &mut PgConnection, job: Uuid, stage: &str, kind: &str) -> ApiResult<()> {
    sqlx::query("DELETE FROM job_knowledge_kind WHERE job_id = $1 AND stage = $2 AND kind = $3")
        .bind(job)
        .bind(stage)
        .bind(kind)
        .execute(&mut *c)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// The design target

/// `knowledge` (D68, R10): which tenant leaf and which platform packs one knowledge kind of a stage reads.
pub struct KnowledgeTarget;

fn job_of(at: Place<'_>) -> ApiResult<Uuid> {
    at.job
        .map(|j| j.id)
        .ok_or_else(|| internal("the knowledge target is read and written at a job place".into()))
}

impl DesignTarget for KnowledgeTarget {
    fn kind(&self) -> &'static str {
        KIND
    }
    fn scope(&self) -> Scope {
        Scope::Job
    }
    fn key(&self, r: &DraftRef) -> String {
        format!("kind:{}:{}", ref_part(r, "stage"), ref_part(r, "kind"))
    }
    fn get<'a>(
        &'a self,
        c: &'a mut PgConnection,
        at: Place<'a>,
        r: &'a DraftRef,
    ) -> BoxFuture<'a, ApiResult<Snap>> {
        Box::pin(async move {
            let job = job_of(at)?;
            let found = row(c, job, ref_part(r, "stage"), ref_part(r, "kind")).await?;
            Ok(found.map(|k| k.value()))
        })
    }
    fn set<'a>(
        &'a self,
        c: &'a mut PgConnection,
        at: Place<'a>,
        r: &'a DraftRef,
        v: &'a Snap,
    ) -> BoxFuture<'a, ApiResult<()>> {
        Box::pin(async move {
            let job = job_of(at)?;
            let (stage, kind) = (ref_part(r, "stage"), ref_part(r, "kind"));
            match v {
                None => delete_row(c, job, stage, kind).await,
                Some(v) => {
                    let (store, packs) = value_parts(v)?;
                    upsert_value(c, job, stage, kind, store.as_deref(), &packs).await
                }
            }
        })
    }
    fn places<'a>(
        &'a self,
        c: &'a mut PgConnection,
        at: Place<'a>,
    ) -> BoxFuture<'a, ApiResult<Option<Vec<DraftRef>>>> {
        Box::pin(async move {
            let job = job_of(at)?;
            let refs: Vec<(String, String)> = sqlx::query_as(
                "SELECT stage, kind FROM job_knowledge_kind WHERE job_id = $1 ORDER BY stage, kind",
            )
            .bind(job)
            .fetch_all(&mut *c)
            .await?;
            Ok(Some(
                refs.iter()
                    .map(|(stage, kind)| kind_ref(stage, kind))
                    .collect(),
            ))
        })
    }
    fn text(&self, v: &Snap, _r: &DraftRef) -> Option<String> {
        Some(value_text(v))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Template seeds and materialise

/// One knowledge kind a template asks a stage for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindSeed {
    /// A stage, or `*` (every stage, D107).
    pub stage: String,
    pub kind: String,
    pub required: bool,
    /// D110: the tenant's own data (frozen packs alone do not satisfy it).
    pub tenant_data: bool,
    pub description: String,
    /// The template's pack pins for the kind (`key@version`, sorted by key, at most [`MAX_PINS`]; PK-1/PK-2).
    pub packs: Vec<String>,
}

/// The pack pins a template sets on a seed's kind (`packs_source = 'template'`): [`KindSeed::packs`].
pub fn template_pack_pins(seed: &KindSeed) -> Vec<String> {
    seed.packs.clone()
}

/// One `stage` / `kind` part as the 0054 CHECKs take it: `1..=max` characters, no `:`, `|` or whitespace.
fn seed_part_ok(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.chars().count())
        && !s.chars().any(|c| c == ':' || c == '|' || c.is_whitespace())
}

/// `(stage, kind)` of a `stage_knowledge_kind` row key `stage|kind` when the 0054 CHECKs accept both parts (stage
/// 1-64 characters, kind 1-128, neither with `:`, `|` or whitespace); `None` otherwise. The layer validator
/// (`agent_model::kinds::split_stage_knowledge_key`) is stricter, so a row saved through it always passes.
pub fn seed_parts(key: &str) -> Option<(&str, &str)> {
    let (stage, kind) = key.split_once('|')?;
    (seed_part_ok(stage, 64) && seed_part_ok(kind, 128)).then_some((stage, kind))
}

/// The kind seeds of a template: the job's effective knowledge kinds over the pinned tags under `sel`
/// ([`template_packs::knowledge`]: D107/D112/D115 — base, industry, each selected department after its archetype,
/// the job; the union over the departments), by key. `required` / `description` / `tenant_data` are the folded
/// kind's. A kind whose key the 0054 CHECKs would refuse ([`seed_parts`]) is skipped with a warning: bad template
/// data never fails job creation or an approve. No industry, no department or no pin: no seeds.
///
/// `packs` = the `knowledge_pack` fold of the pinned tags for the seed's kind ([`packs::template::pins_for`]),
/// minus `job`'s `knowledge_pack` refinement tombstones (none without a job: the compiler's overlay base).
///
/// [`packs::template::pins_for`]: super::packs::template::pins_for
pub async fn template_seeds(
    c: &mut PgConnection,
    pins: &[TemplatePin],
    sel: Option<&Selection>,
    job: Option<&JobRef>,
) -> ApiResult<Vec<KindSeed>> {
    let Some(sel) = sel else {
        return Ok(Vec::new());
    };
    if sel.industry.is_empty() || pins.is_empty() || sel.departments.is_empty() {
        return Ok(Vec::new());
    }
    let knowledge = template_packs::knowledge(&mut *c, pins, sel).await?;
    let mut out = Vec::with_capacity(knowledge.kinds.len());
    for k in &knowledge.kinds {
        let key = k.key();
        if seed_parts(&key).is_none() {
            // a row the 0054 CHECKs would refuse never fails job creation or an approve: skipped, loudly
            tracing::warn!(key = %key, "stage_knowledge_kind key is not a valid stage|kind; skipped");
            continue;
        }
        out.push(KindSeed {
            stage: k.stage.clone(),
            kind: k.kind.clone(),
            required: k.required,
            tenant_data: k.tenant_data,
            description: k.description.clone(),
            packs: Vec::new(),
        });
    }
    if out.is_empty() {
        return Ok(out);
    }
    let refs = template_packs::refs_of(&knowledge);
    let tombstones = match job {
        Some(j) => template_packs::job_tombstones(&mut *c, j.id).await?,
        None => Vec::new(),
    };
    for s in &mut out {
        s.packs = template_packs::pins_for(&refs, &s.stage, &s.kind, &tombstones);
    }
    Ok(out)
}

/// D107: the pack references of the job's draft template (its pins and draft selection) that match none of its
/// effective knowledge kinds — `pack_not_applicable`, listed in the job's knowledge view, never an error.
pub async fn not_applicable_packs(
    c: &mut PgConnection,
    job: &JobRef,
) -> ApiResult<Vec<agent_model::compile::FoldedPack>> {
    Ok(template_knowledge(c, job)
        .await?
        .map(|k| k.not_applicable)
        .unwrap_or_default())
}

/// The knowledge fold of the job's draft template (its pins and draft selection): every pack reference it inherits,
/// each with the layer that set it (base → industry → department, D112/D115), and the `not_applicable` ones. `None`
/// while the job has no draft selection.
pub async fn template_knowledge(
    c: &mut PgConnection,
    job: &JobRef,
) -> ApiResult<Option<agent_model::compile::CompiledKnowledge>> {
    let (pins, sel) = draft_template(&mut *c, job).await?;
    let Some(sel) = sel else {
        return Ok(None);
    };
    Ok(Some(template_packs::knowledge(&mut *c, &pins, &sel).await?))
}

/// Write the template's kinds into the job's working rows (idempotent): a new kind is inserted (`origin = 'base'`,
/// `packs` = [`template_pack_pins`] (the seed's), `packs_source = 'template'`); an existing one keeps its `store_path` and
/// `origin`, takes the template's `required` / `tenant_data` / `description`, and takes its pins only while
/// `packs_source = 'template'` (a `binding` row's pins are never overwritten). This is a PARTIAL upsert: kinds the seed
/// set does not name are left alone, so a caller that is writing a whole template follows it with
/// [`demote_absent_kinds`] ([`materialise_from_template`] does).
pub async fn materialise(tx: &mut PgConnection, job: &JobRef, seeds: &[KindSeed]) -> ApiResult<()> {
    for s in seeds {
        let packs = template_pack_pins(s);
        sqlx::query(
            "INSERT INTO job_knowledge_kind \
                    (job_id, stage, kind, required, tenant_data, description, origin, packs, packs_source, \
                     updated_by) \
             VALUES ($1, $2, $3, $4, $5, $6, 'base', $7, 'template', $8) \
             ON CONFLICT (tenant_id, job_id, stage, kind) DO UPDATE \
                SET required = EXCLUDED.required, tenant_data = EXCLUDED.tenant_data, \
                    description = EXCLUDED.description, \
                    packs = CASE WHEN job_knowledge_kind.packs_source = 'template' \
                                 THEN EXCLUDED.packs ELSE job_knowledge_kind.packs END",
        )
        .bind(job.id)
        .bind(&s.stage)
        .bind(&s.kind)
        .bind(s.required)
        .bind(s.tenant_data)
        .bind(&s.description)
        .bind(packs)
        .bind(SET_BY)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Demote, never delete, the job's kinds the new template no longer names (`seeds`): `required = false`, and
/// `packs = '{}'` only while `packs_source = 'template'` (the old template's pins). A `binding` row keeps its packs —
/// they are the tenant's own choice — and every row keeps its `store_path`, `origin` and `tenant_data`, so a later
/// template that asks for the kind again finds the tenant's binding intact. A row that is already demoted and free of
/// template pins is not touched (idempotent). A seed's stage `*` covers every stage of its kind (D107: an archetype
/// kind is folded as `*|<kind>`), so a concrete row a wildcard seed still names is kept. An empty seed list means the
/// job has no template to compare against (no selection, no pins, or unreadable template data), so nothing is
/// demoted — otherwise `unnest` of two empty arrays would demote every row. The second step of
/// [`materialise_from_template`].
pub async fn demote_absent_kinds(
    tx: &mut PgConnection,
    job: &JobRef,
    seeds: &[KindSeed],
) -> ApiResult<()> {
    if seeds.is_empty() {
        return Ok(());
    }
    let stages: Vec<String> = seeds.iter().map(|s| s.stage.clone()).collect();
    let kinds: Vec<String> = seeds.iter().map(|s| s.kind.clone()).collect();
    sqlx::query(
        "UPDATE job_knowledge_kind k \
            SET required = false, \
                packs = CASE WHEN k.packs_source = 'template' THEN '{}'::text[] ELSE k.packs END, \
                updated_by = $2, updated_at = clock_timestamp() \
          WHERE k.job_id = $1 \
            AND (k.required OR (k.packs_source = 'template' AND cardinality(k.packs) > 0)) \
            AND NOT EXISTS (SELECT 1 FROM unnest($3::text[], $4::text[]) AS s(stage, kind) \
                            WHERE s.kind = k.kind AND (s.stage = '*' OR s.stage = k.stage))",
    )
    .bind(job.id)
    .bind(SET_BY)
    .bind(stages.as_slice())
    .bind(kinds.as_slice())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// [`template_seeds`] then [`materialise`] then [`demote_absent_kinds`]: the job-creation hook's call and every stack
/// change (a moved target, an adopted pin set). The seeds are the new template's kinds; the kinds it no longer asks for
/// are demoted, never deleted, so a move to another department cannot leave a stale `required` kind blocking
/// readiness.
pub async fn materialise_from_template(
    tx: &mut PgConnection,
    job: &JobRef,
    pins: &[TemplatePin],
    sel: Option<&Selection>,
) -> ApiResult<()> {
    let seeds = template_seeds(&mut *tx, pins, sel, Some(job)).await?;
    materialise(&mut *tx, job, &seeds).await?;
    demote_absent_kinds(tx, job, &seeds).await
}

/// After a `knowledge_pack` refinement tombstone of `job` was written or removed (`overlay_key` =
/// `stage|kind|pack_key`, either part may be `*`): the template-sourced pins of the kinds that key covers follow the
/// template again (the job's draft pins and selection; its tombstones as they are now). Runs inside the overlay
/// write's `design::track` closure (tests/design_antidrift.rs: this module is the kind's targets module). `binding`
/// rows and kinds the template does not seed are left alone; a key that is not a `knowledge_pack` key changes nothing.
pub async fn refresh_template_packs(
    c: &mut PgConnection,
    job: &JobRef,
    overlay_key: &str,
) -> ApiResult<()> {
    let Some((stage, kind, _)) = knowledge_pack::split_key(overlay_key) else {
        return Ok(());
    };
    let any = knowledge_pack::ANY;
    let (pins, sel) = draft_template(&mut *c, job).await?;
    let seeds = template_seeds(&mut *c, &pins, sel.as_ref(), Some(job)).await?;
    for s in seeds
        .iter()
        .filter(|s| (stage == any || s.stage == stage) && (kind == any || s.kind == kind))
    {
        sqlx::query(
            "UPDATE job_knowledge_kind SET packs = $4, updated_by = $5, updated_at = clock_timestamp() \
              WHERE job_id = $1 AND stage = $2 AND kind = $3 AND packs_source = 'template' \
                AND packs IS DISTINCT FROM $4",
        )
        .bind(job.id)
        .bind(&s.stage)
        .bind(&s.kind)
        .bind(&s.packs)
        .bind(SET_BY)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

/// The job's pins (`jobs.pins`) and draft selection (`job_target.selection`).
async fn draft_template(
    c: &mut PgConnection,
    job: &JobRef,
) -> ApiResult<(Vec<TemplatePin>, Option<Selection>)> {
    let pins: Value = sqlx::query_scalar("SELECT pins FROM jobs WHERE id = $1")
        .bind(job.id)
        .fetch_one(&mut *c)
        .await?;
    let pins: Vec<TemplatePin> = serde_json::from_value(pins)
        .map_err(|e| internal(format!("jobs.pins of {} is unreadable: {e}", job.key)))?;
    let sel = stored_selection(&mut *c, job).await?;
    Ok((pins, sel))
}

/// `job_target.selection` of the job (`None` without a row or a selection).
async fn stored_selection(c: &mut PgConnection, job: &JobRef) -> ApiResult<Option<Selection>> {
    let stored: Option<Option<Value>> =
        sqlx::query_scalar("SELECT selection FROM job_target WHERE job_id = $1")
            .bind(job.id)
            .fetch_optional(&mut *c)
            .await?;
    stored
        .flatten()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| internal(format!("job_target.selection is unreadable: {e}")))
}

/// The B2 `PinsAdopted` hook (§0 R9): adopted pins re-materialise the job's kinds from the new template tags. The
/// seeds are recomputed over the NEW pins, so template-sourced pack pins follow the adopted tags' `knowledge_pack`
/// rows, minus the job's `knowledge_pack` tombstones (which survive an adopt: their key has no version, PK-2).
pub struct Rematerialise;

/// [`Rematerialise`] as `AppState.pins_adopted` holds it.
pub fn pins_adopted_hook() -> Arc<dyn PinsAdopted> {
    Arc::new(Rematerialise)
}

impl PinsAdopted for Rematerialise {
    fn on_pins_adopted<'a>(
        &'a self,
        c: &'a mut PgConnection,
        job: &'a JobRef,
        _old: &'a [TemplatePin],
        new: &'a [TemplatePin],
        _compiled: &'a Compiled,
    ) -> BoxFuture<'a, ApiResult<()>> {
        Box::pin(async move {
            let sel = stored_selection(&mut *c, job).await?;
            materialise_from_template(c, job, new, sel.as_ref()).await
        })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The platform-pack cache (R10)

/// One `platform_pack` row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct CachedPack {
    pub pack_key: String,
    pub version: i32,
    pub root_id: Uuid,
    pub published_at: Option<DateTime<Utc>>,
    pub listed: bool,
    pub checked_at: DateTime<Utc>,
    pub unreadable_at: Option<DateTime<Utc>>,
    /// The platform owner's classification (PK-5): `published | retired | draft | missing`; `None` = not classified.
    pub state: Option<String>,
    /// The tenant's exclusion prefix that hides the pack (PK-10); `None` = not excluded.
    pub excluded_by: Option<String>,
}

impl CachedPack {
    pub fn pin(&self) -> String {
        format!("{}@{}", self.pack_key, self.version)
    }

    /// Known unsearchable without asking strata again: marked unreadable, excluded, or classified missing / draft.
    pub fn unusable(&self) -> bool {
        self.unreadable_at.is_some()
            || self.excluded_by.is_some()
            || matches!(self.state.as_deref(), Some("missing" | "draft"))
    }
}

/// Every cached pack of the scoped tenant, by key then version.
pub async fn cached_packs(c: &mut PgConnection) -> ApiResult<Vec<CachedPack>> {
    Ok(sqlx::query_as(
        "SELECT pack_key, version, root_id, published_at, listed, checked_at, unreadable_at, state, excluded_by \
           FROM platform_pack ORDER BY pack_key, version",
    )
    .fetch_all(&mut *c)
    .await?)
}

/// The number of cached leaves (`platform_pack_leaf`) per pin `"<key>@<version>"` of the scoped tenant.
pub async fn cached_leaf_counts(c: &mut PgConnection) -> ApiResult<BTreeMap<String, i64>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT pack_key || '@' || version::text, count(*) FROM platform_pack_leaf GROUP BY pack_key, version",
    )
    .fetch_all(&mut *c)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The packs of a listing the tenant may pin: not retired, with a well-formed key.
pub fn pinnable(listing: &[PlatformPack]) -> impl Iterator<Item = &PlatformPack> {
    listing
        .iter()
        .filter(|p| p.retired_at.is_none() && p.version >= 1 && valid_pack_key(&p.key))
}

/// Write one `GET /api/platform/packs` answer into the cache: each listed pack upserted `listed = true` (an earlier
/// unreadable mark is cleared: the tenant may read it again), every other cached pack of the tenant `listed = false`.
pub async fn record_listing(
    c: &mut PgConnection,
    tenant: Uuid,
    listing: &[PlatformPack],
) -> ApiResult<()> {
    let mut pins: Vec<String> = Vec::new();
    for p in pinnable(listing) {
        let published: Option<DateTime<Utc>> = p
            .published_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        sqlx::query(
            "INSERT INTO platform_pack (tenant_id, pack_key, version, root_id, published_at, listed, checked_at) \
             VALUES ($1, $2, $3, $4, $5, true, clock_timestamp()) \
             ON CONFLICT (tenant_id, pack_key, version) DO UPDATE \
                SET root_id = EXCLUDED.root_id, published_at = EXCLUDED.published_at, listed = true, \
                    checked_at = EXCLUDED.checked_at, unreadable_at = NULL",
        )
        .bind(tenant)
        .bind(&p.key)
        .bind(p.version)
        .bind(p.root_id.0)
        .bind(published)
        .execute(&mut *c)
        .await?;
        pins.push(format!("{}@{}", p.key, p.version));
    }
    sqlx::query(
        "UPDATE platform_pack SET listed = false, checked_at = clock_timestamp() \
          WHERE NOT (pack_key || '@' || version::text = ANY($1::text[]))",
    )
    .bind(pins)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// R11: pins a query found unreadable (`listed = false`, `unreadable_at = now()`; an earlier mark is kept).
pub async fn mark_unreadable(c: &mut PgConnection, pins: &[String]) -> ApiResult<()> {
    if pins.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE platform_pack SET listed = false, unreadable_at = coalesce(unreadable_at, clock_timestamp()) \
          WHERE pack_key || '@' || version::text = ANY($1::text[])",
    )
    .bind(pins)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The newest pinnable version of `pin`'s key when it is newer than the pin (`"<key>@<v>"`, R10 D3: shown, never
/// applied).
pub fn newer_of(pin: &str, listed: &[(String, i32)]) -> Option<String> {
    let p = parse_pin(pin)?;
    listed
        .iter()
        .filter(|(k, v)| *k == p.key && *v > p.version)
        .map(|(_, v)| *v)
        .max()
        .map(|v| format!("{}@{v}", p.key))
}

// ---------------------------------------------------------------------------------------------------------------
// Leaf sets and the kind-scoped search (R10/R11, PK-7, PK-8)

/// What a kind searches: its tenant leaf (the strata store of the job's pinned generation) and its pinned packs
/// resolved to their leaves (PK-7).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeafSet {
    /// The tenant leaf's strata store in the job's pinned generation (`None` = unbound there).
    pub tenant: Option<StrataStoreId>,
    /// The tenant leaf's agent store id (`None` = no store bound, or its path is no leaf of the tree).
    pub tenant_store: Option<Uuid>,
    /// The pins with leaves to search, or known unsearchable (`unreadable`), in pin order.
    pub packs: Vec<PackLeaves>,
    /// Pins with no leaves in the design's source (snapshot or cache) and not known unsearchable: reported degraded
    /// (a draft search refreshes them from strata once first).
    pub unresolved: Vec<String>,
}

impl LeafSet {
    /// Nothing to send strata: no tenant leaf and no pack with a leaf to search.
    pub fn is_empty(&self) -> bool {
        self.tenant.is_none() && !self.packs.iter().any(PackLeaves::live)
    }

    /// Every pin of the set (`packs` then `unresolved`).
    pub fn pins(&self) -> Vec<String> {
        self.packs
            .iter()
            .map(|p| p.pin.clone())
            .chain(self.unresolved.iter().cloned())
            .collect()
    }
}

/// The leaf store at `path` (keys root-first joined by `/`), if the tree has one.
pub fn leaf_by_path<'s>(stores: &'s [StoreRow], path: &str) -> Option<&'s StoreRow> {
    stores
        .iter()
        .find(|s| s.is_leaf() && stores::path_of(stores, s.id).join("/") == path)
}

/// `(pin, leaf)` rows, grouped per pin by [`group_leaves`].
type PinLeaf = (String, Uuid);

fn group_leaves(rows: Vec<PinLeaf>) -> BTreeMap<String, Vec<StrataStoreId>> {
    let mut out: BTreeMap<String, Vec<StrataStoreId>> = BTreeMap::new();
    for (pin, leaf) in rows {
        out.entry(pin).or_default().push(StrataStoreId(leaf));
    }
    out
}

/// The leaves release `release` of `job` snapshotted for `pins` (`release_pack_leaf`, immutable), by leaf id.
async fn release_leaves(
    c: &mut PgConnection,
    job: Uuid,
    release: &str,
    pins: &[String],
) -> ApiResult<BTreeMap<String, Vec<StrataStoreId>>> {
    let rows: Vec<PinLeaf> = sqlx::query_as(
        "SELECT pin, leaf_id FROM release_pack_leaf \
          WHERE job_id = $1 AND release_id = $2 AND pin = ANY($3::text[]) ORDER BY pin, leaf_id",
    )
    .bind(job)
    .bind(release)
    .bind(pins)
    .fetch_all(&mut *c)
    .await?;
    Ok(group_leaves(rows))
}

/// The cached leaves of `pins` (`platform_pack_leaf`, the tenant's last `…/stores` answers), by leaf id.
async fn cached_leaves(
    c: &mut PgConnection,
    pins: &[String],
) -> ApiResult<BTreeMap<String, Vec<StrataStoreId>>> {
    let rows: Vec<PinLeaf> = sqlx::query_as(
        "SELECT pack_key || '@' || version::text AS pin, leaf_id FROM platform_pack_leaf \
          WHERE pack_key || '@' || version::text = ANY($1::text[]) ORDER BY pack_key, version, leaf_id",
    )
    .bind(pins)
    .fetch_all(&mut *c)
    .await?;
    Ok(group_leaves(rows))
}

/// The release a design reads pack leaves from: `Release(id)` itself, `Live` the job's current release (`None` =
/// never released), `Draft` the job's newest release (the fallback for pins the cache has no leaves of: published
/// packs never change per `key@version`, T4's cached-pin rule).
async fn leaf_release(
    c: &mut PgConnection,
    job: &JobRef,
    of: &DesignOf,
) -> ApiResult<Option<String>> {
    Ok(match of {
        DesignOf::Release(id) => Some(id.clone()),
        DesignOf::Live => sqlx::query_scalar::<_, Option<String>>(
            "SELECT current_release_id FROM jobs WHERE id = $1",
        )
        .bind(job.id)
        .fetch_optional(&mut *c)
        .await?
        .flatten(),
        DesignOf::Draft => {
            sqlx::query_scalar::<_, String>(
                "SELECT release_id FROM job_release WHERE job_id = $1 AND state <> 'withdrawn' \
              ORDER BY approved_at DESC, release_id DESC LIMIT 1",
            )
            .bind(job.id)
            .fetch_optional(&mut *c)
            .await?
        }
    })
}

/// The leaf set of `(stage, kind)` in the job's design `of` (404 `kind_not_found` when the design has no such kind),
/// PK-7: the pins of `of` resolved to leaves from `release_pack_leaf` of the release (`Release(id)`; `Live` = the
/// current release, none when never released) or from the tenant's leaf cache `platform_pack_leaf` (`Draft`, then
/// the job's newest release for a pin the cache has no leaves of). A pin the cache marks unreadable or excluded
/// (`platform_pack.unreadable_at` / `excluded_by`) is `unreadable` (left out up front); a draft pin without leaves
/// that the cache knows is unsearchable (also classified missing / draft) too; any other pin without leaves is
/// `unresolved`.
pub async fn leaf_set(
    c: &mut PgConnection,
    reg: &Registry,
    job: &JobRef,
    stage: &str,
    kind: &str,
    of: &DesignOf,
) -> ApiResult<LeafSet> {
    let r = kind_ref(stage, kind);
    let Some(v) = design::value(&mut *c, reg, job, of, KIND, &r).await? else {
        return Err(kind_not_found(stage, kind));
    };
    let (store, packs) = value_parts(&v)?;
    let tenant_store = match store {
        Some(path) => {
            let all = stores::all(&mut *c).await?;
            leaf_by_path(&all, &path).map(|s| s.id)
        }
        None => None,
    };
    // T4a: the strata store of the job's pinned generation in `of` (what readiness and analytics read too)
    let tenant = match tenant_store {
        Some(id) => generations::strata_for(&mut *c, job, id, of).await?,
        None => None,
    };
    let mut out = LeafSet {
        tenant,
        tenant_store,
        ..LeafSet::default()
    };
    if packs.is_empty() {
        return Ok(out);
    }
    let cache: BTreeMap<String, CachedPack> = cached_packs(&mut *c)
        .await?
        .into_iter()
        .map(|p| (p.pin(), p))
        .collect();
    let release = leaf_release(&mut *c, job, of).await?;
    let mut leaves = match of {
        DesignOf::Draft => cached_leaves(&mut *c, &packs).await?,
        DesignOf::Live | DesignOf::Release(_) => BTreeMap::new(),
    };
    let missing: Vec<String> = packs
        .iter()
        .filter(|p| !leaves.contains_key(*p))
        .cloned()
        .collect();
    if let Some(rel) = release.as_deref()
        && !missing.is_empty()
    {
        leaves.extend(release_leaves(&mut *c, job.id, rel, &missing).await?);
    }
    for pin in packs {
        let cached = cache.get(&pin);
        let marked = cached.is_some_and(|p| p.unreadable_at.is_some() || p.excluded_by.is_some());
        match leaves.remove(&pin) {
            Some(l) => out.packs.push(PackLeaves {
                pin,
                leaves: l,
                unreadable: marked,
            }),
            None if *of == DesignOf::Draft && cached.is_some_and(CachedPack::unusable) => {
                out.packs.push(PackLeaves {
                    pin,
                    leaves: Vec::new(),
                    unreadable: true,
                });
            }
            None => out.unresolved.push(pin),
        }
    }
    Ok(out)
}

/// PK-8: the tenant's `supersedes` topic keys of the tenant leaf `store` (agent store id): the union over the
/// enabled sources writing into it and its direct uploads, sorted and deduplicated.
pub async fn tenant_supersedes(c: &mut PgConnection, store: Uuid) -> ApiResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT k FROM ( \
             SELECT unnest(supersedes) AS k FROM source WHERE enabled AND target_store_id = $1 \
             UNION ALL \
             SELECT unnest(supersedes) FROM knowledge_upload WHERE store_id = $1) s \
          ORDER BY k",
    )
    .bind(store)
    .fetch_all(&mut *c)
    .await?)
}

/// PK-8: the request's `supersedes` with the tenant's added, sorted and deduplicated. `None` when both are empty
/// (nothing is sent). Fails loud, never truncates: a request key that is not a topic key
/// (crate::knowledge::topic_keys) is 422 `invalid_supersedes`, and a merged set over strata's 32 keys
/// (`MAX_SUPERSEDES`) is 422 `supersedes_limit` (dropping keys would silently drop tenant overrides).
pub fn merge_supersedes(
    req: Option<&[String]>,
    tenant: &[String],
) -> ApiResult<Option<Vec<String>>> {
    let req = check_request_supersedes(req)?;
    let mut all: Vec<String> = req
        .into_iter()
        .chain(tenant.iter().map(|k| k.trim().to_string()))
        .filter(|k| !k.is_empty())
        .collect();
    all.sort();
    all.dedup();
    if all.len() > super::sources::MAX_SUPERSEDES {
        return Err(ApiError::Unprocessable(
            "supersedes_limit",
            format!(
                "The request's supersedes and this kind's tenant supersedes together name {} topic keys; at most {} \
                 can be sent. Supersede fewer topics in the request or in this kind's sources and uploads.",
                all.len(),
                super::sources::MAX_SUPERSEDES
            ),
        ));
    }
    Ok((!all.is_empty()).then_some(all))
}

/// The request's own `supersedes` through the shared validator (crate::knowledge::topic_keys): trimmed, sorted,
/// deduplicated; blank entries are ignored (they were never sent). 422 `invalid_supersedes` naming the rule.
pub fn check_request_supersedes(req: Option<&[String]>) -> ApiResult<Vec<String>> {
    let keys = req
        .unwrap_or_default()
        .iter()
        .map(|k| k.as_str())
        .filter(|k| !k.trim().is_empty());
    super::topic_keys::normalize("supersedes", keys)
        .map_err(|m| ApiError::Unprocessable("invalid_supersedes", m))
}

/// The leaf set and the tenant supersedes of `(stage, kind)`, read in one short scoped transaction (PK-8: the same
/// transaction as the leaf set), committed before returning.
async fn read_set(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    stage: &str,
    kind: &str,
    of: &DesignOf,
) -> ApiResult<(LeafSet, Vec<String>)> {
    let mut tx = begin_scoped(&st.db, tenant).await?;
    let set = leaf_set(&mut tx, &st.design, job, stage, kind, of).await?;
    let sup = match set.tenant_store {
        Some(s) => tenant_supersedes(&mut tx, s).await?,
        None => Vec::new(),
    };
    tx.commit().await?;
    Ok((set, sup))
}

/// The kind-scoped search (B4's entry point, R10/R11, PK-7/PK-8): the leaf set of `(stage, kind)` in `of`, searched
/// with `req` as `leaf_ids` (never `root_id` / `root_ids`), its `supersedes` widened by the tenant's (PK-8). In the
/// draft, pins the cache has no leaves of are refreshed from strata once ([`resolve::refresh_pins`], no transaction
/// open; a failure is logged and the pins degrade). An empty set makes no strata call. Pinned packs strata finds
/// unreadable degrade the answer (never fail it, however many): each pin is marked in the cache (also when the search
/// then fails for another reason), counted (`agent_knowledge_pack_unavailable_total{pack}`) and listed in
/// `degraded`, as are pins without leaves. Only the tenant leaf being unreadable (or any other strata error) fails
/// the search. No transaction is held across a strata call.
pub async fn search(
    st: &AppState,
    tenant: Uuid,
    job: &JobRef,
    stage: &str,
    kind: &str,
    of: &DesignOf,
    req: &QueryReq,
) -> ApiResult<LeafSetAnswer> {
    // refused before any read or strata call: a bad key would only become strata's 400
    check_request_supersedes(req.supersedes.as_deref())?;
    let (mut set, mut sup) = read_set(st, tenant, job, stage, kind, of).await?;
    // a draft pin the cache is cold for and the refresh could not warm: searched without, named in `cold`
    let mut cold_draft = false;
    if *of == DesignOf::Draft && !set.unresolved.is_empty() {
        match resolve::refresh_pins(st, tenant, &set.unresolved).await {
            Ok(()) => {
                let asked = set.unresolved.clone();
                (set, sup) = read_set(st, tenant, job, stage, kind, of).await?;
                // still nothing to search after a good refresh: strata cannot read it; skip the refresh next time
                let gone: Vec<String> = set
                    .unresolved
                    .iter()
                    .chain(set.packs.iter().filter(|p| !p.live()).map(|p| &p.pin))
                    .filter(|p| asked.contains(*p))
                    .cloned()
                    .collect();
                if !gone.is_empty()
                    && let Err(e) = mark_fresh(st, tenant, &gone).await
                {
                    tracing::error!(tenant = %tenant, pins = ?gone, error = %e, "knowledge_pack_unreadable_mark_failed");
                }
            }
            Err(e) => {
                tracing::warn!(tenant = %tenant, pins = ?set.unresolved, code = e.code(),
                               "knowledge_pack_refresh_failed; searching without them");
                cold_draft = true;
            }
        }
    }
    if set.is_empty() {
        let mut degraded: Vec<String> = set.packs.into_iter().map(|p| p.pin).collect();
        let mut cold = Vec::new();
        if cold_draft {
            cold = set.unresolved;
        } else {
            degraded.extend(set.unresolved);
        }
        return Ok(LeafSetAnswer {
            degraded,
            cold,
            ..LeafSetAnswer::default()
        });
    }
    let mut tx = begin_scoped(&st.db, tenant).await?;
    let b = strata::bind_gate(st, &mut tx, tenant, Service::Rag).await?;
    tx.commit().await?;
    let p = b.into_plane(st).await?;
    let mut req = req.clone();
    req.supersedes = merge_supersedes(req.supersedes.as_deref(), &sup)?;
    let run = stores::query_leaf_set(&st.http, &p, set.tenant, &set.packs, &req).await;
    // marked on every path, the failed one included, so the next search leaves them out up front
    let fresh: Vec<String> = set
        .packs
        .iter()
        .filter(|k| k.live() && run.degraded.contains(&k.pin))
        .map(|k| k.pin.clone())
        .collect();
    if !fresh.is_empty()
        && let Err(e) = mark_fresh(st, tenant, &fresh).await
    {
        // the cache only saves the next search a failing first try; the answer stands
        tracing::error!(tenant = %tenant, pins = ?fresh, error = %e, "knowledge_pack_unreadable_mark_failed");
    }
    let mut answer = run.into_answer()?;
    answer.searched = set
        .packs
        .iter()
        .filter(|k| k.live() && !answer.degraded.contains(&k.pin))
        .map(|k| k.pin.clone())
        .collect();
    if cold_draft {
        answer.cold = set.unresolved;
    } else {
        answer.degraded.extend(set.unresolved);
    }
    Ok(answer)
}

async fn mark_fresh(st: &AppState, tenant: Uuid, pins: &[String]) -> ApiResult<()> {
    let mut tx = begin_scoped(&st.db, tenant).await?;
    mark_unreadable(&mut tx, pins).await?;
    tx.commit().await?;
    Ok(())
}

/// The platform packs the tenant may pin now (strata_rag `GET /api/platform/packs`; platform knowledge off = `[]`),
/// written to the cache. No transaction is held across the call.
pub async fn refresh_packs(st: &AppState, tenant: Uuid) -> ApiResult<Vec<PlatformPack>> {
    let mut tx = begin_scoped(&st.db, tenant).await?;
    let b = strata::bind_gate(st, &mut tx, tenant, Service::Rag).await?;
    tx.commit().await?;
    let p = b.into_plane(st).await?;
    let listing = rag::platform_packs(&st.http, &p).await?;
    let mut tx = begin_scoped(&st.db, tenant).await?;
    record_listing(&mut tx, tenant, &listing).await?;
    tx.commit().await?;
    Ok(listing)
}

// ---------------------------------------------------------------------------------------------------------------
// Boot backfill (review I4)

/// The advisory lock that serialises replicas booting at once (the second finds nothing left to do).
const BACKFILL_LOCK: &str = "agent.knowledge.kinds_backfill";
/// The longest a tenant's backfill waits for a lock (the advisory lock, a job row a serving replica holds).
const BACKFILL_LOCK_TIMEOUT: &str = "5s";

/// What [`backfill`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backfilled {
    /// Jobs that got kinds.
    pub jobs: usize,
    /// Kinds written.
    pub kinds: usize,
    /// Tenants that failed (logged; the next boot retries them).
    pub failed_tenants: usize,
}

/// A job [`backfill`] looks at: one with no knowledge kind yet.
#[derive(sqlx::FromRow)]
struct BareJob {
    id: Uuid,
    key: String,
    pins: Value,
    template_layer: Option<String>,
    template_version: Option<i32>,
    selection: Option<Value>,
}

/// Jobs created before B3 have no `job_knowledge_kind` rows (kinds are materialised at job creation and on adopted
/// pins only): every job of every tenant that has none gets its template's kinds ([`materialise_from_template`] with
/// the job's pins and its stored selection, else the template's default one). Idempotent: a job with any kind row is
/// never touched, and one whose template asks for no kind stays without. Runs at boot after migrations and BEFORE
/// `design::coverage::backfill`, so the rows it writes are what that backfill copies into the job's older baseline
/// and releases (no phantom draft change). Per tenant: one RLS-scoped transaction under an advisory lock, every lock
/// wait bounded by `lock_timeout`; a failing tenant is logged (`knowledge_kinds_backfill_failed`), counted and
/// skipped. Never fails the boot.
pub async fn backfill(db: &sqlx::PgPool) -> Backfilled {
    let mut out = Backfilled::default();
    let tenants = match list_tenants(db).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "knowledge_kinds_backfill_tenants_unreadable");
            return out;
        }
    };
    for tenant in tenants {
        match backfill_tenant(db, tenant).await {
            Ok((jobs, kinds)) => {
                out.jobs += jobs;
                out.kinds += kinds;
            }
            Err(e) => {
                tracing::error!(tenant = %tenant, error = %e, "knowledge_kinds_backfill_failed");
                out.failed_tenants += 1;
            }
        }
    }
    tracing::info!(
        jobs = out.jobs,
        kinds = out.kinds,
        failed_tenants = out.failed_tenants,
        "knowledge_kinds_backfill"
    );
    out
}

/// Every tenant (`agent_list_tenants()` is granted to `agent_platform` alone, 0031).
async fn list_tenants(db: &sqlx::PgPool) -> ApiResult<Vec<Uuid>> {
    let mut tx = crate::platform_db::begin_platform(db).await?;
    let tenants: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM agent_list_tenants()")
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(tenants)
}

/// One tenant: `(jobs that got kinds, kinds written)`. Rolled back (on drop) when anything fails.
async fn backfill_tenant(db: &sqlx::PgPool, tenant: Uuid) -> ApiResult<(usize, usize)> {
    let mut tx = begin_scoped(db, tenant).await?;
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(BACKFILL_LOCK_TIMEOUT)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(BACKFILL_LOCK)
        .execute(&mut *tx)
        .await?;
    // the job rows locked as `design::track` locks them, so a tracked write on a serving replica cannot interleave
    let jobs: Vec<BareJob> = sqlx::query_as(
        "SELECT j.id, j.key, j.pins, j.template_layer, j.template_version, t.selection \
           FROM jobs j LEFT JOIN job_target t ON t.job_id = j.id \
          WHERE j.status = 'active' \
            AND NOT EXISTS (SELECT 1 FROM job_knowledge_kind k WHERE k.job_id = j.id) \
          ORDER BY j.id FOR UPDATE OF j",
    )
    .fetch_all(&mut *tx)
    .await?;
    let (mut done, mut written) = (0, 0);
    for j in jobs {
        let pins: Vec<TemplatePin> = serde_json::from_value(j.pins)
            .map_err(|e| internal(format!("jobs.pins of {} is unreadable: {e}", j.key)))?;
        let sel: Option<Selection> = match j.selection {
            Some(v) => Some(serde_json::from_value(v).map_err(|e| {
                internal(format!(
                    "job_target.selection of {} is unreadable: {e}",
                    j.key
                ))
            })?),
            None => match (j.template_layer.as_deref(), j.template_version) {
                (Some(layer), Some(version)) => {
                    design::default_selection(&mut tx, layer, version).await?
                }
                _ => None,
            },
        };
        let job = JobRef {
            id: j.id,
            key: j.key,
        };
        let seeds = template_seeds(&mut tx, &pins, sel.as_ref(), Some(&job)).await?;
        if seeds.is_empty() {
            continue;
        }
        materialise(&mut tx, &job, &seeds).await?;
        done += 1;
        written += seeds.len();
    }
    tx.commit().await?;
    Ok((done, written))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_follow_the_check() {
        for ok in [
            "base@1",
            "industry/retail@2",
            "a-b_c/d@999999999",
            "a/b/c/d/e/f@3",
        ] {
            assert!(parse_pin(ok).is_some(), "{ok}");
        }
        for bad in [
            "base",
            "base@0",
            "base@01",
            "base@1000000000",
            "Base@1",
            "@1",
            "a//b@1",
            "a/b/c/d/e/f/g@1",
            "base@x",
            "base@",
            "ba se@1",
        ] {
            assert!(parse_pin(bad).is_none(), "{bad}");
        }
        assert_eq!(
            parse_pin("industry/retail@2"),
            Some(PackPin {
                key: "industry/retail".into(),
                version: 2
            })
        );
    }

    #[test]
    fn check_pins_sorts_and_refuses() {
        let got = check_pins(&["z@1".to_string(), "base@2".to_string()]).unwrap();
        assert_eq!(
            got.iter().map(PackPin::pin).collect::<Vec<_>>(),
            ["base@2", "z@1"]
        );
        assert_eq!(
            check_pins(&["base@1".to_string(), "base@2".to_string()])
                .unwrap_err()
                .code(),
            "invalid_pack"
        );
        let many: Vec<String> = (0..17).map(|i| format!("p{i}@1")).collect();
        assert_eq!(check_pins(&many).unwrap_err().code(), "invalid_pack");
        assert!(check_pins(&many[..16]).is_ok());
    }

    #[test]
    fn value_text_names_store_and_pins() {
        assert_eq!(value_text(&None), "unbound");
        assert_eq!(value_text(&Some(kind_value(None, &[]))), "unbound");
        assert_eq!(
            value_text(&Some(kind_value(
                Some("faq/policy"),
                &["base@1".to_string(), "industry/retail@2".to_string()]
            ))),
            "faq/policy + base@1 + industry/retail@2"
        );
    }

    #[test]
    fn seed_parts_follow_the_0054_checks() {
        assert_eq!(
            seed_parts("support|tariff.sheet"),
            Some(("support", "tariff.sheet"))
        );
        let stage64 = format!("{}|faq", "s".repeat(64));
        assert!(seed_parts(&stage64).is_some());
        let kind128 = format!("support|{}", "k".repeat(128));
        assert!(seed_parts(&kind128).is_some());
        let stage65 = format!("{}|faq", "s".repeat(65));
        let kind129 = format!("support|{}", "k".repeat(129));
        for bad in [
            "support",
            "|faq",
            "support|",
            "support:returns|faq",
            "a|b|c",
            "support|faq:x",
            "sup port|faq",
            "support|faq\tx",
            stage65.as_str(),
            kind129.as_str(),
        ] {
            assert_eq!(seed_parts(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn newer_is_the_highest_listed_version_above_the_pin() {
        let listed = [
            ("base".to_string(), 1),
            ("base".to_string(), 3),
            ("base".to_string(), 2),
            ("other".to_string(), 9),
        ];
        assert_eq!(newer_of("base@1", &listed).as_deref(), Some("base@3"));
        assert_eq!(newer_of("base@3", &listed), None);
        assert_eq!(newer_of("gone@1", &listed), None);
    }

    #[test]
    fn supersedes_merge_is_sorted_deduplicated_and_fails_loud() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let code = |r: ApiResult<Option<Vec<String>>>| r.unwrap_err().code().to_string();
        assert_eq!(
            merge_supersedes(None, &[]).unwrap(),
            None,
            "nothing to send"
        );
        assert_eq!(
            merge_supersedes(Some(&s(&[])[..]), &s(&[" "])).unwrap(),
            None
        );
        assert_eq!(
            merge_supersedes(
                Some(&s(&["hr/leave", "faq/returns"])[..]),
                &s(&["faq/returns", "hr/a"])
            )
            .unwrap(),
            Some(s(&["faq/returns", "hr/a", "hr/leave"]))
        );
        assert_eq!(
            merge_supersedes(None, &s(&["x"])).unwrap(),
            Some(s(&["x"])),
            "the tenant's keys alone are sent"
        );
        let many: Vec<String> = (0..40).map(|i| format!("k{i:02}")).collect();
        // exactly 32 merged keys pass; 33 fail loud, nothing is dropped
        assert_eq!(
            merge_supersedes(Some(&many[..16]), &many[16..32])
                .unwrap()
                .map(|v| v.len()),
            Some(32)
        );
        assert_eq!(
            code(merge_supersedes(Some(&many[..20]), &many[20..])),
            "supersedes_limit"
        );
        assert_eq!(
            code(merge_supersedes(Some(&many[..1]), &many[..33])),
            "supersedes_limit",
            "the tenant's set alone over the limit is refused, not truncated"
        );
        // the request's keys go through the shared topic-key validator
        for bad in ["Hours", "a b", "hr:leave"] {
            assert_eq!(
                code(merge_supersedes(Some(&s(&[bad])[..]), &[])),
                "invalid_supersedes",
                "{bad:?}"
            );
        }
        assert_eq!(
            code(merge_supersedes(Some(&many[..33]), &[])),
            "invalid_supersedes",
            "the request alone past 32 keys"
        );
    }

    #[test]
    fn locale_tags_accept_language_and_resolution_follow_the_job_languages() {
        assert_eq!(language_tag("de-DE").as_deref(), Some("de"));
        assert_eq!(language_tag(" zh_CN ").as_deref(), Some("zh"));
        assert_eq!(language_tag("und").as_deref(), Some("und"));
        assert_eq!(language_tag("e"), None);
        assert_eq!(language_tag("english!"), None);
        assert_eq!(language_tag(""), None);

        assert_eq!(
            accept_language_tags("fr-CA, fr;q=0.9, en;q=0.5, de;q=0, nl;q=0.8"),
            ["fr", "nl", "en"]
        );

        let served: Vec<String> = ["en", "nl", "de", "fr"]
            .into_iter()
            .map(str::to_string)
            .collect();
        // explicit served locale wins, case/subtag normalised
        assert_eq!(resolve_locale(Some("DE-de"), None, &served), "de");
        // explicit unserved locale falls back to Accept-Language
        assert_eq!(
            resolve_locale(Some("es"), Some("fr-CA,fr;q=0.9,en;q=0.5"), &served),
            "fr"
        );
        // no explicit locale: first served Accept-Language tag
        assert_eq!(
            resolve_locale(None, Some("es-ES,es;q=0.9, nl;q=0.8"), &served),
            "nl"
        );
        // nothing usable: the job's primary language, else en
        assert_eq!(resolve_locale(None, None, &served), "en");
        let nl_first: Vec<String> = ["nl", "en"].into_iter().map(str::to_string).collect();
        assert_eq!(resolve_locale(None, Some("ja"), &nl_first), "nl");
        assert_eq!(resolve_locale(None, None, &[]), "en");
        // a stateless env binding (no served list) keeps a valid requested/header tag
        assert_eq!(resolve_locale(Some("fr-CH"), None, &[]), "fr");
        assert_eq!(resolve_locale(None, Some("de-DE"), &[]), "de");
        assert_eq!(language_name("de"), "German");
        assert_eq!(language_name("nl"), "Dutch");
    }

    #[test]
    fn detects_the_visitors_message_language_from_script_and_common_words() {
        for (text, want) in [
            ("Was kostet das?", "de"),
            ("Wie viel kostet der Versand?", "de"),
            ("Kan ik met iemand spreken?", "nl"),
            ("Hoe werkt Merqi?", "nl"),
            ("Hoeveel kost het?", "nl"),
            ("Combien ça coûte ?", "fr"),
            ("¿Cuánto cuesta?", "es"),
            ("Ile to kosztuje?", "pl"),
            ("How can I get in touch?", "en"),
            ("What is RaiseMyTickets?", "en"),
            ("How does the demo work?", "en"),
            ("כמה זה עולה?", "he"),
            ("كم يكلف؟", "ar"),
            ("Привет, как дела?", "ru"),
            ("你好，多少钱？", "zh"),
        ] {
            assert_eq!(detect_language(text).as_deref(), Some(want), "{text}");
        }
        // too short, shared-only or untellable text is no answer, never a guess
        assert_eq!(detect_language("Hallo"), None);
        assert_eq!(detect_language("Merqi"), None);
        assert_eq!(detect_language("12345"), None);
        assert_eq!(detect_language("こんにちは"), None);
    }

    /// ë and ï are no evidence of French on their own: Dutch uses both, and names and loan words carry them anywhere.
    #[test]
    fn a_diaeresis_alone_does_not_make_a_message_french() {
        for (text, want) in [
            ("Ik ben geïnteresseerd", Some("nl")),
            ("Leveren jullie in België?", Some("nl")),
            ("De winkel in België", Some("nl")),
            ("What is the naïve approach?", Some("en")),
            ("My name is Zoë", Some("en")),
            // "I" and "am" are also Polish and German words: undecidable, so the caller's fallback applies
            ("I am Zoë", None),
            ("Zoë", None),
            // French stays French, with and without the letters
            ("Livraison en Israël ?", Some("fr")),
            ("Est-ce que vous êtes ouverts à Noël ?", Some("fr")),
            ("Livrez-vous en Israël ?", Some("fr")),
            ("Combien ça coûte ?", Some("fr")),
            ("Je voudrais parler avec une personne", Some("fr")),
        ] {
            assert_eq!(detect_language(text).as_deref(), want, "{text}");
        }
    }

    #[test]
    fn the_writing_system_beats_a_wrong_language_gate_answer() {
        let merqi: Vec<String> = ["en", "nl", "fr", "de", "es", "pl", "ar", "he"]
            .into_iter()
            .map(str::to_string)
            .collect();
        // live 2027-01-01: B6 answered "Arabic" (0.92) for a Hebrew message; the script is certain
        assert_eq!(
            message_language("כמה זה עולה?", &merqi, Some("ar")).as_deref(),
            Some("he")
        );
        assert_eq!(
            message_language("كم يكلف؟", &merqi, Some("he")).as_deref(),
            Some("ar")
        );
        assert_eq!(
            reply_locale(Some("כמה זה עולה?"), &merqi, Some("ar"), Some("en")).as_deref(),
            Some("he")
        );
        // live 2027-01-01: B6 answered "Arabic" (0.97) for an English question; the word score is clear
        assert_eq!(
            message_language(
                "What is included in the Merqi Starter plan?",
                &merqi,
                Some("ar")
            )
            .as_deref(),
            Some("en")
        );
        // live 2027-01-01: the newest B6 answer can be from an earlier message (a handover request skips the
        // gates): an English question then a Dutch handover request must get the Dutch notice
        assert_eq!(
            message_language("Kan ik met iemand spreken?", &merqi, Some("en")).as_deref(),
            Some("nl")
        );
        assert_eq!(
            reply_locale(
                Some("Kan ik met iemand spreken?"),
                &merqi,
                Some("en"),
                Some("en")
            )
            .as_deref(),
            Some("nl")
        );
        assert_eq!(
            message_language("Was kostet das?", &merqi, Some("fr")).as_deref(),
            Some("de")
        );
        // text the detector cannot place falls back to the B6 answer
        assert_eq!(
            message_language("Hallo", &merqi, Some("fr")).as_deref(),
            Some("fr")
        );
        assert_eq!(
            message_language("Merqi", &merqi, Some("en")).as_deref(),
            Some("en")
        );
        // a weak one-word score (1 against 0) yields to a B6 answer naming another served language
        assert_eq!(
            message_language("Preis", &merqi, Some("fr")).as_deref(),
            Some("fr")
        );
        assert_eq!(
            message_language("Preis", &merqi, Some("other")).as_deref(),
            Some("de")
        );
        // a diaeresis is not French evidence: a Dutch message with "België" has a clear Dutch score
        assert_eq!(
            message_language("Leveren jullie in België?", &merqi, Some("fr")).as_deref(),
            Some("nl")
        );
    }

    #[test]
    fn a_script_language_b6_answer_without_that_script_is_ignored() {
        let merqi: Vec<String> = ["en", "nl", "fr", "de", "es", "pl", "ar", "he"]
            .into_iter()
            .map(str::to_string)
            .collect();
        // Latin text: a B6 answer naming a script the message is not written in is impossible
        assert_eq!(
            message_language("Pricing?", &merqi, Some("ar")).as_deref(),
            Some("en")
        );
        assert_eq!(
            message_language("Pricing?", &merqi, Some("ru")).as_deref(),
            Some("en")
        );
        assert_eq!(message_language("Hallo", &merqi, Some("ar")), None);
        assert_eq!(message_language("Merqi", &merqi, Some("he")), None);
        // with the script present the B6 answer is kept (the detector still decides Hebrew text)
        assert_eq!(
            message_language("כמה זה עולה?", &merqi, Some("ar")).as_deref(),
            Some("he")
        );
        // a Latin B6 answer on undecidable Latin text still stands
        assert_eq!(
            message_language("Hallo", &merqi, Some("fr")).as_deref(),
            Some("fr")
        );
    }

    #[test]
    fn a_served_message_language_beats_the_session_locale_but_not_an_english_only_job() {
        let merqi: Vec<String> = ["en", "nl", "fr", "de", "es", "pl", "ar", "he"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let english_only: Vec<String> = ["en".to_string()].to_vec();
        // B6 answered "other" with low confidence live: the detector decides for a served language
        assert_eq!(
            message_language("Was kostet das?", &merqi, Some("other")).as_deref(),
            Some("de")
        );
        assert_eq!(
            message_language("כמה זה עולה?", &merqi, Some("other")).as_deref(),
            Some("he")
        );
        assert_eq!(
            message_language("Kan ik met iemand spreken?", &merqi, None).as_deref(),
            Some("nl")
        );
        // the message's own words beat a wrong B6 answer; B6 is the fallback for text the detector cannot place
        assert_eq!(
            message_language("Was kostet das?", &merqi, Some("fr")).as_deref(),
            Some("de")
        );
        assert_eq!(
            message_language("Hallo", &merqi, Some("fr")).as_deref(),
            Some("fr")
        );
        // the visitor's message language is the reply locale when the job serves it; session locale is the fallback
        assert_eq!(
            reply_locale(Some("Was kostet das?"), &merqi, Some("other"), Some("en")).as_deref(),
            Some("de")
        );
        assert_eq!(
            reply_locale(Some("כמה זה עולה?"), &merqi, None, Some("en")).as_deref(),
            Some("he")
        );
        assert_eq!(
            reply_locale(Some("Kan ik met iemand spreken?"), &merqi, None, Some("en")).as_deref(),
            Some("nl")
        );
        // an English-only job (raisemytickets): a German message does not override its session locale, and a
        // single-language job keeps the session locale exactly (also when it is absent)
        assert_eq!(
            reply_locale(Some("Was kostet das?"), &english_only, None, Some("en")).as_deref(),
            Some("en")
        );
        assert_eq!(
            reply_locale(Some("Was kostet das?"), &english_only, None, None),
            None
        );
        // a language the job does not serve keeps the session locale
        let en_nl: Vec<String> = ["en", "nl"].into_iter().map(str::to_string).collect();
        assert_eq!(
            reply_locale(Some("Was kostet das?"), &en_nl, None, Some("nl")).as_deref(),
            Some("nl")
        );
        // no session and nothing detected: no locale, as before
        assert_eq!(reply_locale(Some("Merqi"), &merqi, None, None), None);
    }

    #[test]
    fn live_hits_filter_to_the_locale_keeping_platform_and_und() {
        let en_src = Uuid::from_u128(11);
        let fr_src = Uuid::from_u128(12);
        let mut sources: HashMap<Uuid, String> = HashMap::new();
        sources.insert(en_src, "en".into());
        sources.insert(fr_src, "fr".into());
        let upload = Uuid::from_u128(5);
        let mut uploads: HashMap<Uuid, String> = HashMap::new();
        uploads.insert(upload, "nl".into());
        let hit =
            |id: u128, source_id: Option<String>, layer: &str, pack: Option<&str>| -> rag::Hit {
                let mut v = json!({
                    "chunk_id": Uuid::from_u128(id), "document_id": Uuid::from_u128(1000 + id),
                    "text": "text", "source": "s", "title": "t", "scores": {"dense": 0.8},
                });
                if let Some(sid) = source_id {
                    v["source_id"] = json!(sid);
                }
                if layer == "platform" {
                    v["layer"] = json!("platform");
                    v["pack"] = json!(pack);
                } else if let Some(lang) = pack {
                    v["metadata"] = json!({"language": lang});
                }
                serde_json::from_value(v).unwrap()
            };
        let mut hits = vec![
            hit(1, Some(en_src.to_string()), "tenant", None),
            hit(2, Some(fr_src.to_string()), "tenant", None),
            hit(3, None, "platform", Some("base/policy@1")),
            hit(4, Some(format!("upload:{upload}")), "tenant", None),
            hit(5, None, "tenant", None),
            hit(6, None, "tenant", Some("en")),
        ];
        filter_hits_by_language(&mut hits, "EN", &uploads, &sources);
        let ids: Vec<u128> = hits.iter().map(|h| h.chunk_id.as_u128()).collect();
        assert_eq!(ids, [1, 3, 5, 6]);
    }

    #[test]
    fn live_hits_keep_tenant_knowledge_when_no_tenant_hit_matches_the_locale() {
        let upload = Uuid::from_u128(5);
        let mut uploads: HashMap<Uuid, String> = HashMap::new();
        uploads.insert(upload, "en".into());
        let sources: HashMap<Uuid, String> = HashMap::new();
        let hit = |id: u128, source_id: Option<String>, platform: bool| -> rag::Hit {
            let mut v = json!({
                "chunk_id": Uuid::from_u128(id), "document_id": Uuid::from_u128(1000 + id),
                "text": "text", "source": "s", "title": "t", "scores": {"dense": 0.8},
            });
            if let Some(sid) = source_id {
                v["source_id"] = json!(sid);
            }
            if platform {
                v["layer"] = json!("platform");
                v["pack"] = json!("platform/shipping@1");
            }
            serde_json::from_value(v).unwrap()
        };
        let mut hits = vec![
            hit(1, Some(format!("upload:{upload}")), false),
            hit(2, None, true),
        ];
        // the session's locale is de while the tenant's own document is en: keep both sources
        filter_hits_by_language(&mut hits, "de", &uploads, &sources);
        let ids: Vec<u128> = hits.iter().map(|h| h.chunk_id.as_u128()).collect();
        assert_eq!(ids, [1, 2]);
    }

    /// Tenant hits of one English and one German source: `(id, language, rerank score)`.
    fn filtered_for_en(scored: &[(u128, &str, f64)]) -> Vec<u128> {
        let (en, de) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let sources: HashMap<Uuid, String> =
            HashMap::from([(en, "en".to_owned()), (de, "de".to_owned())]);
        let mut hits: Vec<rag::Hit> = scored
            .iter()
            .map(|(id, lang, score)| {
                serde_json::from_value(json!({
                    "chunk_id": Uuid::from_u128(*id), "document_id": Uuid::from_u128(1000 + id),
                    "text": "text", "source": "s", "title": "t", "scores": {"rerank": score},
                    "source_id": if *lang == "en" { en } else { de }.to_string(),
                }))
                .unwrap()
            })
            .collect();
        filter_hits_by_language(&mut hits, "en", &HashMap::new(), &sources);
        ground::floor_and_rank(hits, 5)
            .iter()
            .map(|h| h.chunk_id.as_u128())
            .collect()
    }

    /// @verify=KNOW-LOCALE-FLOOR-1: a weak passage in the session language does not remove the answer
    /// The live scores of a German question about a public site in a session whose locale is `en`.
    #[test]
    fn a_weak_hit_in_the_locale_does_not_drop_a_grounded_hit_in_another_language() {
        let kept = filtered_for_en(&[(10, "de", 0.743), (11, "en", 0.311), (12, "en", 0.288)]);
        assert_eq!(kept, [10]);
    }

    /// @verify=KNOW-LOCALE-FLOOR-2: a usable passage in the session language is still preferred
    #[test]
    fn a_grounded_hit_in_the_locale_is_still_preferred() {
        let kept = filtered_for_en(&[(10, "de", 0.774), (11, "en", 0.599)]);
        assert_eq!(kept, [11]);
    }
}

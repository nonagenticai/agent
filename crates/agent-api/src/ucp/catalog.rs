//! What a UCP platform can "buy" here: the free Common Practice ebook, one variant per language
//! edition — the eight editions the chat-bridge / `/book/request` form offered. Price 0, currency
//! EUR. Port of chat-bridge `src/ucp/catalog.ts`.
//!
//! The agent service has no book-fulfillment readiness feed yet: `UCP_AVAILABLE_LANGS` (default
//! all eight) is the operator's explicit published-edition list. An edition not in it is listed
//! with `availability.available = false`, status `planned` (the spec's "can this be obtained"
//! signal; chat-bridge's shape before a successful readiness fetch).

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub const CURRENCY: &str = "EUR";
pub const PRODUCT_ID: &str = "common-practice";
const VARIANT_PREFIX: &str = "common-practice-epub-";

pub const EBOOK_LANGS: [&str; 8] = ["en", "nl", "pl", "fr", "es", "de", "ar", "he"];

pub fn is_ebook_lang(lang: &str) -> bool {
    EBOOK_LANGS.contains(&lang)
}

pub fn ebook_language_name(lang: &str) -> &'static str {
    match lang {
        "en" => "English",
        "nl" => "Dutch",
        "pl" => "Polish",
        "fr" => "French",
        "es" => "Spanish",
        "de" => "German",
        "ar" => "Arabic",
        "he" => "Hebrew",
        _ => "Unknown",
    }
}

pub fn variant_id(lang: &str) -> String {
    format!("{VARIANT_PREFIX}{lang}")
}

/// The edition language an item id names, or `None` for anything else.
pub fn lang_of_item(item_id: Option<&Value>) -> Option<&'static str> {
    let item_id = item_id?.as_str()?;
    let lang = item_id.strip_prefix(VARIANT_PREFIX)?;
    EBOOK_LANGS.iter().copied().find(|l| *l == lang)
}

pub fn item_title(lang: &str) -> String {
    format!(
        "Common Practice — ebook (EPUB), {} edition",
        ebook_language_name(lang)
    )
}

const DESCRIPTION: &str = "Common Practice by George Dekker: a 40-chapter business novel in the tradition of Goldratt's The Goal. Free. This service records a free order for the ebook; this service does not send the download itself.";

fn price() -> Value {
    json!({"amount": 0, "currency": CURRENCY})
}

fn variant(lang: &str, site: &str, available: &[String]) -> Value {
    let name = ebook_language_name(lang);
    let ready = available.iter().any(|l| l == lang);
    json!({
        "id": variant_id(lang),
        "sku": variant_id(lang),
        "title": item_title(lang),
        "description": {"plain": format!("{name} edition (EPUB). {DESCRIPTION}")},
        "price": price(),
        "url": format!("{site}/book"),
        "availability": if ready {
            json!({"available": true, "status": "in_stock"})
        } else {
            json!({"available": false, "status": "planned"})
        },
        "options": [{"name": "Language", "label": name}],
    })
}

pub fn product(site: &str, variants: Vec<Value>) -> Value {
    json!({
        "id": PRODUCT_ID,
        "handle": PRODUCT_ID,
        "title": "Common Practice — ebook (EPUB)",
        "description": {"plain": DESCRIPTION},
        "url": format!("{site}/book"),
        "categories": [{"value": "Books > eBooks"}],
        "price_range": {"min": price(), "max": price()},
        "variants": variants,
    })
}

/// `catalog.lookup`: product id ⇒ every edition (match "featured"); variant id ⇒ that edition
/// (match "exact"). Ids that resolve to nothing are reported in `not_found` (an info message),
/// never an error.
pub fn lookup(site: &str, ids: &[String], available: &[String]) -> (Vec<Value>, Vec<String>) {
    let mut by_variant: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut not_found: Vec<String> = Vec::new();
    for id in ids {
        if id.as_str() == PRODUCT_ID {
            for lang in EBOOK_LANGS {
                by_variant
                    .entry(lang.to_string())
                    .or_default()
                    .push(json!({"id": id, "match": "featured"}));
            }
            continue;
        }
        match EBOOK_LANGS
            .iter()
            .copied()
            .find(|l| variant_id(l) == id.as_str())
        {
            Some(lang) => by_variant
                .entry(lang.to_string())
                .or_default()
                .push(json!({"id": id, "match": "exact"})),
            None => not_found.push(id.clone()),
        }
    }
    let mut variants = Vec::new();
    for lang in EBOOK_LANGS {
        if let Some(hits) = by_variant.get(lang) {
            let mut v = variant(lang, site, available);
            v["inputs"] = Value::Array(hits.clone());
            variants.push(v);
        }
    }
    let products = if variants.is_empty() {
        Vec::new()
    } else {
        vec![product(site, variants)]
    };
    (products, not_found)
}

/// `catalog.search`: a free-text query matches the product's words or an edition's language; no
/// query returns everything. One product, so no paging.
pub fn search(site: &str, query: Option<&Value>, available: &[String]) -> Vec<Value> {
    let q = query
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if q.is_empty() {
        return vec![product(
            site,
            EBOOK_LANGS
                .iter()
                .map(|l| variant(l, site, available))
                .collect(),
        )];
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let product_text = format!(
        "common practice ebook e-book epub book novel george dekker goldratt free {DESCRIPTION}"
    )
    .to_ascii_lowercase();
    let lang_hits: Vec<&'static str> = EBOOK_LANGS
        .iter()
        .copied()
        .filter(|l| {
            let l = *l;
            words.iter().any(|w| {
                let w = *w;
                ebook_language_name(l).to_ascii_lowercase() == w || w == l
            })
        })
        .collect();
    if !lang_hits.is_empty() {
        return vec![product(
            site,
            lang_hits
                .iter()
                .map(|l| variant(l, site, available))
                .collect(),
        )];
    }
    if words
        .iter()
        .any(|w| w.len() >= 3 && product_text.contains(w))
    {
        vec![product(
            site,
            EBOOK_LANGS
                .iter()
                .map(|l| variant(l, site, available))
                .collect(),
        )]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_editions_round_trip_and_anything_else_is_not_an_item() {
        for l in EBOOK_LANGS {
            let id = json!(variant_id(l));
            assert_eq!(lang_of_item(Some(&id)), Some(l));
        }
        for x in [
            json!(PRODUCT_ID),
            json!("common-practice-epub-xx"),
            json!("common-practice-epub-"),
            json!(42),
            json!(null),
        ] {
            assert_eq!(lang_of_item(Some(&x)), None, "{x}");
        }
    }

    fn available() -> Vec<String> {
        EBOOK_LANGS.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn lookup_reports_unknown_ids_and_search_with_no_match_is_empty() {
        let a = available();
        let (products, missing) = lookup("https://nonagentic.ai", &["zzz".into()], &a);
        assert!(products.is_empty());
        assert_eq!(missing, vec!["zzz".to_string()]);
        assert!(search("https://nonagentic.ai", Some(&json!("lawnmower")), &a).is_empty());
        let all = search("https://nonagentic.ai", None, &a);
        assert_eq!(all[0]["id"], PRODUCT_ID);
        assert_eq!(
            all[0]["variants"][0]["availability"],
            json!({"available": true, "status": "in_stock"})
        );
    }

    #[test]
    fn lookup_by_product_returns_every_edition_and_search_by_language_narrows() {
        let a = available();
        let (products, missing) = lookup("https://nonagentic.ai", &[PRODUCT_ID.into()], &a);
        assert!(missing.is_empty());
        assert_eq!(
            products[0]["variants"].as_array().unwrap().len(),
            EBOOK_LANGS.len()
        );
        let dutch = search("https://nonagentic.ai", Some(&json!("dutch")), &a);
        assert_eq!(
            dutch[0]["variants"][0]["id"],
            json!("common-practice-epub-nl")
        );
        let single = lookup(
            "https://nonagentic.ai",
            &["common-practice-epub-he".into()],
            &a,
        );
        assert_eq!(
            single.0[0]["variants"][0]["inputs"],
            json!([{"id": "common-practice-epub-he", "match": "exact"}])
        );
        let planned = lookup(
            "https://nonagentic.ai",
            &[PRODUCT_ID.into()],
            &["en".to_string()],
        );
        assert_eq!(
            planned.0[0]["variants"][1]["availability"],
            json!({"available": false, "status": "planned"})
        );
    }
}

//! Validation of the coaching knowledge pack (issue #219, `@verify=north-star.2`).
//!
//! The pack under `crates/agent-api/seed/knowledge/coaching` is the authored, source-grounded knowledge
//! for the CommonPractice Coaching jobs `book_coach` and `platform_coach`. This test is the offline content
//! gate the repo applies to knowledge documents: the manifest parses, every listed document exists and
//! carries the knowledge-pack front-matter, every store/key/kind follows the live API grammar, no document is
//! a placeholder, and every validation scenario has the shape `POST /api/jobs/{job}/validation/scenarios`
//! accepts. It reads local files only; no database, no network.
//!
//! Keep in sync with the live-apply checklist: `docs/runbooks/coaching-knowledge.md` §4.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The CommonPractice Coaching tenant the packs are applied to.
const TENANT: &str = "01a28a1c-f0c8-7661-9778-65c423ee3d3e";

fn pack_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("seed/knowledge/coaching")
}

fn is_rfc3339(raw: &str) -> bool {
    let Some((date, time_zone)) = raw.split_once('T') else {
        return false;
    };
    let date_bytes = date.as_bytes();
    if date_bytes.len() != 10
        || date_bytes[4] != b'-'
        || date_bytes[7] != b'-'
        || !date_bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }
    let (time, zone_ok) = if let Some(t) = time_zone.strip_suffix('Z') {
        (t, true)
    } else if let Some((t, offset)) = time_zone
        .rsplit_once('+')
        .or_else(|| time_zone.rsplit_once('-'))
    {
        let b = offset.as_bytes();
        (
            t,
            b.len() == 5
                && b[0].is_ascii_digit()
                && b[1].is_ascii_digit()
                && b[2] == b':'
                && b[3].is_ascii_digit()
                && b[4].is_ascii_digit(),
        )
    } else {
        return false;
    };
    if !zone_ok {
        return false;
    }
    let mut parts = time.split(':');
    let (Some(h), Some(m), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if parts.next().is_some()
        || h.len() != 2
        || m.len() != 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let s_bytes = s.as_bytes();
    if s_bytes.len() < 2 || !s_bytes[0].is_ascii_digit() || !s_bytes[1].is_ascii_digit() {
        return false;
    }
    s_bytes.len() == 2
        || (s_bytes[2] == b'.'
            && s_bytes.len() > 3
            && s_bytes[3..].iter().all(|b| b.is_ascii_digit()))
}

fn topic_key_ok(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'/' | b'-')
        })
}

fn store_key_ok(key: &str) -> bool {
    let bytes = key.as_bytes();
    (2..=63).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn kind_key_ok(key: &str) -> bool {
    let mut parts = key.split('.');
    let first = parts.next().unwrap_or_default();
    !first.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
        && !key.starts_with('.')
        && !key.ends_with('.')
}

/// The `---`-fenced front-matter: `key: value` or `key: [a, b]`, and the Markdown body after it.
fn parse_front_matter(raw: &str) -> Result<(BTreeMap<String, Vec<String>>, String), String> {
    let mut lines = raw.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err("empty document".into());
    };
    if first.trim() != "---" {
        return Err("no opening --- front-matter fence".into());
    }
    let mut meta: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut closed = false;
    let mut body_start = first.len();
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            closed = true;
            body_start += line.len();
            break;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            return Err(format!(
                "front-matter line is not \"key: value\": {trimmed:?}"
            ));
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() {
            return Err(format!("front-matter key is blank in {trimmed:?}"));
        }
        if meta.contains_key(key) {
            return Err(format!("front-matter key {key} appears twice"));
        }
        let parsed = if value.starts_with('[') && value.ends_with(']') {
            value[1..value.len() - 1]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            vec![value.to_owned()]
        };
        meta.insert(key.to_owned(), parsed);
        body_start += line.len();
    }
    if !closed {
        return Err("front-matter has no closing --- fence".into());
    }
    let body = raw.get(body_start..).unwrap_or_default().trim().to_owned();
    Ok((meta, body))
}

fn scalar<'a>(meta: &'a BTreeMap<String, Vec<String>>, key: &str) -> Option<&'a str> {
    meta.get(key).and_then(|v| v.first()).map(String::as_str)
}

fn check_doc(where_: &str, raw: &str) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    let (meta, body) = match parse_front_matter(raw) {
        Ok(v) => v,
        Err(e) => return Err(vec![format!("{where_}: {e}")]),
    };
    for key in [
        "title",
        "source_url",
        "license",
        "retrieved_at",
        "topic_keys",
        "review",
    ] {
        if meta
            .get(key)
            .is_none_or(|v| v.is_empty() || v.first().is_none_or(|s| s.trim().is_empty()))
        {
            problems.push(format!("{where_}: missing {key}"));
        }
    }
    if let Some(title) = scalar(&meta, "title")
        && title.chars().count() > 200
    {
        problems.push(format!("{where_}: title longer than 200 characters"));
    }
    if let Some(url) = scalar(&meta, "source_url") {
        let rest = url.strip_prefix("https://").unwrap_or_default();
        let host = rest.split('/').next().unwrap_or_default();
        if rest.is_empty() || !host.contains('.') || host.contains('@') {
            problems.push(format!("{where_}: source_url must be a public https URL"));
        }
    }
    if let Some(at) = scalar(&meta, "retrieved_at")
        && !is_rfc3339(at)
    {
        problems.push(format!("{where_}: retrieved_at must be RFC 3339: {at:?}"));
    }
    let keys = meta.get("topic_keys").cloned().unwrap_or_default();
    if keys.is_empty() || keys.len() > 32 {
        problems.push(format!("{where_}: topic_keys must have 1 to 32 entries"));
    }
    if let Some(bad) = keys.iter().find(|k| !topic_key_ok(k)) {
        problems.push(format!("{where_}: invalid topic key {bad:?}"));
    }
    if let Some(review) = scalar(&meta, "review")
        && review.trim().is_empty()
    {
        problems.push(format!("{where_}: review is blank"));
    }
    if body.chars().count() < 500 {
        problems.push(format!(
            "{where_}: body is {} characters; a useful knowledge doc needs substance (>= 500)",
            body.chars().count()
        ));
    }
    let lower = body.to_ascii_lowercase();
    for marker in ["todo", "tbd", "lorem ipsum", "placeholder"] {
        if lower.contains(marker) {
            problems.push(format!(
                "{where_}: body contains placeholder marker {marker:?}"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

#[test]
fn coaching_manifest_and_docs_are_valid() {
    let root = pack_root();
    let raw = fs::read_to_string(root.join("manifest.json")).expect("manifest.json is readable");
    let manifest: Value = serde_json::from_str(&raw).expect("manifest.json is valid JSON");
    assert_eq!(
        manifest.get("tenant").and_then(Value::as_str),
        Some(TENANT),
        "manifest tenant is the CommonPractice Coaching tenant"
    );
    let packs = manifest
        .get("packs")
        .and_then(Value::as_array)
        .expect("manifest has packs");
    assert_eq!(packs.len(), 2, "both coaching jobs have a pack");

    let mut jobs = BTreeSet::new();
    let mut stores = BTreeSet::new();
    let mut kinds = BTreeSet::new();
    let mut scenario_ids = BTreeSet::new();
    let mut all_text = String::new();

    for pack in packs {
        let job = pack.get("job").and_then(Value::as_str).expect("job key");
        assert!(jobs.insert(job.to_owned()), "job {job} appears twice");
        assert_eq!(
            pack.get("job_label").and_then(Value::as_str),
            Some(if job == "book_coach" {
                "Book review coach"
            } else {
                "Platform onboarding coach"
            })
        );
        let dir = pack.get("dir").and_then(Value::as_str).expect("dir");
        assert!(
            !dir.is_empty()
                && dir.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'-' | b'_')),
            "dir {dir:?} is one [a-z0-9_-] directory name"
        );
        let store = pack.get("store").expect("store");
        let store_key = store.get("key").and_then(Value::as_str).expect("store.key");
        assert!(
            store_key_ok(store_key),
            "store key {store_key:?} must match ^[a-z][a-z0-9_]{{1,62}}$ (setStageKnowledgeKind)"
        );
        assert!(
            stores.insert(store_key.to_owned()),
            "store key appears twice"
        );
        let label = store
            .get("label")
            .and_then(Value::as_str)
            .expect("store.label");
        assert!(!label.trim().is_empty() && label.chars().count() <= 200);
        assert_eq!(store.get("kind").and_then(Value::as_str), Some("leaf"));

        let kind = pack.get("knowledge_kind").expect("knowledge_kind");
        let stage = kind.get("stage").and_then(Value::as_str).expect("stage");
        let kind_key = kind.get("kind").and_then(Value::as_str).expect("kind");
        assert_eq!(stage, "orientation", "the coaching activity's stage");
        assert!(kind_key_ok(kind_key), "invalid kind key {kind_key:?}");
        assert!(kinds.insert((stage.to_owned(), kind_key.to_owned())));
        assert!(
            !kind
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .is_empty()
        );
        assert!(
            !kind
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .is_empty()
        );
        assert_eq!(kind.get("required").and_then(Value::as_bool), Some(true));
        assert_eq!(
            kind.get("tenant_data").and_then(Value::as_bool),
            Some(false)
        );

        let docs: Vec<&str> = pack
            .get("docs")
            .and_then(Value::as_array)
            .expect("docs")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(!docs.is_empty(), "{job} has documents");
        let doc_dir = root.join(dir);
        let on_disk: BTreeSet<String> = fs::read_dir(&doc_dir)
            .expect("pack directory exists")
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.ends_with(".md"))
            .collect();
        let listed: BTreeSet<String> = docs.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(listed.len(), docs.len(), "{job}: a doc is listed twice");
        assert_eq!(
            listed, on_disk,
            "{job}: docs list must equal the .md files on disk in {dir}"
        );

        for doc in &docs {
            let path = doc_dir.join(doc);
            let text = fs::read_to_string(&path).unwrap_or_default();
            check_doc(&format!("{dir}/{doc}"), &text)
                .unwrap_or_else(|problems| panic!("{}", problems.join("\n")));
            all_text.push_str(&text.to_ascii_lowercase());
            all_text.push('\n');
        }

        let scenarios = pack
            .get("validation_scenarios")
            .and_then(Value::as_array)
            .expect("validation_scenarios");
        assert!(scenarios.len() >= 4, "{job} has validation scenarios");
        for s in scenarios {
            let id = s.get("id").and_then(Value::as_str).expect("scenario id");
            assert!(
                scenario_ids.insert(id.to_owned()),
                "scenario id {id} repeats"
            );
            assert_eq!(
                s.get("activity").and_then(Value::as_str),
                Some("orientation:coach_conversation")
            );
            let style = s.get("style").and_then(Value::as_str).unwrap_or("plain");
            assert!(
                matches!(style, "plain" | "indirect" | "nl"),
                "scenario {id}: unknown style {style:?}"
            );
            for field in ["phrasing", "expected"] {
                let value = s.get(field).and_then(Value::as_str).unwrap_or_default();
                assert!(!value.trim().is_empty(), "scenario {id}: empty {field}");
            }
        }
    }

    assert_eq!(
        jobs.into_iter().collect::<Vec<_>>(),
        vec!["book_coach".to_owned(), "platform_coach".to_owned()]
    );

    // Scope coverage: the authored docs must actually state the coaching contract, not just exist.
    let squash = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    };
    let all_text = squash(&all_text);
    for phrase in [
        "socratic",
        "never give advice",
        "one question",
        "closing",
        "did i get that right",
        "george@nonagentic.ai",
        "twenty-minute",
        "lead qualification",
        "safety",
        "b1",
        "handover",
    ] {
        assert!(
            all_text.contains(phrase),
            "coaching docs must cover {phrase:?}"
        );
    }
    let book_text = squash(
        &["01-method-and-book.md", "03-boundaries-and-tool-scope.md"]
            .iter()
            .map(|f| fs::read_to_string(root.join("book-coach").join(f)).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" "),
    );
    for phrase in [
        "common practice",
        "meridian assurance",
        "mark",
        "john",
        "goldratt",
    ] {
        assert!(
            book_text.contains(phrase),
            "book-coach docs must name {phrase:?}"
        );
    }
    let platform_text = squash(
        &[
            "01-platform-and-onboarding-scope.md",
            "03-boundaries-and-tool-scope.md",
        ]
        .iter()
        .map(|f| fs::read_to_string(root.join("platform-coach").join(f)).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" "),
    );
    for phrase in [
        "building blocks",
        "visual canvas",
        "votes",
        "feature",
        "onboarding",
    ] {
        assert!(
            platform_text.contains(phrase),
            "platform-coach docs must name {phrase:?}"
        );
    }
}

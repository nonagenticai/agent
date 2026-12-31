//! The BDD chat scenario -> test manifest contract (no database): `bdd/chat.feature` is the
//! source of every chat `@verify=<id>`, and `bdd/chat-manifest.json` maps each id to its status
//! and the named tests that prove it. Asserts:
//!
//! 1. every `@verify=<id>` in the feature file has exactly one manifest entry, and every manifest
//!    id exists in the feature file;
//! 2. the feature scenario's status tag (`@covered`, `@partial`, `@live-measurement`, `@external`,
//!    `@unimplemented`) matches the manifest entry's `status`;
//! 3. a `covered` or `partial` entry names at least one test, and every named test exists in the
//!    named file: a Rust `fn <name>` carrying a test attribute (`#[test]`, `#[tokio::test]`,
//!    `#[sqlx::test]`), or a vitest title string in a `.test.ts` file;
//! 4. a `live-measurement`, `external` or `unimplemented` entry claims no test.
//!
//! Every failure is collected and listed together, so one run names every gap.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The scenario statuses the manifest may use, and the feature tag that must match each.
const STATUSES: [&str; 5] = [
    "covered",
    "partial",
    "live-measurement",
    "external",
    "unimplemented",
];

/// A test attribute that marks the `fn` below it as a test.
const TEST_ATTRS: [&str; 3] = ["#[test]", "#[tokio::test", "#[sqlx::test"];

fn repo_root() -> PathBuf {
    // tests/bdd_manifest.rs is compiled with CARGO_MANIFEST_DIR = <repo>/crates/agent-api
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{} is readable: {e}", path.display()))
}

/// One scenario of the feature file: its `@verify=<id>`, its status tag and its title.
struct Scenario {
    id: String,
    status: Option<String>,
    title: String,
}

/// Parse `bdd/chat.feature`: every `Scenario:` (never an outline) must carry exactly one
/// `@verify=<id>` and exactly one status tag. Errors are pushed into `errors`.
fn parse_feature(text: &str, errors: &mut Vec<String>) -> Vec<Scenario> {
    let mut out: Vec<Scenario> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    for (no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.starts_with('@') {
            for tag in line.split_whitespace() {
                if tag.starts_with('@') {
                    tags.push(tag.to_string());
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("Scenario:") {
            let title = rest.trim().to_string();
            let verifies: Vec<String> = tags
                .iter()
                .filter_map(|t| t.strip_prefix("@verify=").map(str::to_string))
                .collect();
            let statuses: Vec<String> = tags
                .iter()
                .filter_map(|t| t.strip_prefix('@').map(str::to_string))
                .filter(|t| STATUSES.contains(&t.as_str()))
                .collect();
            if verifies.len() != 1 {
                errors.push(format!(
                    "line {}: scenario {title:?} must carry exactly one @verify=<id>, found {:?}",
                    no + 1,
                    verifies
                ));
            } else {
                if statuses.len() != 1 {
                    errors.push(format!(
                        "line {}: scenario {} ({title}) must carry exactly one status tag ({}), found {:?}",
                        no + 1,
                        verifies[0],
                        STATUSES.join(", "),
                        statuses
                    ));
                }
                out.push(Scenario {
                    id: verifies[0].clone(),
                    status: statuses.into_iter().next(),
                    title,
                });
            }
            tags.clear();
            continue;
        }
        if line.starts_with("Feature:") || line.is_empty() || line.starts_with('#') {
            tags.clear();
        }
    }
    out
}

/// The byte offset of `fn <name>` in `text`, as a whole identifier (not a prefix of another name).
fn find_fn(text: &str, name: &str) -> Option<usize> {
    let needle = format!("fn {name}");
    let mut from = 0;
    while let Some(at) = text[from..].find(&needle) {
        let start = from + at;
        let after = text[start + needle.len()..].chars().next();
        let before = text[..start].chars().next_back();
        let before_ok = before.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if before_ok && after.is_none_or(|c| !(c.is_alphanumeric() || c == '_')) {
            return Some(start);
        }
        from = start + needle.len();
    }
    None
}

/// Whether `fn <name>` in `text` is directly preceded (within the 10 lines above it) by a test
/// attribute.
fn fn_is_test(text: &str, name: &str) -> bool {
    let Some(at) = find_fn(text, name) else {
        return false;
    };
    let before: Vec<&str> = text[..at].lines().collect();
    let window = before
        .iter()
        .rev()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    TEST_ATTRS.iter().any(|a| window.contains(a))
}

/// Check one manifest test claim against the named file.
fn check_test(id: &str, file: &str, test: &str, root: &Path, errors: &mut Vec<String>) {
    let path = root.join(file);
    if !path.is_file() {
        errors.push(format!(
            "{id}: test file {file} does not exist (test `{test}`)"
        ));
        return;
    }
    let text = fs::read_to_string(&path).unwrap_or_default();
    if file.ends_with(".rs") {
        if find_fn(&text, test).is_none() {
            errors.push(format!("{id}: no `fn {test}` in {file} (missing test)"));
        } else if !fn_is_test(&text, test) {
            errors.push(format!(
                "{id}: `fn {test}` in {file} carries no test attribute ({}) nearby",
                TEST_ATTRS.join(", ")
            ));
        }
    } else if file.ends_with(".ts") || file.ends_with(".tsx") || file.ends_with(".js") {
        if !text.contains(test) {
            errors.push(format!("{id}: test title {test:?} not found in {file}"));
        }
    } else {
        errors.push(format!(
            "{id}: unsupported test file type {file} (test `{test}`)"
        ));
    }
}

#[test]
fn every_chat_scenario_is_mapped_to_existing_named_tests() {
    let root = repo_root();
    let root: &Path = &root;
    let feature = read(&root.join("bdd/chat.feature"));
    let manifest = read(&root.join("bdd/chat-manifest.json"));
    let json: Value = serde_json::from_str(&manifest).expect("bdd/chat-manifest.json is JSON");
    let mut errors: Vec<String> = Vec::new();

    // ---- the feature file ----
    let scenarios = parse_feature(&feature, &mut errors);
    let mut by_id: BTreeMap<String, &Scenario> = BTreeMap::new();
    for s in &scenarios {
        if by_id.insert(s.id.clone(), s).is_some() {
            errors.push(format!("feature: duplicate @verify id {}", s.id));
        }
    }

    // ---- the manifest ----
    let entries = json["scenarios"]
        .as_array()
        .expect("bdd/chat-manifest.json has a `scenarios` array");
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for entry in entries {
        let id = entry["id"]
            .as_str()
            .unwrap_or_else(|| panic!("manifest entry without id: {entry}"))
            .to_string();
        if !seen.insert(id.clone()) {
            errors.push(format!("manifest: duplicate id {id}"));
            continue;
        }
        let status = entry["status"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: manifest entry without status"))
            .to_string();
        if !STATUSES.contains(&status.as_str()) {
            errors.push(format!(
                "{id}: unknown manifest status {status:?} (expected one of {})",
                STATUSES.join(", ")
            ));
            continue;
        }
        // (b) every manifest id exists in the feature file, with the same status tag
        match by_id.get(&id) {
            None => errors.push(format!(
                "manifest: id {id} is not a @verify scenario in bdd/chat.feature"
            )),
            Some(s) => {
                if let Some(feature_status) = s.status.as_deref()
                    && feature_status != status.as_str()
                {
                    errors.push(format!(
                        "{id}: feature tag @{feature_status} disagrees with manifest status {status:?}"
                    ));
                }
            }
        }
        let tests = entry["tests"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("{id}: manifest entry has no `tests` array"));
        if matches!(status.as_str(), "covered" | "partial") {
            // (c) covered/partial: at least one named test, and every named test exists
            if tests.is_empty() {
                errors.push(format!("{id}: status {status} must name at least one test"));
            }
            for t in &tests {
                let file = t["file"].as_str().unwrap_or_default();
                let test = t["test"].as_str().unwrap_or_default();
                if file.is_empty() || test.is_empty() {
                    errors.push(format!(
                        "{id}: a test claim must carry both `file` and `test`: {t}"
                    ));
                    continue;
                }
                check_test(&id, file, test, root, &mut errors);
            }
        } else if !tests.is_empty() {
            // (d) live-measurement / external / unimplemented claim no test
            errors.push(format!(
                "{id}: status {status} claims {} test(s); it must claim none",
                tests.len()
            ));
        }
    }

    // (a) every @verify id in the feature file has exactly one manifest entry
    for s in &scenarios {
        if !seen.contains(&s.id) {
            errors.push(format!(
                "feature: @verify={} ({}) has no entry in bdd/chat-manifest.json",
                s.id, s.title
            ));
        }
    }

    assert!(
        errors.is_empty(),
        "the chat BDD manifest has {} gap(s):\n{}",
        errors.len(),
        errors.join("\n")
    );
}

//! The committed connector seed corpus (`seed/connectors/<key>/template.json`): every platform template this
//! repository ships, with its own recorded fixtures, replayed offline.
//!
//! The corpus is the source of record for RV-CONN. [`replay`] runs the same T1 replay the publish gate runs
//! (`crate::connectors::t1`), which answers from the template's OWN fixtures through the stub transport — no
//! socket is opened. A template whose fixtures do not replay stays a draft with its blocker; it is never
//! published on a red T1.
//!
//! The seed is the definition, not runtime state: `t1`, `t2`, `drift` and the publish metadata are stripped
//! (they belong to the live row). `status` is kept so a re-seed knows which wave shipped active.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::model::ConnectorTemplate;
use super::t1::{self, T1Report};

/// `crates/agent-api/seed/connectors`, resolved from the crate root (never the process cwd).
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("seed/connectors")
}

/// Every seed file, sorted by directory name so a run is deterministic.
pub fn seed_files() -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root()).with_context(|| format!("read {}", root().display()))? {
        let dir = entry?.path();
        let file = dir.join("template.json");
        if file.is_file() {
            files.push(file);
        }
    }
    files.sort();
    Ok(files)
}

/// Parse one seed file.
pub fn load(path: &Path) -> Result<ConnectorTemplate> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let template: ConnectorTemplate = serde_json::from_str(&text)
        .with_context(|| format!("parse {} as a ConnectorTemplate", path.display()))?;
    Ok(template)
}

/// Replay every fixture of every op of the seed at `path`.
pub fn replay(path: &Path) -> Result<T1Report> {
    Ok(t1::replay(&load(path)?))
}

/// Seeds that cannot replay yet, with the exact blocker. A seed is here only when its template is a DRAFT
/// with the blocker recorded — never as a way to hide a regression in an active template. Removing an entry
/// is the test of the fix: the seed must replay green.
// entra_graph: `credential.reset` renders `{{step.temporary_password}}`, a generated per-call secret the
// renderer does not provide (the contract's `temporary_password_sent` output). The template stays DRAFT with
// this blocker until a generated step secret lands; the second tuple element is the reason marker.
#[cfg(test)]
const BLOCKED: &[(&str, &str)] = &[("entra_graph", "{{step.temporary_password}}")];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_seed_replays_its_own_fixtures() {
        let files = seed_files().expect("seed corpus present");
        assert!(
            files.len() >= 17,
            "the corpus carries the second wave (12) and the ITSD wave (5); found {}",
            files.len()
        );
        let mut failed = Vec::new();
        for file in files {
            let dir = file
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str());
            let template = load(&file).unwrap_or_else(|e| panic!("{e:#}"));
            assert_eq!(
                Some(template.key.as_str()),
                dir,
                "{}: the directory names the template key",
                file.display()
            );
            assert!(
                !template.ops.is_empty(),
                "{}: a seed without ops cannot be replayed",
                template.key
            );
            let report = replay(&file).unwrap_or_else(|e| panic!("{e:#}"));
            let listed = BLOCKED.iter().any(|(key, _)| *key == template.key.as_str());
            if report.passed() {
                assert!(
                    !listed,
                    "{}: listed in BLOCKED but now replays green — remove the blocker",
                    template.key
                );
                continue;
            }
            // A recorded blocker is allowed only for a draft whose every failure carries the marker. Any
            // other failure — or a new failure on a blocked seed — fails this test.
            let blocked = BLOCKED
                .iter()
                .find(|(key, _)| *key == template.key.as_str())
                .is_some_and(|(_, marker)| {
                    template.status == super::super::model::TemplateStatus::Draft
                        && report.failures.iter().all(|f| f.reason.contains(marker))
                });
            if !blocked {
                failed.push(format!(
                    "{}: {} of {} fixtures failed: {:?}",
                    template.key,
                    report.failures.len(),
                    report.replayed,
                    report.failures
                ));
            }
        }
        assert!(
            failed.is_empty(),
            "seeds that do not replay:\n{}",
            failed.join("\n")
        );
    }
}

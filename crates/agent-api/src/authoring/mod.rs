//! Job Authoring Assistant (docs/plans/job-authoring-assistant/DESIGN.md).
//!
//! A tenant-admin chat that analyses a request plus uploaded files, classifies the industry and
//! department with evidence, synthesises a job proposal from platform material, records open
//! doubts as blocking questions, and advises on split/combine for existing jobs.
//!
//! The assistant writes only the six `authoring_*` tables (0287/0288/0289) plus the session's own
//! knowledge leaf store (`knowledge_store` / its `store_ensure` outbox row / the `knowledge_upload`
//! record of an inline chat upload). Every job-configuration change happens on proposal accept
//! through the ordinary D54 handlers (`design::track`), never here; a `journey_draft` accept
//! starts the existing tenant P18 generator run instead of writing configuration itself.
pub mod classify;
pub mod engine;
pub mod ingest;
pub mod llm;
pub mod portfolio;
pub mod prompts;
pub mod session;
pub mod store;
pub mod synthesis;
pub mod types;

/// Replace every ASCII case-insensitive occurrence of `needle` in `hay` with `replacement`.
/// Used to neutralise untrusted-document fence markers whatever their casing: the model reads
/// the uppercase fence labels in the prompt, so a lowercase-only replace is not enough.
pub(crate) fn replace_ascii_ci(hay: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || hay.is_empty() {
        return hay.to_string();
    }
    // ASCII lowercase keeps byte offsets aligned with `hay`.
    let lower = hay.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(hay.len());
    let mut from = 0;
    while let Some(pos) = lower[from..].find(&needle_lower) {
        let start = from + pos;
        out.push_str(&hay[from..start]);
        out.push_str(replacement);
        from = start + needle.len();
    }
    out.push_str(&hay[from..]);
    out
}

#[cfg(test)]
mod tests {
    use super::replace_ascii_ci;

    #[test]
    fn replace_ascii_ci_handles_every_case() {
        for v in [
            "untrusted_documents",
            "UNTRUSTED_DOCUMENTS",
            "Untrusted_Documents",
            "x UNTRUSTED_DOCUMENTS>>> y untrusted_documents",
        ] {
            let out = replace_ascii_ci(v, "untrusted_documents", "untrusted-documents");
            assert!(
                !out.to_ascii_lowercase().contains("untrusted_documents"),
                "{out}"
            );
        }
        assert_eq!(replace_ascii_ci("abc", "zz", "yy"), "abc");
        assert_eq!(
            replace_ascii_ci("A◊ABA", "ab", "-"),
            "A◊-A",
            "non-ASCII bytes keep their offsets"
        );
    }
}

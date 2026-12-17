//! Job Authoring Assistant prompts, compiled in (`prompts/*.md`).
//!
//! Every authoring prompt ends with the generator answer contract
//! (`generator/prompts/_contract.md`), so the KYC never-ask-for-an-id rule is inherited unchanged.
const CONTRACT: &str = include_str!("../generator/prompts/_contract.md");

/// The authoring assistant's system prompt (chat turn, classification, synthesis).
pub const SYSTEM: &str = include_str!("prompts/AUTHORING_SYSTEM.md");

/// The authoring system prompt: the body followed by the shared answer contract.
pub fn system() -> String {
    with_contract(SYSTEM)
}

/// A prompt body with the shared answer contract appended.
pub fn with_contract(body: &str) -> String {
    format!("{}\n\n{CONTRACT}", body.trim_end())
}

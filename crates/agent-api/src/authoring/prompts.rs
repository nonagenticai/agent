//! Job Authoring Assistant prompts, compiled in (`prompts/*.md`).
//!
//! Every authoring prompt ends with the owner's KYC never-ask-for-an-id rule, inherited unchanged
//! from `generator/prompts/_contract.md`. The generator's `{"items":[...]}` answer schema from
//! that file is deliberately NOT appended: it contradicts the authoring and classify schemas.
pub const IDENTITY_RULE: &str = "Identity rule (owner ruling 2026-10-26, never break it): the customer is KYC'd, identified and verified before the conversation starts, and the agent already holds their orders, payments, deliveries and cases. Never draft an activity, step, message, question, sample dialogue or scenario in which the agent asks the customer for an order number, order id, customer id, postcode, email address, tracking number, reference number or any other lookup key, and never make such a value a required input of an object. Resolve every reference from the known customer's data: pick the most recent or relevant order, or, when it is genuinely ambiguous, name the candidates in plain words (\"the rug from 12 October or the lamp from 20 October?\"). The customer never types an id in a sample dialogue or scenario.";

/// The authoring assistant's system prompt (chat turn, classification, synthesis).
pub const SYSTEM: &str = include_str!("prompts/AUTHORING_SYSTEM.md");

/// The authoring system prompt: the body followed by the KYC identity rule.
pub fn system() -> String {
    with_contract(SYSTEM)
}

/// A prompt body with the KYC identity rule appended.
pub fn with_contract(body: &str) -> String {
    format!("{}\n\n{IDENTITY_RULE}", body.trim_end())
}

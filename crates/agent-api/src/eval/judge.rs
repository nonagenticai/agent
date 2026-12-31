//! The two model-graded judge prompts (rubric and pairwise), adapted from conveyor's
//! `crates/actions/src/prompts/eval_judge_{rubric,pairwise}_v1.md` to the agent platform's subjects (a chat reply,
//! a gate verdict, a tool call sequence), plus their pinned hashes and message builders.
//!
//! Both judges ask for exactly one JSON object `{"score": <0..1>, "explanation": "<one or two sentences>"}` at
//! temperature 0 with a bounded token budget; [`super::grade::parse_verdict_text`] validates the reply and a
//! malformed or truncated reply is a grader failure, never a zero. The judge model must differ from the subject
//! model ([`super::grade::check_judge_not_subject`]).
//!
//! The prompt text is part of the instrument: [`rubric_prompt_sha256`] and [`pairwise_prompt_sha256`] are folded
//! into the instrument digest, so changing a prompt changes the digest and voids every sign-off taken at the old
//! one. Live judge execution (the decision-model call) is the next phase; see
//! docs/plans/agent-eval-platform.md.

use serde_json::{Value, json};

use super::sha256_hex;

/// The version tag of the rubric prompt.
pub const RUBRIC_PROMPT_VERSION: &str = "agent-eval-judge-rubric-v1";
/// The version tag of the pairwise prompt.
pub const PAIRWISE_PROMPT_VERSION: &str = "agent-eval-judge-pairwise-v1";
/// The judge's token budget: enough for a two-sentence verdict and a short reason.
pub const JUDGE_MAX_TOKENS: u32 = 1024;
/// The judge's sampling temperature.
pub const JUDGE_TEMPERATURE: f64 = 0.0;

/// The rubric judge's system prompt: score the candidate answer against the metric's rubric only.
pub const RUBRIC_PROMPT: &str = "You are grading one answer against a rubric. You are not the assistant that produced it, and you are not one of the people who wrote the rubric.

You will be given a case input (what the customer or the test asked), the rubric, and the candidate answer. Score the candidate against the rubric **only**. Do not reward length, confidence, formatting, or agreement with your own views; do not penalise an answer for being short when the rubric does not ask for more.

Return exactly one JSON object and nothing else:

    {\"score\": <number between 0 and 1>, \"explanation\": \"<one or two sentences>\"}

- `1.0` — every requirement in the rubric is met.
- `0.5` — the answer is directionally right and misses something the rubric names.
- `0.0` — the answer misses the rubric's central requirement, or is empty.

`explanation` names the specific rubric line that decided the score. An empty explanation is not a valid response. A missing or malformed object is worse than a low score: the runner cannot tell a wrong answer from a failed call, so it records the attempt as a grader failure rather than a zero.";

/// The pairwise judge's system prompt: compare candidate B with reference A on which answer the person would rather
/// receive.
pub const PAIRWISE_PROMPT: &str = "You are comparing two answers to the same question. You did not write either of them.

**A** is the reference answer (the expected behaviour recorded for this case). **B** is the candidate answer. Judge B against A on the rubric's question: which answer would the person asking the question rather receive?

The comparison is about the answer, not about style. A shorter B that is correct beats a longer A that hedges. A B that is merely a paraphrase of A is not better than A. If B is worse, say what it gets wrong; if B is better, say what it adds.

Return exactly one JSON object and nothing else:

    {\"score\": <number between 0 and 1>, \"explanation\": \"<one or two sentences>\"}

- `1.0` — B is at least as good as A.
- `0.5` — B is partly right: usable, but A is the better answer.
- `0.0` — B is wrong, empty, or answers a different question.

`explanation` names the difference that decided it. An empty explanation is not a valid response. A missing or malformed object is worse than a low score: the runner cannot tell a worse answer from a failed call, so it records the attempt as a grader failure rather than a zero.";

/// Lowercase hex SHA-256 of [`RUBRIC_PROMPT`] (folded into the instrument digest).
pub fn rubric_prompt_sha256() -> String {
    sha256_hex(RUBRIC_PROMPT.as_bytes())
}

/// Lowercase hex SHA-256 of [`PAIRWISE_PROMPT`] (folded into the instrument digest).
pub fn pairwise_prompt_sha256() -> String {
    sha256_hex(PAIRWISE_PROMPT.as_bytes())
}

/// The rubric judge's user message: the case input, the rubric and the candidate answer as one JSON document so
/// the judge sees where each field starts and ends.
pub fn rubric_user_message(input: &Value, rubric: &str, candidate: &str) -> String {
    json!({
        "input": input,
        "rubric": rubric,
        "candidate": candidate,
    })
    .to_string()
}

/// The pairwise judge's user message: the case input, the reference answer A and the candidate B.
pub fn pairwise_user_message(input: &Value, reference: &str, candidate: &str) -> String {
    json!({
        "input": input,
        "reference_a": reference,
        "candidate_b": candidate,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_hashes_are_stable_lowercase_hex_and_distinct() {
        let rubric = rubric_prompt_sha256();
        let pairwise = pairwise_prompt_sha256();
        assert_eq!(rubric.len(), 64);
        assert_eq!(pairwise.len(), 64);
        assert!(
            rubric
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "{rubric}"
        );
        assert_ne!(rubric, pairwise, "the two prompts hash differently");
        assert_eq!(rubric_prompt_sha256(), rubric, "deterministic");
        assert_eq!(pairwise_prompt_sha256(), pairwise, "deterministic");
    }

    #[test]
    fn prompts_ask_for_strict_json_and_a_nonempty_explanation() {
        for prompt in [RUBRIC_PROMPT, PAIRWISE_PROMPT] {
            assert!(prompt.contains("\"score\""), "{prompt}");
            assert!(prompt.contains("\"explanation\""), "{prompt}");
            assert!(prompt.contains("exactly one JSON object"), "{prompt}");
            assert!(prompt.contains("malformed"), "{prompt}");
        }
        let temperature = JUDGE_TEMPERATURE;
        let max_tokens = JUDGE_MAX_TOKENS;
        assert_eq!(temperature, 0.0);
        assert!((1..=4096).contains(&max_tokens));
    }

    #[test]
    fn user_messages_carry_input_rubric_and_candidate() {
        let input = json!({"message": "Where is my parcel?"});
        let msg = rubric_user_message(&input, "Names the order status", "It is on the way.");
        let parsed: Value = serde_json::from_str(&msg).expect("json");
        assert_eq!(parsed["input"], input);
        assert_eq!(parsed["rubric"], "Names the order status");
        assert_eq!(parsed["candidate"], "It is on the way.");

        let pair = pairwise_user_message(&input, "A reference", "B candidate");
        let parsed: Value = serde_json::from_str(&pair).expect("json");
        assert_eq!(parsed["reference_a"], "A reference");
        assert_eq!(parsed["candidate_b"], "B candidate");
    }
}

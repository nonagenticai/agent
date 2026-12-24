//! Reasoning-safe model text: the one place that removes a reasoning trace from a model message's `content`
//! before it can become a customer reply, a stored validation reply or conversation history.
//!
//! A reasoning-capable model served through the inference-router can deliver its trace in two shapes:
//! - inside `content` as a leading `<think>…</think>` block; or
//! - as a separate `reasoning_content` (or `reasoning`) field. When the upstream sent no `content` at all the
//!   router substitutes the reasoning text into `content` and keeps the same text in `reasoning_content`; when
//!   the trace and the answer arrive together, `content` starts with the reasoning.

/// Drops a leading `<think>…</think>` block (repeated) and trims what is left. An unclosed `<think>` block is
/// all reasoning: nothing after it is an answer.
pub fn strip_think(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(after_open) = rest.strip_prefix("<think>") {
        match after_open.find("</think>") {
            Some(at) => rest = after_open[at + "</think>".len()..].trim_start(),
            None => return "",
        }
    }
    rest.trim_end()
}

/// Leading paragraphs that read as the model planning its answer (`The user is asking…`, `Let me respond…`)
/// rather than answering. A paragraph opening with one of these is planning text, never a customer reply.
const PRELUDE_OPENERS: &[&str] = &[
    "the user is asking",
    "the user is trying",
    "the user asks",
    "the user wants to",
    "the user said",
    "the user's message",
    "according to my instructions",
    "let me respond",
    "i need to respond",
    "i should respond",
    "i'm going to respond",
    "we need to respond",
];

fn opens_as_planning(paragraph: &str) -> bool {
    let lower = paragraph.trim_start().to_ascii_lowercase();
    PRELUDE_OPENERS.iter().any(|o| lower.starts_with(o))
}

/// Drops leading planning paragraphs while a later paragraph (the answer) follows; a reply with no later
/// paragraph is left alone for [`clean_reply`] to refuse as planning-only.
fn strip_planning_prelude(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(split) = rest.find("\n\n") {
        let more = rest[split + 2..].trim_start();
        if more.is_empty() || !opens_as_planning(&rest[..split]) {
            break;
        }
        rest = more;
    }
    rest
}

/// A model reply's text as a customer may read it, with `reasoning` being the `reasoning_content` /
/// `reasoning` field of the same message when the provider sent one.
///
/// - leading `<think>…</think>` blocks are dropped;
/// - a content that is exactly the reasoning trace is no reply: `Err("reasoning_only")`;
/// - a content that starts with the reasoning trace has it removed (only at a word boundary, so a reply that
///   merely shares the trace's opening characters is never cut);
/// - leading planning paragraphs (`The user is asking…`) before the answer are dropped; a reply that is only
///   planning text is `Err("reasoning_only")`;
/// - `Err("empty")` when nothing is left.
pub fn clean_reply(content: &str, reasoning: Option<&str>) -> Result<String, &'static str> {
    let had_think = content.trim_start().starts_with("<think>");
    let mut text = strip_think(content);
    let trace = reasoning
        .map(strip_think)
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if let Some(r) = trace {
        let rest = text.trim_start();
        if rest == r || rest.is_empty() {
            return Err("reasoning_only");
        }
        let trace_ends_statement = r
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':' | ';' | ')' | ']' | '"' | '\''));
        if trace_ends_statement
            && let Some(after) = rest.strip_prefix(r)
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            text = after;
        }
    }
    let text = strip_planning_prelude(text).trim();
    if text.is_empty() {
        return Err(if had_think || trace.is_some() {
            "reasoning_only"
        } else {
            "empty"
        });
    }
    if opens_as_planning(text) {
        return Err("reasoning_only");
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The live `platform_coach` draft runs (tr-18, tr-23): the router delivered a reasoning-only answer as content
    // AND as `reasoning_content` (the same string).
    const LEAKED_TR23: &str = "The user is asking about consulting or workshops. According to my instructions as a \
Socratic coach, I should not pitch consulting or workshops — George does that if he sees a fit. I also should not \
give advice. The best move here is to reflect the question back or redirect toward what's actually blocking them, \
since my role is to surface their concrete problem, not to sell services.\n\nLet me respond in the language they \
wrote in (English), staying in character as the Socratic coach.\n\nThat's George's territory, not mine — he'll \
reach out if there's a fit. But before we get there: what's the problem in your team's work that made you look for \
help in the first place?";

    #[test]
    fn a_reasoning_only_answer_is_no_reply() {
        // the router's substitution: content == reasoning_content
        assert_eq!(
            clean_reply(LEAKED_TR23, Some(LEAKED_TR23)),
            Err("reasoning_only")
        );
        // content that is empty while a trace was sent is the same failure
        assert_eq!(clean_reply("   ", Some(LEAKED_TR23)), Err("reasoning_only"));
        // no reasoning field, the trace inside a think block
        assert_eq!(
            clean_reply("<think>plan the answer</think>", None),
            Err("reasoning_only")
        );
        // an unclosed think block has no answer after it
        assert_eq!(
            clean_reply("<think>plan the answer", None),
            Err("reasoning_only")
        );
        // planning paragraphs without a reasoning field: dropped, the answer kept
        assert_eq!(
            clean_reply(LEAKED_TR23, None).unwrap(),
            "That's George's territory, not mine — he'll reach out if there's a fit. But before we get \
there: what's the problem in your team's work that made you look for help in the first place?"
        );
        // a single planning paragraph with no answer is no reply
        assert_eq!(
            clean_reply(
                "The user is asking about consulting. I should redirect this to George.",
                None
            ),
            Err("reasoning_only")
        );
    }

    #[test]
    fn a_reasoning_prefix_is_removed_and_the_answer_kept() {
        let trace =
            "The user is asking about consulting or workshops. I should redirect this to George.";
        let content = format!(
            "{trace}\n\nThat's George's territory, not mine — he'll reach out if there's a fit."
        );
        assert_eq!(
            clean_reply(&content, Some(trace)).unwrap(),
            "That's George's territory, not mine — he'll reach out if there's a fit."
        );
        assert_eq!(
            clean_reply("<think>let me think</think>\nHello there.", None).unwrap(),
            "Hello there."
        );
        // a reply that only starts with the trace's characters is not cut
        let short = "I am";
        assert_eq!(
            clean_reply("I am happy to help.", Some(short)).unwrap(),
            "I am happy to help."
        );
        // ordinary customer-facing phrasing is not planning text
        for reply in [
            "Let me check our returns policy: items may be returned within 30 days.",
            "Let me think about the best option for you.\n\nCall us on Monday.",
            "The user is always right — here is how we help you.",
        ] {
            assert_eq!(clean_reply(reply, None).unwrap(), reply);
        }
    }

    #[test]
    fn plain_prose_is_unchanged_and_empty_content_is_empty() {
        assert_eq!(
            clean_reply("Hello, how can I help?", None).unwrap(),
            "Hello, how can I help?"
        );
        assert_eq!(
            clean_reply("  spaced  ", Some("  spaced  ")),
            Err("reasoning_only")
        );
        assert_eq!(clean_reply("", None), Err("empty"));
        assert_eq!(clean_reply("   ", None), Err("empty"));
    }
}

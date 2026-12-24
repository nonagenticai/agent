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
/// rather than answering. An opener alone is never enough to call a paragraph planning text: a staff-facing
/// reply can legitimately report what the user said or wants (`The user said they were charged twice.`), so a
/// paragraph counts as a planning prelude only when it also carries one of [`PLANNING_MARKERS`].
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

/// What a reasoning paragraph says about planning the reply itself (its instructions, its role, how it will
/// respond). A paragraph that opens like `The user wants to…` without one of these is ordinary reply text.
const PLANNING_MARKERS: &[&str] = &[
    "my instructions",
    "my role",
    "i should",
    "i need to",
    "i must",
    "i'm going to",
    "should not",
    "staying in character",
    "in character",
    "respond in",
    "respond with",
    "respond to the user",
    "redirect this",
    "best move",
    "in the language they",
];

fn starts_with_opener(lower: &str) -> bool {
    PRELUDE_OPENERS.iter().any(|o| lower.starts_with(o))
}

fn opens_as_planning(paragraph: &str) -> bool {
    let lower = paragraph.trim_start().to_ascii_lowercase();
    starts_with_opener(&lower) && PLANNING_MARKERS.iter().any(|m| lower.contains(m))
}

/// Drops leading planning paragraphs while a later paragraph (the answer) follows; a reply with no later
/// paragraph is left alone for [`clean_reply`] to refuse as planning-only. A leading paragraph that only opens
/// like planning (`The user is asking…`) is dropped too when the very next paragraph is planning text: the trace
/// continues across the break (`The user is asking X.\n\nI should respond Y.`). A marker in the next paragraph
/// of an otherwise ordinary reply never makes that reply planning text.
fn strip_planning_prelude(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(split) = rest.find("\n\n") {
        let more = rest[split + 2..].trim_start();
        if more.is_empty() {
            break;
        }
        let paragraph = &rest[..split];
        let next = more.split("\n\n").next().unwrap_or(more);
        let lower = paragraph.trim_start().to_ascii_lowercase();
        let planning =
            opens_as_planning(paragraph) || (starts_with_opener(&lower) && opens_as_planning(next));
        if !planning {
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
/// - a content that starts with the reasoning trace has it removed at a word boundary when the trace is a
///   whole paragraph, ends a statement, or is a long unpunctuated trace followed by an answer that starts a
///   fresh sentence (so a reply that merely continues the trace's opening words is never cut);
/// - leading planning paragraphs (`The user is asking… I should…`) before the answer are dropped; a reply that
///   is only planning text is `Err("reasoning_only")` (the refusal reads the first paragraph only, so a planning
///   marker in a later paragraph never refuses a genuine reply);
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
        // A trace ending in a code fence, markdown emphasis, bullet or emoji (or plain prose with no final
        // punctuation) is still a trace: strip any trace prefix that ends at a word or line boundary when the
        // trace is a whole paragraph, ends a statement, or is long enough not to be a short answer starter.
        if let Some(after) = rest.strip_prefix(r)
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            let trace_ends_statement = r.chars().last().is_some_and(|c| {
                matches!(
                    c,
                    '.' | '!' | '?' | ':' | ';' | ')' | ']' | '"' | '\'' | '`' | '*' | '_' | '…'
                )
            });
            let paragraph_break = after.trim_start_matches([' ', '\t']).starts_with('\n');
            // A long unpunctuated trace is only cut where the answer starts a fresh sentence
            // (capitalised, digit, symbol or emoji). A lowercase continuation is the same reply
            // sharing the opening words, not a trace followed by an answer.
            let answer_starts_fresh = after
                .trim_start()
                .chars()
                .next()
                .is_some_and(|c| !c.is_lowercase());
            let long_trace = (r.split_whitespace().count() >= 8 || r.chars().count() >= 40)
                && answer_starts_fresh;
            if trace_ends_statement || paragraph_break || long_trace {
                text = after;
            }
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
    let first = text.split("\n\n").next().unwrap_or(text).trim();
    if opens_as_planning(first) {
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
    fn a_trace_without_final_punctuation_still_strips_at_its_boundary() {
        // reasoning_content ending in a code fence, markdown emphasis or emoji is still the trace
        let fence = "Okay, let me work this out:\n- find the policy\n```\nreturns = 30 days\n```";
        let content = format!("{fence}\n\nThat's George's territory, not mine.");
        assert_eq!(
            clean_reply(&content, Some(fence)).unwrap(),
            "That's George's territory, not mine."
        );
        let emphasis = "Weighing the tone, maybe *warm*";
        assert_eq!(
            clean_reply(&format!("{emphasis} Real answer here."), Some(emphasis)).unwrap(),
            "Real answer here."
        );
        let emoji = "Let me map the steps out carefully 🙂";
        assert_eq!(
            clean_reply(&format!("{emoji}\n\nCall us on Monday."), Some(emoji)).unwrap(),
            "Call us on Monday."
        );
        // a short trace that is a whole paragraph is stripped at the line break too
        assert_eq!(
            clean_reply("Let me think\n\nHello there.", Some("Let me think")).unwrap(),
            "Hello there."
        );
        // the identical substitution (content == reasoning_content) fails even without punctuation
        let trace = "The user wants a refund and I need to check the order";
        assert_eq!(clean_reply(trace, Some(trace)), Err("reasoning_only"));
        // a short shared opening is not cut: "I am happy to help." keeps its first words
        assert_eq!(
            clean_reply("I am happy to help you today.", Some("I am happy to help")).unwrap(),
            "I am happy to help you today."
        );
    }

    #[test]
    fn a_long_unpunctuated_trace_is_stripped_only_before_a_fresh_sentence() {
        // Sole strip condition: exactly 8 words (35 chars), plain final letter, single-space answer.
        let by_words = "Let me check the order and get back";
        assert_eq!(by_words.split_whitespace().count(), 8);
        assert!(by_words.chars().count() < 40);
        assert_eq!(
            clean_reply(
                &format!("{by_words} The answer is forty days."),
                Some(by_words)
            )
            .unwrap(),
            "The answer is forty days."
        );
        // Sole strip condition: exactly 40 chars (7 words), plain final letter, single-space answer.
        let by_chars = "Shipping label and return form are ready";
        assert_eq!(by_chars.chars().count(), 40);
        assert!(by_chars.split_whitespace().count() < 8);
        assert_eq!(
            clean_reply(&format!("{by_chars} Real answer here."), Some(by_chars)).unwrap(),
            "Real answer here."
        );
    }

    #[test]
    fn a_long_shared_opening_in_a_genuine_reply_is_not_cut() {
        // 13-word trace ending on a plain letter, but the content continues that sentence in
        // lowercase: the whole thing is one reply sharing the opening, not trace + fresh answer.
        let trace = "I will check the order status and let you know the delivery date";
        let reply = format!("{trace} is tomorrow.");
        assert_eq!(clean_reply(&reply, Some(trace)).unwrap(), reply);
    }

    #[test]
    fn a_backtick_terminated_trace_alone_is_stripped_on_the_same_line() {
        // 5 words / 34 chars, no line break, no other terminator: only the backtick strips it.
        let trace = "The field is named `delivery_date`";
        assert_eq!(trace.chars().last(), Some('`'));
        assert_eq!(
            clean_reply(
                &format!("{trace} You'll see it on the confirmation page."),
                Some(trace)
            )
            .unwrap(),
            "You'll see it on the confirmation page."
        );
    }

    #[test]
    fn an_underscore_terminated_trace_alone_is_stripped_on_the_same_line() {
        // 5 words / 28 chars, no line break, no other terminator: only the underscore strips it.
        let trace = "Mark the status as _pending_";
        assert_eq!(trace.chars().last(), Some('_'));
        assert_eq!(
            clean_reply(&format!("{trace} Then confirm the change."), Some(trace)).unwrap(),
            "Then confirm the change."
        );
    }

    #[test]
    fn an_ellipsis_terminated_trace_alone_is_stripped_on_the_same_line() {
        // 5 words / 33 chars, no line break, no other terminator: only `…` strips it.
        let trace = "Thinking about the return window…";
        assert_eq!(trace.chars().last(), Some('…'));
        assert_eq!(
            clean_reply(
                &format!("{trace} You can return it within 30 days."),
                Some(trace)
            )
            .unwrap(),
            "You can return it within 30 days."
        );
    }

    #[test]
    fn staff_facing_user_meta_replies_are_not_refused_as_planning() {
        // "The user said…" / "The user wants to…" alone is a report of the user's words, not a reasoning trace
        for reply in [
            "The user said they were charged twice this month.",
            "The user wants to change their delivery address; you can update it on the account page.",
            "The user is trying to reset a password; the Forgot password link opens the reset page.",
            "The user's message reached our team and a colleague will reply today.",
            "We need to respond to your request within 48 hours.",
            "Let me respond to your concerns about the delay.",
        ] {
            assert_eq!(clean_reply(reply, None).unwrap(), reply, "{reply}");
        }
        // a multi-paragraph staff reply that opens with what the user said is kept whole
        let relay = "The user said the parcel never arrived.\n\nI've opened a replacement order; it ships tomorrow.";
        assert_eq!(clean_reply(relay, None).unwrap(), relay);
        // a marker in a later paragraph of a staff reply never turns the first paragraph into planning text
        for reply in [
            "The user said the parcel never arrived.\n\nI need to check with the courier before I confirm.",
            "The user said they were overcharged.\n\nI should refund the duplicate charge once verified.",
            "The user wants to cancel.\n\nI should call them back tomorrow.",
            "You can return an item within 30 days.\n\nThe user is asking about refunds. I should respond with the policy.",
        ] {
            assert_eq!(clean_reply(reply, None).unwrap(), reply, "{reply}");
        }
        // planning paragraphs are still dropped and a planning-only reply is refused
        assert_eq!(
            clean_reply(
                "The user wants to cancel. I should respond with the cancellation policy.",
                None
            ),
            Err("reasoning_only")
        );
        assert_eq!(
            clean_reply(
                "The user is asking about refunds. I need to respond with the returns policy.\n\n\
                 You can return an item within 30 days.",
                None
            )
            .unwrap(),
            "You can return an item within 30 days."
        );
        // a trace split across two paragraphs still strips both before the answer
        assert_eq!(
            clean_reply(
                "The user is asking about refunds.\n\n\
                 I should respond with the returns policy.\n\n\
                 You can return an item within 30 days.",
                None
            )
            .unwrap(),
            "You can return an item within 30 days."
        );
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

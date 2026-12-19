//! "The customer asks for a person" (B12 §3 flows): a conservative phrase match in English, Dutch and German. Words are
//! compared whole (lowercased, punctuation stripped), so `mensen` is not `mens` and `humane` is not `human`. A hyphen
//! is word-internal, so `human-in-the-loop` is one word and is not the handoff word `human`. A match queues a handover
//! item with reason `customer_asked` (the D64 value of the web `HandoverReason`).

/// Single words that, on their own in a message, ask for a person. A bare "human" (or "humans") is not here: it is
/// an ordinary mention ("human review", "the human side") unless it appears in an explicit request phrase below.
const WORDS: &[&str] = &[
    "medewerker",
    "mens",
    "mitarbeiter",
    "mitarbeiterin",
    "mensch",
    "menschen",
];

/// Word sequences that ask for a person.
const PHRASES: &[&str] = &[
    "talk to a human",
    "speak to a human",
    "speak with a human",
    "talk to a real human",
    "speak to a real human",
    "real human",
    "want a human",
    "need a human",
    "connect me to a human",
    "connect me to a person",
    "transfer me to a human",
    "transfer to a human",
    "real person",
    "live person",
    "live agent",
    "real agent",
    "human agent",
    "talk to someone",
    "speak to someone",
    "speak with someone",
    "talk to somebody",
    "speak to somebody",
    "talk to a person",
    "speak to a person",
    "speak with a person",
    "customer service agent",
    "echt persoon",
    "echte persoon",
    "iemand spreken",
    "met iemand praten",
    "iemand aan de lijn",
    "echte person",
    "echten person",
    "mit jemandem sprechen",
    "mit jemandem reden",
];

pub(crate) fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .map(|w| w.trim_matches('-'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Does `text` ask for a person?
pub fn asks_for_person(text: &str) -> bool {
    let ws = words(text);
    if ws.iter().any(|w| WORDS.contains(&w.as_str())) {
        return true;
    }
    PHRASES.iter().any(|p| {
        let pw: Vec<&str> = p.split(' ').collect();
        ws.windows(pw.len())
            .any(|win| win.iter().zip(&pw).all(|(a, b)| a == b))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_dutch_and_german_requests_match() {
        for t in [
            "I want to talk to a human!",
            "Can I speak to a real person please?",
            "talk to someone",
            "Ik wil een medewerker spreken",
            "Kan ik met een mens praten?",
            "Ich möchte einen Mitarbeiter sprechen",
            "Bitte einen Menschen.",
            "live agent",
            "Can I talk to a human please?",
            "I need to speak to a human.",
            "connect me to a human",
            "transfer me to a human",
            "I want a real human",
        ] {
            assert!(asks_for_person(t), "{t}");
        }
    }

    #[test]
    fn ordinary_messages_do_not_match() {
        for t in [
            "Where is my order?",
            "Wat kost verzending naar België?",
            "Mensen zeggen dat het snel is",
            "That was humane of you",
            "Wann kommt mein Paket?",
            "The person who delivered it was rude",
            // A compound keeps its hyphens: the whole word is not a handoff word.
            "Is human-in-the-loop review part of this?",
            "we use a human-in-the-middle check",
            "the human-on-the-loop policy",
            "human-to-human handover is disabled",
            "that is a human-agent pairing",
            "human",
            "Human.",
            "humans",
            "The human review step is scheduled for Tuesday.",
            "Can a human forum be replaced entirely by gates?",
            "",
        ] {
            assert!(!asks_for_person(t), "{t}");
        }
    }

    /// The shared corpus also feeds the Lean model (proof/vectors/agent-vectors.json): drift fails one side.
    #[test]
    fn the_handoff_corpus_matches_the_proof_vectors() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../../../proof/vectors/agent-vectors.json"))
                .unwrap();
        for c in v["handoff"].as_array().unwrap() {
            let text = c["text"].as_str().unwrap();
            assert_eq!(
                asks_for_person(text),
                c["expected"].as_bool().unwrap(),
                "{text}"
            );
        }
    }

    #[test]
    fn a_hyphenated_phrase_is_still_one_word() {
        assert_eq!(words("human-in-the-loop"), vec!["human-in-the-loop"]);
        assert_eq!(words("-human-"), vec!["human"]);
        // a bare token, hyphen-trimmed or not, is a mention and never a handover request on its own
        assert!(!asks_for_person("-human-"));
        assert!(!asks_for_person("human"));
    }
}

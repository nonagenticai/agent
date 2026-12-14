//! AG-UI 1.0 run events for a web chat conversation (wave 1, A3): one run is one agent turn.
//!
//! The wire is SSE: every `data:` frame is one AG-UI event object, and the event's `type` is the JSON field the
//! protocol reads (never the SSE event name). Ported from chat-bridge `src/agui/translate.ts`, reduced to what this
//! platform produces: a runtime turn is stored and answered whole, so the answer is one `TEXT_MESSAGE_CONTENT`
//! rather than deltas. Surfaces replay as `ACTIVITY_SNAPSHOT`s before any text, so a reload paints the cards from
//! the store without waiting for a turn.
use serde_json::{Value, json};

/// The run id used on the wire when the client sends none.
pub fn new_run_id() -> String {
    format!("run-{}", uuid::Uuid::new_v4().simple())
}

/// The events of one run: `RUN_STARTED`, one `STATE_SNAPSHOT`, one `ACTIVITY_SNAPSHOT` per stored surface, the
/// answer's `TEXT_MESSAGE_*` (absent when the turn produced no text), and exactly one terminal event
/// (`RUN_FINISHED`, or `RUN_ERROR` with a fixed protocol message and the internal code kept apart).
pub fn run_events(
    thread: &str,
    run: &str,
    surfaces: &[Value],
    answer: Option<&str>,
    error: Option<&str>,
) -> Vec<Value> {
    let message_id = format!("msg-{run}");
    let mut events = vec![
        json!({"type": "RUN_STARTED", "threadId": thread, "runId": run}),
        json!({
            "type": "STATE_SNAPSHOT",
            "snapshot": {
                "threadId": thread, "runId": run, "state": {},
                "cursor": "0", "actions": [],
            },
        }),
    ];
    for surface in surfaces {
        let (Some(id), Some(operations)) = (
            surface.get("surfaceId").and_then(Value::as_str),
            surface.get("operations").cloned(),
        ) else {
            continue;
        };
        events.push(json!({
            "type": "ACTIVITY_SNAPSHOT",
            "messageId": format!("a2ui-surface-{thread}-{id}"),
            "activityType": "a2ui-surface",
            "content": {"a2ui_operations": operations},
            "replace": true,
        }));
    }
    if let Some(code) = error {
        events.push(json!({
            "type": "RUN_ERROR",
            "message": "assistant_unavailable",
            "code": code,
        }));
        return events;
    }
    if let Some(text) = answer.filter(|t| !t.trim().is_empty()) {
        events.push(json!({
            "type": "TEXT_MESSAGE_START", "messageId": message_id, "role": "assistant",
        }));
        events.push(json!({
            "type": "TEXT_MESSAGE_CONTENT", "messageId": message_id, "delta": text,
        }));
        events.push(json!({"type": "TEXT_MESSAGE_END", "messageId": message_id}));
    }
    events.push(json!({"type": "RUN_FINISHED", "threadId": thread, "runId": run}));
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_has_one_terminal_event_and_the_answer_between_its_text_marks() {
        let events = run_events("wc_1", "r1", &[], Some("Forty seats."), None);
        let types: Vec<&str> = events.iter().filter_map(|e| e["type"].as_str()).collect();
        assert_eq!(
            types,
            [
                "RUN_STARTED",
                "STATE_SNAPSHOT",
                "TEXT_MESSAGE_START",
                "TEXT_MESSAGE_CONTENT",
                "TEXT_MESSAGE_END",
                "RUN_FINISHED"
            ]
        );
        assert_eq!(events[3]["messageId"], "msg-r1");
        assert_eq!(events[3]["delta"], "Forty seats.");
    }

    #[test]
    fn stored_surfaces_replay_before_any_text() {
        let surfaces = vec![json!({"surfaceId": "card", "operations": [{"createSurface": {}}]})];
        let events = run_events("wc_1", "r1", &surfaces, None, None);
        assert_eq!(events[2]["type"], "ACTIVITY_SNAPSHOT");
        assert_eq!(events[2]["messageId"], "a2ui-surface-wc_1-card");
        assert_eq!(
            events[2]["content"]["a2ui_operations"],
            json!([{"createSurface": {}}])
        );
        assert!(events.iter().all(|e| e["type"] != "TEXT_MESSAGE_START"));
        assert_eq!(events.last().unwrap()["type"], "RUN_FINISHED");
    }

    #[test]
    fn an_error_is_the_only_terminal_event_and_hides_the_internal_payload() {
        let events = run_events("wc_1", "r1", &[], Some("ignored"), Some("turn_failed"));
        let last = events.last().unwrap();
        assert_eq!(last["type"], "RUN_ERROR");
        assert_eq!(last["message"], "assistant_unavailable");
        assert_eq!(last["code"], "turn_failed");
        assert!(events.iter().all(|e| e["type"] != "RUN_FINISHED"));
        assert!(events.iter().all(|e| e["type"] != "TEXT_MESSAGE_CONTENT"));
    }
}

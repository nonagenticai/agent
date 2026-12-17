//! AG-UI 1.0 run events for a web chat conversation (wave 1, A3): one run is one agent turn.
//!
//! The wire is SSE: every `data:` frame is one AG-UI event object, and the event's `type` is the JSON field the
//! protocol reads (never the SSE event name). Ported from chat-bridge `src/agui/translate.ts`, reduced to what this
//! platform produces: a runtime turn is stored and answered whole, so the answer is one `TEXT_MESSAGE_CONTENT`
//! rather than fake deltas. Surfaces replay as `ACTIVITY_SNAPSHOT`s before any text, so a reload paints the cards
//! from the store without waiting for a turn; a surface created or changed during the turn is emitted again after
//! the answer. `STATE_SNAPSHOT` carries the data the run actually knows (thread/run, conversation, surfaces,
//! citations, available actions, cursor); `RUN_FINISHED` carries citations and attachment references when present;
//! a failed turn ends with `RUN_ERROR`, never a bare HTTP error once the run has started.
use serde_json::{Value, json};

/// The run id used on the wire when the client sends none.
pub fn new_run_id() -> String {
    format!("run-{}", uuid::Uuid::new_v4().simple())
}

/// Everything one run knows when its events are built. The defaults keep the pre-AG-UI callers' shape.
pub struct RunOutput<'a> {
    /// The answer text; absent when the turn produced no text.
    pub answer: Option<&'a str>,
    /// The internal error code of a failed turn; when set the run ends in `RUN_ERROR`.
    pub error: Option<&'a str>,
    /// Core's conversation id.
    pub conversation_id: Option<&'a str>,
    /// Stored surfaces before the turn: replayed as `ACTIVITY_SNAPSHOT`s before any text.
    pub surfaces_before: &'a [Value],
    /// Stored surfaces after the turn: new/changed ones are emitted after the answer.
    pub surfaces_after: &'a [Value],
    /// Visitor-safe citations (`title` + `provenance.source_url` only).
    pub citations: &'a [Value],
    /// Visitor-safe attachment references of the turn's reply.
    pub attachments: &'a [Value],
    /// The client's `RunAgentInput.state`, echoed in the state snapshot when present.
    pub state: Option<Value>,
    /// The turn status (`answered`, `queued`, …), carried in `RUN_FINISHED.result`.
    pub status: Option<&'a str>,
    /// A real message or surface count for the state snapshot's cursor.
    pub cursor: Option<String>,
}

impl<'a> Default for RunOutput<'a> {
    fn default() -> Self {
        Self {
            answer: None,
            error: None,
            conversation_id: None,
            surfaces_before: &[],
            surfaces_after: &[],
            citations: &[],
            attachments: &[],
            state: None,
            status: None,
            cursor: None,
        }
    }
}

fn push_surfaces(events: &mut Vec<Value>, thread: &str, surfaces: &[Value]) {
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
}

/// The surface actions declared by the stored surfaces, as deterministic `{surfaceId, name}` objects.
fn surface_actions(surfaces: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for surface in surfaces {
        let (Some(id), Some(operations)) = (
            surface.get("surfaceId").and_then(Value::as_str),
            surface.get("operations").and_then(Value::as_array),
        ) else {
            continue;
        };
        let targets = super::a2ui::declared_actions(operations);
        let mut names: Vec<String> = targets.events.into_iter().collect();
        names.sort();
        for name in names {
            out.push(json!({"surfaceId": id, "name": name}));
        }
    }
    out
}

/// The events of one run: `RUN_STARTED`, one `STATE_SNAPSHOT`, one `ACTIVITY_SNAPSHOT` per stored pre-turn
/// surface, the answer's `TEXT_MESSAGE_*` (absent when the turn produced no text) and any surface created/changed
/// during the run, and exactly one terminal event (`RUN_FINISHED`, or `RUN_ERROR` with a fixed protocol message
/// and the internal code kept apart).
pub fn events(thread: &str, run: &str, out: &RunOutput<'_>) -> Vec<Value> {
    let message_id = format!("msg-{run}");
    let effective_surfaces = if out.surfaces_after.is_empty() {
        out.surfaces_before
    } else {
        out.surfaces_after
    };
    let surface_ids: Vec<&str> = effective_surfaces
        .iter()
        .filter_map(|s| s.get("surfaceId").and_then(Value::as_str))
        .collect();
    let mut snapshot = json!({
        "threadId": thread,
        "runId": run,
        "state": out.state.clone().filter(|v| !v.is_null()).unwrap_or_else(|| json!({})),
        "cursor": out.cursor.clone().unwrap_or_else(|| effective_surfaces.len().to_string()),
        "surfaceIds": surface_ids,
        "citations": out.citations.to_vec(),
        "actions": surface_actions(effective_surfaces),
    });
    if let Some(id) = out.conversation_id {
        snapshot["conversationId"] = json!(id);
    }
    let mut events = vec![
        json!({"type": "RUN_STARTED", "threadId": thread, "runId": run}),
        json!({"type": "STATE_SNAPSHOT", "snapshot": snapshot}),
    ];
    push_surfaces(&mut events, thread, out.surfaces_before);
    if let Some(code) = out.error {
        events.push(json!({
            "type": "RUN_ERROR",
            "message": "assistant_unavailable",
            "code": code,
            "threadId": thread,
            "runId": run,
        }));
        return events;
    }
    if let Some(text) = out.answer.filter(|t| !t.trim().is_empty()) {
        events.push(json!({
            "type": "TEXT_MESSAGE_START", "messageId": message_id, "role": "assistant",
        }));
        events.push(json!({
            "type": "TEXT_MESSAGE_CONTENT", "messageId": message_id, "delta": text,
        }));
        events.push(json!({"type": "TEXT_MESSAGE_END", "messageId": message_id}));
    }
    // surfaces created or patched during the turn, after the text, each a full snapshot (`replace: true`)
    let changed: Vec<Value> = out
        .surfaces_after
        .iter()
        .filter(|surface| {
            let Some(id) = surface.get("surfaceId").and_then(Value::as_str) else {
                return false;
            };
            match out
                .surfaces_before
                .iter()
                .find(|before| before.get("surfaceId").and_then(Value::as_str) == Some(id))
            {
                Some(before) => before.get("operations") != surface.get("operations"),
                None => true,
            }
        })
        .cloned()
        .collect();
    push_surfaces(&mut events, thread, &changed);
    let mut finished = json!({"type": "RUN_FINISHED", "threadId": thread, "runId": run});
    let mut result = serde_json::Map::new();
    if let Some(id) = out.conversation_id {
        result.insert("conversationId".into(), json!(id));
    }
    if let Some(status) = out.status {
        result.insert("status".into(), json!(status));
    }
    if !out.citations.is_empty() {
        result.insert("citations".into(), json!(out.citations.to_vec()));
    }
    if !out.attachments.is_empty() {
        result.insert("attachments".into(), json!(out.attachments.to_vec()));
    }
    if !result.is_empty() {
        finished["result"] = Value::Object(result);
    }
    events.push(finished);
    events
}

/// The original compact entry point (surfaces replayed before text, no post-turn refresh): kept for callers that
/// have no conversation/surface/citation context.
pub fn run_events(
    thread: &str,
    run: &str,
    surfaces: &[Value],
    answer: Option<&str>,
    error: Option<&str>,
) -> Vec<Value> {
    let out = RunOutput {
        answer,
        error,
        surfaces_before: surfaces,
        ..Default::default()
    };
    events(thread, run, &out)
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

    #[test]
    fn a_surface_shown_during_the_run_is_emitted_after_the_text() {
        let before = vec![
            json!({"surfaceId": "card", "operations": [{"createSurface": {"surfaceId": "card"}}]}),
        ];
        let after = vec![
            json!({"surfaceId": "card", "operations": [{"createSurface": {"surfaceId": "card", "components": []}}]}),
            json!({"surfaceId": "new", "operations": [{"createSurface": {"surfaceId": "new", "components": [{"id": "btn", "action": {"event": {"name": "book_call"}}}]}}]}),
        ];
        let citations = vec![json!({"title": "Returns"})];
        let attachments = vec![json!({"id": "a1", "display_name": "bill.pdf"})];
        let out = RunOutput {
            answer: Some("Done."),
            conversation_id: Some("conv-1"),
            surfaces_before: &before,
            surfaces_after: &after,
            citations: &citations,
            attachments: &attachments,
            state: Some(json!({"page": "pricing"})),
            status: Some("answered"),
            cursor: Some("4".into()),
            ..Default::default()
        };
        let evs = events("wc_1", "r1", &out);
        let types: Vec<&str> = evs.iter().filter_map(|e| e["type"].as_str()).collect();
        assert_eq!(
            types,
            [
                "RUN_STARTED",
                "STATE_SNAPSHOT",
                "ACTIVITY_SNAPSHOT",
                "TEXT_MESSAGE_START",
                "TEXT_MESSAGE_CONTENT",
                "TEXT_MESSAGE_END",
                "ACTIVITY_SNAPSHOT",
                "ACTIVITY_SNAPSHOT",
                "RUN_FINISHED"
            ]
        );
        // deterministic message ids, no random UUID on the wire
        assert_eq!(evs[4]["messageId"], "msg-r1");
        assert!(
            evs.iter()
                .filter(|e| e["type"] == "ACTIVITY_SNAPSHOT")
                .all(|e| e["messageId"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("a2ui-surface-wc_1-")))
        );
        let snapshot = &evs[1]["snapshot"];
        assert_eq!(snapshot["threadId"], "wc_1");
        assert_eq!(snapshot["runId"], "r1");
        assert_eq!(snapshot["conversationId"], "conv-1");
        assert_eq!(snapshot["state"], json!({"page": "pricing"}));
        assert_eq!(snapshot["cursor"], "4");
        assert_eq!(snapshot["surfaceIds"], json!(["card", "new"]));
        assert_eq!(snapshot["citations"], json!([{"title": "Returns"}]));
        assert_eq!(
            snapshot["actions"],
            json!([{"surfaceId": "new", "name": "book_call"}])
        );
        let last = evs.last().unwrap();
        assert_eq!(last["type"], "RUN_FINISHED");
        assert_eq!(last["result"]["status"], "answered");
        assert_eq!(last["result"]["conversationId"], "conv-1");
        assert_eq!(last["result"]["citations"], json!([{"title": "Returns"}]));
        assert_eq!(
            last["result"]["attachments"],
            json!([{"id": "a1", "display_name": "bill.pdf"}])
        );
    }

    #[test]
    fn unchanged_surfaces_are_not_re_emitted_after_the_text() {
        let s = vec![json!({"surfaceId": "card", "operations": [{"createSurface": {}}]})];
        let out = RunOutput {
            answer: Some("Hi"),
            surfaces_before: &s,
            surfaces_after: &s,
            ..Default::default()
        };
        let evs = events("wc_1", "r1", &out);
        let snapshots = evs
            .iter()
            .filter(|e| e["type"] == "ACTIVITY_SNAPSHOT")
            .count();
        assert_eq!(snapshots, 1, "pre-turn replay only");
    }
}

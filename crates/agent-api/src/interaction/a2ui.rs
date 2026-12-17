//! A2UI 1.0 surfaces on the channel wire: the envelopes a turn emits, the cumulative state a reconnect replays, and
//! the action a rendered card sends back.
//!
//! The envelope shape is the upstream one the chat-bridge adapter already speaks: an array of single-key objects
//! (`createSurface`, `updateComponents`, `updateDataModel`, `deleteSurface`), each payload naming its `surfaceId`.
//! This module owns three pure things and nothing else:
//!
//! - [`SurfaceAccumulator`] — applies a frame's envelopes per conversation thread, so a patch that arrives in a later
//!   turn still has the base it was written against, and a reconnect can replay every surface before any text.
//! - [`parse_action`] — reads a card's action off a request, bounded (ids, name, context bytes) and never silently
//!   dropped when it is present but malformed.
//! - [`declared_actions`] / [`validate_action`] — the provenance rule: the surface must belong to this thread, the
//!   name must be declared by a component on it, and a `sourceComponentId` must be one of its components.
//!
//! Nothing here talks to the database, the model or the hub; the caller composes those.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The Basic Catalog every surface in this estate is validated against.
pub const CATALOG: &str = "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json";
/// Longest surface or component id accepted on the wire.
pub const MAX_ID_CHARS: usize = 128;
/// Longest action name accepted on the wire.
pub const MAX_NAME_CHARS: usize = 64;
/// Largest serialised `context` accepted (the cap that keeps a card from becoming a text-injection channel).
pub const MAX_CONTEXT_BYTES: usize = 4096;

/// The cumulative envelopes of one surface, base first: what an AG-UI `ACTIVITY_SNAPSHOT` and a reconnect both send.
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceSnapshot {
    pub surface_id: String,
    pub operations: Vec<Value>,
}

/// What one [`SurfaceAccumulator::apply`] changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    /// The touched surfaces' cumulative envelopes, in first-seen order, deduplicated.
    pub snapshots: Vec<SurfaceSnapshot>,
    /// Surface ids that existed and were deleted.
    pub deleted: Vec<String>,
    /// Surface ids whose patch had no base (dropped, never emitted).
    pub dropped: Vec<String>,
}

impl Applied {
    /// True when this apply touched nothing (the caller can skip the publish and the write).
    pub fn is_empty(&self) -> bool {
        self.snapshots.is_empty() && self.deleted.is_empty()
    }
}

/// Cumulative A2UI state, keyed per conversation thread then surface id. Two visitors never share a surface even
/// when the model reuses a `surfaceId`.
#[derive(Default)]
pub struct SurfaceAccumulator {
    threads: HashMap<String, HashMap<String, Vec<Value>>>,
}

impl SurfaceAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one frame's envelopes (`ui` array). A non-array frame carries no A2UI messages.
    pub fn apply(&mut self, thread_id: &str, messages: &Value) -> Applied {
        let mut applied = Applied::default();
        let Some(entries) = messages.as_array() else {
            return applied;
        };
        let mut changed: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for entry in entries {
            let Some(object) = entry.as_object() else {
                continue;
            };

            if let Some(created) = object.get("createSurface").and_then(Value::as_object) {
                let Some(surface_id) = payload_surface_id(created) else {
                    continue;
                };
                // A repeated createSurface REPLACES the surface: it becomes the new base.
                self.threads
                    .entry(thread_id.to_string())
                    .or_default()
                    .insert(surface_id.to_string(), vec![entry.clone()]);
                note(&mut changed, &mut seen, surface_id);
                continue;
            }

            let patch = object
                .get("updateComponents")
                .or_else(|| object.get("updateDataModel"))
                .and_then(Value::as_object);
            if let Some(patch) = patch {
                let Some(surface_id) = payload_surface_id(patch) else {
                    continue;
                };
                let Some(operations) = self
                    .threads
                    .get_mut(thread_id)
                    .and_then(|surfaces| surfaces.get_mut(surface_id))
                else {
                    // A patch without a base cannot be applied by the widget; dropping it is correct.
                    applied.dropped.push(surface_id.to_string());
                    continue;
                };
                operations.push(entry.clone());
                note(&mut changed, &mut seen, surface_id);
                continue;
            }

            if let Some(deleted) = object.get("deleteSurface").and_then(Value::as_object) {
                let Some(surface_id) = payload_surface_id(deleted) else {
                    continue;
                };
                let removed = self
                    .threads
                    .get_mut(thread_id)
                    .and_then(|surfaces| surfaces.remove(surface_id))
                    .is_some();
                // A create-then-delete in one frame still reports the id (it existed by the time of the delete).
                if removed || seen.contains(surface_id) {
                    applied.deleted.push(surface_id.to_string());
                    seen.remove(surface_id);
                    changed.retain(|id| id != surface_id);
                }
            }
            // Unknown keys and malformed entries fall through ignored.
        }

        for surface_id in changed {
            if let Some(operations) = self
                .threads
                .get(thread_id)
                .and_then(|surfaces| surfaces.get(&surface_id))
            {
                applied.snapshots.push(SurfaceSnapshot {
                    surface_id,
                    operations: operations.clone(),
                });
            }
        }
        applied
    }

    /// Hydrate from the database at run start. A surface a live frame already created is never overwritten by older
    /// stored state.
    pub fn seed(&mut self, thread_id: &str, rows: impl IntoIterator<Item = SurfaceSnapshot>) {
        for row in rows {
            let surfaces = self.threads.entry(thread_id.to_string()).or_default();
            surfaces
                .entry(row.surface_id)
                .or_insert_with(|| row.operations);
        }
    }

    /// Every surface of one thread, base first, for a reconnect replay.
    pub fn snapshot(&self, thread_id: &str) -> Vec<SurfaceSnapshot> {
        self.threads
            .get(thread_id)
            .map(|surfaces| {
                surfaces
                    .iter()
                    .map(|(surface_id, operations)| SurfaceSnapshot {
                        surface_id: surface_id.clone(),
                        operations: operations.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The envelopes of one surface, or `None` when this thread never received it.
    pub fn operations(&self, thread_id: &str, surface_id: &str) -> Option<&[Value]> {
        self.threads
            .get(thread_id)
            .and_then(|surfaces| surfaces.get(surface_id))
            .map(Vec::as_slice)
    }
}

fn payload_surface_id(payload: &serde_json::Map<String, Value>) -> Option<&str> {
    payload
        .get("surfaceId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn note(changed: &mut Vec<String>, seen: &mut HashSet<String>, surface_id: &str) {
    if seen.insert(surface_id.to_string()) {
        changed.push(surface_id.to_string());
    }
}

/// The action a rendered card sends back to the agent (the A2UI 1.0 middleware wire shape).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceAction {
    pub surface_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_component_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

/// Why an action was refused. `code()` is the wire string the route answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionError {
    /// The field is present but the shape, an id, the name or the context size is wrong.
    Malformed,
    /// The surface does not belong to this conversation.
    UnknownSurface,
    /// The named action (or its source component) is not declared by the surface.
    UnknownAction,
}

impl ActionError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => "a2ui_action_malformed",
            Self::UnknownSurface => "unknown_surface_action",
            Self::UnknownAction => "unknown_surface_action",
        }
    }
}

/// Read `action` off a request body. `Ok(None)` means the field was absent (a plain text turn).
pub fn parse_action(raw: Option<&Value>) -> Result<Option<SurfaceAction>, ActionError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(object) = raw.as_object() else {
        return Err(ActionError::Malformed);
    };
    // A card action carries known members only; `userMessage` is accepted (A2UI 1.0) and ignored here.
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "surfaceId" | "name" | "sourceComponentId" | "context" | "timestamp" | "userMessage"
        ) {
            return Err(ActionError::Malformed);
        }
    }
    if let Some(m) = object.get("userMessage").and_then(Value::as_str) {
        if m.chars().count() > 500 || m.chars().any(char::is_control) {
            return Err(ActionError::Malformed);
        }
    }
    let Some(surface_id) = object.get("surfaceId").and_then(Value::as_str) else {
        return Err(ActionError::Malformed);
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return Err(ActionError::Malformed);
    };
    if !bounded_id(surface_id, MAX_ID_CHARS) || !bounded_id(name, MAX_NAME_CHARS) {
        return Err(ActionError::Malformed);
    }
    let source_component_id = match object.get("sourceComponentId") {
        None => None,
        Some(v) => {
            let Some(id) = v.as_str() else {
                return Err(ActionError::Malformed);
            };
            if !bounded_id(id, MAX_ID_CHARS) {
                return Err(ActionError::Malformed);
            }
            Some(id.to_string())
        }
    };
    let timestamp = match object.get("timestamp") {
        None => None,
        Some(v) => {
            let Some(t) = v.as_str() else {
                return Err(ActionError::Malformed);
            };
            if !bounded_id(t, MAX_ID_CHARS) {
                return Err(ActionError::Malformed);
            }
            Some(t.to_string())
        }
    };
    let context = match object.get("context") {
        None => None,
        Some(v) => {
            if !v.is_object() {
                return Err(ActionError::Malformed);
            }
            // Serialised size, not key count: the cap stops a card from becoming a text-injection channel.
            if v.to_string().len() > MAX_CONTEXT_BYTES {
                return Err(ActionError::Malformed);
            }
            Some(v.clone())
        }
    };
    Ok(Some(SurfaceAction {
        surface_id: surface_id.to_string(),
        name: name.to_string(),
        source_component_id,
        context,
        timestamp,
    }))
}

fn bounded_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max
        && !value.chars().any(|c| c.is_control() || c == '\u{7f}')
}

/// What a surface can send back: its component ids and the event names its components declare, with the
/// components that declare each event (provenance for an action's `sourceComponentId`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActionTargets {
    pub components: HashSet<String>,
    pub events: HashSet<String>,
    pub event_sources: HashMap<String, HashSet<String>>,
}

/// Walk a surface's envelopes and collect every component id and every `action.event.name`.
///
/// Pure and idempotent: replayed frames re-add the same entries. An envelope kind this build does not know
/// contributes nothing, which is the safe direction.
pub fn declared_actions(operations: &[Value]) -> ActionTargets {
    let mut targets = ActionTargets::default();
    for entry in operations {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let source = object
            .get("createSurface")
            .or_else(|| object.get("updateComponents"))
            .and_then(Value::as_object);
        let Some(source) = source else {
            continue;
        };
        let Some(components) = source.get("components") else {
            continue;
        };
        match components {
            Value::Array(items) => items.iter().filter_map(Value::as_object).for_each(|c| {
                declare_component(&mut targets, c);
            }),
            Value::Object(map) => map.values().filter_map(Value::as_object).for_each(|c| {
                declare_component(&mut targets, c);
            }),
            _ => {}
        }
    }
    targets
}

fn declare_component(targets: &mut ActionTargets, component: &serde_json::Map<String, Value>) {
    let id = component
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(id) = id {
        targets.components.insert(id.to_string());
    }
    let event = component
        .get("action")
        .and_then(Value::as_object)
        .and_then(|action| action.get("event"))
        .and_then(Value::as_object);
    if let Some(name) = event
        .and_then(|e| e.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        targets.events.insert(name.to_string());
        if let Some(id) = id {
            targets
                .event_sources
                .entry(name.to_string())
                .or_default()
                .insert(id.to_string());
        }
    }
}

/// The provenance rule: the surface belongs to this conversation, the name is declared by a component on it, and a
/// `sourceComponentId` (when given) is one of its components.
pub fn validate_action(action: &SurfaceAction, operations: &[Value]) -> Result<(), ActionError> {
    let targets = declared_actions(operations);
    if !targets.events.contains(&action.name) {
        return Err(ActionError::UnknownAction);
    }
    if let Some(component) = action.source_component_id.as_deref() {
        // The source component must be one that declares THIS event, not merely any component on the surface.
        let declares = targets
            .event_sources
            .get(&action.name)
            .is_some_and(|ids| ids.contains(component));
        if !declares {
            return Err(ActionError::UnknownAction);
        }
    }
    Ok(())
}

/// The text a turn carries for an action, in the form the model reads: the action's typed context, compact JSON.
/// The surface never becomes model-authored HTML; it is data.
pub fn action_prompt(action: &SurfaceAction) -> String {
    let mut body = serde_json::json!({
        "surfaceId": action.surface_id,
        "name": action.name,
    });
    if let Some(component) = action.source_component_id.as_deref() {
        body["sourceComponentId"] = Value::String(component.to_string());
    }
    if let Some(context) = action.context.as_ref() {
        body["context"] = context.clone();
    }
    format!("A2UI user action:\n{body}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create(surface: &str) -> Value {
        json!({"createSurface": {"surfaceId": surface, "catalogId": CATALOG,
            "components": [{"id": "root", "component": "Column"}], "data": {}}})
    }

    #[test]
    fn create_surface_is_the_base() {
        let mut acc = SurfaceAccumulator::new();
        let applied = acc.apply("t1", &json!([create("card")]));
        assert_eq!(applied.snapshots.len(), 1);
        assert_eq!(applied.snapshots[0].surface_id, "card");
        assert_eq!(applied.snapshots[0].operations.len(), 1);
        assert!(applied.deleted.is_empty());
    }

    #[test]
    fn a_repeated_create_replaces_the_base() {
        let mut acc = SurfaceAccumulator::new();
        acc.apply("t1", &json!([create("card")]));
        let applied = acc.apply("t1", &json!([create("card")]));
        assert_eq!(applied.snapshots[0].operations.len(), 1);
    }

    #[test]
    fn a_patch_without_a_base_is_dropped() {
        let mut acc = SurfaceAccumulator::new();
        let applied = acc.apply(
            "t1",
            &json!([{"updateComponents": {"surfaceId": "card", "components": []}}]),
        );
        assert!(applied.snapshots.is_empty());
        assert_eq!(applied.dropped, vec!["card".to_string()]);
    }

    #[test]
    fn a_patch_after_a_base_accumulates() {
        let mut acc = SurfaceAccumulator::new();
        acc.apply("t1", &json!([create("card")]));
        let applied = acc.apply(
            "t1",
            &json!([{"updateDataModel": {"surfaceId": "card", "data": {"seats": 40}}}]),
        );
        assert_eq!(applied.snapshots[0].operations.len(), 2);
        assert_eq!(acc.snapshot("t1").len(), 1);
    }

    #[test]
    fn two_threads_never_share_a_surface() {
        let mut acc = SurfaceAccumulator::new();
        acc.apply("t1", &json!([create("card")]));
        let applied = acc.apply(
            "t2",
            &json!([{"updateComponents": {"surfaceId": "card", "components": []}}]),
        );
        assert_eq!(applied.dropped, vec!["card".to_string()]);
        assert!(acc.snapshot("t2").is_empty());
    }

    #[test]
    fn delete_reports_only_known_surfaces() {
        let mut acc = SurfaceAccumulator::new();
        acc.apply("t1", &json!([create("card")]));
        let unknown = acc.apply("t1", &json!([{"deleteSurface": {"surfaceId": "gone"}}]));
        assert!(unknown.deleted.is_empty());
        let known = acc.apply("t1", &json!([{"deleteSurface": {"surfaceId": "card"}}]));
        assert_eq!(known.deleted, vec!["card".to_string()]);
        assert!(acc.snapshot("t1").is_empty());
    }

    #[test]
    fn malformed_entries_are_ignored() {
        let mut acc = SurfaceAccumulator::new();
        let applied = acc.apply("t1", &json!([1, "x", {}, {"createSurface": {}}]));
        assert!(applied.is_empty());
        let applied = acc.apply("t1", &json!({"createSurface": {"surfaceId": "card"}}));
        assert!(applied.is_empty());
    }

    #[test]
    fn seed_never_overwrites_live_state() {
        let mut acc = SurfaceAccumulator::new();
        acc.apply("t1", &json!([create("card")]));
        acc.seed(
            "t1",
            vec![SurfaceSnapshot {
                surface_id: "card".into(),
                operations: vec![json!({"createSurface": {"surfaceId": "stale"}})],
            }],
        );
        assert_eq!(acc.operations("t1", "card").unwrap().len(), 1);
    }

    #[test]
    fn action_parse_bounds() {
        assert_eq!(parse_action(None), Ok(None));
        assert_eq!(parse_action(Some(&Value::Null)), Ok(None));
        assert_eq!(parse_action(Some(&json!({}))), Err(ActionError::Malformed));
        assert_eq!(
            parse_action(Some(&json!({"surfaceId": "card", "name": ""}))),
            Err(ActionError::Malformed)
        );
        assert_eq!(
            parse_action(Some(&json!({"surfaceId": "card", "name": "go\u{0}"}))),
            Err(ActionError::Malformed)
        );
        let big = "x".repeat(MAX_CONTEXT_BYTES);
        assert_eq!(
            parse_action(Some(
                &json!({"surfaceId": "card", "name": "go", "context": {"v": big}})
            )),
            Err(ActionError::Malformed)
        );
        let ok = parse_action(Some(&json!({
            "surfaceId": "card", "name": "go", "sourceComponentId": "btn", "context": {"seats": 40}
        })));
        let action = ok.unwrap().unwrap();
        assert_eq!(action.name, "go");
        assert_eq!(action.source_component_id.as_deref(), Some("btn"));
    }

    #[test]
    fn declared_actions_read_create_and_update() {
        let created = create("card");
        let updated = json!({"updateComponents": {"surfaceId": "card", "components": [
            {"id": "btn", "component": "Button", "action": {"event": {"name": "book_call"}}}
        ]}});
        let targets = declared_actions(&[created, updated]);
        assert!(targets.components.contains("root"));
        assert!(targets.components.contains("btn"));
        assert!(targets.events.contains("book_call"));
    }

    #[test]
    fn declared_actions_accept_the_map_form() {
        let ops = vec![
            json!({"createSurface": {"surfaceId": "card", "components": {
                "root": {"id": "root", "component": "Column",
                         "action": {"event": {"name": "go"}}}
            }}}),
        ];
        let targets = declared_actions(&ops);
        assert!(targets.components.contains("root"));
        assert!(targets.events.contains("go"));
    }

    #[test]
    fn validate_requires_a_declared_event_and_component() {
        let ops = vec![
            json!({"createSurface": {"surfaceId": "card", "components": [
                {"id": "root", "component": "Column"}
            ]}}),
        ];
        let unknown = SurfaceAction {
            surface_id: "card".into(),
            name: "go".into(),
            source_component_id: None,
            context: None,
            timestamp: None,
        };
        assert_eq!(
            validate_action(&unknown, &ops),
            Err(ActionError::UnknownAction)
        );
        let ops = vec![
            json!({"createSurface": {"surfaceId": "card", "components": [
                {"id": "btn", "component": "Button", "action": {"event": {"name": "go"}}}
            ]}}),
        ];
        let ok = SurfaceAction {
            surface_id: "card".into(),
            name: "go".into(),
            source_component_id: Some("btn".into()),
            context: Some(json!({"seats": 40})),
            timestamp: None,
        };
        assert_eq!(validate_action(&ok, &ops), Ok(()));
        let wrong_component = SurfaceAction {
            source_component_id: Some("other".into()),
            ..ok.clone()
        };
        assert_eq!(
            validate_action(&wrong_component, &ops),
            Err(ActionError::UnknownAction)
        );
        // a component that exists on the surface but does not declare THIS event is refused too
        let ops_two = vec![
            json!({"createSurface": {"surfaceId": "card", "components": [
                {"id": "root", "component": "Column"},
                {"id": "btn", "component": "Button", "action": {"event": {"name": "go"}}}
            ]}}),
        ];
        let other_component = SurfaceAction {
            source_component_id: Some("root".into()),
            ..ok.clone()
        };
        assert_eq!(
            validate_action(&other_component, &ops_two),
            Err(ActionError::UnknownAction)
        );
    }

    #[test]
    fn parse_action_refuses_unknown_keys_and_accepts_user_message() {
        let base = json!({"surfaceId": "card", "name": "go"});
        assert!(parse_action(Some(&base)).is_ok());
        let with_message = json!({"surfaceId": "card", "name": "go", "userMessage": "Contact me"});
        assert!(parse_action(Some(&with_message)).is_ok());
        let unknown = json!({"surfaceId": "card", "name": "go", "role": "system"});
        assert_eq!(parse_action(Some(&unknown)), Err(ActionError::Malformed));
        assert_eq!(parse_action(Some(&Value::Null)), Ok(None));
    }

    #[test]
    fn action_prompt_is_data_not_markup() {
        let action = SurfaceAction {
            surface_id: "card".into(),
            name: "go".into(),
            source_component_id: None,
            context: Some(json!({"seats": 40})),
            timestamp: None,
        };
        let prompt = action_prompt(&action);
        assert!(prompt.starts_with("A2UI user action:\n"));
        assert!(prompt.contains("\"seats\":40"));
        assert!(!prompt.contains("<"));
    }
}

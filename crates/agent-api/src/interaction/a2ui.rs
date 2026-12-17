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
use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::surface_template::{MAX_COMPONENTS, validate_component_object};

/// The Basic Catalog every surface in this estate is validated against.
pub const CATALOG: &str = "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json";
/// Longest surface or component id accepted on the wire.
pub const MAX_ID_CHARS: usize = 128;
/// Longest action name accepted on the wire.
pub const MAX_NAME_CHARS: usize = 64;
/// Largest serialised `context` accepted (the cap that keeps a card from becoming a text-injection channel).
pub const MAX_CONTEXT_BYTES: usize = 4096;
/// Longest string value inside an action `context` (anything longer is refused, never silently truncated).
pub const MAX_CONTEXT_STRING_CHARS: usize = 512;
/// Deepest nesting inside an action `context`.
pub const MAX_CONTEXT_DEPTH: usize = 8;
/// Most entries in one action-context object or array.
pub const MAX_CONTEXT_ITEMS: usize = 64;
/// Most keys a template's `action.event.context` may declare.
pub const MAX_EVENT_CONTEXT_KEYS: usize = 32;
/// Most cumulative envelopes one stored surface may hold (base plus patches).
pub const MAX_OPERATIONS_PER_SURFACE: usize = 256;
/// Largest serialised stored surface, matching the edge widget's frame cap.
pub const MAX_SURFACE_BYTES: usize = 64 * 1024;
/// Most components (including root) one stored surface may hold; same cap as a surface template.
pub const MAX_COMPONENTS_PER_SURFACE: usize = MAX_COMPONENTS;
/// Future clock skew accepted on an action timestamp.
pub const ACTION_FUTURE_SKEW_SECS: i64 = 5 * 60;
/// Oldest age accepted on an action timestamp.
pub const ACTION_STALE_SECS: i64 = 15 * 60;
/// Longest timestamp string accepted on the wire.
pub const MAX_TIMESTAMP_CHARS: usize = 64;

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
    if let Some(m) = object.get("userMessage").and_then(Value::as_str)
        && (m.chars().count() > 500 || m.chars().any(char::is_control))
    {
        return Err(ActionError::Malformed);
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
    // A card action must carry a fresh ISO-8601 timestamp: the widget sets `new Date().toISOString()`, and a
    // replayed or forged old action is refused with the same 400 `a2ui_action_malformed` the other bad shapes use.
    let Some(timestamp) = object.get("timestamp").and_then(Value::as_str) else {
        return Err(ActionError::Malformed);
    };
    validate_timestamp(timestamp)?;
    let context = match object.get("context") {
        None => None,
        Some(v) => {
            let Some(map) = v.as_object() else {
                return Err(ActionError::Malformed);
            };
            // Serialised size, not key count: the cap stops a card from becoming a text-injection channel.
            if v.to_string().len() > MAX_CONTEXT_BYTES {
                return Err(ActionError::Malformed);
            }
            Some(Value::Object(sanitize_context_map(map, 0)?))
        }
    };
    Ok(Some(SurfaceAction {
        surface_id: surface_id.to_string(),
        name: name.to_string(),
        source_component_id,
        context,
        timestamp: Some(timestamp.to_string()),
    }))
}

fn bounded_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max
        && !value.chars().any(|c| c.is_control() || c == '\u{7f}')
}

/// Validate the action's ISO-8601 timestamp: parseable RFC 3339, not more than [`ACTION_FUTURE_SKEW_SECS`] in the
/// future and not older than [`ACTION_STALE_SECS`]. The caller's clock is the server's UTC clock.
fn validate_timestamp(raw: &str) -> Result<(), ActionError> {
    if !bounded_id(raw, MAX_TIMESTAMP_CHARS) {
        return Err(ActionError::Malformed);
    }
    let Ok(at) = DateTime::parse_from_rfc3339(raw) else {
        return Err(ActionError::Malformed);
    };
    let at = at.with_timezone(&Utc);
    let now = Utc::now();
    if at > now + Duration::seconds(ACTION_FUTURE_SKEW_SECS)
        || now - at > Duration::seconds(ACTION_STALE_SECS)
    {
        return Err(ActionError::Malformed);
    }
    Ok(())
}

/// Sanitise one action-context object: bounded keys/items, no control characters, nested values capped and card
/// numbers redacted before the context becomes the model's action prompt. Unknown keys are checked later against
/// the declaring component's `action.event.context` whitelist.
fn sanitize_context_map(
    map: &Map<String, Value>,
    depth: usize,
) -> Result<Map<String, Value>, ActionError> {
    if depth > MAX_CONTEXT_DEPTH || map.len() > MAX_CONTEXT_ITEMS {
        return Err(ActionError::Malformed);
    }
    let mut out = Map::new();
    for (key, value) in map {
        if !bounded_id(key, 64) {
            return Err(ActionError::Malformed);
        }
        out.insert(key.clone(), sanitize_context_value(value, depth)?);
    }
    Ok(out)
}

fn sanitize_context_value(value: &Value, depth: usize) -> Result<Value, ActionError> {
    if depth > MAX_CONTEXT_DEPTH {
        return Err(ActionError::Malformed);
    }
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(value.clone()),
        Value::String(s) => {
            if s.chars().count() > MAX_CONTEXT_STRING_CHARS || s.chars().any(char::is_control) {
                return Err(ActionError::Malformed);
            }
            Ok(Value::String(crate::turn::redact::redact(s).text))
        }
        Value::Array(items) => {
            if items.len() > MAX_CONTEXT_ITEMS {
                return Err(ActionError::Malformed);
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(sanitize_context_value(item, depth + 1)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => Ok(Value::Object(sanitize_context_map(map, depth + 1)?)),
    }
}

/// What a surface can send back: its component ids and the event names its components declare, with the
/// components that declare each event (provenance for an action's `sourceComponentId`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActionTargets {
    pub components: HashSet<String>,
    pub events: HashSet<String>,
    pub event_sources: HashMap<String, HashSet<String>>,
    /// Keys each event declares in its component `action.event.context` (the allowed action-context whitelist).
    pub event_context_keys: HashMap<String, HashSet<String>>,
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
        if let Some(context) = event
            .and_then(|e| e.get("context"))
            .and_then(Value::as_object)
        {
            let declared = targets
                .event_context_keys
                .entry(name.to_string())
                .or_default();
            for key in context.keys() {
                declared.insert(key.clone());
            }
        }
    }
}

/// The provenance rule: the surface belongs to this conversation, the name is declared by a component on it, and a
/// `sourceComponentId` (when given) is one of its components. When the declaring component declares an
/// `action.event.context` map, the action's context keys are a conservative whitelist: an unexpected key is refused
/// (`a2ui_action_malformed`), never passed to the model. A surface whose event declares no context map keeps the
/// existing bounded-context behaviour (backward compatible with older stored surfaces and contact-card actions).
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
    if let Some(declared) = targets.event_context_keys.get(&action.name)
        && let Some(context) = action.context.as_ref().and_then(Value::as_object)
    {
        for key in context.keys() {
            if !declared.contains(key) {
                return Err(ActionError::Malformed);
            }
        }
    }
    Ok(())
}

/// Validate a stored surface's cumulative envelopes before replay, history or action validation.
///
/// The checks are the same limits the producer and the renderer share: an array of single-operation envelopes
/// naming this surface, a `createSurface` base using the Basic Catalog, component shapes from the vendored
/// catalog, at most [`MAX_COMPONENTS_PER_SURFACE`] components, the one-`root` reachable acyclic id graph, and the
/// [`MAX_OPERATIONS_PER_SURFACE`] / [`MAX_SURFACE_BYTES`] caps. `deleteSurface` never appears in a stored live
/// surface (its row is removed instead). The error names the surface and the reason, never the payload.
pub fn validate_surface_operations(surface_id: &str, operations: &[Value]) -> Result<(), String> {
    if !bounded_id(surface_id, MAX_ID_CHARS) {
        return Err("a surface id is empty or too long".to_string());
    }
    if operations.is_empty() {
        return Err(format!("surface {surface_id}: has no envelopes"));
    }
    if operations.len() > MAX_OPERATIONS_PER_SURFACE {
        return Err(format!(
            "surface {surface_id}: more than {MAX_OPERATIONS_PER_SURFACE} envelopes"
        ));
    }
    if serde_json::to_string(operations)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > MAX_SURFACE_BYTES
    {
        return Err(format!(
            "surface {surface_id}: larger than {MAX_SURFACE_BYTES} bytes"
        ));
    }

    let mut components: BTreeMap<String, Value> = BTreeMap::new();
    let mut created = false;
    for entry in operations {
        let Some(object) = entry.as_object() else {
            return Err(format!("surface {surface_id}: an envelope is an object"));
        };
        let kinds: Vec<&str> = [
            "createSurface",
            "updateComponents",
            "updateDataModel",
            "deleteSurface",
        ]
        .into_iter()
        .filter(|k| object.contains_key(*k))
        .collect();
        if kinds.len() != 1 {
            return Err(format!(
                "surface {surface_id}: an envelope names exactly one A2UI operation"
            ));
        }
        for key in object.keys() {
            if key != kinds[0] && key != "version" {
                return Err(format!(
                    "surface {surface_id}: unexpected envelope key {key}"
                ));
            }
        }
        if let Some(version) = object.get("version")
            && version.as_str() != Some("1.0")
        {
            return Err(format!("surface {surface_id}: version must be \"1.0\""));
        }
        let payload = object
            .get(kinds[0])
            .and_then(Value::as_object)
            .ok_or_else(|| format!("surface {surface_id}: {} is an object", kinds[0]))?;
        let target = payload
            .get("surfaceId")
            .and_then(Value::as_str)
            .filter(|id| *id == surface_id);
        if target.is_none() {
            return Err(format!(
                "surface {surface_id}: an envelope names another surface"
            ));
        }
        match kinds[0] {
            "createSurface" => {
                if payload.get("catalogId").and_then(Value::as_str) != Some(CATALOG) {
                    return Err(format!(
                        "surface {surface_id}: createSurface must use the Basic Catalog"
                    ));
                }
                let raw = payload.get("components").ok_or_else(|| {
                    format!("surface {surface_id}: createSurface needs components")
                })?;
                let mut fresh = BTreeMap::new();
                collect_surface_components(raw, surface_id, &mut fresh)?;
                if fresh.is_empty() {
                    return Err(format!(
                        "surface {surface_id}: createSurface declares no components"
                    ));
                }
                if fresh.len() > MAX_COMPONENTS_PER_SURFACE {
                    return Err(format!(
                        "surface {surface_id}: more than {MAX_COMPONENTS_PER_SURFACE} components"
                    ));
                }
                let data = payload.get("dataModel").or_else(|| payload.get("data"));
                if let Some(data) = data
                    && !data.is_object()
                {
                    return Err(format!("surface {surface_id}: dataModel is an object"));
                }
                components = fresh;
                created = true;
            }
            "updateComponents" => {
                if !created {
                    return Err(format!(
                        "surface {surface_id}: updateComponents before createSurface"
                    ));
                }
                let raw = payload.get("components").ok_or_else(|| {
                    format!("surface {surface_id}: updateComponents needs components")
                })?;
                let mut patch = BTreeMap::new();
                collect_surface_components(raw, surface_id, &mut patch)?;
                for (id, component) in patch {
                    if !components.contains_key(&id)
                        && components.len() >= MAX_COMPONENTS_PER_SURFACE
                    {
                        return Err(format!(
                            "surface {surface_id}: more than {MAX_COMPONENTS_PER_SURFACE} components"
                        ));
                    }
                    components.insert(id, component);
                }
            }
            "updateDataModel" => {
                if !created {
                    return Err(format!(
                        "surface {surface_id}: updateDataModel before createSurface"
                    ));
                }
                let path = payload
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty());
                if let Some(path) = path {
                    if !path.starts_with('/')
                        || path.chars().count() > 256
                        || path.chars().any(char::is_control)
                    {
                        return Err(format!(
                            "surface {surface_id}: updateDataModel path is a JSON pointer"
                        ));
                    }
                } else if !(payload.get("data").is_some_and(Value::is_object)
                    || payload.get("value").is_some_and(Value::is_object))
                {
                    return Err(format!(
                        "surface {surface_id}: updateDataModel needs a path or data/value object"
                    ));
                }
            }
            "deleteSurface" => {
                return Err(format!(
                    "surface {surface_id}: a stored surface must not contain deleteSurface"
                ));
            }
            _ => unreachable!("kinds was filtered from the fixed list"),
        }
    }
    if !created {
        return Err(format!("surface {surface_id}: has no createSurface base"));
    }
    validate_component_graph(surface_id, &components)
}

fn collect_surface_components(
    raw: &Value,
    surface_id: &str,
    out: &mut BTreeMap<String, Value>,
) -> Result<(), String> {
    match raw {
        Value::Array(items) => {
            if items.len() > MAX_COMPONENTS_PER_SURFACE {
                return Err(format!(
                    "surface {surface_id}: more than {MAX_COMPONENTS_PER_SURFACE} components"
                ));
            }
            for item in items {
                let Some(object) = item.as_object() else {
                    return Err(format!("surface {surface_id}: a component is an object"));
                };
                insert_surface_component(None, object, surface_id, out)?;
            }
        }
        Value::Object(map) => {
            if map.len() > MAX_COMPONENTS_PER_SURFACE {
                return Err(format!(
                    "surface {surface_id}: more than {MAX_COMPONENTS_PER_SURFACE} components"
                ));
            }
            for (key, item) in map {
                let Some(object) = item.as_object() else {
                    return Err(format!("surface {surface_id}: a component is an object"));
                };
                insert_surface_component(Some(key), object, surface_id, out)?;
            }
        }
        _ => {
            return Err(format!("surface {surface_id}: components is a list or map"));
        }
    }
    Ok(())
}

fn insert_surface_component(
    key: Option<&str>,
    object: &Map<String, Value>,
    surface_id: &str,
    out: &mut BTreeMap<String, Value>,
) -> Result<(), String> {
    let declared = object.get("id").and_then(Value::as_str);
    let id = match (key, declared) {
        (Some(k), Some(d)) if k != d => {
            return Err(format!(
                "surface {surface_id}: component id {d} does not match its map key {k}"
            ));
        }
        (Some(k), _) => k,
        (None, Some(d)) => d,
        (None, None) => {
            return Err(format!("surface {surface_id}: a component needs an id"));
        }
    };
    if !bounded_id(id, MAX_ID_CHARS) {
        return Err(format!("surface {surface_id}: a component id is invalid"));
    }
    if out.contains_key(id) {
        return Err(format!(
            "surface {surface_id}: component id {id} is declared twice"
        ));
    }
    validate_component_object(id, object).map_err(|e| format!("surface {surface_id}: {e}"))?;
    out.insert(id.to_string(), Value::Object(object.clone()));
    Ok(())
}

fn validate_component_graph(
    surface_id: &str,
    components: &BTreeMap<String, Value>,
) -> Result<(), String> {
    if !components.contains_key("root") {
        return Err(format!("surface {surface_id}: has no root component"));
    }
    let mut referenced: HashSet<&str> = HashSet::new();
    let mut refs: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, component) in components {
        let Some(object) = component.as_object() else {
            return Err(format!("surface {surface_id}: component {id} is an object"));
        };
        let mut outgoing: Vec<&str> = Vec::new();
        for prop in ["child", "children", "trigger", "content"] {
            let Some(value) = object.get(prop) else {
                continue;
            };
            match value {
                Value::String(target) => outgoing.push(target.as_str()),
                Value::Array(items) => {
                    for item in items {
                        let Some(target) = item.as_str() else {
                            return Err(format!(
                                "surface {surface_id}: component {id}: {prop} names component ids"
                            ));
                        };
                        outgoing.push(target);
                    }
                }
                Value::Object(map) => {
                    let Some(target) = map.get("componentId").and_then(Value::as_str) else {
                        return Err(format!(
                            "surface {surface_id}: component {id}: {prop} names component ids"
                        ));
                    };
                    outgoing.push(target);
                }
                _ => {
                    return Err(format!(
                        "surface {surface_id}: component {id}: {prop} names component ids"
                    ));
                }
            }
        }
        for target in &outgoing {
            if !components.contains_key(*target) {
                return Err(format!(
                    "surface {surface_id}: component {id}: child {target} is not a component"
                ));
            }
            referenced.insert(*target);
        }
        refs.insert(id.as_str(), outgoing);
    }
    if referenced.contains("root") {
        return Err(format!(
            "surface {surface_id}: root is referenced by another component"
        ));
    }
    let roots: Vec<&str> = components
        .keys()
        .map(String::as_str)
        .filter(|id| !referenced.contains(*id))
        .collect();
    if roots.len() != 1 || roots[0] != "root" {
        return Err(format!(
            "surface {surface_id}: exactly one component is unreferenced and it is root"
        ));
    }
    let mut state: HashMap<&str, u8> = HashMap::new();
    let mut stack: Vec<(&str, usize)> = vec![("root", 0)];
    state.insert("root", 1);
    while let Some((id, next)) = stack.pop() {
        let outgoing = refs.get(id).map(Vec::as_slice).unwrap_or_default();
        if next >= outgoing.len() {
            state.insert(id, 2);
            continue;
        }
        stack.push((id, next + 1));
        let child = outgoing[next];
        match state.get(child).copied() {
            Some(1) => {
                return Err(format!(
                    "surface {surface_id}: component {id}: child {child} makes a cycle"
                ));
            }
            Some(2) => continue,
            _ => {
                state.insert(child, 1);
                stack.push((child, 0));
            }
        }
    }
    for id in components.keys() {
        if state.get(id.as_str()).copied() != Some(2) {
            return Err(format!(
                "surface {surface_id}: component {id} is unreachable from root"
            ));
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

    fn now_iso() -> String {
        Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[test]
    fn action_parse_bounds() {
        let ts = now_iso();
        assert_eq!(parse_action(None), Ok(None));
        assert_eq!(parse_action(Some(&Value::Null)), Ok(None));
        assert_eq!(parse_action(Some(&json!({}))), Err(ActionError::Malformed));
        assert_eq!(
            parse_action(Some(
                &json!({"surfaceId": "card", "name": "", "timestamp": ts.as_str()})
            )),
            Err(ActionError::Malformed)
        );
        assert_eq!(
            parse_action(Some(
                &json!({"surfaceId": "card", "name": "go\u{0}", "timestamp": ts.as_str()})
            )),
            Err(ActionError::Malformed)
        );
        let big = "x".repeat(MAX_CONTEXT_BYTES);
        assert_eq!(
            parse_action(Some(
                &json!({"surfaceId": "card", "name": "go", "timestamp": ts.as_str(), "context": {"v": big}})
            )),
            Err(ActionError::Malformed)
        );
        let ok = parse_action(Some(&json!({
            "surfaceId": "card", "name": "go", "sourceComponentId": "btn",
            "context": {"seats": 40}, "timestamp": ts
        })));
        let action = ok.unwrap().unwrap();
        assert_eq!(action.name, "go");
        assert_eq!(action.source_component_id.as_deref(), Some("btn"));
        assert_eq!(action.timestamp.as_deref(), Some(ts.as_str()));
    }

    #[test]
    fn action_timestamp_must_be_fresh_iso8601() {
        let missing = json!({"surfaceId": "card", "name": "go"});
        assert_eq!(parse_action(Some(&missing)), Err(ActionError::Malformed));
        let invalid = json!({"surfaceId": "card", "name": "go", "timestamp": "not-a-date"});
        assert_eq!(parse_action(Some(&invalid)), Err(ActionError::Malformed));
        let future = (Utc::now() + Duration::minutes(6)).to_rfc3339();
        assert_eq!(
            parse_action(Some(&json!({
                "surfaceId": "card", "name": "go", "timestamp": future
            }))),
            Err(ActionError::Malformed)
        );
        let stale = (Utc::now() - Duration::minutes(16)).to_rfc3339();
        assert_eq!(
            parse_action(Some(&json!({
                "surfaceId": "card", "name": "go", "timestamp": stale
            }))),
            Err(ActionError::Malformed)
        );
        let offset = (Utc::now() - Duration::minutes(1))
            .with_timezone(&chrono::FixedOffset::east_opt(2 * 3600).unwrap())
            .to_rfc3339();
        assert!(
            parse_action(Some(&json!({
                "surfaceId": "card", "name": "go", "timestamp": offset
            })))
            .is_ok()
        );
    }

    #[test]
    fn action_context_is_sanitised_and_redacted() {
        let ts = now_iso();
        let long = "x".repeat(MAX_CONTEXT_STRING_CHARS + 1);
        assert_eq!(
            parse_action(Some(&json!({
                "surfaceId": "card", "name": "go", "timestamp": ts.as_str(),
                "context": {"note": long}
            }))),
            Err(ActionError::Malformed)
        );
        assert_eq!(
            parse_action(Some(&json!({
                "surfaceId": "card", "name": "go", "timestamp": ts.as_str(),
                "context": {"note": "line\nbreak"}
            }))),
            Err(ActionError::Malformed)
        );
        let action = parse_action(Some(&json!({
            "surfaceId": "card", "name": "go", "timestamp": ts.as_str(),
            "context": {"card": "4111 1111 1111 1111", "email": "ada@example.com"}
        })))
        .unwrap()
        .unwrap();
        let context = action.context.unwrap();
        assert_eq!(context["card"], crate::turn::redact::CARD_REMOVED);
        assert_eq!(context["email"], "ada@example.com");
    }

    #[test]
    fn declared_context_keys_are_a_whitelist() {
        let ops = vec![
            json!({"createSurface": {"surfaceId": "card", "components": [
                {"id": "btn", "component": "Button", "action": {"event": {
                    "name": "contact_request",
                    "context": {"email": {"@path": "/email"}, "name": {"@path": "/name"}}
                }}}
            ]}}),
        ];
        let targets = declared_actions(&ops);
        assert!(targets.event_context_keys["contact_request"].contains("email"));
        let ts = now_iso();
        let request = |context: Value| {
            let raw = json!({
                "surfaceId": "card", "name": "contact_request",
                "sourceComponentId": "btn", "timestamp": ts.clone(), "context": context
            });
            let action = parse_action(Some(&raw)).unwrap().unwrap();
            validate_action(&action, &ops)
        };
        assert_eq!(
            request(json!({"email": "ada@example.com", "name": "Ada"})),
            Ok(())
        );
        assert_eq!(
            request(json!({"email": "ada@example.com", "role": "system"})),
            Err(ActionError::Malformed)
        );
    }

    #[test]
    fn stored_surface_validation_accepts_a_valid_graph_and_refuses_bad_ones() {
        let valid = vec![json!({"version": "1.0", "createSurface": {
            "surfaceId": "card", "catalogId": CATALOG,
            "components": [
                {"id": "root", "component": "Column", "children": ["title", "btn"]},
                {"id": "title", "component": "Text", "text": "Hello"},
                {"id": "btn", "component": "Button", "child": "label",
                 "action": {"event": {"name": "go", "context": {"email": {"@path": "/email"}}}}},
                {"id": "label", "component": "Text", "text": "Go"}
            ],
            "dataModel": {"email": "ada@example.com"}
        }})];
        assert_eq!(validate_surface_operations("card", &valid), Ok(()));
        let patch = json!({"updateDataModel": {"surfaceId": "card", "data": {"email": "grace@example.com"}}});
        let mut with_patch = valid.clone();
        with_patch.push(patch);
        assert_eq!(validate_surface_operations("card", &with_patch), Ok(()));

        // another surface id
        assert!(validate_surface_operations("other", &valid).is_err());
        // no base / empty
        assert!(validate_surface_operations("card", &[]).is_err());
        let no_base = vec![json!({"updateDataModel": {"surfaceId": "card", "data": {}}})];
        assert!(validate_surface_operations("card", &no_base).is_err());
        // wrong catalog / unknown component / bad graph / delete in stored
        let mut wrong_catalog = valid.clone();
        wrong_catalog[0]["createSurface"]["catalogId"] = json!("basic");
        assert!(validate_surface_operations("card", &wrong_catalog).is_err());
        let mut unknown = valid.clone();
        unknown[0]["createSurface"]["components"][1]["component"] = json!("Chart");
        assert!(validate_surface_operations("card", &unknown).is_err());
        let mut dangling = valid.clone();
        dangling[0]["createSurface"]["components"][0]["children"] = json!(["title", "gone"]);
        assert!(validate_surface_operations("card", &dangling).is_err());
        let mut deleted = valid.clone();
        deleted.push(json!({"deleteSurface": {"surfaceId": "card"}}));
        assert!(validate_surface_operations("card", &deleted).is_err());
        let mut unknown_key = valid.clone();
        unknown_key[0]["extra"] = json!(true);
        assert!(validate_surface_operations("card", &unknown_key).is_err());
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
        let ts = now_iso();
        let base = json!({"surfaceId": "card", "name": "go", "timestamp": ts.as_str()});
        assert!(parse_action(Some(&base)).is_ok());
        let with_message = json!({
            "surfaceId": "card", "name": "go", "timestamp": ts.clone(), "userMessage": "Contact me"
        });
        assert!(parse_action(Some(&with_message)).is_ok());
        let unknown =
            json!({"surfaceId": "card", "name": "go", "timestamp": ts.as_str(), "role": "system"});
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

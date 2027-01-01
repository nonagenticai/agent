//! Surface templates (web presence, migration 0271): the per-job registry the `surface.show` built-in renders
//! from.
//!
//! A template is design content, not a table of its own: an overlay `extension` row in `job_overlay_row` with
//! object [`OBJECT`] — the tenant-rule precedent (`release::rule_authoring`). The release snapshot already covers
//! "every tenant row" (`release::targets`), so a template is Draft in Test and Live in Production with no second
//! design path, and tenant isolation is the table's own.
//!
//! A template is DATA, never markup the model writes. It declares a typed slot schema ([`Slot`]) and Basic Catalog
//! components whose dynamic properties bind `{"@path": "/<slot>"}`; `surface.show` validates the model's values
//! against the schema and sets them as the surface's `dataModel`. Nothing is string-substituted, so a value can
//! never become a component, an attribute or a URL the author did not declare.
//!
//! The Basic Catalog is vendored (`assets/a2ui/`, see its `PROVENANCE.md`) and the validator is deliberately
//! narrow: it reads each component's inline schema (name in the catalog, required properties present, unknown
//! properties refused, inline enums matched), the id graph (`child`/`children`/`trigger`/`content` resolve, one
//! `root`, every component reachable, no cycle), and the bindings (`@path` names a declared slot; `@call` is not
//! evaluated in v1). It does not evaluate `$ref` sub-schemas, functions, or the data model's types beyond [`Slot`].
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::a2ui::CATALOG;
use super::a2ui::MAX_EVENT_CONTEXT_KEYS;
use super::a2ui::MAX_ID_CHARS;
use crate::design::{self, DesignOf, DraftWrite, JobRef, Label, Registry};
use crate::error::{ApiError, ApiResult};
use crate::tenancy::JobCtx;

/// The `job_overlay_row.object` of a surface template (migration 0271).
pub const OBJECT: &str = "surface_template";
/// Most templates one job may author.
pub const MAX_TEMPLATES: usize = 32;
/// Most components (including `root`) one template may declare.
pub const MAX_COMPONENTS: usize = 64;
/// Most slots one template may declare.
pub const MAX_SLOTS: usize = 16;
/// Largest serialised template accepted (the row item).
pub const MAX_TEMPLATE_BYTES: usize = 32 * 1024;
/// Longest string slot value accepted.
pub const MAX_STRING_SLOT_CHARS: usize = 200;
/// Longest template description (what the model reads).
pub const MAX_DESCRIPTION_CHARS: usize = 200;
/// Most values an enum slot may declare.
pub const MAX_ENUM_VALUES: usize = 32;

const CATALOG_JSON: &str = include_str!("../../assets/a2ui/basic-v1.catalog.json");
const COMMON_TYPES_JSON: &str = include_str!("../../assets/a2ui/v1_0.common-types.json");

/// Component properties the spec's `ComponentCommon` / `Checkable` add to every component (the catalog's inline
/// schema does not repeat them): the id, per-component catalog/accessibility/metadata overrides, and checks.
const COMMON_PROPS: [&str; 5] = ["id", "@catalogId", "@accessibility", "@metadata", "@checks"];
/// Properties that name another component (a `Child`/`ChildList` reference), by property name.
const REF_PROPS: [&str; 4] = ["child", "children", "trigger", "content"];
/// Properties that put a URL in front of the visitor: a template may set them literally, never from a slot
/// (a model-chosen URL is not something an authored card should be able to produce).
const URL_PROPS: [&str; 5] = ["url", "src", "href", "posterUrl", "imageUrl"];

/// `^[a-z][a-z0-9_]{0,63}$` — the template key (also the surface id).
pub fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some('a'..='z'))
        && key.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The type of a slot's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotType {
    Integer,
    Number,
    Boolean,
    String,
    Enum,
}

/// One typed slot of a template: what `surface.show` accepts and what a component may bind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    #[serde(rename = "type")]
    pub kind: SlotType,
    #[serde(default)]
    pub required: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_bound"
    )]
    pub min: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_bound"
    )]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
}

/// One authored surface template: the stored item of an [`OBJECT`] design row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceTemplate {
    /// `^[a-z][a-z0-9_]{0,63}$`; also the A2UI `surfaceId`, so re-showing a template updates one surface.
    pub key: String,
    /// One line the model reads when choosing a template.
    #[serde(default)]
    pub description: String,
    /// The catalog id every component belongs to; defaults to [`CATALOG`] and must equal it.
    #[serde(default = "default_catalog")]
    pub catalog: String,
    #[serde(default)]
    pub slots: BTreeMap<String, Slot>,
    /// Basic Catalog components, `root` included.
    pub components: Vec<Value>,
}

fn default_catalog() -> String {
    CATALOG.to_owned()
}

/// A whole, in-range bound is a JSON integer (`2000`), the only shape the canonical row hash
/// ([`crate::release::hash::row_hash`]) accepts; a fractional or out-of-range bound serializes as a float, which
/// [`validate_slot`] refuses before it is stored. [`parse`] still reads an integer back into the `f64` field.
fn serialize_bound<S>(bound: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match bound {
        Some(v) if whole_int(*v) => serializer.serialize_i64(*v as i64),
        Some(v) => serializer.serialize_f64(*v),
        None => serializer.serialize_none(),
    }
}

/// A bound the stored template can carry: whole and inside `i64` (the strict upper bound matters — `i64::MAX as
/// f64` rounds up to `2^63`). `-0.0` is whole and casts to `0`.
fn whole_int(v: f64) -> bool {
    v.is_finite()
        && v.fract() == 0.0
        && v >= -9_223_372_036_854_775_808.0
        && v < 9_223_372_036_854_775_808.0
}

/// Refuse a bound the stored template cannot carry: the canonical row hash stores integers only.
fn whole_bounds(slot: &Slot) -> Result<(), String> {
    for bound in [slot.min, slot.max].into_iter().flatten() {
        if !whole_int(bound) {
            return Err(
                "a slot bound must be a whole number: the stored template stores bounds as integers only"
                    .to_string(),
            );
        }
    }
    Ok(())
}

impl SurfaceTemplate {
    /// The template of `key` in `templates`.
    pub fn find<'a>(templates: &'a [SurfaceTemplate], key: &str) -> Option<&'a SurfaceTemplate> {
        templates.iter().find(|t| t.key == key)
    }

    /// What the model reads in the tool's `template` input: the key, the description, and its slots.
    pub fn summary(&self) -> String {
        let mut out = self.key.clone();
        let description = self.description.trim();
        if !description.is_empty() {
            out.push_str(": ");
            out.push_str(description);
        }
        if !self.slots.is_empty() {
            let slots: Vec<String> = self
                .slots
                .iter()
                .map(|(name, slot)| {
                    let mut s = format!("{name} {}", slot.kind_name());
                    if slot.required {
                        s.push_str(" required");
                    }
                    s
                })
                .collect();
            out.push_str(" (slots: ");
            out.push_str(&slots.join(", "));
            out.push(')');
        }
        out
    }

    /// The A2UI 1.0 message this template renders with `data` as the surface's data model. One `createSurface`:
    /// a repeated create replaces the surface's base in the accumulator and in the renderer's state
    /// (`crate::interaction::a2ui`), which is what re-showing the same template means.
    pub fn envelope(&self, data: Map<String, Value>) -> Value {
        json!({
            "version": "1.0",
            "createSurface": {
                "surfaceId": self.key,
                "catalogId": CATALOG,
                "components": self.components,
                "dataModel": data,
            }
        })
    }

    /// The surface's envelope list, as `published_surface` and the store take it.
    pub fn payload(&self, data: Map<String, Value>) -> Value {
        Value::Array(vec![self.envelope(data)])
    }
}

impl Slot {
    fn kind_name(&self) -> &'static str {
        match self.kind {
            SlotType::Integer => "integer",
            SlotType::Number => "number",
            SlotType::Boolean => "boolean",
            SlotType::String => "string",
            SlotType::Enum => "enum",
        }
    }
}

/// Why a template, a slot value or a component graph was refused. The message is what the author (or the model,
/// for [`Refusal::params`]) reads; it never echoes a slot's value.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// The template definition is wrong: the authoring API answers 422 `invalid_surface_template`.
    Template(String),
    /// The call's values are wrong: `surface.show` answers `invalid_input`.
    Params(String),
}

impl Refusal {
    pub fn message(&self) -> &str {
        match self {
            Self::Template(m) | Self::Params(m) => m,
        }
    }
}

/// The inline schema of one Basic Catalog component (its `allOf` entry when the entry wraps a `$ref`).
struct ComponentSchema {
    required: Vec<String>,
    props: BTreeMap<String, Option<Vec<String>>>,
}

/// The vendored catalog's component schemas, parsed once.
fn schemas() -> &'static HashMap<String, ComponentSchema> {
    static SCHEMAS: OnceLock<HashMap<String, ComponentSchema>> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let Ok(catalog) = serde_json::from_str::<Value>(CATALOG_JSON) else {
            return HashMap::new();
        };
        let Some(components) = catalog.get("components").and_then(Value::as_object) else {
            return HashMap::new();
        };
        components
            .iter()
            .filter_map(|(name, schema)| {
                // a component with `allOf` keeps its own properties in the last entry; the earlier entries are
                // `$ref`s to the spec's common types, which this validator does not evaluate
                let own = match schema.get("allOf").and_then(Value::as_array) {
                    Some(parts) => parts.last()?,
                    None => schema,
                };
                let required = own
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|xs| {
                        xs.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let props = own
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|ps| {
                        ps.iter()
                            .map(|(p, rule)| {
                                let values = rule.get("enum").and_then(Value::as_array).map(|vs| {
                                    vs.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                });
                                (p.clone(), values)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some((name.clone(), ComponentSchema { required, props }))
            })
            .collect()
    })
}

/// Whether `name` is a component of the vendored Basic Catalog.
pub fn component_in_catalog(name: &str) -> bool {
    schemas().contains_key(name)
}

/// Check one Basic Catalog component object against its inline schema (name, required and unknown properties,
/// inline enums and the event-action shape), without its graph references. Used by stored-surface validation.
pub fn validate_component_object(id: &str, object: &Map<String, Value>) -> Result<(), String> {
    let name = object
        .get("component")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("component {id}: a component names its catalog component"))?;
    let Some(schema) = schemas().get(name) else {
        return Err(format!(
            "component {id}: {name} is not in the Basic Catalog"
        ));
    };
    for required in &schema.required {
        if !object.contains_key(required) {
            return Err(format!("component {id}: {name} requires {required}"));
        }
    }
    for property in object.keys() {
        if property == "component"
            || COMMON_PROPS.contains(&property.as_str())
            || schema.props.contains_key(property)
        {
            continue;
        }
        return Err(format!("component {id}: {name} has no property {property}"));
    }
    // inline enums (a bound value is the slot's type's business, not a literal this check can read)
    for (property, rule) in &schema.props {
        let Some(values) = rule.as_ref() else {
            continue;
        };
        let Some(Value::String(literal)) = object.get(property) else {
            continue;
        };
        if !values.contains(literal) {
            return Err(format!(
                "component {id}: {property} must be one of {}",
                values.join(", ")
            ));
        }
    }
    // action: an agent event whose name is required; a renderer-side function is not v1
    if let Some(action) = object.get("action") {
        let (action_required, event_required) = action_shape();
        let Some(action) = action.as_object() else {
            return Err(format!("component {id}: action is an object"));
        };
        if action.contains_key("function") {
            return Err(format!(
                "component {id}: a v1 template dispatches an event, not a renderer function"
            ));
        }
        for required in action_required {
            if !action.contains_key(required) {
                return Err(format!("component {id}: action requires {required}"));
            }
        }
        let Some(event) = action.get("event").and_then(Value::as_object) else {
            return Err(format!("component {id}: action.event is an object"));
        };
        for required in event_required {
            let present = event.get(required).is_some_and(|v| match v {
                Value::String(s) => !s.trim().is_empty(),
                Value::Null => false,
                _ => true,
            });
            if !present {
                return Err(format!(
                    "component {id}: action.event requires a non-empty {required}"
                ));
            }
        }
        if let Some(name) = event.get("name").and_then(Value::as_str)
            && name.chars().count() > 64
        {
            return Err(format!(
                "component {id}: an action name is at most 64 characters"
            ));
        }
        if let Some(context) = event.get("context") {
            let Some(context) = context.as_object() else {
                return Err(format!("component {id}: action.event.context is an object"));
            };
            if context.len() > MAX_EVENT_CONTEXT_KEYS {
                return Err(format!(
                    "component {id}: action.event.context declares at most {MAX_EVENT_CONTEXT_KEYS} keys"
                ));
            }
            for key in context.keys() {
                if key.is_empty()
                    || key.chars().count() > 64
                    || key.chars().any(|c| c.is_control() || c == '\u{7f}')
                {
                    return Err(format!(
                        "component {id}: action.event.context key {key:?} is 1..=64 characters with no control characters"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The `event` action's required member names, read from the spec's common types: `event` on the action, `name`
/// on the event. A2UI 1.0's action is `{event: {name, …}}`; a renderer-side `function` action is not v1.
fn action_shape() -> &'static (Vec<String>, Vec<String>) {
    static SHAPE: OnceLock<(Vec<String>, Vec<String>)> = OnceLock::new();
    SHAPE.get_or_init(|| {
        let required = |v: Option<&Value>| {
            v.and_then(|d| d.get("required"))
                .and_then(Value::as_array)
                .map(|xs| {
                    xs.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let Ok(common) = serde_json::from_str::<Value>(COMMON_TYPES_JSON) else {
            return (Vec::new(), Vec::new());
        };
        let defs = common.get("$defs");
        let action = defs.and_then(|d| d.get("Action"));
        let event = action
            .and_then(|a| a.get("oneOf"))
            .and_then(Value::as_array)
            .and_then(|xs| xs.first());
        (
            required(event),
            required(
                event
                    .and_then(|e| e.get("properties"))
                    .and_then(|p| p.get("event")),
            ),
        )
    })
}

/// Decode and validate one stored or authored template.
pub fn parse(value: &Value) -> Result<SurfaceTemplate, Refusal> {
    parse_checked(value).map_err(Refusal::Template)
}

/// Decode and validate one stored or authored template (the message is the author's).
fn parse_checked(value: &Value) -> Result<SurfaceTemplate, String> {
    let size = value.to_string().len();
    if size > MAX_TEMPLATE_BYTES {
        return Err(format!(
            "A surface template is at most {MAX_TEMPLATE_BYTES} bytes; this one is {size}."
        ));
    }
    let template: SurfaceTemplate =
        serde_json::from_value(value.clone()).map_err(|e| format!("Unreadable template: {e}"))?;
    validate(&template)?;
    Ok(template)
}

/// Validate `template` against its own slot schema, the vendored Basic Catalog and the id graph.
pub fn validate(template: &SurfaceTemplate) -> Result<(), String> {
    if !valid_key(&template.key) {
        return Err(
            "A template key starts with a lower-case letter and uses up to 64 lower-case letters, digits or underscores."
                .to_string(),
        );
    }
    if template.description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "A template description is at most {MAX_DESCRIPTION_CHARS} characters."
        ));
    }
    if template.catalog != CATALOG {
        return Err(format!(
            "A template's catalog must be the Basic Catalog ({CATALOG})."
        ));
    }
    if template.slots.len() > MAX_SLOTS {
        return Err(format!("A template declares at most {MAX_SLOTS} slots."));
    }
    for (name, slot) in &template.slots {
        validate_slot_name(name)?;
        validate_slot(slot).map_err(|e| format!("slot {name}: {e}"))?;
    }
    validate_components(template)
}

fn validate_slot_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let ok = matches!(chars.next(), Some('a'..='z'))
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "slot {name}: a slot name starts with a lower-case letter and uses up to 32 lower-case letters, digits or underscores"
        ))
    }
}

fn validate_slot(slot: &Slot) -> Result<(), String> {
    let finite = |v: f64| v.is_finite();
    if slot.min.is_some_and(|v| !finite(v)) || slot.max.is_some_and(|v| !finite(v)) {
        return Err("a bound must be a finite number".to_string());
    }
    if let (Some(lo), Some(hi)) = (slot.min, slot.max)
        && lo > hi
    {
        return Err("min is above max".to_string());
    }
    match slot.kind {
        SlotType::Integer => {
            if slot.max_length.is_some() || !slot.values.is_empty() {
                return Err("an integer slot takes min/max only".to_string());
            }
            whole_bounds(slot)?;
        }
        SlotType::Number => {
            if slot.max_length.is_some() || !slot.values.is_empty() {
                return Err("a number slot takes min/max only".to_string());
            }
            whole_bounds(slot)?;
        }
        SlotType::Boolean => {
            if slot.min.is_some()
                || slot.max.is_some()
                || slot.max_length.is_some()
                || !slot.values.is_empty()
            {
                return Err("a boolean slot declares no bounds or values".to_string());
            }
        }
        SlotType::String => {
            if slot.min.is_some() || slot.max.is_some() || !slot.values.is_empty() {
                return Err("a string slot takes max_length only".to_string());
            }
            if let Some(n) = slot.max_length
                && !(1..=MAX_STRING_SLOT_CHARS).contains(&n)
            {
                return Err(format!(
                    "a string slot's max_length is 1..={MAX_STRING_SLOT_CHARS}"
                ));
            }
        }
        SlotType::Enum => {
            if slot.min.is_some() || slot.max.is_some() || slot.max_length.is_some() {
                return Err("an enum slot takes values only".to_string());
            }
            if slot.values.is_empty() || slot.values.len() > MAX_ENUM_VALUES {
                return Err(format!(
                    "an enum slot declares 1..={MAX_ENUM_VALUES} values"
                ));
            }
            let mut seen = BTreeSet::new();
            for value in &slot.values {
                if value.is_empty()
                    || value.chars().count() > 64
                    || value.chars().any(char::is_control)
                {
                    return Err(
                        "an enum value is 1..=64 characters with no control characters".into(),
                    );
                }
                if !seen.insert(value.as_str()) {
                    return Err(format!("the enum value {value:?} is declared twice"));
                }
            }
        }
    }
    Ok(())
}

/// The end of a component graph: every component, its references, and whether it is referenced at all.
#[derive(Default)]
struct Graph {
    order: Vec<String>,
    refs: HashMap<String, Vec<String>>,
    referenced: HashSet<String>,
}

fn validate_components(template: &SurfaceTemplate) -> Result<(), String> {
    if template.components.is_empty() || template.components.len() > MAX_COMPONENTS {
        return Err(format!(
            "A template declares 1..={MAX_COMPONENTS} components."
        ));
    }
    let mut graph = Graph::default();
    let mut seen = BTreeSet::new();
    for component in &template.components {
        let Some(object) = component.as_object() else {
            return Err("A component is a JSON object.".to_string());
        };
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "A component has a non-empty id.".to_string())?;
        if id.chars().count() > MAX_ID_CHARS {
            return Err(format!(
                "component id {id}: at most {MAX_ID_CHARS} characters"
            ));
        }
        if !seen.insert(id.to_string()) {
            return Err(format!("component id {id} is declared twice"));
        }
        validate_component_object(id, object)?;
        let mut refs = Vec::new();
        collect_refs(object, id, template, &mut refs)?;
        for r in &refs {
            graph.referenced.insert(r.clone());
        }
        graph.refs.insert(id.to_string(), refs);
        graph.order.push(id.to_string());
    }
    validate_graph(&graph)
}

/// Walk one component's properties, checking bindings and collecting child references.
fn collect_refs(
    object: &Map<String, Value>,
    id: &str,
    template: &SurfaceTemplate,
    refs: &mut Vec<String>,
) -> Result<(), String> {
    for (property, value) in object {
        if property == "component" {
            continue;
        }
        if URL_PROPS.contains(&property.as_str())
            && let Some(path) = binding_path(value)
        {
            return Err(format!(
                "component {id}: {property} is a literal; a slot cannot put a URL in front of the visitor ({path})"
            ));
        }
        check_bindings(value, property, id, template)?;
        if REF_PROPS.contains(&property.as_str()) {
            match value {
                Value::String(target) => refs.push(target.clone()),
                Value::Array(items) => {
                    for item in items {
                        let Some(target) = item.as_str() else {
                            return Err(format!("component {id}: {property} names component ids"));
                        };
                        refs.push(target.to_string());
                    }
                }
                _ => {
                    return Err(format!("component {id}: {property} names component ids"));
                }
            }
        }
    }
    Ok(())
}

/// The `@path` of a data binding, if `value` is one.
fn binding_path(value: &Value) -> Option<&str> {
    value.get("@path").and_then(Value::as_str)
}

/// Every object inside `value`: an `@path` must name a declared slot; an `@call` is refused in v1.
fn check_bindings(
    value: &Value,
    property: &str,
    id: &str,
    template: &SurfaceTemplate,
) -> Result<(), String> {
    match value {
        Value::Array(items) => {
            for item in items {
                check_bindings(item, property, id, template)?;
            }
        }
        Value::Object(object) => {
            if let Some(path) = object.get("@path").and_then(Value::as_str) {
                let Some(slot) = path.strip_prefix('/').filter(|s| !s.contains('/')) else {
                    return Err(format!(
                        "component {id}: {property} binds {path:?}; a v1 binding is \"/<slot>\""
                    ));
                };
                if !template.slots.contains_key(slot) {
                    return Err(format!(
                        "component {id}: {property} binds {path}, which is not a declared slot"
                    ));
                }
            }
            if object.contains_key("@call") {
                return Err(format!(
                    "component {id}: {property} calls a function; a v1 template binds a slot only"
                ));
            }
            for child in object.values() {
                check_bindings(child, property, id, template)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// One `root`, every component reachable from it, no cycle and no dangling reference.
fn validate_graph(graph: &Graph) -> Result<(), String> {
    for (id, refs) in &graph.refs {
        for r in refs {
            if !graph.refs.contains_key(r) {
                return Err(format!(
                    "component {id}: child {r} is not a component of this template"
                ));
            }
        }
    }
    if !graph.refs.contains_key("root") {
        return Err("A template has one component with id \"root\".".to_string());
    }
    if graph.referenced.contains("root") {
        return Err(
            "component root is referenced by another component; root is the surface's child".into(),
        );
    }
    let roots: Vec<&String> = graph
        .order
        .iter()
        .filter(|id| !graph.referenced.contains(*id))
        .collect();
    if roots.len() != 1 || roots.first().map(|r| r.as_str()) != Some("root") {
        return Err(format!(
            "exactly one component is unreferenced and it is root; found {:?}",
            roots
        ));
    }
    let mut state: HashMap<&str, u8> = HashMap::new();
    let mut stack: Vec<(&str, usize)> = vec![("root", 0)];
    state.insert("root", 1);
    while let Some((id, next)) = stack.pop() {
        let refs = graph.refs.get(id).map(Vec::as_slice).unwrap_or_default();
        if next >= refs.len() {
            state.insert(id, 2);
            continue;
        }
        stack.push((id, next + 1));
        let child = refs[next].as_str();
        match state.get(child).copied() {
            Some(1) => return Err(format!("component {id}: child {child} makes a cycle")),
            Some(2) => continue,
            _ => {
                state.insert(child, 1);
                stack.push((child, 0));
            }
        }
    }
    let unreached: Vec<&str> = graph
        .order
        .iter()
        .map(String::as_str)
        .filter(|id| state.get(id).copied() != Some(2))
        .collect();
    if !unreached.is_empty() {
        return Err(format!(
            "every component is reachable from root; unreachable: {}",
            unreached.join(", ")
        ));
    }
    Ok(())
}

/// The surface's data model from the model's `params`: every key a declared slot, every required slot present,
/// every value the slot's type and bounds. Unknown keys are refused, never dropped, and strings are redacted and
/// capped exactly as a text frame is. The message names the slot, never its value.
pub fn data_model(
    template: &SurfaceTemplate,
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, Refusal> {
    let unknown: Vec<&str> = params
        .keys()
        .filter(|k| !template.slots.contains_key(*k))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(Refusal::Params(format!(
            "{} declares no slot {}.",
            template.key,
            unknown.join(", ")
        )));
    }
    let mut data = Map::new();
    for (name, slot) in &template.slots {
        let value = match params.get(name) {
            Some(Value::Null) | None => {
                if slot.required {
                    return Err(Refusal::Params(format!("slot {name} is required.")));
                }
                continue;
            }
            Some(v) => v,
        };
        let invalid = |why: &str| Refusal::Params(format!("slot {name}: {why}"));
        let normalized = match slot.kind {
            SlotType::Integer => {
                let Some(n) = value.as_i64() else {
                    return Err(invalid("an integer is required."));
                };
                if slot.min.is_some_and(|lo| (n as f64) < lo)
                    || slot.max.is_some_and(|hi| (n as f64) > hi)
                {
                    return Err(invalid("out of range."));
                }
                json!(n)
            }
            SlotType::Number => {
                let Some(n) = value.as_f64().filter(|n| n.is_finite()) else {
                    return Err(invalid("a number is required."));
                };
                if slot.min.is_some_and(|lo| n < lo) || slot.max.is_some_and(|hi| n > hi) {
                    return Err(invalid("out of range."));
                }
                json!(n)
            }
            SlotType::Boolean => {
                let Some(b) = value.as_bool() else {
                    return Err(invalid("true or false is required."));
                };
                json!(b)
            }
            SlotType::String => {
                let Some(s) = value.as_str() else {
                    return Err(invalid("a string is required."));
                };
                if s.chars().any(char::is_control) {
                    return Err(invalid("a value carries no control characters."));
                }
                let max = slot.max_length.unwrap_or(MAX_STRING_SLOT_CHARS);
                if s.chars().count() > max {
                    return Err(invalid(&format!("at most {max} characters.")));
                }
                let text = crate::turn::redact::redact(s).text;
                Value::String(text)
            }
            SlotType::Enum => {
                let Some(s) = value.as_str() else {
                    return Err(invalid("an enum value is required."));
                };
                if !slot.values.iter().any(|v| v == s) {
                    return Err(invalid("not one of the declared values."));
                }
                json!(s)
            }
        };
        data.insert(name.clone(), normalized);
    }
    Ok(data)
}

/// The templates of a design, from the `overlay` values of `of` (Draft in Test, the release snapshot in
/// Production). A row that does not decode or validate is left out and logged by key: a broken stored template
/// must not fail a turn.
pub fn from_design_rows(rows: Vec<design::DesignRow>) -> Vec<SurfaceTemplate> {
    rows.into_iter()
        .filter(|r| r.r#ref.get("object").and_then(Value::as_str) == Some(OBJECT))
        .filter_map(|r| {
            let key = r.r#ref.get("key").and_then(Value::as_str).unwrap_or("-");
            let item = r.snap.and_then(|v| v.get("item").filter(|v| !v.is_null()).cloned())?;
            match parse(&item) {
                Ok(t) => Some(t),
                Err(e) => {
                    tracing::warn!(key, error = %e.message(), "a surface template does not validate");
                    None
                }
            }
        })
        .collect()
}

/// The job's authored templates (`job_overlay_row`, working rows: the designer's draft).
pub async fn working(c: &mut PgConnection, job: &JobRef) -> ApiResult<Vec<SurfaceTemplate>> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT item FROM job_overlay_row WHERE job_id = $1 AND object = $2 AND kind = 'extension' ORDER BY key",
    )
    .bind(job.id)
    .bind(OBJECT)
    .fetch_all(c)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|item| match parse(&item) {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!(error = %e.message(), "a stored surface template does not validate");
                None
            }
        })
        .collect())
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::Unprocessable("invalid_surface_template", message.into())
}

/// Author (or replace) one template. `create` refuses an existing key; an update refuses a missing one.
pub async fn save(
    c: &mut PgConnection,
    reg: &Registry,
    j: &JobCtx,
    key: &str,
    value: Value,
    create: bool,
) -> ApiResult<Value> {
    if !valid_key(key) {
        return Err(invalid(
            "A template key starts with a lower-case letter and uses up to 64 lower-case letters, digits or underscores.",
        ));
    }
    let job = JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    };
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(job.id)
        .execute(&mut *c)
        .await?;
    let own = working(&mut *c, &job).await?;
    let exists = own.iter().any(|t| t.key == key);
    if create && exists {
        return Err(ApiError::Conflict(
            "surface_template_exists",
            format!("A surface template {key} already exists."),
        ));
    }
    if !create && !exists {
        return Err(ApiError::Missing(
            "surface_template_not_found",
            format!("No surface template {key}."),
        ));
    }
    if create && own.len() >= MAX_TEMPLATES {
        return Err(invalid(format!(
            "A job may author up to {MAX_TEMPLATES} surface templates."
        )));
    }
    let template = parse(&value).map_err(|e| invalid(e.message()))?;
    if template.key != key {
        return Err(invalid("The template's key must match the path."));
    }
    let item = serde_json::to_value(&template).map_err(|e| invalid(e.to_string()))?;
    let content_hash =
        crate::release::hash::row_hash(&item, &[]).map_err(|e| invalid(e.to_string()))?;
    let r =
        serde_json::from_value(json!({"object": OBJECT, "key": key})).expect("string reference");
    let write = DraftWrite {
        area: "surfaces",
        page: "J5",
        kind: "overlay",
        r#ref: r,
        label: Label::Now(format!(
            "Surface template {key} {}",
            if create { "created" } else { "updated" }
        )),
    };
    let (job_id, by) = (job.id, j.t.caller.sub.clone());
    let owned = key.to_owned();
    let stored = item.clone();
    design::track::<(), _>(&mut *c, reg, j, write, move |c| {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO job_overlay_row (job_id, object, key, kind, item, content_hash, updated_by) \
                 VALUES ($1, $2, $3, 'extension', $4, $5, $6) \
                 ON CONFLICT (tenant_id, job_id, object, key) DO UPDATE \
                    SET item = EXCLUDED.item, content_hash = EXCLUDED.content_hash, \
                        updated_by = EXCLUDED.updated_by, updated_at = clock_timestamp()",
            )
            .bind(job_id)
            .bind(OBJECT)
            .bind(&owned)
            .bind(&stored)
            .bind(&content_hash)
            .bind(&by)
            .execute(&mut *c)
            .await?;
            Ok(())
        })
    })
    .await?;
    Ok(item)
}

/// Remove one authored template; a missing key is `surface_template_not_found`.
pub async fn remove(c: &mut PgConnection, reg: &Registry, j: &JobCtx, key: &str) -> ApiResult<()> {
    let job = JobRef {
        id: j.job_id,
        key: j.job_key.clone(),
    };
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(job.id)
        .execute(&mut *c)
        .await?;
    if !working(&mut *c, &job).await?.iter().any(|t| t.key == key) {
        return Err(ApiError::Missing(
            "surface_template_not_found",
            format!("No surface template {key}."),
        ));
    }
    let r =
        serde_json::from_value(json!({"object": OBJECT, "key": key})).expect("string reference");
    let write = DraftWrite {
        area: "surfaces",
        page: "J5",
        kind: "overlay",
        r#ref: r,
        label: Label::Now(format!("Surface template {key} removed")),
    };
    let owned = key.to_owned();
    let job_id = job.id;
    design::track::<(), _>(c, reg, j, write, move |c| {
        Box::pin(async move {
            sqlx::query(
                "DELETE FROM job_overlay_row WHERE job_id = $1 AND object = $2 AND key = $3",
            )
            .bind(job_id)
            .bind(OBJECT)
            .bind(owned)
            .execute(&mut *c)
            .await?;
            Ok(())
        })
    })
    .await?;
    Ok(())
}

/// The templates of design `of` (the runtime read `RuntimeDesign::read` performs once per read).
pub async fn list(
    c: &mut PgConnection,
    reg: &Registry,
    job: &JobRef,
    of: &DesignOf,
) -> ApiResult<Vec<SurfaceTemplate>> {
    Ok(from_design_rows(
        design::values_of_kind(c, reg, job, of, "overlay").await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalog the vendored file carries is the one the runtime names.
    #[test]
    fn the_vendored_catalog_is_the_basic_catalog() {
        let catalog: Value =
            serde_json::from_str(CATALOG_JSON).expect("the vendored catalog reads");
        assert_eq!(catalog["catalogId"], CATALOG);
        assert_eq!(catalog["protocolVersion"], "1.0");
        assert!(
            catalog["components"]
                .as_object()
                .is_some_and(|c| c.contains_key("Text"))
        );
        assert!(schemas().contains_key("Button"));
        assert_eq!(
            action_shape().1,
            vec!["name".to_string()],
            "the spec's Action.event requires a name"
        );
    }

    fn template() -> Value {
        json!({
            "key": "licence_estimate",
            "description": "An estimated licence price",
            "slots": {
                "seats": {"type": "integer", "required": true, "min": 1.0, "max": 2000.0},
                "plan": {"type": "enum", "values": ["basic", "pro"]},
                "note": {"type": "string", "max_length": 40}
            },
            "components": [
                {"id": "root", "component": "Card", "child": "col"},
                {"id": "col", "component": "Column", "children": ["title", "seats", "cta"]},
                {"id": "title", "component": "Text", "text": "Estimate"},
                {"id": "seats", "component": "Text", "text": {"@path": "/seats"}},
                {"id": "cta", "component": "Button", "child": "btn_label",
                 "action": {"event": {"name": "request_quote"}}},
                {"id": "btn_label", "component": "Text", "text": "Request a quote"}
            ]
        })
    }

    #[test]
    fn a_valid_template_reads() {
        let t = parse(&template()).expect("valid");
        assert_eq!(t.key, "licence_estimate");
        assert_eq!(t.catalog, CATALOG);
        let data = data_model(&t, json!({"seats": 40, "plan": "pro"}).as_object().unwrap())
            .expect("params");
        assert_eq!(
            Value::Object(data.clone()),
            json!({"seats": 40, "plan": "pro"})
        );
        let payload = t.payload(data);
        let envelope = &payload[0];
        assert_eq!(envelope["version"], "1.0");
        assert_eq!(envelope["createSurface"]["surfaceId"], "licence_estimate");
        assert_eq!(envelope["createSurface"]["catalogId"], CATALOG);
        assert_eq!(
            envelope["createSurface"]["dataModel"],
            json!({"seats": 40, "plan": "pro"})
        );
    }

    fn refused(value: Value) -> String {
        match parse(&value) {
            Err(e) => e.message().to_string(),
            Ok(_) => panic!("expected a refusal for {value}"),
        }
    }

    /// Whole-number bounds round-trip as JSON integers — the only shape the canonical row hash accepts — and read
    /// back through [`parse`] unchanged.
    #[test]
    fn whole_bounds_round_trip_as_integers_and_hash() {
        let t = parse(&template()).expect("valid");
        let item = serde_json::to_value(&t).expect("serializes");
        assert_eq!(item["slots"]["seats"]["min"].as_i64(), Some(1));
        assert_eq!(item["slots"]["seats"]["max"].as_i64(), Some(2000));
        crate::release::hash::row_hash(&item, &[]).expect("the stored shape hashes");
        let back = parse(&item).expect("the stored shape parses");
        assert_eq!(back.slots["seats"].min, Some(1.0));
        assert_eq!(back.slots["seats"].max, Some(2000.0));
    }

    /// A fractional bound is refused for integer and number slots alike, and so is a whole bound outside `i64`:
    /// the stored template stores integers only.
    #[test]
    fn a_fractional_bound_is_refused() {
        for kind in ["integer", "number"] {
            let mut value = template();
            value["slots"]["seats"]["type"] = json!(kind);
            value["slots"]["seats"]["max"] = json!(2000.5);
            let msg = refused(value);
            assert!(msg.contains("whole number"), "{msg}");
            assert!(msg.contains("integers only"), "{msg}");
        }
        let mut big = template();
        big["slots"]["seats"]["max"] = json!(1e20);
        assert!(
            refused(big).contains("whole number"),
            "a whole out-of-range bound"
        );
    }

    /// @verify=surface-template-refused-catalog: a component outside the Basic Catalog is refused at authoring
    #[test]
    fn a_component_outside_the_catalog_is_refused() {
        let mut value = template();
        value["components"][2]["component"] = json!("Chart");
        assert!(refused(value).contains("not in the Basic Catalog"));
    }

    /// @verify=surface-template-refused-graph: a dangling child reference is refused
    #[test]
    fn a_dangling_child_is_refused() {
        let mut value = template();
        value["components"][1]["children"] = json!(["title", "cta", "gone"]);
        assert!(refused(value).contains("child gone is not a component"));
    }

    #[test]
    fn a_cycle_is_refused() {
        let value = json!({
            "key": "cycle",
            "components": [
                {"id": "root", "component": "Card", "child": "a"},
                {"id": "a", "component": "Card", "child": "b"},
                {"id": "b", "component": "Card", "child": "a"}
            ]
        });
        assert!(refused(value).contains("cycle"));
    }

    #[test]
    fn an_orphan_is_refused() {
        let mut value = template();
        value["components"][1]["children"] = json!(["title", "cta"]);
        assert!(refused(value).contains("unreferenced"));
    }

    #[test]
    fn a_referenced_root_is_refused() {
        let mut value = template();
        value["components"][1]["children"] = json!(["title", "seats", "cta", "root"]);
        assert!(refused(value).contains("root is referenced"));
    }

    #[test]
    fn a_missing_required_property_is_refused() {
        let mut value = template();
        value["components"][2]
            .as_object_mut()
            .unwrap()
            .remove("text");
        assert!(refused(value).contains("requires text"));
    }

    #[test]
    fn an_unknown_property_is_refused() {
        let mut value = template();
        value["components"][2]["colour"] = json!("red");
        assert!(refused(value).contains("has no property colour"));
    }

    #[test]
    fn an_inline_enum_is_matched() {
        let mut value = template();
        value["components"][2]["variant"] = json!("huge");
        assert!(refused(value).contains("must be one of"));
    }

    #[test]
    fn a_bound_url_is_refused() {
        let mut value = json!({
            "key": "card", "slots": {"logo": {"type": "string"}},
            "components": [
                {"id": "root", "component": "Image", "url": {"@path": "/logo"}}
            ]
        });
        assert!(refused(value.clone()).contains("literal"));
        value["components"][0] =
            json!({"id": "root", "component": "Text", "text": {"@path": "/logo"}});
        assert!(parse(&value).is_ok());
    }

    #[test]
    fn a_binding_must_name_a_declared_slot() {
        let mut value = template();
        value["components"][3]["text"] = json!({"@path": "/seat_count"});
        assert!(refused(value).contains("not a declared slot"));
    }

    #[test]
    fn a_function_call_is_refused_in_v1() {
        let mut value = template();
        value["components"][3]["text"] = json!({"@call": "formatString", "args": []});
        assert!(refused(value).contains("calls a function"));
    }

    #[test]
    fn a_renderer_function_action_is_refused() {
        let mut value = template();
        value["components"][4]["action"] = json!({"function": "open"});
        assert!(refused(value).contains("dispatches an event"));
    }

    #[test]
    fn a_bad_key_or_catalog_is_refused() {
        let mut value = template();
        value["key"] = json!("Licence Estimate");
        assert!(refused(value).contains("lower-case letter"));
        let mut value = template();
        value["catalog"] = json!("https://example.test/catalog.json");
        assert!(refused(value).contains("Basic Catalog"));
    }

    #[test]
    fn params_are_typed_and_never_dropped() {
        let t = parse(&template()).expect("valid");
        let params = |v: Value| v.as_object().cloned().unwrap();
        assert!(data_model(&t, &params(json!({"seats": "many"}))).is_err());
        assert!(data_model(&t, &params(json!({"seats": 5000}))).is_err());
        assert!(data_model(&t, &params(json!({"seats": 40, "extra": 1}))).is_err());
        assert!(
            data_model(&t, &params(json!({}))).is_err(),
            "seats is required"
        );
        let ok = data_model(&t, &params(json!({"seats": 40}))).expect("params");
        assert_eq!(Value::Object(ok), json!({"seats": 40}));
        assert!(data_model(&t, &params(json!({"seats": 40, "plan": "gold"}))).is_err());
        let long = "x".repeat(41);
        assert!(data_model(&t, &params(json!({"seats": 40, "note": long}))).is_err());
    }

    #[test]
    fn a_refusal_never_echoes_a_value() {
        let t = parse(&template()).expect("valid");
        let err = data_model(
            &t,
            json!({"seats": 1, "plan": "sk-very-secret"})
                .as_object()
                .unwrap(),
        )
        .expect_err("refused");
        assert!(!err.message().contains("sk-very-secret"));
    }

    #[test]
    fn the_summary_names_the_slots_the_model_must_fill() {
        let t = parse(&template()).expect("valid");
        let s = t.summary();
        assert!(s.contains("licence_estimate: An estimated licence price"));
        assert!(s.contains("seats integer required"));
        assert!(s.contains("plan enum"));
    }
}

//! A closed-subset JSON-Schema validator for MCP tool arguments.
//!
//! The platform forwards the model's tool arguments to the MCP server as parsed. Before a
//! `tools/call` goes out, [`validate_arguments`] checks them against the tool's `inputSchema`
//! (from `tools/list`) so a wrong type, an unknown field or an enum typo is refused here with a
//! message the model can act on, instead of reaching the upstream tool as a JSON-RPC error.
//!
//! Ported from conveyor's `actions::spec::validate_input` — the same validator its actions and
//! published tool contracts use — reduced to the subset the tool schemas rely on: `$ref` into
//! the document, `allOf` (a flattened envelope), `anyOf`/`oneOf` (an `Option<T>` or a closed
//! enum's `const` branches), `type`, `enum`, `const`, `required`, `properties`,
//! `additionalProperties` and the numeric `minimum`/`maximum` bounds. Anything outside that
//! subset is accepted rather than guessed: the upstream server stays the final authority, and a
//! validator that crashed on a schema edge would turn a schema typo into an outage.

use serde_json::Value;

use super::ToolError;

/// One field-level validation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
    /// The argument member that failed (dotted path; `body` at the root).
    pub field: String,
    /// A stable slug: `required`, `invalid_type`, `unknown_field`, `invalid_value`.
    pub code: String,
    /// What was wrong.
    pub detail: String,
}

/// Validate `arguments` against `schema` (a tool's `inputSchema`), returning a fatal
/// [`ToolError`] naming the tool and the first offending field. An absent or non-object schema
/// accepts everything (there is nothing to check against).
pub fn validate_arguments(tool: &str, schema: &Value, arguments: &Value) -> Result<(), ToolError> {
    if !schema.is_object() {
        return Ok(());
    }
    let errors = validate_input(schema, arguments);
    if errors.is_empty() {
        return Ok(());
    }
    let detail = errors
        .iter()
        .map(|e| format!("`{}` {}", e.field, e.detail))
        .collect::<Vec<_>>()
        .join("; ");
    Err(ToolError::fatal(format!(
        "tool `{tool}` refused the arguments before any call: {detail}"
    )))
}

/// Validate `value` against `schema` (root document for `$ref`). At most 32 errors.
pub fn validate_input(schema: &Value, value: &Value) -> Vec<FieldError> {
    let mut errors = Vec::new();
    validate_at(schema, schema, value, "", &mut errors);
    errors.truncate(32);
    errors
}

fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
        return schema;
    };
    let Some(path) = reference.strip_prefix("#/") else {
        return schema;
    };
    let mut current = root;
    for segment in path.split('/') {
        let segment = segment.replace("~1", "/").replace("~0", "~");
        match current.get(&segment) {
            Some(next) => current = next,
            None => return schema,
        }
    }
    current
}

/// Merge `allOf` members into one object view (the flattened-envelope case).
fn merged(root: &Value, schema: &Value) -> Value {
    let schema = resolve(root, schema);
    let mut out = schema.clone();
    let Some(members) = schema.get("allOf").and_then(Value::as_array) else {
        return out;
    };
    let Some(target) = out.as_object_mut() else {
        return out;
    };
    target.remove("allOf");
    for member in members {
        let member = resolve(root, member);
        if let Some(object) = member.as_object() {
            for (key, value) in object {
                match key.as_str() {
                    "required" => {
                        if let (Some(existing), Some(extra)) = (
                            target.get_mut("required").and_then(Value::as_array_mut),
                            value.as_array(),
                        ) {
                            for item in extra {
                                if !existing.contains(item) {
                                    existing.push(item.clone());
                                }
                            }
                        } else {
                            target.insert("required".into(), value.clone());
                        }
                    }
                    "properties" => {
                        if let (Some(existing), Some(extra)) = (
                            target.get_mut("properties").and_then(Value::as_object_mut),
                            value.as_object(),
                        ) {
                            for (name, member_schema) in extra {
                                existing
                                    .entry(name.clone())
                                    .or_insert_with(|| member_schema.clone());
                            }
                        } else {
                            target.insert("properties".into(), value.clone());
                        }
                    }
                    _ => {
                        target.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
    out
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}.{name}")
    }
}

fn field(path: &str) -> String {
    if path.is_empty() {
        "body".to_owned()
    } else {
        path.to_owned()
    }
}

fn validate_at(
    root: &Value,
    schema: &Value,
    value: &Value,
    path: &str,
    errors: &mut Vec<FieldError>,
) {
    let schema = merged(root, schema);

    // `anyOf` / `oneOf`: accept when one branch accepts (an Option<T> is the common case).
    for keyword in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(keyword).and_then(Value::as_array) {
            let mut any_ok = false;
            for branch in branches {
                let mut branch_errors = Vec::new();
                validate_at(root, branch, value, path, &mut branch_errors);
                if branch_errors.is_empty() {
                    any_ok = true;
                    break;
                }
            }
            if !any_ok {
                errors.push(FieldError {
                    field: field(path),
                    code: "invalid_value".into(),
                    detail: "does not match any accepted shape".into(),
                });
            }
            return;
        }
    }

    if let Some(types) = schema.get("type") {
        let allowed: Vec<&str> = match types {
            Value::String(single) => vec![single.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !allowed.is_empty() && !allowed.iter().any(|allowed| type_matches(allowed, value)) {
            errors.push(FieldError {
                field: field(path),
                code: "invalid_type".into(),
                detail: format!(
                    "expected {}, got {}",
                    allowed.join(" or "),
                    type_name(value)
                ),
            });
            return;
        }
    }

    if let Some(choices) = schema.get("enum").and_then(Value::as_array)
        && !choices.contains(value)
    {
        errors.push(FieldError {
            field: field(path),
            code: "invalid_value".into(),
            detail: format!("must be one of {choices:?}"),
        });
        return;
    }

    // `const`: schemars renders a closed enum as a `oneOf` of `const` branches, so a validator
    // that ignored `const` would accept any string for a closed enum's field.
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        errors.push(FieldError {
            field: field(path),
            code: "invalid_value".into(),
            detail: format!("must be {expected}"),
        });
        return;
    }

    if let Some(number) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            errors.push(FieldError {
                field: field(path),
                code: "invalid_value".into(),
                detail: format!("must be at least {min}"),
            });
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            errors.push(FieldError {
                field: field(path),
                code: "invalid_value".into(),
                detail: format!("must be at most {max}"),
            });
        }
    }

    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for name in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    errors.push(FieldError {
                        field: join(path, name),
                        code: "required".into(),
                        detail: "is required".into(),
                    });
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, member_schema) in properties {
                if let Some(member) = object.get(name) {
                    validate_at(root, member_schema, member, &join(path, name), errors);
                }
            }
            if schema
                .get("additionalProperties")
                .and_then(Value::as_bool)
                .is_some_and(|allowed| !allowed)
            {
                for name in object.keys() {
                    if !properties.contains_key(name) {
                        errors.push(FieldError {
                            field: join(path, name),
                            code: "unknown_field".into(),
                            detail: "is not a member of this tool's arguments".into(),
                        });
                    }
                }
            }
        }
    }
}

fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer" },
                "mode": { "type": "string", "enum": ["fast", "slow"] }
            },
            "required": ["count"],
            "additionalProperties": false
        })
    }

    #[test]
    fn a_valid_call_passes() {
        let args = json!({ "count": 3, "mode": "fast" });
        assert_eq!(validate_input(&schema(), &args), Vec::new());
        assert!(validate_arguments("do_thing", &schema(), &args).is_ok());
    }

    #[test]
    fn a_wrong_type_names_the_field_and_the_tool() {
        let args = json!({ "count": "three" });
        let err = validate_arguments("do_thing", &schema(), &args).unwrap_err();
        assert!(!err.retryable, "a schema refusal will not pass on retry");
        assert!(err.message.contains("do_thing"), "{}", err.message);
        assert!(err.message.contains("`count`"), "{}", err.message);
        assert!(err.message.contains("expected integer"), "{}", err.message);
    }

    #[test]
    fn an_unknown_field_is_refused() {
        let args = json!({ "count": 1, "surprise": true });
        let err = validate_arguments("do_thing", &schema(), &args).unwrap_err();
        assert!(err.message.contains("`surprise`"), "{}", err.message);
        assert!(err.message.contains("not a member"), "{}", err.message);
    }

    #[test]
    fn an_enum_typo_is_refused() {
        let args = json!({ "count": 1, "mode": "quick" });
        let err = validate_arguments("do_thing", &schema(), &args).unwrap_err();
        assert!(err.message.contains("`mode`"), "{}", err.message);
        assert!(err.message.contains("must be one of"), "{}", err.message);
    }

    #[test]
    fn a_ref_into_the_document_is_resolved() {
        let document = json!({
            "$defs": { "count": { "type": "integer" } },
            "type": "object",
            "properties": { "count": { "$ref": "#/$defs/count" } },
            "required": ["count"]
        });
        let err = validate_arguments("do_thing", &document, &json!({ "count": "x" })).unwrap_err();
        assert!(err.message.contains("expected integer"), "{}", err.message);
    }

    #[test]
    fn a_non_object_schema_accepts_everything() {
        let err = validate_arguments("do_thing", &Value::Null, &json!({ "anything": 1 }));
        assert!(err.is_ok());
    }
}
